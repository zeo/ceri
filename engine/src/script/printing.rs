use super::*;
use crate::layout::ImageLayer;
use crate::printing::{PrintJob, PrintSource};

impl ScriptRuntime {
    // print(): a page that still loads is printed once it has loaded
    pub(super) fn call_print(&mut self, frame: Option<NodeId>) -> Result<(), ScriptError> {
        if self.worker_sender.is_some() {
            return Ok(());
        }
        let sandbox = match frame.and_then(|owner| self.frame_windows.get(&owner)) {
            Some(frame) => frame.link.sandbox(),
            None => self.running_link().sandbox(),
        };
        if !self.unless_sandboxed(sandbox.modals, "printing", "allow-modals") {
            return Ok(());
        }
        if frame.is_none() && self.ready_state.get() != "complete" {
            self.print_once_loaded = true;
            return Ok(());
        }
        self.print_window(frame)
    }

    pub(crate) fn print_page(&mut self) -> Result<(), ScriptError> {
        let _heap = heap::enter(self.heap_id);
        self.print_window(None)?;
        self.drain_microtasks()
    }

    pub(super) fn print_window(&mut self, frame: Option<NodeId>) -> Result<(), ScriptError> {
        if self.printing {
            return Ok(());
        }
        let (target, origin) = match frame {
            Some(owner) => match self.frame_windows.get(&owner) {
                Some(frame) => (ListenerTarget::Object(frame.target), frame.link.origin()),
                None => return Ok(()),
            },
            None => (ListenerTarget::Window, self.link.origin()),
        };
        self.printing = true;
        let before = self
            .fire(target, "beforeprint", HostEventFields::default())
            .and_then(|_| self.show_print_media(true));
        if before.is_ok() {
            self.print_requests = self.print_requests.saturating_add(1);
            if let Some(handler) = self.print_handler.clone() {
                handler();
            }
            if let Some(dialogs) = self.script_dialogs.clone()
                && let Some(job) = self.print_job(frame)
            {
                dialogs.asked_by(&origin);
                dialogs.print(job);
            }
        }
        let after = self.show_print_media(false);
        let told = self.fire(target, "afterprint", HostEventFields::default());
        self.printing = false;
        before?;
        after?;
        told.map(|_| ())
    }

    // matchMedia('print') answers yes while the page is printed
    fn show_print_media(&mut self, print: bool) -> Result<(), ScriptError> {
        self.print_media = print;
        self.tell_media_queries()
    }

    // the document of the page or of a frame as it stands now; none for a frame without one
    pub(crate) fn print_job(&self, frame: Option<NodeId>) -> Option<PrintJob> {
        self.refresh_stylesheet();
        let mut source = match frame {
            Some(owner) => self.frame_print_source(owner)?,
            None => self.page_print_source()?,
        };
        // paper has no scroll position, no pointer over it and nothing dark behind it
        let root = source.document.root();
        let element = crate::css::root_element(&source.document);
        let state = &mut source.state;
        let offsets = state.scroll_offsets.make_mut();
        offsets.remove(&root);
        if let Some(element) = element {
            offsets.remove(&element);
        }
        state.hovered = None;
        state.color_scheme = crate::css::ColorScheme::Light;
        state.container_sizes = Shared::default();
        source
            .layers
            .extend(self.shown_frames.borrow().iter().cloned());
        Some(PrintJob::new(source))
    }

    fn page_print_source(&self) -> Option<PrintSource> {
        let mut state = self.current_style_state()?;
        let lists = self.element_lists();
        let mut sizes = self.known_image_sizes(&lists[4]);
        for (&node, natural) in state.image_sizes.iter() {
            sizes.entry(node).or_insert(*natural);
        }
        state.image_sizes = Shared::from_value(sizes);
        state.pictures = Shared::from_value(self.known_pictures(&lists[4]));
        let inputs = self.layout_inputs.as_ref()?.borrow();
        let document = self.document.borrow();
        let pictures = (lists[4].iter())
            .filter(|&&node| !self.image_deferred(node))
            .filter_map(|&node| {
                let source = (self.chosen_image_source(node).map(|(source, _)| source))
                    .or_else(|| document.attribute(node, "src"))?;
                Some((node, source.to_string()))
            })
            .collect();
        let mut layers: Vec<ImageLayer> = self.canvas_layers();
        layers.extend(self.video_layers());
        Some(PrintSource {
            document: document.clone(),
            stylesheet: inputs.stylesheet.clone(),
            state,
            fonts: inputs.fonts.clone(),
            url: self.location.borrow().to_string(),
            base: self
                .document_base()
                .unwrap_or_else(|| self.location.borrow().clone()),
            pictures,
            images: self.images.borrow().clone(),
            layers,
            selection: (self.selection.range())
                .map(|range| self.range_text_spans(range.get()))
                .unwrap_or_default(),
        })
    }

    fn frame_print_source(&self, owner: NodeId) -> Option<PrintSource> {
        let paint = self.frame_paint(owner)?;
        let page_stand = paint.document.borrow().stand_at(paint.stand);
        let document = paint.document.borrow().clone();
        self.refresh_sheet_of(&document, &paint.inputs, &paint.base);
        paint.document.borrow().stand_at(page_stand);
        let inputs = paint.inputs.borrow();
        let address = (self.frame_windows[&owner].page_location()).map_or_else(
            || self.location.borrow().to_string(),
            |at| at.borrow().to_string(),
        );
        Some(PrintSource {
            stylesheet: inputs.stylesheet.clone(),
            state: inputs.extras.clone(),
            fonts: inputs.fonts.clone(),
            url: address,
            base: paint.base,
            pictures: (paint.pictures.into_iter())
                .filter_map(|(node, source)| Some((node, source?)))
                .collect(),
            images: self.images.borrow().clone(),
            layers: paint.layers,
            selection: (paint.selections.into_iter())
                .filter(|span| span.caret.is_none())
                .collect(),
            document,
        })
    }
}
