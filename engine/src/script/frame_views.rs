use super::geometry::{KeptComputed, LayoutInputs, MeasuredLayout};
use super::ranges::text_spans;
use super::*;
use crate::css::Shared;
use crate::layout::{ImageLayer, LayoutDocument, ProseSpan, Size};
use crate::motion::MotionEvent;

// what is kept of how a frame's document looks, which is read out of the page's document by
// having it stand at the frame's root meanwhile
#[derive(Default)]
struct FrameLooks {
    measured: Option<MeasuredLayout>,
    computed: Option<KeptComputed>,
    controls: Option<ControlLists>,
    disabled: Option<DisabledControls>,
    checked: Option<CheckedControls>,
}

pub(super) struct FrameView {
    // where the document stands to be read as the frame's
    stand: (NodeId, u64),
    inputs: Rc<RefCell<LayoutInputs>>,
    looks: RefCell<FrameLooks>,
    // the policies the frame was served with and those its markup asks for
    policies: Option<Vec<String>>,
}

// what painting a frame's document takes besides its layout
pub(crate) struct FramePaint {
    pub(crate) document: Rc<RefCell<Document>>,
    // where the document stands while the frame is painted
    pub(crate) stand: (NodeId, u64),
    pub(crate) inputs: Rc<RefCell<LayoutInputs>>,
    pub(crate) base: AppUrl,
    // the source of each img, none while it waits to come near the viewport
    pub(crate) pictures: BTreeMap<NodeId, Option<String>>,
    pub(crate) layers: Vec<ImageLayer>,
    // the selected text and the caret of an editing host
    pub(crate) selections: Vec<ProseSpan>,
}

impl ScriptRuntime {
    // the size a frame's document is laid out in: the content box of its iframe, or nothing
    // while that has no box
    fn frame_box_size(&self, owner: NodeId) -> Option<Size> {
        self.box_sizes(owner).map(|(_, content)| Size {
            width: content.width,
            height: content.height,
        })
    }

    pub(super) fn measure_frame_box(&mut self, owner: NodeId) -> Option<Size> {
        if self.document.borrow().is_connected(owner) {
            self.frame_box_size(owner)
        } else {
            self.in_frame(owner, |runtime| runtime.frame_box_size(owner))?
        }
    }

    pub(super) fn frame_viewport(&mut self, owner: NodeId) -> Size {
        self.measure_frame_box(owner).unwrap_or_default()
    }

    pub(super) fn viewport_of(&self, frame: Option<NodeId>) -> Size {
        frame.map_or(
            Size {
                width: self.viewport.width,
                height: self.viewport.height,
            },
            |owner| self.frame_box_size(owner).unwrap_or_default(),
        )
    }

    // answers a question about a node of a frame from that frame's own styles and layout, or
    // none for a node of the page, which the caller answers itself. the document stands at the
    // frame's root meanwhile, so read may run no script and make no wrapper
    pub(super) fn in_frame<T>(
        &mut self,
        node: NodeId,
        read: impl FnOnce(&mut Self) -> T,
    ) -> Option<T> {
        let owner = self.frame_of_node(node)?;
        let page_inputs = self.layout_inputs.clone()?;
        let page = match self.frame_windows[&owner].page_location() {
            Some(page) => page.borrow().clone(),
            None => self.node_base(owner)?,
        };
        let size = self.measure_frame_box(owner);
        let unrendered = size.is_none();
        let size = size.unwrap_or_default();
        let view = self.frame_view(owner, &page_inputs)?;

        let viewport = ViewportMetrics {
            width: size.width,
            height: size.height,
            ..self.viewport
        };
        // without the frames no read looks for another one
        let frames = std::mem::take(&mut self.frame_windows);
        let viewport = std::mem::replace(&mut self.viewport, viewport);
        let base_url = self.base_url.replace(page);
        let document_base = self.document_base.take();
        let revealed = self.revealed.take();
        let pinned = self.measure_pinned.replace(false);
        let hovered = std::mem::replace(&mut self.hovered_node, self.frame_hovered);
        self.layout_inputs = Some(view.inputs.clone());
        self.in_frame_view = true;
        self.frame_unrendered = unrendered;
        self.gc_inhibit += 1;
        std::mem::swap(
            &mut self.computed_styles,
            &mut view.looks.borrow_mut().computed,
        );

        self.swap_looks(&view);
        let page_stand = self.document.borrow().stand_at(view.stand);
        let answer = read(self);
        self.document.borrow().stand_at(page_stand);
        self.swap_looks(&view);

        std::mem::swap(
            &mut self.computed_styles,
            &mut view.looks.borrow_mut().computed,
        );
        self.gc_inhibit -= 1;
        self.hovered_node = hovered;
        self.in_frame_view = false;
        self.frame_unrendered = false;
        self.layout_inputs = Some(page_inputs.clone());
        self.measure_pinned.set(pinned);
        self.revealed.replace(revealed);
        self.document_base.replace(document_base);
        self.base_url = base_url;
        self.viewport = viewport;
        self.frame_windows = frames;
        let notes = std::mem::take(&mut view.inputs.borrow_mut().notes);
        page_inputs.borrow_mut().notes.extend(notes);
        if let Some(frame) = self.frame_windows.get(&owner) {
            frame.view.replace(Some(view));
        }
        Some(answer)
    }

    // has what the runtime keeps about the looks of the page make way for the frame's
    fn swap_looks(&self, view: &FrameView) {
        let looks = &mut *view.looks.borrow_mut();
        std::mem::swap(&mut *self.measured.borrow_mut(), &mut looks.measured);
        std::mem::swap(&mut *self.controls.borrow_mut(), &mut looks.controls);
        std::mem::swap(
            &mut *self.disabled_controls.borrow_mut(),
            &mut looks.disabled,
        );
        std::mem::swap(&mut *self.checked_controls.borrow_mut(), &mut looks.checked);
    }

    // reads the layout an iframe shows its document in, which names the nodes of the copy
    pub(crate) fn read_frame_layout<T>(
        &mut self,
        owner: NodeId,
        read: impl FnOnce(&LayoutDocument, &Document) -> T,
    ) -> Option<T> {
        let _heap = heap::enter(self.heap_id);
        let root = self.frame_paint_root(owner)?;
        self.in_frame(root, |runtime| {
            let fonts = runtime.layout_inputs.as_ref()?.borrow().fonts.clone();
            let _fonts = crate::font::use_fonts(fonts, runtime.viewport.device_pixel_ratio);
            let measured = runtime.measure()?;
            Some(read(&measured.layout, &runtime.document.borrow()))
        })?
    }

    // whether nothing moves in any frame and nothing was written since that was last looked at
    pub(crate) fn frames_at_rest(&self) -> bool {
        let document = self.document.borrow();
        self.frames_settled == Some((document.version(), document.sheets_version()))
            && (self
                .frame_windows
                .values()
                .filter(|frame| frame.document.is_some()))
            .all(|frame| {
                let view = frame.view.borrow();
                view.as_ref()
                    .is_some_and(|view| view.inputs.borrow().motion.is_still())
            })
    }

    // settles what the styles of the frames set in motion, and answers whether anything
    // changed, with the events that calls for
    pub(crate) fn settle_frame_motion(&mut self) -> (bool, Vec<MotionEvent>) {
        let _heap = heap::enter(self.heap_id);
        let mut roots: Vec<_> = (self.frame_windows.values())
            .filter_map(|frame| Some(frame.document.as_ref()?.id))
            .collect();
        roots.sort_unstable();
        let mut changed = false;
        let mut events = Vec::new();
        for root in roots {
            self.in_frame(root, |runtime| {
                runtime.refresh_stylesheet();
                changed |= runtime.settle_motion_for_read();
                if let Some(inputs) = &runtime.layout_inputs {
                    events.extend(inputs.borrow_mut().motion.take_events());
                }
            });
        }
        let document = self.document.borrow();
        self.frames_settled = Some((document.version(), document.sheets_version()));
        drop(document);
        (changed, events)
    }

    // none for a frame whose document is closed to the page or was never written
    pub(crate) fn frame_paint(&self, owner: NodeId) -> Option<FramePaint> {
        self.frame_paint_root(owner)?;
        let base = self.frame_base(owner)?;
        let page_inputs = self.layout_inputs.clone()?;
        let view = self.frame_view(owner, &page_inputs)?;
        let lists = (view.looks.borrow().controls.as_ref())
            .map_or_else(Rc::default, |(_, lists)| lists.clone());
        let document = self.document.borrow();
        let pictures = (lists[4].iter())
            .map(|&node| {
                let source = self
                    .chosen_image_source(node)
                    .map(|(source, _)| source)
                    .or_else(|| document.attribute(node, "src"))
                    .filter(|_| !self.image_deferred(node));
                (node, source.map(str::to_string))
            })
            .collect();
        let canvases = lists[2].iter().filter_map(|&node| {
            let image = self
                .present_canvas(node)
                .or_else(|| self.canvas_links.picture(node))?;
            Some(ImageLayer {
                node,
                image,
                background: None,
                captions: None,
            })
        });
        let videos = lists[3].iter().filter_map(|&node| self.video_layer(node));
        let page_stand = document.stand_at(view.stand);
        let mut selections = (self.frame_windows[&owner].selection.range())
            .map(|range| text_spans(&document, range.get()))
            .unwrap_or_default();
        document.stand_at(page_stand);
        if let Some((host, node, offset)) = self.host_caret()
            && self.frame_of_node(host) == Some(owner)
        {
            selections.push(ProseSpan::caret(host, node, offset));
        }
        let paint = FramePaint {
            document: self.document.clone(),
            stand: view.stand,
            inputs: view.inputs.clone(),
            base,
            pictures,
            layers: canvases.chain(videos).collect(),
            selections,
        };
        self.frame_windows[&owner].view.replace(Some(view));
        Some(paint)
    }

    // the state of the elements while the document stands at the frame
    fn frame_state(&self, opened: u64) -> StyleState {
        let mut state = self.style_state(self.frame_hovered);
        if !state.script_animations.is_empty() {
            for effect in state.script_animations.make_mut().values_mut().flatten() {
                effect.clock.start -= opened as f64;
            }
        }
        let lists = self.element_lists();
        let mut image_sizes = self.known_image_sizes(&lists[4]);
        let document = self.document.borrow();
        for &node in &lists[2] {
            let size = super::canvas_size(&document, node);
            image_sizes.insert(node, crate::image::Natural::of(size));
        }
        for &node in &lists[3] {
            image_sizes.insert(node, self.natural_video(node));
        }
        StyleState {
            image_sizes: Shared::from_value(image_sizes),
            pictures: Shared::from_value(self.known_pictures(&lists[4])),
            clock: self.clock.saturating_sub(opened),
            ..state
        }
    }

    // the policies a frame adds to the page's hold for its document
    pub(super) fn settle_frame_policy(
        &self,
        owner: NodeId,
        root: NodeId,
        known: &mut Option<Vec<String>>,
    ) {
        let document = self.document.borrow();
        let served = self.frame_policy(owner).unwrap_or_default().to_string();
        let policies = std::iter::once(served)
            .chain(document.meta_policies_of(root))
            .collect::<Vec<_>>();
        if known.as_ref() == Some(&policies) {
            return;
        }
        let mut held = document.content_security_policy().clone();
        drop(document);
        for (index, policy) in policies.iter().enumerate() {
            let held = Rc::make_mut(&mut held);
            match index {
                0 => held.add(policy),
                _ => held.add_written(policy),
            }
        }
        if !held.is_empty() {
            self.document.borrow_mut().set_frame_policy(root, held);
        }
        *known = Some(policies);
    }

    fn frame_view(
        &self,
        owner: NodeId,
        page_inputs: &RefCell<LayoutInputs>,
    ) -> Option<Box<FrameView>> {
        let frame = self.frame_windows.get(&owner)?;
        let root = frame.document.as_ref()?.id;
        let mut view = (frame.view.take())
            .filter(|view| view.stand.0 == root)
            .unwrap_or_else(|| {
                let inputs = LayoutInputs::for_frame(&page_inputs.borrow());
                Box::new(FrameView {
                    stand: (root, Document::new_identity()),
                    inputs: Rc::new(RefCell::new(inputs)),
                    looks: RefCell::default(),
                    policies: None,
                })
            });
        self.settle_frame_policy(owner, root, &mut view.policies);
        self.swap_looks(&view);
        let page_stand = self.document.borrow().stand_at(view.stand);
        let state = self.frame_state(frame.opened);
        self.document.borrow().stand_at(page_stand);
        self.swap_looks(&view);
        let page = page_inputs.borrow();
        let mut inputs = view.inputs.borrow_mut();
        inputs.extras = StyleState {
            color_scheme: page.extras.color_scheme,
            reduced_motion: page.extras.reduced_motion,
            forced_colors: page.extras.forced_colors,
            font_sizes: page.extras.font_sizes,
            marker_images: inputs.extras.marker_images.clone(),
            transitions: inputs.motion.transitions().clone(),
            animation_clocks: inputs.motion.clocks().clone(),
            ..state
        };
        drop(inputs);
        Some(view)
    }
}
