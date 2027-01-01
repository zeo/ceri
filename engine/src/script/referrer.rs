use super::*;
use crate::navigation::{
    BodySink, ExternalReport, ExternalRequest, PacketSink, Referral, ServiceWorkerLine,
    SocketConnector,
};

const LONGEST: usize = 4096;

// where a document says it was opened from, and what its server lets the next ones know
#[derive(Default, Clone)]
pub(super) struct Referrer {
    pub(super) text: String,
    // shared with the provider that names the page to servers
    policy: Rc<Cell<&'static str>>,
}

impl Referrer {
    pub(super) fn new(text: String, header: Option<&str>) -> Self {
        let policy = header.and_then(|header| header.split(',').rev().find_map(named));
        Self {
            text,
            policy: Rc::new(Cell::new(policy.unwrap_or_default())),
        }
    }
}

impl HistoryState {
    pub(crate) fn referrer(&self) -> &str {
        &self.referrer
    }

    pub(crate) fn set_referrer(&mut self, referrer: String) {
        self.referrer = referrer;
    }

    pub(crate) fn redirect_referrer(&mut self, to: &AppUrl) {
        self.referrer = redirected_referrer(std::mem::take(&mut self.referrer), to);
    }
}

// a server that sends the reader on to another origin shows it no more than the default
pub(crate) fn redirected_referrer(referrer: String, to: &AppUrl) -> String {
    match crate::weburl::Url::parse(&referrer, None) {
        Some(from) if from.origin() != to.origin() => {
            if from.scheme() == "https" && to.scheme() == "http" {
                String::new()
            } else {
                format!("{}/", from.origin())
            }
        }
        _ => referrer,
    }
}

// the policy an element's referrerpolicy names
pub(super) fn asked(document: &Document, node: NodeId) -> Option<&'static str> {
    document.attribute(node, "referrerpolicy").and_then(named)
}

pub(crate) fn asked_policy(document: &Document, node: NodeId) -> &'static str {
    asked(document, node).unwrap_or_default()
}

fn named(policy: &str) -> Option<&'static str> {
    let policy = policy.trim();
    cors::REFERRER_POLICIES
        .iter()
        .find(|known| !known.is_empty() && known.eq_ignore_ascii_case(policy))
        .copied()
}

fn named_by_meta(policy: &str) -> Option<&'static str> {
    named(policy).or_else(|| match policy.trim().to_ascii_lowercase().as_str() {
        "never" => Some("no-referrer"),
        "default" => Some("strict-origin-when-cross-origin"),
        "always" => Some("unsafe-url"),
        "origin-when-crossorigin" => Some("origin-when-cross-origin"),
        _ => None,
    })
}

// the policy the last meta that names one gives the document at a root
fn by_meta(document: &Document, root: NodeId) -> Option<&'static str> {
    document.cached_meta_referrer(root, || {
        document
            .descendants(root)
            .filter_map(|node| document.element(node))
            .filter(|element| {
                element.name == "meta"
                    && element
                        .attr("name")
                        .is_some_and(|name| name.eq_ignore_ascii_case("referrer"))
            })
            .filter_map(|element| named_by_meta(element.attr("content")?))
            .last()
    })
}

fn without_fragment(url: &AppUrl) -> String {
    url.without_fragment().to_string()
}

// what a policy tells the document at to, or a srcdoc or blank one, of the one at from
fn told(policy: &str, from: &AppUrl, to: Option<&AppUrl>) -> String {
    let same = to.is_some_and(|to| to.origin() == from.origin());
    let downgrade = from.scheme() == "https" && to.is_some_and(|to| to.scheme() == "http");
    let origin = || format!("{}/", from.origin());
    let whole = || Some(without_fragment(from)).filter(|url| url.len() <= LONGEST);
    match policy {
        "no-referrer" => String::new(),
        "same-origin" if !same => String::new(),
        "origin" => origin(),
        "no-referrer-when-downgrade" | "strict-origin" if downgrade => String::new(),
        "strict-origin" => origin(),
        "unsafe-url" | "no-referrer-when-downgrade" => whole().unwrap_or_else(origin),
        _ if same => whole().unwrap_or_else(origin),
        "origin-when-cross-origin" => origin(),
        _ if downgrade => String::new(),
        _ => origin(),
    }
}

// names the page a request was made from to the server, as far as the policy lets it; every
// hop of a redirect comes through here on its own
pub(crate) struct Referring {
    origin_policy: PagePolicy,
    inner: Rc<dyn ResourceProvider>,
    ahead: Rc<ahead::Ahead>,
    cookies: cookies::ReadCookies,
    page: LocationHandle,
    document: Rc<RefCell<Document>>,
    policy: Rc<Cell<&'static str>>,
    client: ClientName,
}

// the name a page that a service worker controls sends its requests under
pub(super) type ClientName = Rc<RefCell<Option<Arc<str>>>>;

impl Referring {
    pub(crate) fn for_head(
        inner: Rc<dyn ResourceProvider>,
        page: AppUrl,
        document: Rc<RefCell<Document>>,
        policy: Option<&str>,
        origin_policy: PagePolicy,
        waker: Option<crate::bridge::Waker>,
    ) -> Self {
        let ahead = Rc::new(ahead::Ahead::default());
        ahead.set_waker(waker);
        Self {
            inner,
            origin_policy,
            ahead,
            cookies: Rc::default(),
            page: Rc::new(RefCell::new(page)),
            document,
            policy: Referrer::new(String::new(), policy).policy,
            client: ClientName::default(),
        }
    }

    fn signed(&self, request: &ResourceRequest) -> Option<ResourceRequest> {
        let signed = sign(
            request,
            &self.page.borrow(),
            || self.page_policy(),
            &self.origin_policy,
            &self.cleartext(),
        );
        told_worker(request, signed, self.client.borrow().as_deref())
    }

    fn cleartext(&self) -> crate::csp::Cleartext {
        self.document
            .try_borrow()
            .map(|document| document.content_security_policy().cleartext().clone())
            .unwrap_or_default()
    }

    fn page_policy(&self) -> &'static str {
        self.document
            .try_borrow()
            .ok()
            .and_then(|document| by_meta(&document, document.root()))
            .unwrap_or(self.policy.get())
    }
}

// has the service worker of the page hear of a request
fn told_worker(
    request: &ResourceRequest,
    signed: Option<ResourceRequest>,
    client: Option<&str>,
) -> Option<ResourceRequest> {
    match client {
        Some(client) => Some(signed.unwrap_or_else(|| request.clone()).asked_by(client)),
        None => signed,
    }
}

// a request that says where it came from, the page when it names nothing else
fn sign(
    request: &ResourceRequest,
    page: &AppUrl,
    fallback: impl FnOnce() -> &'static str,
    origin_policy: &PagePolicy,
    cleartext: &crate::csp::Cleartext,
) -> Option<ResourceRequest> {
    let upgraded = (cleartext.upgraded_url(request.url())).map(|url| request.clone().at(url));
    let request = upgraded.as_ref().unwrap_or(request);
    let omit = origin_policy.omit_credentials(page, request);
    let credentials = request.sends_credentials() && !omit;
    // what an extension asks for is not a site's doing
    let asks = (page.scheme() != "chrome-extension").then(|| page.origin());
    let described = |request: ResourceRequest| {
        request
            .with_credentials(credentials)
            .described(asks, origin_policy.site)
    };
    if request.headers().contains_key("referer") {
        return Some(described(request.clone()));
    }
    let policy = match request.referral().1 {
        "" => fallback(),
        policy => policy,
    };
    let from = request.referral().0.as_deref().unwrap_or(page);
    let referrer = match from.is_web() {
        true => told(policy, from, Some(request.url())),
        false => String::new(),
    };
    Some(described(request.clone().led_from(&referrer)))
}

// the same for other threads, with the page as it was when the request was made
struct SharedReferring {
    origin_policy: PagePolicy,
    inner: Arc<dyn ResourceProvider + Send + Sync>,
    page: AppUrl,
    policy: &'static str,
    cleartext: crate::csp::Cleartext,
    client: Option<Arc<str>>,
}

// holds an answer that comes in pieces to what the page may get from there
struct Judged<'a> {
    from: &'a SharedReferring,
    request: &'a ResourceRequest,
    sink: &'a dyn BodySink,
    // once its head has come
    verdict: RefCell<Option<Result<(), NavigationError>>>,
}

impl BodySink for Judged<'_> {
    fn head(&self, head: ResourceResponse) -> bool {
        let policy = &self.from.origin_policy;
        let judged = policy.check(&self.from.page, self.request, Some(head));
        let (verdict, wanted) = match judged {
            Ok(head) => (Ok(()), head.is_some_and(|head| self.sink.head(head))),
            Err(refused) => (Err(refused), false),
        };
        self.verdict.replace(Some(verdict));
        wanted
    }

    fn piece(&self, bytes: Vec<u8>) -> bool {
        self.sink.piece(bytes)
    }

    fn is_wanted(&self) -> bool {
        self.sink.is_wanted()
    }

    fn when_unwanted(&self, stop: Box<dyn FnOnce() + Send>) {
        self.sink.when_unwanted(stop);
    }
}

impl SharedReferring {
    fn signed(&self, request: &ResourceRequest) -> Option<ResourceRequest> {
        let signed = sign(
            request,
            &self.page,
            || self.policy,
            &self.origin_policy,
            &self.cleartext,
        );
        told_worker(request, signed, self.client.as_deref())
    }

    // what a document's address answers, and every one it is sent on to
    fn follow(
        &self,
        mut request: ResourceRequest,
    ) -> Vec<(
        ResourceRequest,
        Result<Option<ResourceResponse>, NavigationError>,
    )> {
        let mut answers = Vec::new();
        loop {
            let signed = self.signed(&request).unwrap_or_else(|| request.clone());
            let answer = self.inner.provide_response(&signed);
            let next = (answer.as_ref().ok())
                .and_then(Option::as_ref)
                .and_then(|reply| crate::navigation::sent_on(&request, reply))
                .filter(|_| answers.len() < crate::navigation::MAX_NAVIGATION_REDIRECTS);
            answers.push((signed, answer));
            match next {
                Some(next) => request = next,
                None => return answers,
            }
        }
    }
}

impl ResourceProvider for SharedReferring {
    fn asks_worker(&self) -> bool {
        self.client.is_some()
    }

    fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
        self.provide_request(&ResourceRequest::get(url.clone()))
    }

    fn provide_external(
        &self,
        request: &ExternalRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        self.inner.provide_external(request)
    }

    fn provide_request(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<Resource>, NavigationError> {
        if !request.url().is_web() {
            return self.inner.provide_request(request);
        }
        self.provide_response(request)
            .map(|response| response.map(Resource::from))
    }

    fn provide_response(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        let signed = self.signed(request);
        let request = signed.as_ref().unwrap_or(request);
        let reply = self.inner.provide_response(request)?;
        self.origin_policy.check(&self.page, request, reply)
    }

    fn provide_in_pieces(
        &self,
        request: &ResourceRequest,
        sink: &dyn BodySink,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        let signed = self.signed(request);
        let request = signed.as_ref().unwrap_or(request);
        let judged = Judged {
            from: self,
            request,
            sink,
            verdict: RefCell::default(),
        };
        let reply = self.inner.provide_in_pieces(request, &judged);
        match judged.verdict.into_inner() {
            Some(Err(refused)) => Err(refused),
            Some(Ok(())) => reply,
            None => self.origin_policy.check(&self.page, request, reply?),
        }
    }

    fn storage_access(&self, framing: &[String], context: u64, ask: bool) -> bool {
        self.inner.storage_access(framing, context, ask)
    }
}

impl Referring {
    fn to_share(&self) -> Option<SharedReferring> {
        Some(SharedReferring {
            inner: self.inner.shared()?,
            origin_policy: self.origin_policy.clone(),
            page: self.page.borrow().clone(),
            policy: self.page_policy(),
            cleartext: self.cleartext(),
            client: self.client.borrow().clone(),
        })
    }
}

impl ResourceProvider for Referring {
    fn asks_worker(&self) -> bool {
        self.client.borrow().is_some()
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
        self.cookies.take();
        self.inner.provide_external(request)
    }

    fn page_cookies(&self, page: &ResourceRequest) -> Option<Vec<PageCookie>> {
        let address = page.url().to_string();
        let mut read = self.cookies.borrow_mut();
        if read.as_ref().is_none_or(|(at, _)| *at != address) {
            *read = Some((address, self.inner.page_cookies(page)?));
        }
        read.as_ref().map(|(_, cookies)| cookies.clone())
    }

    fn set_page_cookie(&self, page: &ResourceRequest, cookie: &PageCookie) -> bool {
        self.cookies.take();
        self.inner.set_page_cookie(page, cookie)
    }

    fn spawn_external(&self, request: &ExternalRequest, report: ExternalReport) -> bool {
        self.inner.spawn_external(request, report)
    }

    fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
        self.to_share().map(|shared| Arc::new(shared) as _)
    }

    fn read_ahead(&self, request: &ResourceRequest, urgent: bool) -> Option<u64> {
        if !request.url().is_web() {
            return None;
        }
        if request.destination() == ResourceDestination::Frame {
            let (shared, asked) = (self.to_share()?, request.clone());
            let origin = request.url().origin();
            return (self.ahead).send_through(origin, move || shared.follow(asked));
        }
        let shared = self.inner.shared()?;
        let signed = self.signed(request).unwrap_or_else(|| request.clone());
        self.ahead.send(shared, signed, urgent)
    }

    fn provide_request(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<Resource>, NavigationError> {
        if !request.url().is_web() {
            return self.inner.provide_request(request);
        }
        self.provide_response(request)
            .map(|response| response.map(Resource::from))
    }

    fn provide_response(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        self.cookies.take();
        let signed = self.signed(request);
        let request = signed.as_ref().unwrap_or(request);
        let reply = match self.ahead.take(request) {
            Some(answer) => answer,
            None => self.inner.provide_response(request),
        }?;
        self.origin_policy
            .check(&self.page.borrow(), request, reply)
    }

    fn media(&self, url: &AppUrl) -> Option<crate::MediaSource> {
        if url.is_web() && url.origin() != self.page.borrow().origin() {
            return None;
        }
        self.inner.media(url)
    }

    fn connect_socket(&self, url: &str) -> Option<SocketConnector> {
        self.inner.connect_socket(url)
    }

    fn storage_access(&self, framing: &[String], context: u64, ask: bool) -> bool {
        // the cookies read before may be others than the page has by now
        self.cookies.take();
        self.inner.storage_access(framing, context, ask)
    }
}

impl ScriptRuntime {
    pub(crate) fn take_head_reads(&mut self, head: Referring) {
        self.ahead = head.ahead;
        self.ahead.mark_tentative();
    }

    pub(crate) fn finish_head_reads(&self) {
        self.ahead.drop_unconfirmed();
    }

    pub(crate) fn set_referrer(&mut self, referrer: &str, policy: Option<&str>) {
        let named = Referrer::new(referrer.to_string(), policy);
        self.referrer.text = named.text;
        self.referrer.policy.set(named.policy.get());
    }

    pub(super) fn name_referrers(&mut self) {
        self.resource_provider = self.resource_provider.take().map(|inner| {
            Rc::new(Referring {
                inner,
                ahead: self.ahead.clone(),
                cookies: self.read_cookies.clone(),
                origin_policy: self.policy.clone(),
                page: self.location.clone(),
                document: self.document.clone(),
                policy: self.referrer.policy.clone(),
                client: self.service_worker.client.clone(),
            }) as Rc<dyn ResourceProvider>
        });
    }

    // what a fetch names itself by; the running script's document, unless its init says another
    pub(super) fn fetch_referral(&self, asked: &cors::RequestPolicy) -> Referral {
        if !self.web_mode {
            return Referral::default();
        }
        let from = match asked.referrer.as_str() {
            "" => return (None, "no-referrer"),
            "about:client" => None,
            url => AppUrl::parse_web(url).ok(),
        };
        let (client, policy) = self.client(self.script_frame());
        let policy = match asked.referrer_policy {
            "" => policy,
            policy => policy,
        };
        (Some(Box::new(from.unwrap_or(client))), policy)
    }

    // the fetch init that names the document an image is in
    pub(super) fn image_referral(&mut self, node: NodeId) -> Value {
        if !self.web_mode {
            return Value::Undefined;
        }
        let (client, policy) = self.client(self.frame_around(node));
        let policy = asked(&self.document.borrow(), node).unwrap_or(policy);
        self.object_from_entries(vec![
            (
                "referrer".to_string(),
                Value::String(client.to_string().into()),
            ),
            ("referrerPolicy".to_string(), Value::String(policy.into())),
        ])
    }

    pub(super) fn source_referrer(&self, url: &str) -> Option<String> {
        if !self.web_mode || !self.location.borrow().is_web() {
            return None;
        }
        let to = AppUrl::parse_web(url).ok()?;
        let referrer = self.referrer_from(self.script_frame(), None, Some(&to));
        (!referrer.is_empty()).then_some(referrer)
    }

    // what document.referrer reads in the document at a root
    pub(super) fn referrer_text(&self, root: NodeId) -> String {
        if root == self.document_node() {
            return self.referrer.text.clone();
        }
        self.frame_owner(root)
            .map(|owner| self.frame_windows[&owner].referrer.text.clone())
            .unwrap_or_default()
    }

    // what the document at a url learns of the one that leads to it, through the link, form or
    // iframe at source or else through the running script
    pub(super) fn referrer_to(&self, source: Option<NodeId>, to: Option<&AppUrl>) -> String {
        let frame = match source {
            Some(node) => self.frame_around(node),
            None => self.script_frame(),
        };
        let mut policy = None;
        if let Some(node) = source {
            let document = self.document.borrow();
            if let Some(element) = document
                .element(node)
                .filter(|element| matches!(&*element.name, "a" | "area") || element.is_frame())
            {
                if matches!(element.name.as_str(), "a" | "area")
                    && element
                        .attr("rel")
                        .unwrap_or_default()
                        .split_ascii_whitespace()
                        .any(|word| word.eq_ignore_ascii_case("noreferrer"))
                {
                    return String::new();
                }
                policy = element.attr("referrerpolicy").and_then(named);
            }
        }
        self.referrer_from(frame, policy, to)
    }

    pub(crate) fn referrer_from(
        &self,
        frame: Option<NodeId>,
        policy: Option<&'static str>,
        to: Option<&AppUrl>,
    ) -> String {
        let (from, own) = self.client(frame);
        told(policy.unwrap_or(own), &from, to)
    }

    // the address and policy the document of a frame, or the page, goes by
    pub(crate) fn client(&self, frame: Option<NodeId>) -> (AppUrl, &'static str) {
        let shown = frame.and_then(|owner| self.frame_windows.get(&owner));
        // a srcdoc or blank document goes by the address and policy of the page
        let page = shown.and_then(|frame| frame.page_location());
        let own = match (page, shown) {
            (Some(_), Some(frame)) => &frame.referrer,
            _ => &self.referrer,
        };
        let document = self.document.borrow();
        let root = shown
            .and_then(|frame| frame.document.as_ref())
            .map_or_else(|| document.root(), |handle| handle.id);
        let policy = match by_meta(&document, root).unwrap_or(own.policy.get()) {
            "" => "strict-origin-when-cross-origin",
            policy => policy,
        };
        let from = page.unwrap_or(&self.location).borrow().clone();
        (from, policy)
    }

    // the blank document an iframe starts with learns the address whatever the policy
    pub(super) fn blank_referrer(&self) -> String {
        without_fragment(&self.location.borrow())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_referrers_follow_edits_and_tree_order() {
        let mut doc = Document::parse("<meta id=a name=referrer content=origin>").unwrap();
        let root = doc.root();
        let head = doc.head().unwrap();
        let a = doc.find_element_by_id("a").unwrap();
        assert_eq!(by_meta(&doc, root), Some("origin"));
        let b = doc.create_element("meta");
        doc.set_attribute(b, "name", "Referrer".into());
        doc.set_attribute(b, "content", "never".into());
        assert_eq!(by_meta(&doc, root), Some("origin"));
        doc.append_child(head, b).unwrap();
        assert_eq!(by_meta(&doc, root), Some("no-referrer"));
        doc.set_attribute(b, "content", "invalid".into());
        assert_eq!(by_meta(&doc, root), Some("origin"));
        doc.set_attribute(b, "content", "always".into());
        assert_eq!(by_meta(&doc, root), Some("unsafe-url"));
        doc.insert_before(head, b, Some(a)).unwrap();
        assert_eq!(by_meta(&doc, root), Some("origin"));
        doc.remove_attribute(a, "name");
        assert_eq!(by_meta(&doc, root), Some("unsafe-url"));
        doc.remove(b);
        assert_eq!(by_meta(&doc, root), None);
        doc.set_attribute(a, "name", "referrer".into());
        assert_eq!(by_meta(&doc, root), Some("origin"));
    }

    #[test]
    fn frame_and_page_reuse_separate_results_without_caching_the_header() {
        let mut doc = Document::parse("<p>page</p>").unwrap();
        let page = doc.root();
        let frame = doc.parse_document("<meta name=referrer content=never>");
        let document = Rc::new(RefCell::new(doc));
        let mut runtime = ScriptRuntime::new(document.clone());
        assert_eq!(runtime.client(None).1, "strict-origin-when-cross-origin");
        let doc = document.borrow();
        let home = doc.stand_at((frame, Document::new_identity()));
        assert_eq!(runtime.client(None).1, "no-referrer");
        doc.stand_at(home);
        runtime.set_referrer("", Some("origin"));
        assert_eq!(runtime.client(None).1, "origin");
        assert_eq!(
            doc.cached_meta_referrer(frame, || unreachable!()),
            Some("no-referrer")
        );
        assert_eq!(doc.cached_meta_referrer(page, || unreachable!()), None);
    }
}
