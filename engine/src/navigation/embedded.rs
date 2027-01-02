// frames of other origins. each shows a page that a browser of its own runs, with its own heap,
// document and storage, so nothing of it is in reach of the page around it but what a link
// carries: messages, focus and where to go. this browser lends it a place, input and time

use super::{
    AppUrl, BodySink, Browser, DocumentResponse, ExternalReport, ExternalRequest, FramePage,
    HistoryCommit, LoadedResource, NavigationError, PacketSink, PageText, Resource,
    ResourceProvider, ResourceRequest, ResourceResponse, ServiceWorkerLine, SocketConnector,
};
use crate::dom::NodeId;
use crate::host::{EngineHost, InputEvent, InputResult, PointerButton};
use crate::image::Image;
use crate::layout::Size;
use crate::script::remote::WindowLink;
use crate::script::{Delegation, ForeignLoad, HistoryState};
use crate::{PageFeature, ScriptRuntime};
use std::rc::Rc;
use std::sync::Arc;

// what a browser knows of the page it stands in
pub(super) struct Embedding {
    pub(super) observation: Option<Box<super::observe::Observer>>,
    pub(super) link: Rc<WindowLink>,
    // the origin of the outermost page, which storage and cookies are kept apart by
    site: String,
    // what the iframe hands over, which each page that comes for the frame is held to
    allow: Vec<Delegation>,
    // the first page, which came before the browser did
    first: Option<(LoadedResource, DocumentResponse)>,
    // a page of the origin around the frame, which goes back to it
    pub(super) returned: Option<(FramePage, String)>,
    // a page has finished loading since the one around it last looked
    loaded: bool,
}

pub(super) struct Embedded {
    target: u32,
    host: Box<EngineHost>,
    image: Option<Arc<Image>>,
    fullscreen: bool,
}

// where the pointer went down in a frame, which hears it until the click after the release
#[derive(Clone, Copy)]
pub(super) struct EmbeddedPress {
    owner: NodeId,
    released: bool,
}

impl Embedded {
    pub(super) fn browser(&self) -> &Browser {
        self.host.browser()
    }

    pub(super) fn browser_mut(&mut self) -> &mut Browser {
        self.host.browser_mut()
    }

    // what the page looks like at a size, painted anew only when it changed and can be seen
    pub(super) fn picture(&mut self, viewport: Size, scale: f32, seen: bool) -> Option<Arc<Image>> {
        let shown = if self.host.viewport() != viewport {
            self.host.input(InputEvent::Resize(viewport)).map(drop)
        } else {
            Ok(())
        };
        let shown = shown.and_then(|()| {
            if (self.host.scale() - scale).abs() > 1e-4 {
                self.host.input(InputEvent::ScaleChanged(scale))?;
            }
            if seen { self.host.render() } else { Ok(None) }
        });
        if let Ok(Some(frame)) = shown {
            self.image = Some(Arc::new(crate::paint::canvas_image(&frame.canvas)));
        }
        self.image.clone()
    }

    pub(super) fn console_logs(&mut self) -> Vec<(String, String)> {
        self.host.browser_mut().take_console_logs()
    }
}

// asks for what a page in a frame needs, telling the host which pages it stands in
pub(crate) fn framed_provider(
    inner: Rc<dyn ResourceProvider>,
    link: Rc<WindowLink>,
) -> Rc<dyn ResourceProvider> {
    Rc::new(Framed { inner, link })
}

struct Framed {
    inner: Rc<dyn ResourceProvider>,
    link: Rc<WindowLink>,
}

impl Framed {
    fn frame(&self, request: &ResourceRequest) -> ResourceRequest {
        if !request.framing().is_empty() {
            return request.clone();
        }
        // the document that asks may have been left since, for another one in the same frame
        if request.frame_context() != 0
            && request.destination() != super::ResourceDestination::Frame
        {
            return request.clone().framed_by(self.link.origins());
        }
        // a new document inherits its parent's filters but the old page still initiates the navigation
        let context = if request.destination() == super::ResourceDestination::Frame {
            self.link.parent().map_or(0, |p| p.frame_context())
        } else {
            self.link.frame_context()
        };
        request
            .clone()
            .framed_by(self.link.origins())
            .with_frame_context(context)
    }
    fn external(&self, request: &ExternalRequest) -> ExternalRequest {
        if !request.framing().is_empty() {
            return request.clone();
        }
        let context = match request.frame_context() {
            0 => self.link.frame_context(),
            context => context,
        };
        request
            .clone()
            .framed_by(self.link.origins())
            .with_frame_context(context)
    }

    // a page further in has already named the ones around it, and this one with them
    fn framing(&self, named: &[String]) -> Vec<String> {
        match named {
            [] => self.link.origins(),
            _ => named.to_vec(),
        }
    }
}

// the same for other threads, with the pages as they stood when the request was made
struct SharedFramed {
    inner: Arc<dyn ResourceProvider + Send + Sync>,
    around: Vec<String>,
    context: u64,
}

impl SharedFramed {
    fn framed(&self, request: &ResourceRequest) -> ResourceRequest {
        match request.framing() {
            [] => request
                .clone()
                .framed_by(self.around.clone())
                .with_frame_context(self.context_of(request.frame_context())),
            _ => request.clone(),
        }
    }

    fn context_of(&self, named: u64) -> u64 {
        if named == 0 { self.context } else { named }
    }
}

impl ResourceProvider for SharedFramed {
    fn asks_worker(&self) -> bool {
        self.inner.asks_worker()
    }

    fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
        self.provide_request(&ResourceRequest::get(url.clone()))
    }

    fn provide_external(
        &self,
        request: &ExternalRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        match request.framing() {
            [] => (self.inner).provide_external(
                &request
                    .clone()
                    .framed_by(self.around.clone())
                    .with_frame_context(self.context_of(request.frame_context())),
            ),
            _ => self.inner.provide_external(request),
        }
    }

    fn storage_access(&self, framing: &[String], context: u64, ask: bool) -> bool {
        let around = match framing {
            [] => &self.around,
            _ => framing,
        };
        self.inner
            .storage_access(around, self.context_of(context), ask)
    }

    fn connect_socket(&self, url: &str) -> Option<SocketConnector> {
        self.connect_socket_from(url, &[], 0)
    }

    fn connect_framed_socket(&self, url: &str, framing: &[String]) -> Option<SocketConnector> {
        self.connect_socket_from(url, framing, 0)
    }

    fn connect_socket_from(
        &self,
        url: &str,
        framing: &[String],
        context: u64,
    ) -> Option<SocketConnector> {
        let around = match framing {
            [] => &self.around,
            _ => framing,
        };
        self.inner
            .connect_socket_from(url, around, self.context_of(context))
    }

    fn provide_request(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<Resource>, NavigationError> {
        self.inner.provide_request(&self.framed(request))
    }

    fn provide_response(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        self.inner.provide_response(&self.framed(request))
    }

    fn provide_in_pieces(
        &self,
        request: &ResourceRequest,
        sink: &dyn BodySink,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        self.inner.provide_in_pieces(&self.framed(request), sink)
    }
}

impl ResourceProvider for Framed {
    fn asks_worker(&self) -> bool {
        self.inner.asks_worker()
    }

    fn service_worker_line(&self, client: &str, news: PacketSink) -> Option<ServiceWorkerLine> {
        self.inner.service_worker_line(client, news)
    }

    fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
        Some(Arc::new(SharedFramed {
            inner: self.inner.shared()?,
            around: self.link.origins(),
            context: self.link.frame_context(),
        }))
    }

    fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
        self.provide_request(&ResourceRequest::get(url.clone()))
    }

    fn provide_external(
        &self,
        request: &ExternalRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        let request = self.external(request);
        self.inner.provide_external(&request)
    }

    fn spawn_external(&self, request: &ExternalRequest, report: ExternalReport) -> bool {
        let request = self.external(request);
        self.inner.spawn_external(&request, report)
    }

    fn provide_request(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<Resource>, NavigationError> {
        let request = self.frame(request);
        self.inner.provide_request(&request)
    }

    fn provide_response(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        let request = self.frame(request);
        self.inner.provide_response(&request)
    }

    fn page_cookies(&self, page: &ResourceRequest) -> Option<Vec<crate::PageCookie>> {
        self.inner.page_cookies(&self.frame(page))
    }

    fn set_page_cookie(&self, page: &ResourceRequest, cookie: &crate::PageCookie) -> bool {
        self.inner.set_page_cookie(&self.frame(page), cookie)
    }

    fn media(&self, url: &AppUrl) -> Option<crate::MediaSource> {
        self.inner.media(url)
    }

    fn connect_socket(&self, url: &str) -> Option<SocketConnector> {
        self.connect_framed_socket(url, &[])
    }

    fn connect_framed_socket(&self, url: &str, framing: &[String]) -> Option<SocketConnector> {
        self.connect_socket_from(url, framing, 0)
    }

    fn connect_socket_from(
        &self,
        url: &str,
        framing: &[String],
        context: u64,
    ) -> Option<SocketConnector> {
        let context = match context {
            0 => self.link.frame_context(),
            context => context,
        };
        self.inner
            .connect_socket_from(url, &self.framing(framing), context)
    }

    fn storage_access(&self, framing: &[String], context: u64, ask: bool) -> bool {
        let context = match context {
            0 => self.link.frame_context(),
            context => context,
        };
        self.inner
            .storage_access(&self.framing(framing), context, ask)
    }
}

impl Embedding {
    // whether the page it was made for has yet to show, which the page around it let in
    pub(super) fn is_opening(&self) -> bool {
        self.first.is_some()
    }
}

impl Browser {
    // the origin storage is kept apart by, for a page in a frame of another origin
    pub(super) fn storage_key(&self, origin: &str) -> String {
        match &self.embedding {
            Some(embedding) => format!("{origin}^{}", embedding.site),
            None => origin.to_string(),
        }
    }

    pub(super) fn first_page(&mut self) -> Option<(LoadedResource, DocumentResponse)> {
        self.embedding.as_mut()?.first.take()
    }

    // whether a page of `origin` has `feature` here: a page of its own does, and one in a frame
    // does while the page around it hands the feature to that origin
    pub(super) fn lends(&self, feature: &str, origin: &str) -> bool {
        self.embedding.as_ref().is_none_or(|it| {
            (it.allow.iter())
                .find(|delegation| delegation.feature == feature)
                .is_some_and(|delegation| delegation.reaches(origin))
        })
    }

    // in whose name a page asks the user, and which features it may ask for at all
    pub(super) fn asks_for(
        &self,
        runtime: &ScriptRuntime,
        origin: &str,
    ) -> (String, Vec<PageFeature>) {
        let site = (self.embedding.as_ref()).map_or(origin, |embedding| &embedding.site);
        let features = (PageFeature::ALL.into_iter())
            .filter(|feature| match feature {
                PageFeature::Notifications => site == origin,
                feature => {
                    self.lends(feature.name(), origin)
                        && runtime.policy_leaves(feature.name(), origin)
                }
            })
            .collect();
        (site.to_string(), features)
    }

    fn lends_here(&self, feature: &str) -> bool {
        (self.current_url()).is_some_and(|url| self.lends(feature, url.origin()))
    }

    pub(super) fn note_loaded(&mut self) {
        if let Some(embedding) = &mut self.embedding {
            embedding.loaded = true;
        }
    }

    // whether a page that came for this frame may show in it; one of the origin around it goes
    // back to be opened there
    pub(super) fn keeps_page(
        &mut self,
        url: &AppUrl,
        text: &mut Option<PageText>,
        response: &DocumentResponse,
        referrer: &str,
    ) -> Result<bool, String> {
        let Some(embedding) = &mut self.embedding else {
            return Ok(true);
        };
        let Some(around) = embedding.link.parent() else {
            return Ok(false);
        };
        let mut page = FramePage {
            client: response.client.clone(),
            frame_context: response.frame_context,
            origin_policy: response.origin_policy.clone(),
            user_agent: response.user_agent.clone(),
            url: url.clone(),
            text: PageText::default(),
            policy: response
                .policy
                .clone()
                .or_else(|| self.extension_page.as_ref()?.policy().map(str::to_owned)),
            frame_options: response.frame_options.clone(),
            referrer_policy: response.referrer_policy.clone(),
        };
        around.admits(&page)?;
        embedding.link.set_frame_context(page.frame_context);
        // one that is of no origin the page around it could share stays apart
        if around.origin() != page.url.origin() || text.is_none() || !page.sandbox().origin {
            return Ok(true);
        }
        page.text = text.take().unwrap_or_default();
        embedding.returned = Some((page, referrer.to_string()));
        Ok(false)
    }

    fn extension_frame(&self, url: &AppUrl, link: &WindowLink) -> Option<Browser> {
        let runtime = &self.page.as_ref()?.runtime;
        let scripts = runtime.content_provider.as_ref()?;
        let info = super::ExtensionFrame {
            document: self.current_url()?.clone(),
            entry: url.clone(),
            revision: runtime.content_revision,
            frame_id: link.id(),
        };
        if scripts.revision() != info.revision {
            return None;
        }
        let page = Rc::new(super::ExtensionPage {
            entry: url.clone(),
            manifest: scripts.frame_manifest(&info)?,
            messages: scripts.messages(url.host(), info.revision),
            source: super::ExtensionSource::Frame {
                info,
                scripts: scripts.clone(),
            },
        });
        let mut child = Browser::with_resource_provider(Default::default(), page.clone());
        child.extension_page = Some(page);
        Some(child)
    }

    fn open_embedded(&mut self, load: ForeignLoad) {
        let ForeignLoad {
            observation,
            owner,
            target,
            link,
            page,
            referrer,
            viewport,
            mut allow,
        } = load;
        // a frame can't hand on what it doesn't have itself
        allow.retain(|delegation| {
            delegation.feature == "cross-origin-isolated"
                || self.embedding.is_none()
                || self.lends_here(&delegation.feature)
        });
        let site = match &self.embedding {
            Some(embedding) => embedding.site.clone(),
            None => link.top().origin(),
        };
        let mut child = if page.url.scheme() == "chrome-extension" {
            let Some(frame) = self.extension_frame(&page.url, &link) else {
                if let Some(page) = &mut self.page
                    && let Err(error) = page.runtime.finish_foreign(owner, target)
                {
                    page.runtime.report(error.to_string());
                }
                return;
            };
            allow.clear();
            frame
        } else {
            let mut child = Browser::new(self.resources.clone());
            child.resource_provider = self
                .resource_provider
                .clone()
                .map(|inner| framed_provider(inner, link.clone()));
            child.file_picker = self.file_picker.clone();
            child.clipboard_provider = self.clipboard_provider.clone();
            child.script_dialogs = self.script_dialogs.clone();
            child.media_controls = self.media_controls.clone();
            child.audio_device = self.audio_device.clone();
            child.media_decoder = self.media_decoder.clone();
            child.media_encoder = self.media_encoder.clone();
            #[cfg(feature = "media")]
            {
                child.microphones = self.microphones.clone();
                child.cameras = self.cameras.clone();
            }
            child.page_access = self.page_access.clone();
            child.gamepads = self.gamepads.clone();
            child.screen_wake = self.screen_wake.clone();
            if link.sandbox().popups {
                child.link_opener = self.link_opener.clone();
            }
            child.user_stylesheet = self.user_stylesheet.clone();
            child.storage_directory = self.storage_directory.clone();
            child.web_local_storages = self.web_local_storages.clone();
            child.web_session_storages = self.web_session_storages.clone();
            child
        };
        child.web_mode = true;
        child.site = self.site;
        child.time_zone = self.time_zone.clone();
        child.real_time = self.real_time;
        child.locale = self.locale.clone();
        child.display = self.display;
        child.see_through = true;
        child.muted = self.muted;
        child.waker = self.waker.clone();
        child.frame_interval = self.frame_interval;
        child.visible = self.visible;
        child.focused = false;
        child.pointer_modifiers = self.pointer_modifiers;
        child.preferences = self.preferences.clone();
        child.overlay_scrollbars = self
            .overlay_scrollbars
            .map(|_| super::OverlayScrollbars::new());
        child.fonts = Rc::new(self.fonts.without_web_faces());
        let url = page.url.clone();
        let html = page.text.html.clone();
        let answer = DocumentResponse {
            client: page.client,
            frame_context: page.frame_context,
            origin_policy: page.origin_policy,
            user_agent: page.user_agent,
            policy: page.policy,
            frame_options: page.frame_options,
            referrer_policy: page.referrer_policy,
            text: Some(page.text),
            ..DocumentResponse::default()
        };
        child.embedding = Some(Embedding {
            observation,
            link,
            site,
            allow,
            first: Some((
                LoadedResource::new(page.url, Resource::new("text/html", html)),
                answer,
            )),
            returned: None,
            loaded: false,
        });
        let scale = self.effective_dpr(self.viewport.device_pixel_ratio);
        let mut host = Box::new(EngineHost::with_scale(child, viewport, scale));
        let mut state = HistoryState::default();
        state.set_referrer(referrer);
        let opened = host.browser_mut().navigate_request(
            ResourceRequest::get(url.clone()),
            HistoryCommit::Push { state },
            0,
        );
        if let Err(error) = opened {
            self.report(format!("Failed to open frame '{url}': {error}"));
        }
        host.browser_mut().note_loaded();
        if let Some(page) = &self.page {
            page.embedded.borrow_mut().insert(
                owner,
                Embedded {
                    target,
                    host,
                    image: None,
                    fullscreen: false,
                },
            );
        }
    }

    fn report(&mut self, message: String) {
        if let Some(page) = &mut self.page {
            page.runtime.report(message);
        }
    }

    // opens, closes and hears from the pages in frames, and answers whether anything changed
    pub(super) fn settle_embedded(&mut self) -> Result<bool, NavigationError> {
        let Some(page) = self.page.as_mut() else {
            return Ok(false);
        };
        let load = page.runtime.next_foreign_load();
        if load.is_none() && page.embedded.get_mut().is_empty() {
            return Ok(false);
        }
        let mut changed = load.is_some();
        if let Some(load) = load {
            // a page in the frame before hears that it goes
            if let Some(mut before) = page.embedded.get_mut().remove(&load.owner) {
                before.host.browser_mut().leave_page(false);
            }
            self.open_embedded(load);
        }
        let Some(page) = self.page.as_mut() else {
            return Ok(changed);
        };
        let mut embedded = std::mem::take(page.embedded.get_mut());
        let mut outcome = Ok(());
        embedded.retain(|&owner, frame| {
            if page.runtime.foreign_target(owner) != Some(frame.target) {
                frame.host.browser_mut().leave_page(false);
                changed = true;
                return false;
            }
            let Some(embedding) = &mut frame.host.browser_mut().embedding else {
                return false;
            };
            let returned = embedding.returned.take();
            let loaded = std::mem::take(&mut embedding.loaded);
            let settled = match returned {
                Some((back, referrer)) => page.runtime.take_back_frame(
                    owner,
                    frame.target,
                    back,
                    referrer,
                    embedding.observation.take(),
                ),
                None if loaded => page.runtime.finish_foreign(owner, frame.target),
                None => return true,
            };
            changed = true;
            outcome = std::mem::replace(&mut outcome, Ok(())).and(settled);
            let stays = page.runtime.foreign_target(owner) == Some(frame.target);
            if !stays {
                frame.host.browser_mut().leave_page(false);
            }
            stays
        });
        page.embedded.replace(embedded);
        outcome.map_err(super::script_error)?;
        changed |= self.settle_embedded_fullscreen()?;
        Ok(changed)
    }

    // an element of a framed page fills the window through its iframe
    fn settle_embedded_fullscreen(&mut self) -> Result<bool, NavigationError> {
        let Some(page) = self.page.as_mut() else {
            return Ok(false);
        };
        let mut changed = false;
        for (&owner, frame) in page.embedded.get_mut() {
            let wants = frame.browser().fullscreen();
            let holds = page.runtime.fullscreen_node() == Some(owner);
            if wants && !frame.fullscreen {
                changed = true;
                if frame.browser().lends_here("fullscreen") {
                    page.runtime
                        .fill_with_frame(owner)
                        .map_err(super::script_error)?;
                    frame.fullscreen = true;
                } else {
                    frame.host.browser_mut().exit_fullscreen()?;
                }
            } else if frame.fullscreen && !(wants && holds) {
                changed = true;
                frame.fullscreen = false;
                if holds {
                    page.runtime
                        .leave_fullscreen()
                        .map_err(super::script_error)?;
                }
                if wants {
                    frame.host.browser_mut().exit_fullscreen()?;
                }
            }
        }
        Ok(changed)
    }

    // does something to every page in a frame, and counts those that look different after it
    pub(super) fn each_embedded(
        &mut self,
        mut act: impl FnMut(&mut EngineHost) -> Result<usize, NavigationError>,
    ) -> usize {
        let Some(page) = self.page.as_mut() else {
            return 0;
        };
        let mut done = 0;
        let mut failures = Vec::new();
        for frame in page.embedded.get_mut().values_mut() {
            let before = frame.host.is_dirty();
            match act(&mut frame.host) {
                Ok(ran) => done += ran,
                Err(error) => failures.push(format!("a page in a frame failed: {error}")),
            }
            done += usize::from(!before && frame.host.is_dirty());
        }
        for failure in failures {
            page.runtime.report(failure);
        }
        done
    }

    pub(super) fn tell_embedded(&mut self, event: &InputEvent) {
        self.each_embedded(|host| host.input(event.clone()).map(|_| 0));
    }

    pub(super) fn embedded_wake(&self) -> Option<u64> {
        let page = self.page.as_ref()?;
        let embedded = page.embedded.borrow();
        (embedded.values())
            .filter_map(|frame| frame.host.next_wake())
            .min()
    }

    // the iframe whose page has the focus, when that runs apart
    fn focused_embedded(&self) -> Option<NodeId> {
        let page = self.page.as_ref()?;
        let owner = page.runtime.focused_frame()?;
        page.embedded.borrow().contains_key(&owner).then_some(owner)
    }

    // has the page in a frame focused where its iframe is and the window is
    pub(crate) fn settle_embedded_focus(&mut self) {
        let focused = self.focused_embedded().filter(|_| self.focused);
        let Some(page) = self.page.as_mut() else {
            return;
        };
        for (&owner, frame) in page.embedded.get_mut() {
            let wanted = focused == Some(owner);
            if frame.browser().focused != wanted {
                let event = if wanted {
                    InputEvent::Focus
                } else {
                    InputEvent::Blur
                };
                if let Err(error) = frame.host.input(event) {
                    page.runtime
                        .report(format!("a page in a frame failed: {error}"));
                }
            }
        }
    }

    fn embedded_at(
        &mut self,
        viewport: Size,
        x: f32,
        y: f32,
    ) -> Result<Option<NodeId>, NavigationError> {
        let (x, y) = self.unzoom_point(x, y);
        let Some(owner) = self.input_hit(viewport, x, y)? else {
            return Ok(None);
        };
        let Some(page) = &self.page else {
            return Ok(None);
        };
        if page.runtime.pointer_captor().is_some() {
            return Ok(None);
        }
        if page.embedded.borrow().contains_key(&owner) {
            let inside = self
                .layout(viewport)?
                .frame_point(owner, x, y)
                .is_some_and(|at| at.2);
            return Ok(inside.then_some(owner));
        }
        if !page.runtime.has_child_frames(owner) {
            return Ok(None);
        }
        let Some(hit) = self.frame_hit_at(viewport, owner, (x, y), false)? else {
            return Ok(None);
        };
        let page = self.page.as_ref().ok_or(NavigationError::NoPage)?;
        if !page.embedded.borrow().contains_key(&hit.node) {
            return Ok(None);
        }
        let inside = self
            .read_layout_with(viewport, hit.node, |layout, node| {
                layout.frame_point(node, hit.point.0, hit.point.1)
            })?
            .is_some_and(|at| at.2);
        Ok(inside.then_some(hit.node))
    }

    fn embedded_point(
        &mut self,
        viewport: Size,
        mut owner: NodeId,
        mut point: (f32, f32),
        outward: bool,
    ) -> Result<Option<(f32, f32)>, NavigationError> {
        let project = |layout: &crate::layout::LayoutDocument, node, (x, y)| {
            if outward {
                layout.frame_place(node, x, y)
            } else {
                layout.frame_point(node, x, y).map(|(x, y, _)| (x, y))
            }
        };
        let page = self.page.as_ref().ok_or(NavigationError::NoPage)?;
        let Some(parent) = page.runtime.frame_of_node(owner) else {
            let layout = self.layout(viewport)?;
            return Ok(project(&layout, owner, point));
        };
        let mut path = vec![owner, parent];
        owner = parent;
        while let Some(parent) = page.runtime.frame_of_node(owner) {
            path.push(parent);
            owner = parent;
        }
        if !outward {
            path.reverse();
        }
        for owner in path {
            let next = self
                .read_layout_with(viewport, owner, |layout, node| project(layout, node, point))?;
            let Some(next) = next else { return Ok(None) };
            point = next;
        }
        Ok(Some(point))
    }

    fn pass_on(
        &mut self,
        viewport: Size,
        owner: NodeId,
        event: InputEvent,
    ) -> Result<InputResult, NavigationError> {
        let Some(page) = self.page.as_mut() else {
            return Ok(InputResult::default());
        };
        let Some(frame) = page.embedded.get_mut().get_mut(&owner) else {
            return Ok(InputResult::default());
        };
        let mut result = match frame.host.input(event) {
            Ok(result) => result,
            Err(error) => {
                page.runtime
                    .report(format!("a page in a frame failed: {error}"));
                InputResult::default()
            }
        };
        if let Some([x, y, width, height]) = result.ime_cursor_area {
            let place = self.embedded_point(viewport, owner, (x as f32, y as f32), true)?;
            result.ime_cursor_area = place.map(|(x, y)| {
                let shown = |along: f32| (along * self.zoom).round() as i32;
                [shown(x), shown(y), width, height]
            });
        }
        // the page in the frame moves no window
        result.region = None;
        self.process_pending_navigation()?;
        Ok(result)
    }

    fn pass_pointer(
        &mut self,
        viewport: Size,
        owner: NodeId,
        event: &InputEvent,
    ) -> Result<InputResult, NavigationError> {
        let mut event = event.clone();
        let (InputEvent::PointerMove { x, y }
        | InputEvent::PointerDown { x, y, .. }
        | InputEvent::PointerUp { x, y, .. }
        | InputEvent::Click { x, y }
        | InputEvent::Scroll { x, y, .. }
        | InputEvent::SmoothScroll { x, y, .. }) = &mut event
        else {
            return Ok(InputResult::default());
        };
        let point = self.unzoom_point(*x, *y);
        let Some((left, top)) = self.embedded_point(viewport, owner, point, false)? else {
            return Ok(InputResult::default());
        };
        (*x, *y) = (left, top);
        self.pass_on(viewport, owner, event)
    }

    // an input that is for a page in a frame, which this page then hears nothing of; none for
    // one of its own. a page that holds the pointer keeps it over the frame too
    pub(crate) fn embedded_input(
        &mut self,
        viewport: Size,
        event: &InputEvent,
        held: bool,
        scrolling: bool,
    ) -> Result<Option<InputResult>, NavigationError> {
        if (self.page.as_ref()).is_none_or(|page| page.embedded.borrow().is_empty()) {
            self.embedded_hover = None;
            self.embedded_press = None;
            return Ok(None);
        }
        let pressed = self.embedded_press;
        match event {
            InputEvent::PointerMove { x, y } => {
                let owner = match pressed.filter(|press| !press.released) {
                    Some(press) => Some(press.owner),
                    None if held => None,
                    None => self.embedded_at(viewport, *x, *y)?,
                };
                let before = std::mem::replace(&mut self.embedded_hover, owner);
                if let Some(left) = before.filter(|_| before != owner) {
                    let away = InputEvent::PointerMove { x: -1.0, y: -1.0 };
                    self.pass_on(viewport, left, away)?;
                }
                let Some(owner) = owner else {
                    return Ok(None);
                };
                // the iframe itself is hovered from here on
                let entered =
                    before != Some(owner) && self.dispatch_at(viewport, *x, *y, "pointermove")?;
                let mut result = self.pass_pointer(viewport, owner, event)?;
                if let Some(cursor) = result.cursor {
                    self.cursor = cursor;
                }
                result.handled |= entered;
                Ok(Some(result))
            }
            InputEvent::PointerDown { x, y, .. } => {
                let owner = match pressed.filter(|press| !press.released) {
                    Some(press) => Some(press.owner),
                    None if held => None,
                    None => self.embedded_at(viewport, *x, *y)?,
                };
                self.embedded_press = owner.map(|owner| EmbeddedPress {
                    owner,
                    released: false,
                });
                let Some(owner) = owner else {
                    return Ok(None);
                };
                if let Some(page) = self.page.as_mut() {
                    page.runtime.note_activation();
                    page.runtime
                        .focus_frame(owner)
                        .map_err(super::script_error)?;
                }
                self.settle_embedded_focus();
                self.pass_pointer(viewport, owner, event).map(Some)
            }
            InputEvent::PointerUp { button, .. } => {
                let Some(press) = pressed.filter(|press| !press.released) else {
                    return Ok(None);
                };
                let result = self.pass_pointer(viewport, press.owner, event)?;
                // only the primary button is followed by a click
                self.embedded_press =
                    (*button == PointerButton::Primary).then_some(EmbeddedPress {
                        released: true,
                        ..press
                    });
                Ok(Some(result))
            }
            InputEvent::Click { x, y } => {
                self.embedded_press = None;
                let owner = match pressed {
                    Some(press) => Some(press.owner),
                    None if held => None,
                    None => self.embedded_at(viewport, *x, *y)?,
                };
                match owner {
                    Some(owner) => self.pass_pointer(viewport, owner, event).map(Some),
                    None => Ok(None),
                }
            }
            InputEvent::Scroll { x, y, .. } | InputEvent::SmoothScroll { x, y, .. } => {
                if scrolling {
                    return Ok(None);
                }
                let Some(owner) = self.embedded_at(viewport, *x, *y)? else {
                    return Ok(None);
                };
                let result = self.pass_pointer(viewport, owner, event)?;
                // what the frame has no use for scrolls the page
                Ok(result.handled.then_some(result))
            }
            InputEvent::KeyDown { .. }
            | InputEvent::KeyDownWithModifiers { .. }
            | InputEvent::Key { .. }
            | InputEvent::TextInput { .. }
            | InputEvent::CompositionUpdate { .. }
            | InputEvent::CompositionCommit { .. }
            | InputEvent::CompositionCancel => {
                let Some(owner) = self.focused_embedded() else {
                    return Ok(None);
                };
                if let Some(page) = self.page.as_mut()
                    && matches!(
                        event,
                        InputEvent::KeyDown { .. }
                            | InputEvent::KeyDownWithModifiers { .. }
                            | InputEvent::Key { pressed: true, .. }
                    )
                {
                    page.runtime.note_activation();
                }
                let mut result = self.pass_on(viewport, owner, event.clone())?;
                result.handled |= self.leave_embedded_by_tab(owner)?;
                Ok(Some(result))
            }
            _ => Ok(None),
        }
    }

    // goes on past a frame whose page tab ran out of
    fn leave_embedded_by_tab(&mut self, owner: NodeId) -> Result<bool, NavigationError> {
        let Some(page) = self.page.as_mut() else {
            return Ok(false);
        };
        let left = (page.embedded.get_mut().get(&owner))
            .and_then(|frame| frame.browser().embedding.as_ref()?.link.take_tabbed_out());
        let Some(backwards) = left else {
            return Ok(false);
        };
        page.runtime
            .step_focus(backwards)
            .map_err(super::script_error)?;
        self.enter_embedded_by_tab(backwards)?;
        self.settle_embedded_focus();
        Ok(true)
    }

    // tab reached a frame, whose page takes it to its first stop
    pub(super) fn enter_embedded_by_tab(
        &mut self,
        backwards: bool,
    ) -> Result<bool, NavigationError> {
        // frames that have nothing to stop at pass it on
        for _ in 0..16 {
            let Some(owner) = self.focused_embedded() else {
                return Ok(false);
            };
            self.settle_embedded_focus();
            let Some(page) = self.page.as_mut() else {
                return Ok(false);
            };
            let Some(frame) = page.embedded.get_mut().get_mut(&owner) else {
                return Ok(false);
            };
            let inner = frame.host.browser_mut();
            if let Some(inner) = &mut inner.page {
                inner
                    .runtime
                    .step_focus(backwards)
                    .map_err(super::script_error)?;
            }
            inner.enter_embedded_by_tab(backwards)?;
            let left = (inner.embedding.as_ref()).and_then(|it| it.link.take_tabbed_out());
            if left.is_none() {
                return Ok(true);
            }
            page.runtime
                .step_focus(backwards)
                .map_err(super::script_error)?;
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::navigation::ResourceBundle;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    const VIEW: Size = Size {
        width: 200.0,
        height: 200.0,
    };

    type Answer = (u16, &'static [(&'static str, &'static str)], &'static str);

    struct Web {
        pages: BTreeMap<&'static str, Answer>,
        asked: RefCell<Vec<(String, bool, String)>>,
    }

    impl ResourceProvider for Web {
        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            let url = request.url().without_fragment();
            self.asked.borrow_mut().push((
                url.to_string(),
                request.is_top_level(),
                request.framing().join(" "),
            ));
            let Some((status, headers, body)) = self.pages.get(url.to_string().as_str()) else {
                return Ok(None);
            };
            let headers = (headers.iter())
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            ResourceResponse::new(*status, "text/html", headers, body.as_bytes()).map(Some)
        }
    }

    fn open(pages: &[(&'static str, Answer)]) -> (EngineHost, Rc<Web>) {
        let web = Rc::new(Web {
            pages: pages.iter().copied().collect(),
            asked: RefCell::default(),
        });
        let browser = Browser::with_resource_provider(ResourceBundle::default(), web.clone())
            .with_web_mode(true);
        let mut host = EngineHost::new(browser, VIEW);
        host.navigate("https://page.test/").expect("page");
        settle(&mut host);
        (host, web)
    }

    fn settle(host: &mut EngineHost) {
        for _ in 0..12 {
            host.input(InputEvent::AdvanceTime(10)).expect("time");
        }
    }

    fn html(body: &'static str) -> Answer {
        (200, &[], body)
    }

    fn logs(host: &mut EngineHost) -> Vec<String> {
        (host.browser_mut().take_console_logs().into_iter())
            .map(|(_, text)| text)
            .collect()
    }

    fn read(host: &mut EngineHost, source: &str) -> String {
        host.evaluate(source).expect("script")
    }

    type Named = std::sync::Mutex<Vec<(String, String, u64)>>;

    // a site that lets its requests run side by side, and notes the framing of each
    #[derive(Clone)]
    struct SideBySide {
        named: Arc<Named>,
        threads: Arc<std::sync::Mutex<BTreeMap<String, std::thread::ThreadId>>>,
    }

    impl ResourceProvider for SideBySide {
        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
            Some(Arc::new(self.clone()))
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            let url = request.url().to_string();
            (self.named.lock().unwrap()).push((
                url.clone(),
                request.framing().join(" "),
                request.frame_context(),
            ));
            if url.contains("/data") {
                (self.threads.lock().unwrap()).insert(url.clone(), std::thread::current().id());
                std::thread::sleep(std::time::Duration::from_millis(60));
            }
            let mut headers = BTreeMap::new();
            let (status, kind, body) = match url.as_str() {
                "https://page.test/" => (
                    200,
                    "text/html",
                    r#"<script>const heard = []; onmessage = e => heard.push(e.data);
                    onload = () => heard.push("page load");</script>
                    <iframe src="https://middle.test/"></iframe>"#,
                ),
                "https://middle.test/" => (
                    200,
                    "text/html",
                    r#"<iframe src="https://inner.test/"></iframe>
                    <script>fetch("/data/middle").then(() => top.postMessage("middle", "*"));</script>"#,
                ),
                "https://inner.test/" => (
                    200,
                    "text/html",
                    r#"<script src="/data/parsed.js"></script><img src="/data/picture">
                    <script>
                    const x = new XMLHttpRequest();
                    x.open("GET", "/data/xhr");
                    x.onload = () => top.postMessage("xhr", "*");
                    x.send();
                    fetch("/data/moved").then(r => r.text()).then(t => top.postMessage(t, "*"));
                    const added = document.createElement("script");
                    added.src = "/data/added.js";
                    document.head.append(added);
                    </script>"#,
                ),
                "https://inner.test/data/moved" => {
                    headers.insert("location".to_string(), "/data/there".to_string());
                    (302, "text/plain", "")
                }
                "https://inner.test/data/added.js" => {
                    (200, "text/javascript", "top.postMessage('added', '*')")
                }
                "https://inner.test/data/parsed.js" => {
                    (200, "text/javascript", "top.postMessage('parsed', '*')")
                }
                "https://inner.test/data/picture" => (
                    200,
                    "image/svg+xml",
                    r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"/>"#,
                ),
                _ => (200, "text/plain", "there"),
            };
            let context = match url.as_str() {
                "https://middle.test/" => 7,
                "https://inner.test/" => 19,
                _ => 0,
            };
            ResourceResponse::new(status, kind, headers, body.as_bytes())
                .map(|r| Some(r.with_frame_context(context)))
        }
    }

    #[test]
    fn a_frame_asks_for_its_cookies_in_the_name_of_the_pages_around_it() {
        type Told = Arc<std::sync::Mutex<Vec<(String, bool)>>>;
        #[derive(Clone)]
        struct Guarded(Told);
        impl ResourceProvider for Guarded {
            fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }
            fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
                Some(Arc::new(self.clone()))
            }
            fn storage_access(&self, framing: &[String], _context: u64, ask: bool) -> bool {
                (self.0.lock().unwrap()).push((framing.join(" "), ask));
                framing.is_empty() || ask
            }
            fn provide_response(
                &self,
                request: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let body = match request.url().host() {
                    "page.test" => {
                        r#"<body style="margin:0"><script>
                        const heard = [];
                        onmessage = (e) => heard.push(e.data);
                        document.hasStorageAccess().then((has) => heard.push("page " + has));
                        </script><iframe style="border:0;width:100px;height:100px" src="https://inner.test/"></iframe>"#
                    }
                    _ => {
                        r#"<body style="margin:0;height:100px"><script>
                        const say = (text) => top.postMessage(text, "*");
                        document.hasStorageAccess().then((has) => say("frame " + has));
                        document.requestStorageAccess().catch((error) => say(error.name));
                        onclick = () => document.requestStorageAccess().then(() => say("granted"));
                        </script>"#
                    }
                };
                let body = body.as_bytes();
                ResourceResponse::new(200, "text/html", BTreeMap::new(), body).map(Some)
            }
        }
        let told: Told = Arc::default();
        let browser = Browser::with_resource_provider(
            ResourceBundle::default(),
            Rc::new(Guarded(told.clone())),
        )
        .with_web_mode(true);
        let mut host = EngineHost::new(browser, VIEW);
        host.navigate("https://page.test/").expect("page");
        let wait = |host: &mut EngineHost, count: usize| {
            for _ in 0..200 {
                settle(host);
                if read(host, "heard.length") == count.to_string() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            read(host, "heard.sort().join()")
        };
        assert_eq!(wait(&mut host, 3), "NotAllowedError,frame false,page true");
        press(&mut host, 20.0, 20.0);
        assert_eq!(
            wait(&mut host, 4),
            "NotAllowedError,frame false,granted,page true"
        );
        let told = told.lock().unwrap();
        assert!(told.contains(&(String::new(), false)), "{told:?}");
        let framed = "https://inner.test https://page.test".to_string();
        assert_eq!(told.iter().filter(|(_, ask)| *ask).count(), 1, "{told:?}");
        assert!(told.contains(&(framed, true)), "{told:?}");
    }

    #[test]
    fn child_request_context_follows_the_document_not_the_origin() {
        #[derive(Default)]
        struct Sources(RefCell<BTreeMap<String, u64>>);
        impl ResourceProvider for Sources {
            fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }
            fn provide_response(
                &self,
                req: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let path = req.url().path();
                self.0
                    .borrow_mut()
                    .insert(path.to_string(), req.frame_context());
                let (context, kind, html) = match path {
                    "/" => (
                        0,
                        "text/html",
                        r#"<iframe src="/one"></iframe><iframe src="/two"></iframe>"#,
                    ),
                    "/one" => (
                        71,
                        "text/html",
                        r#"<script src="/one.js"></script><script>fetch('/first')</script><iframe src="/child"></iframe>"#,
                    ),
                    "/two" => (0, "text/html", "<script>fetch('/second')</script>"),
                    "/child" => (0, "text/html", "<script>fetch('/inside')</script>"),
                    _ => (0, "text/javascript", "void 0"),
                };
                ResourceResponse::new(200, kind, BTreeMap::new(), html.as_bytes())
                    .map(|r| Some(r.with_frame_context(context)))
            }
        }
        let site = Rc::new(Sources::default());
        let browser =
            Browser::with_resource_provider(Default::default(), site.clone()).with_web_mode(true);
        let mut host = EngineHost::new(browser, VIEW);
        host.navigate("https://page.test/").unwrap();
        settle(&mut host);
        let requests = site.0.borrow();
        for (path, owner) in [
            ("/one", 0),
            ("/two", 0),
            ("/one.js", 71),
            ("/first", 71),
            ("/second", 0),
            ("/child", 71),
            ("/inside", 71),
        ] {
            assert_eq!(requests.get(path), Some(&owner), "{path} {requests:?}");
        }
    }

    #[test]
    fn requests_sent_side_by_side_from_a_frame_name_the_pages_around_it() {
        let site = SideBySide {
            named: Arc::default(),
            threads: Arc::default(),
        };
        let provider = Rc::new(site.clone());
        let browser = Browser::with_resource_provider(ResourceBundle::default(), provider)
            .with_web_mode(true);
        let mut host = EngineHost::new(browser, VIEW);
        host.navigate("https://page.test/").expect("page");
        let started = std::time::Instant::now();
        while read(&mut host, "heard.length") != "6" {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(20),
                "{}",
                read(&mut host, "heard.join()")
            );
            host.input(InputEvent::AdvanceTime(10)).expect("time");
            host.render().expect("render");
        }
        let heard = read(&mut host, "heard.sort().join()");
        assert_eq!(heard, "added,middle,page load,parsed,there,xhr");
        let named = site.named.lock().unwrap();
        for (url, framing, context) in named.iter() {
            let owner = match url.as_str() {
                "https://page.test/" | "https://middle.test/" => 0,
                "https://inner.test/" | "https://middle.test/data/middle" => 7,
                _ => 19,
            };
            assert_eq!(*context, owner, "{url}");
            let within = match url.split('/').nth(2) {
                Some("page.test") => "",
                Some("middle.test") if url.contains("/data") => {
                    "https://middle.test https://page.test"
                }
                Some("middle.test") => "https://page.test",
                _ if url.contains("/data") => {
                    "https://inner.test https://middle.test https://page.test"
                }
                _ => "https://middle.test https://page.test",
            };
            assert_eq!(framing, within, "{url}");
        }
        for path in ["moved", "there", "xhr", "added.js", "parsed.js", "picture"] {
            let url = format!("https://inner.test/data/{path}");
            let times = named.iter().filter(|(asked, ..)| *asked == url).count();
            assert_eq!(times, 1, "{url}");
        }
        let own = std::thread::current().id();
        let threads = site.threads.lock().unwrap();
        for path in [
            "inner.test/data/moved",
            "inner.test/data/there",
            "inner.test/data/xhr",
        ] {
            assert_ne!(threads[&format!("https://{path}")], own, "{path}");
        }
    }

    // reports what it is told by the frame in its title
    const LISTENER: &str =
        "<script>const heard = []; onmessage = e => heard.push(e.data);</script>";

    #[test]
    fn a_page_of_another_origin_loads_and_talks_by_messages() {
        let (mut host, web) = open(&[
            (
                "https://page.test/",
                html(
                    r#"<script>
                    const heard = [];
                    onmessage = e => {
                        const f = document.querySelector("iframe");
                        heard.push([e.data.say, e.origin, e.source === f.contentWindow].join());
                        if (e.data.say === "hello") {
                            e.source.postMessage("no", "https://wrong.test");
                            e.source.postMessage("own");
                            const channel = new MessageChannel();
                            channel.port1.onmessage = e => heard.push("port " + e.data);
                            e.source.postMessage("yes", "https://other.test", [channel.port2]);
                        }
                    };
                    </script>
                    <iframe name="inner" onload="heard.push('load')" src="https://other.test/frame?a=1"></iframe>
                    <script>onload = () => heard.push("page load")</script>"#,
                ),
            ),
            (
                "https://other.test/frame?a=1",
                html(
                    r#"<script>
                    onmessage = e => {
                        parent.postMessage({ say: "got " + e.data + " " + e.origin + " " + (e.source === parent) }, "*");
                        e.ports[0]?.postMessage("through");
                    };
                    parent.postMessage({ say: "hello" }, "https://page.test");
                    parent.postMessage({ say: "lost" }, "https://wrong.test");
                    </script>"#,
                ),
            ),
        ]);
        settle(&mut host);
        let heard = read(&mut host, "heard.join('|')");
        assert!(heard.contains("hello,https://other.test,true"), "{heard}");
        assert!(
            heard.contains("got yes https://page.test true,https://other.test,true"),
            "{heard}"
        );
        assert!(heard.contains("port through"), "{heard}");
        assert!(!heard.contains("lost") && !heard.contains("got no") && !heard.contains("got own"));
        let (inner, page) = (heard.find("load"), heard.find("page load"));
        assert!(inner < page, "the frame loads before the page: {heard}");
        assert_eq!(heard.matches("load").count(), 2, "{heard}");
        let asked = web.asked.borrow();
        assert_eq!(
            asked.as_slice(),
            [
                ("https://page.test/".into(), true, String::new()),
                (
                    "https://other.test/frame?a=1".into(),
                    false,
                    "https://page.test".into()
                ),
            ]
        );
    }

    #[test]
    fn a_frame_has_a_clipboard_that_answers_only_when_it_is_shared() {
        struct Shared;
        impl crate::navigation::ClipboardProvider for Shared {
            fn read_text(&self) -> Result<String, NavigationError> {
                Ok("secret".into())
            }

            fn write_text(&self, _: &str) -> Result<(), NavigationError> {
                panic!("a frame wrote to the clipboard");
            }
        }
        let inner = r#"<script>
            const say = text => parent.postMessage(location.pathname + " " + text, "*");
            say("clipboard" in navigator && "write" in navigator.clipboard);
            navigator.clipboard.readText().then(say, e => say(e.name));
            if (location.pathname === "/closed") {
                navigator.clipboard.writeText("a").catch(e => say("text " + e.name));
                navigator.clipboard.read().catch(e => say("read " + e.name));
                navigator.clipboard.write([new ClipboardItem({ "text/plain": "a" })])
                    .catch(e => say("write " + e.name));
            }
        </script>"#;
        let web = Rc::new(Web {
            pages: [
                (
                    "https://page.test/",
                    html(
                        r#"<script>const heard = []; onmessage = e => heard.push(e.data);</script>
                        <iframe src="https://other.test/closed"></iframe>
                        <iframe allow="clipboard-read" src="https://other.test/shared"></iframe>"#,
                    ),
                ),
                ("https://other.test/closed", html(inner)),
                ("https://other.test/shared", html(inner)),
            ]
            .into(),
            asked: RefCell::default(),
        });
        let browser = Browser::with_resource_provider(ResourceBundle::default(), web)
            .with_web_mode(true)
            .with_clipboard_provider(Rc::new(Shared));
        let mut host = EngineHost::new(browser, VIEW);
        host.navigate("https://page.test/").expect("page");
        settle(&mut host);
        assert_eq!(
            read(&mut host, "heard.sort().join('|')"),
            "/closed NotAllowedError|/closed read NotAllowedError|/closed text NotAllowedError|\
             /closed true|/closed write NotAllowedError|/shared secret|/shared true"
        );
    }

    #[test]
    fn a_feature_handed_to_a_frame_stays_with_the_origin_it_was_handed_to() {
        struct Shared;
        impl crate::navigation::ClipboardProvider for Shared {
            fn read_text(&self) -> Result<String, NavigationError> {
                Ok("secret".into())
            }

            fn write_text(&self, _: &str) -> Result<(), NavigationError> {
                Ok(())
            }
        }
        const TELL: &str = r#"<script>
            const say = text => parent.postMessage(origin + location.pathname + " " + text, "*");
            navigator.clipboard.readText().then(say, e => say(e.name)).then(() => {
                if (location.pathname === "/leaves") location.href = "https://third.test/after";
            });
        </script>"#;
        let web = Rc::new(Web {
            pages: [
                (
                    "https://page.test/",
                    html(
                        r#"<script>const heard = []; onmessage = e => heard.push(e.data);</script>
                        <iframe allow="clipboard-read" src="https://other.test/leaves"></iframe>
                        <iframe allow="clipboard-read 'none'" src="https://other.test/none"></iframe>
                        <iframe allow="clipboard-read https://third.test" src="https://other.test/named"></iframe>
                        <iframe allow="clipboard-read *" src="https://other.test/any"></iframe>"#,
                    ),
                ),
                ("https://other.test/leaves", html(TELL)),
                ("https://other.test/none", html(TELL)),
                ("https://other.test/named", html(TELL)),
                ("https://other.test/any", html(TELL)),
                ("https://third.test/after", html(TELL)),
            ]
            .into(),
            asked: RefCell::default(),
        });
        let browser = Browser::with_resource_provider(ResourceBundle::default(), web)
            .with_web_mode(true)
            .with_clipboard_provider(Rc::new(Shared));
        let mut host = EngineHost::new(browser, VIEW);
        host.navigate("https://page.test/").expect("page");
        settle(&mut host);
        settle(&mut host);
        assert_eq!(
            read(&mut host, "heard.sort().join('|')"),
            "https://other.test/any secret|https://other.test/leaves secret|\
             https://other.test/named NotAllowedError|https://other.test/none NotAllowedError|\
             https://third.test/after NotAllowedError"
        );
    }

    #[test]
    fn neither_page_reaches_into_the_other() {
        let probe = r#"
            const probe = (name, read) => {
                try { out.push(name + "=" + read()); } catch (e) { out.push(name + "!" + e.name); }
            };
            const look = w => {
                probe("document", () => w.document);
                probe("secret", () => w.secret);
                probe("storage", () => w.localStorage);
                probe("eval", () => w.eval);
                probe("href", () => w.location.href);
                probe("set", () => { w.secret = 2; });
                probe("has", () => "secret" in w);
                probe("closed", () => w.closed);
                probe("length", () => w.length);
                probe("self", () => w.self === w && w.window === w);
                probe("proto", () => Object.getPrototypeOf(w) === Window.prototype);
                probe("keys", () => Object.keys(w).length);
            };
        "#;
        let outer = format!(
            r#"<iframe src="https://other.test/"></iframe>
            <script>var out = [], secret = 1; {probe} localStorage.setItem("mine", "1");</script>"#
        );
        let inner = format!(
            r#"<script>var out = [], secret = 1; {probe} look(parent);
            out.push(parent === top, parent === self, frameElement, window.origin, localStorage.getItem("mine"), length);
            localStorage.setItem("mine", "inner");
            parent.postMessage(out.join(" "), "*");</script>"#
        );
        let (outer, inner): (&'static str, &'static str) = (outer.leak(), inner.leak());
        let (mut host, _) = open(&[
            ("https://page.test/", html(outer)),
            ("https://other.test/", html(inner)),
        ]);
        read(&mut host, "onmessage = e => out.push('inner ' + e.data)");
        let expected = "document!SecurityError secret!SecurityError storage!SecurityError eval!SecurityError href!SecurityError set!SecurityError has!SecurityError closed=false length=";
        let outside = read(
            &mut host,
            "look(document.querySelector('iframe').contentWindow); probe('doc', () => document.querySelector('iframe').contentDocument); out.join(' ')",
        );
        assert!(outside.starts_with(&format!("{expected}0")), "{outside}");
        assert!(outside.ends_with("doc=null"), "{outside}");
        assert!(outside.contains("self=true proto=true keys=0"), "{outside}");
        // the frame is asked again, now that the page listens
        read(
            &mut host,
            "out.length = 0; document.querySelector('iframe').src = 'https://other.test/'; 0",
        );
        settle(&mut host);
        let inside = read(&mut host, "out.join('|')");
        assert!(
            inside.starts_with(&format!("inner {expected}1")),
            "{inside}"
        );
        assert!(
            inside.contains("true false  https://other.test inner 0")
                || inside.contains("true false null https://other.test inner 0"),
            "{inside}"
        );
        assert_eq!(read(&mut host, "localStorage.getItem('mine')"), "1");
    }

    fn pixel(host: &mut EngineHost, x: u32, y: u32) -> [u8; 3] {
        let frame = host.render().expect("frame").expect("a frame to show");
        let at = ((y * frame.canvas.width() + x) * 4) as usize;
        frame.canvas.rgba_pixels()[at..at + 3].try_into().unwrap()
    }

    const PLACED: &str = r#"<style>body { margin: 0; background: #fff }
        iframe { border: 0; position: absolute; left: 50px; top: 40px; width: 100px; height: 80px }</style>
        <input id="before" style="position:absolute;top:0;left:0;width:40px">
        <iframe src="https://other.test/"></iframe>
        <input id="after" style="position:absolute;top:150px;left:0;width:40px">"#;

    #[test]
    fn a_page_in_a_frame_is_drawn_and_drawn_again_as_it_changes() {
        let (mut host, _) = open(&[
            ("https://page.test/", html(PLACED)),
            (
                "https://other.test/",
                html(
                    r#"<style>body { margin: 0; background: rgb(0, 128, 0) }</style>
                    <script>setTimeout(() => { document.body.style.background = "rgb(0, 0, 200)" }, 500);
                    onresize = () => { document.body.style.background = "rgb(200, 0, " + innerWidth + ")" };</script>"#,
                ),
            ),
        ]);
        assert_eq!(pixel(&mut host, 60, 50), [0, 128, 0]);
        assert_eq!(pixel_kept(&mut host, 20, 100), [255, 255, 255]);
        host.input(InputEvent::AdvanceTime(600)).expect("time");
        assert_eq!(pixel(&mut host, 60, 50), [0, 0, 200]);
        read(
            &mut host,
            "document.querySelector('iframe').style.width = '60px'; 0",
        );
        host.render().expect("frame");
        settle(&mut host);
        assert_eq!(pixel(&mut host, 60, 50), [200, 0, 60]);
        // a page at rest asks for no frame
        settle(&mut host);
        assert!(host.render().expect("frame").is_none());
    }

    fn pixel_kept(host: &mut EngineHost, x: u32, y: u32) -> [u8; 3] {
        let canvas = host.browser().paint(VIEW).expect("frame");
        let at = ((y * canvas.width() + x) * 4) as usize;
        canvas.rgba_pixels()[at..at + 3].try_into().unwrap()
    }

    fn press(host: &mut EngineHost, x: f32, y: f32) {
        let button = PointerButton::Primary;
        host.input(InputEvent::PointerMove { x, y }).expect("move");
        host.input(InputEvent::PointerDown { x, y, button })
            .expect("down");
        host.input(InputEvent::PointerUp { x, y, button })
            .expect("up");
        host.input(InputEvent::Click { x, y }).expect("click");
    }

    fn key(host: &mut EngineHost, key: &str) {
        host.input(InputEvent::KeyDown { key: key.into() })
            .expect("key");
    }

    #[test]
    fn a_page_in_a_frame_takes_the_pointer_the_keys_and_the_wheel() {
        let (mut host, _) = open(&[
            (
                "https://page.test/",
                html(
                    Box::leak(
                        format!(
                            "{LISTENER}{PLACED}<div style='height:900px'></div><script>onmousedown = e => heard.push('outer ' + e.target.tagName)</script>"
                        )
                        .into_boxed_str(),
                    ),
                ),
            ),
            (
                "https://other.test/",
                html(
                    r#"<style>body { margin: 0; height: 300px } input { position: absolute; left: 5px; top: 5px; width: 60px; height: 20px }</style>
                    <input id="field"><button style="position:absolute;top:40px;left:0;width:50px;height:30px">b</button>
                    <script>
                    const tell = text => parent.postMessage(text, "*");
                    document.querySelector("button").onclick = e => tell("click " + e.clientX + "," + e.clientY + " " + navigator.userActivation.isActive);
                    field.onfocus = () => tell("focus " + document.hasFocus());
                    field.onblur = () => tell("blur");
                    field.oninput = () => tell("value " + field.value);
                    onscroll = () => tell("scroll " + scrollY);
                    </script>"#,
                ),
            ),
        ]);
        let heard = |host: &mut EngineHost| {
            settle(host);
            read(host, "heard.splice(0).join('|')")
        };
        press(&mut host, 60.0, 90.0);
        assert_eq!(heard(&mut host), "click 10,50 true");
        assert_eq!(read(&mut host, "document.activeElement.tagName"), "IFRAME");
        press(&mut host, 70.0, 55.0);
        host.input(InputEvent::TextInput { text: "hi".into() })
            .expect("text");
        assert_eq!(heard(&mut host), "focus true|value hi");
        assert_eq!(read(&mut host, "after.value + before.value"), "");
        let wheel = |delta_y| InputEvent::Scroll {
            x: 70.0,
            y: 110.0,
            delta_x: 0.0,
            delta_y,
        };
        host.input(wheel(30.0)).expect("wheel");
        assert_eq!(heard(&mut host), "scroll 30");
        assert_eq!(read(&mut host, "scrollY"), "0");
        host.input(wheel(1000.0)).expect("wheel");
        heard(&mut host);
        host.input(wheel(25.0)).expect("wheel");
        settle(&mut host);
        assert_eq!(read(&mut host, "scrollY"), "25");
        read(&mut host, "scrollTo(0, 0); heard.length = 0; 0");
        settle(&mut host);
        press(&mut host, 10.0, 155.0);
        assert_eq!(heard(&mut host), "outer INPUT|blur");
        host.input(InputEvent::TextInput { text: "x".into() })
            .expect("text");
        assert_eq!(read(&mut host, "after.value"), "x");
    }

    #[test]
    fn tab_goes_through_a_page_in_a_frame_and_out_again() {
        let (mut host, _) = open(&[
            (
                "https://page.test/",
                html(Box::leak(format!("{LISTENER}{PLACED}").into_boxed_str())),
            ),
            (
                "https://other.test/",
                html(
                    r#"<input id="one"><input id="two"><script>
                    onfocusin = e => parent.postMessage(e.target.id, "*");</script>"#,
                ),
            ),
        ]);
        let mut seen = Vec::new();
        for _ in 0..4 {
            key(&mut host, "Tab");
            settle(&mut host);
            let outer = read(&mut host, "document.activeElement.id");
            let inner = read(&mut host, "heard.splice(0).join()");
            seen.push(format!("{outer}/{inner}"));
        }
        assert_eq!(seen, ["before/", "/one", "/two", "after/"]);
    }

    #[test]
    fn a_page_that_refuses_to_be_framed_is_not_shown() {
        let refuse = |header: &'static [(&'static str, &'static str)]| -> usize {
            let (mut host, _) = open(&[
                (
                    "https://page.test/",
                    html(
                        "<script>let n = 0; onmessage = () => n++;</script><iframe src='https://other.test/'></iframe>",
                    ),
                ),
                (
                    "https://other.test/",
                    (200, header, "<script>parent.postMessage(1, '*')</script>"),
                ),
            ]);
            read(&mut host, "n").parse().expect("a count")
        };
        assert_eq!(refuse(&[]), 1);
        assert_eq!(refuse(&[("x-frame-options", "DENY")]), 0);
        assert_eq!(refuse(&[("x-frame-options", "SAMEORIGIN")]), 0);
        assert_eq!(
            refuse(&[("content-security-policy", "frame-ancestors 'self'")]),
            0
        );
        assert_eq!(
            refuse(&[
                (
                    "content-security-policy",
                    "frame-ancestors https://page.test"
                ),
                ("x-frame-options", "DENY"),
            ]),
            1
        );
        let (mut host, web) = open(&[
            (
                "https://page.test/",
                html(
                    "<iframe src='http://plain.test/'></iframe><iframe src='https://other.test/'></iframe>",
                ),
            ),
            (
                "https://other.test/",
                html("<iframe src='https://page.test/'></iframe>"),
            ),
        ]);
        assert_eq!(web.asked.borrow().len(), 2, "{:?}", web.asked.borrow());
        let logs = logs(&mut host).join("\n");
        assert!(logs.contains("Mixed Content"), "{logs}");
        assert!(logs.contains("already open"), "{logs}");
    }

    const PLAIN: &str = r#"<link rel="stylesheet" href="http://plain.test/a.css">
        <script src="http://plain.test/a.js"></script>
        <script>
        const heard = [];
        onmessage = e => heard.push(e.data);
        fetch("http://plain.test/data").then(r => r.text(), () => "refused").then(t => heard.push(t));
        try { new WebSocket("ws://plain.test/"); heard.push("socket"); } catch (e) { heard.push(e.name); }
        </script>"#;

    fn asked(web: &Web) -> Vec<String> {
        let mut asked: Vec<_> = (web.asked.borrow().iter())
            .map(|(url, ..)| url.clone())
            .filter(|url| url.contains("plain.test"))
            .collect();
        asked.sort();
        asked.dedup();
        asked
    }

    #[test]
    fn a_safe_page_neither_runs_nor_reads_what_came_in_the_clear() {
        let (mut host, web) = open(&[
            ("https://page.test/", html(PLAIN)),
            ("http://plain.test/a.js", html("window.ran = 1")),
            ("http://plain.test/data", html("read")),
        ]);
        assert_eq!(asked(&web), [""; 0]);
        assert_eq!(
            read(&mut host, "heard.sort().join() + typeof ran"),
            "SecurityError,refusedundefined"
        );
        let logs = logs(&mut host).join("\n");
        for kind in ["stylesheet", "script", "resource"] {
            let line = format!("but requested an insecure {kind} '");
            assert!(logs.contains(&line), "{kind}: {logs}");
        }
    }

    #[test]
    fn a_page_that_asks_for_it_has_old_addresses_loaded_encrypted_in_its_frames_too() {
        const ANSWERS: &[(&str, &str)] = &[
            ("access-control-allow-origin", "*"),
            ("content-type", "text/javascript"),
        ];
        let (mut host, web) = open(&[
            (
                "https://page.test/",
                html(Box::leak(
                    format!(
                        r#"<meta http-equiv="Content-Security-Policy" content="upgrade-insecure-requests">{PLAIN}
                        <iframe src="http://plain.test/frame"></iframe>"#
                    )
                    .into_boxed_str(),
                )),
            ),
            ("https://plain.test/data", (200, ANSWERS, "read")),
            (
                "https://plain.test/frame",
                html("<script>fetch('http://plain.test/inner').then(r => r.text()).then(t => parent.postMessage(t, '*'))</script>"),
            ),
            ("https://plain.test/inner", html("inner")),
        ]);
        assert_eq!(
            asked(&web),
            ["a.css", "a.js", "data", "frame", "inner"]
                .map(|name| format!("https://plain.test/{name}"))
        );
        assert_eq!(read(&mut host, "heard.sort().join()"), "inner,read,socket");
        assert!(!logs(&mut host).join("\n").contains("Mixed Content"));
    }

    #[test]
    fn a_sandbox_holds_a_page_of_another_origin_to_what_it_allows() {
        let run = |sandbox: &str| -> String {
            let page = format!(
                "{LISTENER}<iframe sandbox='allow-same-origin {sandbox}' src='https://other.test/'></iframe>"
            );
            let (mut host, _) = open(&[
                ("https://page.test/", html(page.leak())),
                (
                    "https://other.test/",
                    html(
                        "<script>parent.postMessage('ran', '*'); try { top.location = 'https://away.test/' } catch (e) { parent.postMessage(e.name, '*') }</script>",
                    ),
                ),
                ("https://away.test/", html("away")),
            ]);
            read(&mut host, "location.host + ' ' + heard.join()")
        };
        assert_eq!(run(""), "page.test ");
        assert_eq!(run("allow-scripts"), "page.test ran,SecurityError");
        // without a press from the user no frame takes the page away
        assert_eq!(
            run("allow-scripts allow-top-navigation"),
            "page.test ran,SecurityError"
        );
    }

    #[test]
    fn only_the_site_in_the_address_bar_asks_the_user() {
        #[derive(Default)]
        struct Asked(RefCell<Vec<String>>);
        impl crate::navigation::ScriptDialogs for Asked {
            fn alert(&self, _: &str, message: &str) {
                self.0.borrow_mut().push(format!("alert {message}"));
            }
            fn confirm(&self, _: &str, message: &str) -> bool {
                self.0.borrow_mut().push(format!("confirm {message}"));
                true
            }
            fn prompt(&self, _: &str, message: &str, _: &str) -> Option<String> {
                self.0.borrow_mut().push(format!("prompt {message}"));
                Some("secret".into())
            }
            fn print(&self, _: crate::PrintJob) {
                self.0.borrow_mut().push("print".into());
            }
            fn asked_by(&self, origin: &str) {
                self.0.borrow_mut().push(format!("[{origin}]"));
            }
        }
        let ask = r#"<script>
            alert(location.host);
            const told = [confirm(location.host), prompt(location.host)].join();
            print();
            parent.postMessage(told, "*");
        </script>"#;
        let run = |frame: &str| {
            let page = format!("{LISTENER}<iframe {frame}></iframe>");
            let web = Rc::new(Web {
                pages: [
                    ("https://page.test/", html(page.leak())),
                    ("https://page.test/own", html(ask)),
                    ("https://other.test/", html(ask)),
                ]
                .into(),
                asked: RefCell::default(),
            });
            let asked = Rc::new(Asked::default());
            let browser = Browser::with_resource_provider(ResourceBundle::default(), web)
                .with_script_dialogs(asked.clone())
                .with_web_mode(true);
            let mut host = EngineHost::new(browser, VIEW);
            host.navigate("https://page.test/").expect("page");
            settle(&mut host);
            let heard = read(&mut host, "heard.join()");
            (asked.0.take().join("|"), heard)
        };
        assert_eq!(
            run("src=/own"),
            (
                [
                    "alert page.test",
                    "confirm page.test",
                    "prompt page.test",
                    "print"
                ]
                .map(|asked| format!("[https://page.test]|{asked}"))
                .join("|"),
                "true,secret".into()
            )
        );
        assert_eq!(
            run("src='https://other.test/'"),
            ("[https://other.test]|print".into(), "false,".into())
        );
        for source in ["/own", "https://other.test/"] {
            assert_eq!(
                run(&format!(
                    "sandbox='allow-scripts allow-same-origin' src='{source}'"
                )),
                (String::new(), "false,".into()),
                "{source}"
            );
        }
    }

    #[test]
    fn a_press_lets_a_frame_send_the_whole_page_on() {
        let (mut host, _) = open(&[
            ("https://page.test/", html(PLACED)),
            (
                "https://other.test/",
                html(
                    "<style>body{margin:0}</style><a target=_top href='/next' style='display:block;height:60px'>go</a>",
                ),
            ),
            ("https://other.test/next", html("<p>next</p>")),
        ]);
        press(&mut host, 60.0, 50.0);
        settle(&mut host);
        assert_eq!(
            host.browser().current_url_string().as_deref(),
            Some("https://other.test/next")
        );
    }

    #[test]
    fn a_frame_that_comes_back_to_the_page_s_origin_is_open_to_it_again() {
        // as a silent sign-in goes: out to another site, which sends the frame home
        let (mut host, web) = open(&[
            (
                "https://page.test/",
                html(
                    "<script>let loads = 0</script><iframe onload='loads++' src='https://other.test/sign'></iframe>",
                ),
            ),
            (
                "https://other.test/sign",
                html(
                    "<script>onload = () => setTimeout(() => location.href = 'https://page.test/done#token', 30)</script>",
                ),
            ),
            ("https://page.test/done", html("<p id=p>done</p>")),
        ]);
        settle(&mut host);
        assert_eq!(
            read(
                &mut host,
                "const w = document.querySelector('iframe').contentWindow; [w.location.hash, w.document.getElementById('p').textContent, loads].join()"
            ),
            "#token,done,2"
        );
        assert_eq!(
            web.asked.borrow().last().unwrap().2,
            "https://other.test https://page.test"
        );
        let (mut host, _) = open(&[
            (
                "https://page.test/",
                html(Box::leak(
                    format!("{LISTENER}<iframe src='/go'></iframe>").into_boxed_str(),
                )),
            ),
            (
                "https://page.test/go",
                (302, &[("location", "https://other.test/")], ""),
            ),
            (
                "https://other.test/",
                html(
                    "<script>parent.postMessage(location.href + ' ' + document.referrer, '*')</script>",
                ),
            ),
        ]);
        assert_eq!(
            read(&mut host, "heard.join()"),
            "https://other.test/ https://page.test/"
        );
    }

    #[test]
    fn a_local_frame_loads_its_own_children_before_its_load_event() {
        let (mut host, web) = open(&[
            (
                "https://page.test/",
                html(
                    r#"<script>
                    window.seen = [];
                    onmessage = e => seen.push(e.data + ':' + (e.source === frames[0][0]));
                    </script><iframe id=outer src="/app/shell" onload="seen.push('outer')"></iframe>"#,
                ),
            ),
            (
                "https://page.test/app/shell",
                html(
                    r#"<base href="parts/"><iframe name=widget src="child" onload="top.seen.push('inner')"></iframe>
                       <script>window.onload = () => top.seen.push('shell:' + length)</script>"#,
                ),
            ),
            (
                "https://page.test/app/parts/child",
                html(
                    r#"<script>
                    top.seen.push([parent !== top, parent.parent === top, parent.frames[0] === window,
                        parent.frames.widget === window, frameElement.contentWindow === window].join());
                    top.postMessage('ready', '*');
                    </script>"#,
                ),
            ),
        ]);
        assert_eq!(
            read(
                &mut host,
                "seen.filter(x=>!x.startsWith('ready')).join('|')"
            ),
            "true,true,true,true,true|inner|shell:1|outer"
        );
        assert_eq!(read(&mut host, "seen.includes('ready:true')"), "true");
        assert_eq!(web.asked.borrow().len(), 3);
        assert_eq!(
            read(
                &mut host,
                "const w=outer.contentWindow; [length,w.length,w[0]===w.document.querySelector('iframe').contentWindow].join()"
            ),
            "1,1,true"
        );
    }

    #[test]
    fn input_reaches_a_foreign_frame_inside_a_local_frame() {
        let (mut host, _) = open(&[
            (
                "https://page.test/",
                html(
                    "<iframe src=/shell style='position:absolute;left:30px;top:20px;border:0;width:165px;height:165px'></iframe><script>onmessage=e=>document.title=e.data</script>",
                ),
            ),
            (
                "https://page.test/shell",
                html(
                    "<iframe src=https://inner.test/ style='position:absolute;left:15px;top:10px;border:0;width:140px;height:140px'></iframe>",
                ),
            ),
            (
                "https://inner.test/",
                html(
                    r#"<style>*{margin:0;padding:0;border:0}button,input,a{display:block;width:130px;height:32px}</style>
                <button style="background:#008000" onclick="top.postMessage([event.clientX,event.clientY].join(), '*')">Go</button>
                <input oninput="top.postMessage(this.value,'*')">
                <a href="/news">Read story</a>
                <button oncontextmenu="event.preventDefault()">Cancel</button>
                <div style="height:600px"></div><script>onscroll=()=>top.postMessage('scroll '+scrollY,'*')</script>"#,
                ),
            ),
        ]);
        assert_eq!(pixel(&mut host, 55, 40), [0, 128, 0]);
        press(&mut host, 55., 40.);
        settle(&mut host);
        assert_eq!(read(&mut host, "document.title"), "10,10");
        press(&mut host, 55., 72.);
        host.input(InputEvent::TextInput {
            text: "notes".into(),
        })
        .unwrap();
        settle(&mut host);
        assert_eq!(read(&mut host, "document.title"), "notes");
        let mut menu = |y| {
            let (x, button) = (55., PointerButton::Secondary);
            host.input(InputEvent::PointerMove { x, y }).unwrap();
            host.input(InputEvent::PointerDown { x, y, button })
                .unwrap();
            host.input(InputEvent::PointerUp { x, y, button })
                .unwrap()
                .context_menu
        };
        let link = menu(104.).unwrap();
        assert_eq!(link.link_url.as_deref(), Some("https://inner.test/news"));
        assert_eq!(link.link_text.as_deref(), Some("Read story"));
        assert!(menu(136.).is_none());
        host.input(InputEvent::Scroll {
            x: 55.,
            y: 120.,
            delta_x: 0.,
            delta_y: 35.,
        })
        .unwrap();
        settle(&mut host);
        assert_eq!(read(&mut host, "document.title"), "scroll 35");
        assert_eq!(read(&mut host, "scrollY"), "0");
    }

    #[test]
    fn a_nested_local_frame_draws_and_takes_the_pointer_at_its_own_offset() {
        let (mut host, _) = open(&[
            (
                "https://page.test/",
                html(
                    "<iframe src='/shell' style='position:absolute;left:40px;top:30px;border:0;width:180px;height:130px'></iframe>",
                ),
            ),
            (
                "https://page.test/shell",
                html(
                    "<iframe src='/button' style='position:absolute;left:25px;top:20px;border:0;width:80px;height:65px'></iframe>",
                ),
            ),
            (
                "https://page.test/button",
                html(
                    r#"<style>body{margin:0}button{width:80px;height:65px;border:0;background:#008000}</style>
                    <button onclick="top.clicked=[event.clientX,event.clientY].join(); this.style.background='#0000c8'"></button>"#,
                ),
            ),
        ]);
        assert_eq!(pixel(&mut host, 75, 63), [0, 128, 0]);
        assert_eq!(pixel_kept(&mut host, 55, 63), [255, 255, 255]);
        press(&mut host, 75.0, 63.0);
        assert_eq!(read(&mut host, "window.clicked"), "10,13");
        assert_eq!(pixel(&mut host, 75, 63), [0, 0, 200]);
    }

    #[test]
    fn a_local_frame_tracks_dynamic_windows_and_drops_them_on_navigation() {
        let (mut host, _) = open(&[
            (
                "https://page.test/",
                html("<iframe id=outer src='/app/shell'></iframe>"),
            ),
            ("https://page.test/app/shell", html("<body>shell")),
            ("https://page.test/app/page", html("<body>child")),
        ]);
        assert_eq!(
            read(
                &mut host,
                r#"
                const w=outer.contentWindow, doc=w.document;
                const c=doc.createElement('iframe'), d=doc.createElement('iframe');
                c.src='page';
                doc.body.append(c);
                d.srcdoc='<body>first';
                doc.body.prepend(d);
                [length,w.length,w[1]===c.contentWindow,w[0]===d.contentWindow].join()
            "#
            ),
            "1,2,true,true"
        );
        settle(&mut host);
        assert_eq!(
            read(
                &mut host,
                "const saved=w[1]; [saved.document.body.textContent,saved.parent===w,w[0].document.body.textContent].join()"
            ),
            "child,true,first"
        );
        assert_eq!(read(&mut host, "d.remove(); w.length"), "1");
        settle(&mut host);
        assert_eq!(read(&mut host, "[w.length,w[0]===saved].join()"), "1,true");
        read(&mut host, "outer.srcdoc='<body>new'; 0");
        settle(&mut host);
        assert_eq!(
            read(
                &mut host,
                "[w.length,saved.closed,c.contentWindow===null,w.document.body.textContent].join()"
            ),
            "0,true,true,new"
        );
    }

    #[test]
    fn a_local_frame_link_can_replace_its_parent_without_leaving_the_page() {
        let (mut host, _) = open(&[
            (
                "https://page.test/",
                html("<iframe id=outer src='/app/shell'></iframe>"),
            ),
            (
                "https://page.test/app/shell",
                html("<iframe src='parts/child'></iframe>"),
            ),
            (
                "https://page.test/app/parts/child",
                html("<a target='_parent' href='../done'>finish</a>"),
            ),
            ("https://page.test/app/done", html("<body>done")),
        ]);
        read(
            &mut host,
            "frames[0][0].document.querySelector('a').click(); 0",
        );
        settle(&mut host);
        assert_eq!(
            read(
                &mut host,
                "[location.pathname,outer.contentDocument.body.textContent].join()"
            ),
            "/,done"
        );
    }

    #[test]
    fn nested_frames_respect_ancestor_limits_and_their_parents_policy() {
        let (mut host, web) = open(&[
            (
                "https://page.test/",
                html(
                    r#"<iframe id=looping src="/loop"></iframe><iframe id=blocked src="/blocked"></iframe>
                       <iframe id=quiet sandbox="allow-same-origin" src="/quiet"></iframe>
                       <iframe id=restricted src="/restricted"></iframe>"#,
                ),
            ),
            (
                "https://page.test/loop",
                html("<iframe src='/loop#again'></iframe>"),
            ),
            (
                "https://page.test/blocked",
                (
                    200,
                    &[("content-security-policy", "frame-src 'none'")],
                    "<iframe src='/no'></iframe>",
                ),
            ),
            (
                "https://page.test/quiet",
                html("<iframe srcdoc='<script>top.ran=true</script>'></iframe>"),
            ),
            (
                "https://page.test/restricted",
                (
                    200,
                    &[("content-security-policy", "script-src 'none'")],
                    "<iframe srcdoc='<script>top.ran=true</script>'></iframe>",
                ),
            ),
        ]);
        assert_eq!(web.asked.borrow().len(), 5);
        assert_eq!(
            read(
                &mut host,
                "[typeof ran, quiet.contentWindow.length, blocked.contentWindow.length, restricted.contentWindow.length].join()"
            ),
            "undefined,1,1,1"
        );
        assert_eq!(
            read(
                &mut host,
                r#"
                let count = 0, doc = document;
                while (doc && count < 12) {
                    const frame = doc.createElement('iframe');
                    doc.body.append(frame);
                    doc = frame.contentDocument;
                    if (doc) count++;
                }
                count
            "#
            ),
            "8"
        );
    }

    #[test]
    fn a_nested_frame_keeps_its_document_when_src_moves_to_a_fragment() {
        let (mut host, web) = open(&[
            (
                "https://page.test/",
                html(
                    "<script>const heard=[]; onmessage=e=>heard.push(e.data)</script>\
                      <iframe src='https://other.test/reader/index'></iframe>",
                ),
            ),
            (
                "https://other.test/reader/index",
                html(
                    r#"<iframe id=f src="part?view=1#one"></iframe><script>
                    const seen = [];
                    let loads = 0;
                    f.onload = () => {
                        if (++loads !== 1) return;
                        const doc = f.contentDocument, w = f.contentWindow;
                        w.field.value = 'edited';
                        w.history.replaceState(42, '');
                        w.onpopstate = e => seen.push('pop:' + e.state + ':' + (w.scrollY < 300));
                        w.onhashchange = e => seen.push(e.oldURL.slice(-4) + e.newURL.slice(-4));
                        f.src = 'part?view=1#two';
                        seen.push('now:' + w.location.hash);
                        setTimeout(() => {
                            top.postMessage([loads,doc===f.contentDocument,w.field.value,
                                w.history.state===null,w.scrollY>300,seen.join('/')].join(), '*');
                        }, 20);
                    };
                    </script>"#,
                ),
            ),
            (
                "https://other.test/reader/part?view=1",
                html(
                    "<input id=field value=orig><div id=one style='height:700px'>A</div><div id=two>B</div>",
                ),
            ),
        ]);
        settle(&mut host);
        assert_eq!(
            read(&mut host, "heard.join()"),
            "1,true,edited,true,true,pop:null:true/now:#two/#one#two"
        );
        assert_eq!(
            web.asked
                .borrow()
                .iter()
                .filter(|(url, ..)| url.ends_with("/part?view=1"))
                .count(),
            1
        );
        assert_eq!(read(&mut host, "frames[0].length"), "1");
    }

    #[test]
    fn a_frame_keeps_only_fragment_changes_in_place() {
        let (mut host, web) = open(&[
            (
                "https://page.test/",
                html("<iframe id=f src='/part?v=1#one'></iframe>"),
            ),
            ("https://page.test/part?v=1", html("<p>first</p>")),
            ("https://page.test/part?v=2", html("<p>second</p>")),
        ]);
        read(
            &mut host,
            "const first=f.contentDocument; f.src='/part?v=1#'; 0",
        );
        settle(&mut host);
        assert_eq!(read(&mut host, "first===f.contentDocument"), "true");
        read(&mut host, "f.src='/part?v=2#one'; 0");
        settle(&mut host);
        assert_eq!(
            read(&mut host, "f.contentDocument.body.textContent"),
            "second"
        );
        assert_eq!(web.asked.borrow().len(), 3);
        read(
            &mut host,
            "const old=f.contentWindow, node=f; node.remove(); document.body.append(node); 0",
        );
        settle(&mut host);
        assert_eq!(read(&mut host, "old===f.contentWindow"), "false");
        assert_eq!(web.asked.borrow().len(), 4);
        read(
            &mut host,
            "f.sandbox='allow-scripts'; f.src='/part?v=1#two'; 0",
        );
        settle(&mut host);
        assert_eq!(read(&mut host, "f.contentDocument===null"), "true");
        read(&mut host, "f.src='/part?v=1#three'; 0");
        settle(&mut host);
        assert_eq!(read(&mut host, "f.contentDocument===null"), "true");
    }

    #[test]
    fn frames_nest_and_know_the_windows_around_them() {
        let (mut host, web) = open(&[
            (
                "https://page.test/",
                html(
                    Box::leak(
                        format!("{LISTENER}<iframe name=a src='https://a.test/'></iframe><iframe name=b src='https://b.test/'></iframe>")
                            .into_boxed_str(),
                    ),
                ),
            ),
            (
                "https://a.test/",
                html("<iframe name=deep src='https://deep.test/'></iframe><script>onmessage = e => e.source.postMessage('a heard ' + e.data, '*')</script>"),
            ),
            (
                "https://b.test/",
                html("<script>onmessage = e => top.postMessage(name + ' heard ' + e.data + ' ' + (e.source === parent.frames.a), '*'); setTimeout(() => parent.frames.a.postMessage('sibling', 'https://a.test'), 60)</script>"),
            ),
            (
                "https://deep.test/",
                html("<script>top.postMessage('deep ' + name + (top !== parent) + (parent.parent === top) + top.length, '*')</script>"),
            ),
        ]);
        settle(&mut host);
        let heard = read(&mut host, "heard.join('|')");
        assert!(heard.contains("deep deeptruetrue2"), "{heard}");
        assert!(heard.contains("b heard a heard sibling true"), "{heard}");
        let sites: Vec<_> = (web.asked.borrow().iter())
            .filter(|(url, ..)| url.contains("deep"))
            .map(|(.., site)| site.clone())
            .collect();
        assert_eq!(sites, ["https://a.test https://page.test"]);
        read(
            &mut host,
            "var gone = frames.a; document.querySelector('iframe').remove(); 0",
        );
        settle(&mut host);
        assert_eq!(read(&mut host, "[gone.closed, length].join()"), "true,1");
    }
}
