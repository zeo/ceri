// every request a document makes names the document it came from, by the number the host gave it
// with the page. the host knows the page by that and not by what the engine says of it

use super::{
    AppUrl, BodySink, ExternalReport, ExternalRequest, NavigationError, PacketSink, PageCookie,
    Resource, ResourceProvider, ResourceRequest, ResourceResponse, ServiceWorkerLine,
    SocketConnector,
};
use std::rc::Rc;
use std::sync::Arc;

struct Given<P> {
    inner: P,
    context: u64,
}

pub(crate) fn given_provider(
    inner: Rc<dyn ResourceProvider>,
    context: u64,
) -> Rc<dyn ResourceProvider> {
    match context {
        0 => inner,
        _ => Rc::new(Given { inner, context }),
    }
}

impl<P> Given<P> {
    fn request(&self, request: &ResourceRequest) -> ResourceRequest {
        match request.frame_context() {
            0 => request.clone().with_frame_context(self.context),
            _ => request.clone(),
        }
    }

    fn external(&self, request: &ExternalRequest) -> ExternalRequest {
        match request.frame_context() {
            0 => request.clone().with_frame_context(self.context),
            _ => request.clone(),
        }
    }
}

impl ResourceProvider for Given<Arc<dyn ResourceProvider + Send + Sync>> {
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
        self.inner.provide_external(&self.external(request))
    }

    fn provide_request(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<Resource>, NavigationError> {
        self.inner.provide_request(&self.request(request))
    }

    fn provide_response(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        self.inner.provide_response(&self.request(request))
    }

    fn provide_in_pieces(
        &self,
        request: &ResourceRequest,
        sink: &dyn BodySink,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        self.inner.provide_in_pieces(&self.request(request), sink)
    }

    fn storage_access(&self, framing: &[String], context: u64, ask: bool) -> bool {
        let context = match context {
            0 => self.context,
            context => context,
        };
        self.inner.storage_access(framing, context, ask)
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
        let context = if context == 0 { self.context } else { context };
        self.inner.connect_socket_from(url, framing, context)
    }
}

impl ResourceProvider for Given<Rc<dyn ResourceProvider>> {
    fn asks_worker(&self) -> bool {
        self.inner.asks_worker()
    }

    fn service_worker_line(&self, client: &str, news: PacketSink) -> Option<ServiceWorkerLine> {
        self.inner.service_worker_line(client, news)
    }

    fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
        self.provide_request(&ResourceRequest::get(url.clone()))
    }

    fn provide_external(
        &self,
        request: &ExternalRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        self.inner.provide_external(&self.external(request))
    }

    fn spawn_external(&self, request: &ExternalRequest, report: ExternalReport) -> bool {
        self.inner.spawn_external(&self.external(request), report)
    }

    fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
        Some(Arc::new(Given {
            inner: self.inner.shared()?,
            context: self.context,
        }))
    }

    fn read_ahead(&self, request: &ResourceRequest, urgent: bool) -> Option<u64> {
        self.inner.read_ahead(&self.request(request), urgent)
    }

    fn provide_request(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<Resource>, NavigationError> {
        self.inner.provide_request(&self.request(request))
    }

    fn provide_response(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        self.inner.provide_response(&self.request(request))
    }

    fn storage_access(&self, framing: &[String], context: u64, ask: bool) -> bool {
        let context = match context {
            0 => self.context,
            context => context,
        };
        self.inner.storage_access(framing, context, ask)
    }

    fn page_cookies(&self, page: &ResourceRequest) -> Option<Vec<PageCookie>> {
        self.inner.page_cookies(&self.request(page))
    }

    fn set_page_cookie(&self, page: &ResourceRequest, cookie: &PageCookie) -> bool {
        self.inner.set_page_cookie(&self.request(page), cookie)
    }

    fn media(&self, url: &AppUrl) -> Option<crate::MediaSource> {
        self.inner.media(url)
    }

    fn provide_local(
        &self,
        request: &ResourceRequest,
    ) -> Option<Result<Resource, NavigationError>> {
        self.inner.provide_local(request)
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
        let context = if context == 0 { self.context } else { context };
        self.inner.connect_socket_from(url, framing, context)
    }
}
