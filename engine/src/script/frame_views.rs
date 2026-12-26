use super::geometry::{KeptComputed, LayoutInputs, MeasuredLayout};
use super::ranges::text_spans;
use super::*;
use crate::css::Shared;
use crate::layout::{ImageLayer, LayoutDocument, ProseSpan, Size};
use crate::motion::MotionEvent;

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

// what painting a frame's document takes besides its layout, by the nodes of the copy
pub(crate) struct FramePaint {
    pub(crate) document: Rc<RefCell<Document>>,
    pub(crate) inputs: Rc<RefCell<LayoutInputs>>,
    pub(crate) base: AppUrl,
    // the source of each img, none while it waits to come near the viewport
    pub(crate) pictures: BTreeMap<NodeId, Option<String>>,
    pub(crate) layers: Vec<ImageLayer>,
    // the selected text and the caret of an editing host
    pub(crate) selections: Vec<ProseSpan>,
}

pub(crate) struct FrameNodes {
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

    pub(crate) fn copy(&self, node: NodeId) -> Option<NodeId> {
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

    fn set(&self, nodes: &BTreeSet<NodeId>) -> BTreeSet<NodeId> {
        nodes.iter().filter_map(|&node| self.copy(node)).collect()
    }

    fn map<V: Clone>(&self, values: &BTreeMap<NodeId, V>) -> BTreeMap<NodeId, V> {
        values
            .iter()
            .filter_map(|(&node, value)| Some((self.copy(node)?, value.clone())))
            .collect()
    }

    pub(crate) fn original(&self, copy: NodeId) -> Option<NodeId> {
        self.originals.get(&copy).copied()
    }
}

impl FrameView {
    fn lists(&self) -> Rc<[Vec<NodeId>; 6]> {
        (self.controls.as_ref()).map_or_else(Rc::default, |(_, lists)| lists.clone())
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
        let revealed = self.revealed.take();
        let computed = std::mem::replace(&mut self.computed_styles, view.computed.take());
        let controls = self.controls.replace(view.controls.take());
        let disabled = self.disabled_controls.take();
        let checked = self.checked_controls.take();
        let pinned = self.measure_pinned.replace(false);
        let hovered = self.frame_hovered.and_then(|node| view.nodes.copy(node));
        let hovered = std::mem::replace(&mut self.hovered_node, hovered);
        self.layout_inputs = Some(view.inputs.clone());
        self.in_frame_view = true;
        self.frame_unrendered = unrendered;
        self.gc_inhibit += 1;

        let answer = read(self, &view.nodes);

        self.gc_inhibit -= 1;
        self.hovered_node = hovered;
        self.in_frame_view = false;
        self.frame_unrendered = false;
        self.layout_inputs = Some(page_inputs.clone());
        self.measure_pinned.set(pinned);
        self.disabled_controls.replace(disabled);
        self.checked_controls.replace(checked);
        view.controls = self.controls.replace(controls);
        view.computed = std::mem::replace(&mut self.computed_styles, computed);
        view.measured = self.measured.replace(measured);
        self.revealed.replace(revealed);
        self.document_base.replace(document_base);
        self.base_url = base_url;
        self.viewport = viewport;
        self.document = document;
        self.frame_windows = frames;
        let notes = std::mem::take(&mut view.inputs.borrow_mut().notes);
        page_inputs.borrow_mut().notes.extend(notes);
        if let Some(frame) = self.frame_windows.get(&owner) {
            frame.view.replace(Some(view));
        }
        Some(answer)
    }

    // reads the layout an iframe shows its document in, which names the nodes of the copy
    pub(crate) fn read_frame_layout<T>(
        &mut self,
        owner: NodeId,
        read: impl FnOnce(&LayoutDocument, &Document, &FrameNodes) -> T,
    ) -> Option<T> {
        let _heap = heap::enter(self.heap_id);
        let root = self.frame_paint_root(owner)?;
        self.read_frame(root, |runtime, nodes| {
            let fonts = runtime.layout_inputs.as_ref()?.borrow().fonts.clone();
            let _fonts = crate::font::use_fonts(fonts, runtime.viewport.device_pixel_ratio);
            let measured = runtime.measure()?;
            Some(read(&measured.layout, &runtime.document.borrow(), nodes))
        })?
    }

    // settles what the styles of the frames set in motion, and answers whether anything
    // changed, with the events that calls for by the nodes of the page
    pub(crate) fn settle_frame_motion(&mut self) -> (bool, Vec<MotionEvent>) {
        let _heap = heap::enter(self.heap_id);
        let mut roots: Vec<_> = (self.frame_windows.values())
            .filter_map(|frame| Some(frame.document.as_ref()?.id))
            .collect();
        roots.sort_unstable();
        let mut changed = false;
        let mut events = Vec::new();
        for root in roots {
            self.read_frame(root, |runtime, nodes| {
                runtime.refresh_stylesheet();
                changed |= runtime.settle_motion_for_read();
                let Some(inputs) = &runtime.layout_inputs else {
                    return;
                };
                let called = inputs.borrow_mut().motion.take_events();
                events.extend(called.into_iter().filter_map(|event| {
                    let node = nodes.original(event.node)?;
                    Some(MotionEvent { node, ..event })
                }));
            });
        }
        (changed, events)
    }

    // none for a frame whose document is closed to the page or was never written
    pub(crate) fn frame_paint(&self, owner: NodeId) -> Option<FramePaint> {
        self.frame_paint_root(owner)?;
        let base = self.frame_base(owner)?;
        let page_inputs = self.layout_inputs.clone()?;
        let view = self.frame_view(owner, &page_inputs)?;
        let lists = view.lists();
        let originals = |list: usize| {
            let nodes = &view.nodes;
            (lists[list].iter()).filter_map(|&copy| Some((copy, nodes.original(copy)?)))
        };
        let document = self.document.borrow();
        let pictures = originals(4)
            .map(|(copy, node)| {
                let source = self
                    .chosen_image_source(node)
                    .map(|(source, _)| source)
                    .or_else(|| document.attribute(node, "src"))
                    .filter(|_| !self.image_deferred(node));
                (copy, source.map(str::to_string))
            })
            .collect();
        let canvases = originals(2).filter_map(|(copy, node)| {
            let image = self
                .present_canvas(node)
                .or_else(|| self.canvas_links.picture(node))?;
            Some(ImageLayer {
                node: copy,
                image,
                background: None,
                captions: None,
            })
        });
        let videos = originals(3).filter_map(|(copy, node)| {
            Some(ImageLayer {
                node: copy,
                ..self.video_layer(node)?
            })
        });
        let mut selections = (self.frame_windows[&owner].selection.range())
            .and_then(|range| view.nodes.range(range.get()))
            .map(|range| text_spans(&view.document.borrow(), range))
            .unwrap_or_default();
        if let Some((host, node, offset)) = self.host_caret()
            && let Some((host, node)) = view.nodes.copy(host).zip(view.nodes.copy(node))
        {
            selections.push(ProseSpan::caret(host, node, offset));
        }
        let paint = FramePaint {
            document: view.document.clone(),
            inputs: view.inputs.clone(),
            base,
            pictures,
            layers: canvases.chain(videos).collect(),
            selections,
        };
        self.frame_windows[&owner].view.replace(Some(view));
        Some(paint)
    }

    // the page's state of a frame's elements, by the nodes of the copy
    fn frame_state(&self, view: &FrameView, opened: u64) -> StyleState {
        let nodes = &view.nodes;
        let lists = view.lists();
        let page = self.style_state(None);
        let one = |node: Option<NodeId>| node.and_then(|node| nodes.copy(node));
        let mut checked = nodes.set(&page.checked);
        let mut unchecked = nodes.set(&page.unchecked);
        for (option, original) in
            (lists[0].iter()).filter_map(|&option| Some((option, nodes.original(option)?)))
        {
            if self.is_option_selected(original) {
                checked.insert(option);
            } else {
                unchecked.insert(option);
            }
        }
        let disabled = (lists[1].iter().copied())
            .filter(|&control| {
                nodes
                    .original(control)
                    .is_some_and(|node| self.is_disabled(node))
            })
            .collect::<BTreeSet<_>>();
        let mut animations = nodes.map(&page.script_animations);
        for effect in animations.values_mut().flatten() {
            effect.clock.start -= opened as f64;
        }
        let mut image_sizes = self.image_sizes_in(nodes);
        let document = self.document.borrow();
        for &copy in &lists[2] {
            if let Some(node) = nodes.original(copy) {
                let size = super::canvas_size(&document, node);
                image_sizes.insert(copy, crate::image::Natural::of(size));
            }
        }
        for &copy in &lists[3] {
            if let Some(node) = nodes.original(copy) {
                image_sizes.insert(copy, crate::image::Natural::of(self.video_size(node)));
            }
        }
        StyleState {
            hovered: one(self.frame_hovered),
            focused: one(page.focused),
            focus_visible: page.focus_visible,
            fullscreen: one(page.fullscreen),
            active: one(page.active),
            checked: Shared::from_value(checked),
            unchecked: Shared::from_value(unchecked),
            disabled: Shared::from_value(disabled),
            indeterminate: Shared::from_value(nodes.set(&page.indeterminate)),
            custom_states: Shared::from_value(nodes.map(&page.custom_states)),
            custom_elements: Shared::from_value(nodes.set(&page.custom_elements)),
            custom_validity: Shared::from_value(nodes.map(&page.custom_validity)),
            popovers: Shared::from_value(nodes.set(&page.popovers)),
            top_layer: Shared::from_value(
                (page.top_layer.iter())
                    .filter_map(|&node| nodes.copy(node))
                    .collect::<Vec<_>>(),
            ),
            scroll_offsets: Shared::from_value(nodes.map(&page.scroll_offsets)),
            control_values: Shared::from_value(nodes.map(&page.control_values)),
            text_selections: Shared::from_value(nodes.map(&page.text_selections)),
            user_interacted: Shared::from_value(nodes.set(&page.user_interacted)),
            script_animations: Shared::from_value(animations),
            image_sizes: Shared::from_value(image_sizes),
            pictures: Shared::from_value(self.pictures_in(nodes)),
            clock: self.clock.saturating_sub(opened),
            ..StyleState::default()
        }
    }

    fn frame_view(
        &self,
        owner: NodeId,
        page_inputs: &RefCell<LayoutInputs>,
    ) -> Option<Box<FrameView>> {
        let frame = self.frame_windows.get(&owner)?;
        let root = frame.document.as_ref()?.id;
        let held = frame.view.take();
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
                let (inputs, earlier) = held.map_or_else(
                    || {
                        let inputs = LayoutInputs::for_frame(&page_inputs.borrow());
                        (Rc::new(RefCell::new(inputs)), None)
                    },
                    |view| (view.inputs, Some(view.nodes)),
                );
                inputs.borrow_mut().sheets_version = u64::MAX;
                if let Some(earlier) = &earlier {
                    (inputs.borrow_mut().motion)
                        .carry_over(|node| nodes.copy(earlier.original(node)?));
                }
                let lists = Rc::new(super::list_elements(&copy));
                let controls = Some((copy.selector_version(), lists));
                Box::new(FrameView {
                    document: Rc::new(RefCell::new(copy)),
                    inputs,
                    measured: None,
                    computed: None,
                    controls,
                    nodes,
                    change_stamp: document.change_stamp(),
                    rules_version: document.rules_version(),
                })
            }
        };
        drop(document);
        let state = self.frame_state(&view, frame.opened);
        let page = page_inputs.borrow();
        let mut inputs = view.inputs.borrow_mut();
        inputs.extras = StyleState {
            color_scheme: page.extras.color_scheme,
            reduced_motion: page.extras.reduced_motion,
            forced_colors: page.extras.forced_colors,
            marker_images: inputs.extras.marker_images.clone(),
            transitions: inputs.motion.transitions().clone(),
            animation_clocks: inputs.motion.clocks().clone(),
            ..state
        };
        drop(inputs);
        Some(view)
    }
}
