// what a page on the open web may send to and read from other origins with fetch and
// XMLHttpRequest, as the fetch standard has it

use super::*;
use crate::navigation::{FetchTerms, Referral};
use std::time::{Duration, Instant};

const PREFLIGHT_SECONDS: u64 = 5;
const MAX_PREFLIGHT_SECONDS: u64 = 7200;
const MAX_PREFLIGHTS: usize = 256;

pub(super) const REFERRER_POLICIES: &[&str] = &[
    "",
    "no-referrer",
    "no-referrer-when-downgrade",
    "same-origin",
    "origin",
    "strict-origin",
    "origin-when-cross-origin",
    "strict-origin-when-cross-origin",
    "unsafe-url",
];

// the members of a request that say how it may cross origins, and those only reported back
#[derive(Clone)]
pub(super) struct RequestPolicy {
    // a non-network address, which stands in for the request's url
    pub(super) held: Option<String>,
    pub(super) mode: &'static str,
    pub(super) credentials: &'static str,
    pub(super) referrer: String,
    pub(super) referrer_policy: &'static str,
    pub(super) integrity: String,
    pub(super) keepalive: bool,
    pub(super) cache: ResourceCacheMode,
    pub(super) redirect: FetchRedirectMode,
    // what a service worker's fetch event tells of the request it shows
    pub(super) destination: &'static str,
    pub(super) reload: bool,
}

impl Default for RequestPolicy {
    fn default() -> Self {
        Self {
            held: None,
            mode: "cors",
            credentials: "same-origin",
            referrer: "about:client".to_string(),
            referrer_policy: "",
            integrity: String::new(),
            keepalive: false,
            cache: ResourceCacheMode::Default,
            redirect: FetchRedirectMode::Follow,
            destination: "",
            reload: false,
        }
    }
}

// an init member that names one of a fixed set of values
fn enum_member(
    value: Option<Value>,
    member: &str,
    kind: &str,
    allowed: &[&'static str],
) -> Result<Option<&'static str>, ScriptError> {
    let value = match value.map(|value| value.resolve()) {
        None | Some(Value::Undefined) => return Ok(None),
        Some(value) => value.string_value(),
    };
    allowed
        .iter()
        .find(|name| **name == value)
        .map(|name| Some(*name))
        .ok_or_else(|| {
            runtime_error(format!(
                "Failed to read the '{member}' property from 'RequestInit': The provided value \
                 '{value}' is not a valid enum value of type {kind}."
            ))
        })
}

impl RequestPolicy {
    // how an element asks for what it shows: with the credentials mode its crossorigin names, or
    // without cors, when the answer may be another site's that the page can't read
    pub(super) fn for_element(mut self, crossorigin: Option<&'static str>) -> Self {
        (self.mode, self.credentials) = match crossorigin {
            Some(credentials) => ("cors", credentials),
            None => ("no-cors", "include"),
        };
        self
    }

    // lays an init object's members over what the request already had
    pub(super) fn read(
        mut self,
        get: impl Fn(&str) -> Option<Value>,
        base: Option<&AppUrl>,
    ) -> Result<Self, ScriptError> {
        let text = |name: &str| match get(name).map(|value| value.resolve()) {
            None | Some(Value::Undefined) => None,
            Some(value) => Some(value.string_value()),
        };
        if let Some(mode) = enum_member(
            get("mode"),
            "mode",
            "RequestMode",
            &["cors", "no-cors", "same-origin", "navigate"],
        )? {
            if mode == "navigate" {
                return Err(runtime_error(
                    "Cannot construct a Request with a RequestInit whose mode member is set as \
                     'navigate'.",
                ));
            }
            self.mode = mode;
        }
        if let Some(credentials) = enum_member(
            get("credentials"),
            "credentials",
            "RequestCredentials",
            &["omit", "same-origin", "include"],
        )? {
            self.credentials = credentials;
        }
        // only a navigation the browser made navigates, and a copy that was changed is none
        if self.mode == "navigate" {
            self.mode = "same-origin";
        }
        self.reload = false;
        // an init object replaces what a copied request said about its referrer
        self.referrer = "about:client".to_string();
        self.referrer_policy = "";
        if let Some(policy) = enum_member(
            get("referrerPolicy"),
            "referrerPolicy",
            "ReferrerPolicy",
            REFERRER_POLICIES,
        )? {
            self.referrer_policy = policy;
        }
        match enum_member(
            get("cache"),
            "cache",
            "RequestCache",
            &[
                "default",
                "no-store",
                "reload",
                "no-cache",
                "force-cache",
                "only-if-cached",
            ],
        )? {
            None => {}
            Some("no-store") => self.cache = ResourceCacheMode::NoStore,
            Some("reload") => self.cache = ResourceCacheMode::Reload,
            Some("no-cache") => self.cache = ResourceCacheMode::NoCache,
            Some("force-cache") => self.cache = ResourceCacheMode::ForceCache,
            Some("only-if-cached") => self.cache = ResourceCacheMode::OnlyIfCached,
            Some(_) => self.cache = ResourceCacheMode::Default,
        }
        match enum_member(
            get("redirect"),
            "redirect",
            "RequestRedirect",
            &["follow", "error", "manual"],
        )? {
            None => {}
            Some("error") => self.redirect = FetchRedirectMode::Error,
            Some("manual") => self.redirect = FetchRedirectMode::Manual,
            Some(_) => self.redirect = FetchRedirectMode::Follow,
        }
        enum_member(get("duplex"), "duplex", "RequestDuplex", &["half"])?;
        enum_member(
            get("priority"),
            "priority",
            "FetchPriority",
            &["high", "low", "auto"],
        )?;
        if let Some(referrer) = text("referrer") {
            self.referrer = match (referrer.as_str(), base) {
                ("" | "about:client", _) | (_, None) => referrer,
                (_, Some(base)) => match base.resolve(&referrer) {
                    Ok(url) if url.origin() == base.origin() => url.to_string(),
                    Ok(_) => "about:client".to_string(),
                    Err(_) => {
                        return Err(runtime_error(format!(
                            "Referrer '{referrer}' is not a valid URL."
                        )));
                    }
                },
            };
        }
        if let Some(integrity) = text("integrity") {
            self.integrity = integrity;
        }
        if let Some(keepalive) = get("keepalive").map(|value| value.resolve())
            && !matches!(keepalive, Value::Undefined)
        {
            self.keepalive = keepalive.truthy();
        }
        Ok(self)
    }

    pub(super) fn terms(&self) -> FetchTerms {
        FetchTerms {
            mode: self.mode,
            credentials: self.credentials,
            redirect: match self.redirect {
                FetchRedirectMode::Follow => "follow",
                FetchRedirectMode::Error => "error",
                FetchRedirectMode::Manual => "manual",
            },
            integrity: self.integrity.clone(),
            keepalive: self.keepalive,
        }
    }

    // the rules that hold between the members once all are known; a no-cors request keeps
    // only the headers any page may send
    pub(super) fn settle(
        &self,
        method: &str,
        headers: &mut BTreeMap<String, String>,
    ) -> Result<(), ScriptError> {
        if self.cache == ResourceCacheMode::OnlyIfCached && self.mode != "same-origin" {
            return Err(runtime_error(
                "'only-if-cached' can be set only with 'same-origin' mode",
            ));
        }
        if self.mode == "no-cors" {
            if !is_simple_method(method) {
                return Err(runtime_error(format!(
                    "'{method}' is unsupported in no-cors mode."
                )));
            }
            headers.retain(|name, value| may_carry(self.mode, name, value));
        }
        Ok(())
    }
}

// the method as a request reports it, refused when no page may use it
pub(super) fn request_method(method: &str) -> Result<String, ScriptError> {
    if method.is_empty() || !method.bytes().all(crate::navigation::is_http_token_byte) {
        return Err(runtime_error(format!(
            "'{method}' is not a valid HTTP method."
        )));
    }
    let upper = method.to_ascii_uppercase();
    Ok(match upper.as_str() {
        "CONNECT" | "TRACE" | "TRACK" => {
            return Err(runtime_error(format!(
                "'{method}' HTTP method is unsupported."
            )));
        }
        "DELETE" | "GET" | "HEAD" | "OPTIONS" | "POST" | "PUT" => upper,
        _ => method.to_string(),
    })
}

fn is_simple_method(method: &str) -> bool {
    matches!(method, "GET" | "HEAD" | "POST")
}

fn is_simple_header(name: &str, value: &str) -> bool {
    let plain = |value: &str| {
        !value.bytes().any(|byte| {
            (byte < 0x20 && byte != b'\t') || byte == 0x7f || b"\"():<>?@[\\]{}".contains(&byte)
        })
    };
    value.len() <= 128
        && match name {
            "accept" => plain(value),
            "accept-language" | "content-language" => value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b" *,-.;=".contains(&byte)),
            "content-type" => {
                let essence = value.split(';').next().unwrap_or_default().trim();
                plain(value)
                    && [
                        "application/x-www-form-urlencoded",
                        "multipart/form-data",
                        "text/plain",
                    ]
                    .iter()
                    .any(|simple| essence.eq_ignore_ascii_case(simple))
            }
            "range" => value
                .strip_prefix("bytes=")
                .and_then(|range| range.split_once('-'))
                .is_some_and(|(start, end)| {
                    !start.is_empty()
                        && start.bytes().chain(end.bytes()).all(|b| b.is_ascii_digit())
                }),
            _ => false,
        }
}

// the names a preflight has to ask about, sorted as the map holds them
fn unsafe_headers(headers: &BTreeMap<String, String>) -> Vec<&str> {
    headers
        .iter()
        .filter(|(name, value)| *name != "origin" && !is_simple_header(name, value))
        .map(|(name, _)| name.as_str())
        .collect()
}

// stands for the headers of a response among the modes of requests
pub(super) const RESPONSE: &str = "response";

// whether script may give a request of this mode, or a response, the header
pub(super) fn may_carry(mode: &str, name: &str, value: &str) -> bool {
    match mode {
        RESPONSE => !matches!(name, "set-cookie" | "set-cookie2"),
        "no-cors" => name != "range" && is_simple_header(name, value),
        _ => !is_forbidden_header(name, value),
    }
}

// headers the browser alone sets
fn is_forbidden_header(name: &str, value: &str) -> bool {
    matches!(
        name,
        "accept-charset"
            | "accept-encoding"
            | "access-control-request-headers"
            | "access-control-request-method"
            | "connection"
            | "content-length"
            | "cookie"
            | "cookie2"
            | "date"
            | "dnt"
            | "expect"
            | "host"
            | "keep-alive"
            | "origin"
            | "referer"
            | "set-cookie"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "via"
    ) || name.starts_with("proxy-")
        || name.starts_with("sec-")
        || matches!(
            name,
            "x-http-method" | "x-http-method-override" | "x-method-override"
        ) && value.split(',').any(|method| {
            matches!(
                method.trim().to_ascii_uppercase().as_str(),
                "CONNECT" | "TRACE" | "TRACK"
            )
        })
}

fn header<'a>(headers: &'a BTreeMap<String, String>, wanted: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
        .map(|(_, value)| value.trim())
}

fn lists(value: Option<&str>, matches: impl Fn(&str) -> bool) -> bool {
    value.is_some_and(|value| value.split(',').any(|item| matches(item.trim())))
}

// why a response's headers keep this origin from reading it; with credentials the server must
// name the origin and allow credentials
pub(super) fn refusal(
    headers: &BTreeMap<String, String>,
    origin: &str,
    credentials: bool,
) -> Option<String> {
    let Some(allowed) = header(headers, "access-control-allow-origin") else {
        return Some(
            "No 'Access-Control-Allow-Origin' header is present on the requested resource."
                .to_string(),
        );
    };
    if allowed == "*" && !credentials {
        return None;
    }
    if allowed == "*" {
        return Some(
            "The value of the 'Access-Control-Allow-Origin' header in the response must not be \
             the wildcard '*' when the request's credentials mode is 'include'."
                .to_string(),
        );
    }
    if allowed != origin {
        return Some(format!(
            "The 'Access-Control-Allow-Origin' header has a value '{allowed}' that is not equal \
             to the supplied origin."
        ));
    }
    (credentials && header(headers, "access-control-allow-credentials") != Some("true")).then(
        || {
            "The value of the 'Access-Control-Allow-Credentials' header in the response must be \
             'true' when the request's credentials mode is 'include'."
                .to_string()
        },
    )
}

// the hashes integrity metadata lists, of which only the strongest kind counts
pub(super) fn integrity_holds(metadata: &str, bytes: &[u8]) -> bool {
    let hashes: Vec<(usize, &str)> = metadata
        .split_ascii_whitespace()
        .filter_map(|item| {
            let (kind, digest) = item.split_once('-')?;
            let length = match kind.to_ascii_lowercase().as_str() {
                "sha256" => 32,
                "sha384" => 48,
                "sha512" => 64,
                _ => return None,
            };
            Some((length, digest.split('?').next().unwrap_or_default()))
        })
        .collect();
    let Some(strongest) = hashes.iter().map(|(length, _)| *length).max() else {
        return true;
    };
    let digest = crate::csp::digest(bytes, strongest);
    hashes.iter().any(|(length, expected)| {
        *length == strongest && crate::csp::normalize_base64(expected) == digest
    })
}

fn holds_up_drawing(document: &Document, node: NodeId) -> bool {
    let waits = document
        .element(node)
        .is_some_and(|element| match &*element.name {
            "script" => {
                let is_module = |kind: &str| kind.trim().eq_ignore_ascii_case("module");
                document.attribute(node, "async").is_none()
                    && document.attribute(node, "defer").is_none()
                    && !document.attribute(node, "type").is_some_and(is_module)
            }
            name => name == "link",
        });
    let named = |at: &NodeId| document.element(*at).is_some_and(|e| &*e.name == "head");
    waits
        && std::iter::successors(document.parent(node), |at| document.parent(*at))
            .any(|at| named(&at))
}

// the credentials mode an element's crossorigin attribute names
pub(super) fn crossorigin(document: &Document, node: NodeId) -> Option<&'static str> {
    (document.attribute(node, "crossorigin")).map(|value| {
        match value.trim().eq_ignore_ascii_case("use-credentials") {
            true => "include",
            false => "same-origin",
        }
    })
}

// what an element asks of the answer to its load: that the server lets the page read it, with
// the credentials mode its crossorigin names, and that it has a digest its integrity lists
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ElementLoad {
    credentials: Option<&'static str>,
    integrity: String,
    referral: Referral,
    // whether drawing the page waits for it
    blocking: bool,
    surroundings: Surroundings,
    // the encoding a script element says its script is in
    charset: Option<Encoding>,
}

// what a load inherits of the page, or of the sheet, that asks for it
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Surroundings {
    encoding: Encoding,
    // an old page takes a sheet of its own site whatever type that is served with
    quirks: bool,
}

impl ElementLoad {
    pub(crate) fn of(document: &Document, node: NodeId) -> Self {
        Self {
            credentials: crossorigin(document, node),
            integrity: document
                .attribute(node, "integrity")
                .unwrap_or_default()
                .trim()
                .to_string(),
            referral: (None, asked_policy(document, node)),
            blocking: holds_up_drawing(document, node),
            charset: (document.element(node))
                .filter(|element| element.name == "script")
                .and_then(|element| Encoding::for_label(element.attr("charset")?)),
            ..Self::in_page(document, node)
        }
    }

    // what an inline sheet hands on to the sheets it imports
    pub(crate) fn in_page(document: &Document, node: NodeId) -> Self {
        let page = document.document_of(node);
        Self {
            surroundings: Surroundings {
                encoding: document.encoding(page),
                quirks: document.is_quirky(page),
            },
            ..Self::default()
        }
    }

    // the load of what a sheet that is in an encoding asks for
    pub(crate) fn within(&self, encoding: Encoding) -> Self {
        Self {
            surroundings: Surroundings {
                encoding,
                ..self.surroundings
            },
            ..Self::default()
        }
    }

    // the encoding of what asks
    pub(crate) fn encoding(&self) -> Encoding {
        self.surroundings.encoding
    }

    pub(crate) fn script_charset(&self) -> Encoding {
        self.charset.unwrap_or(self.surroundings.encoding)
    }

    // whether a page of an origin may read an answer from an address as a style sheet
    pub(crate) fn takes_sheet(
        &self,
        page: Option<&str>,
        url: &AppUrl,
        resource: &Resource,
    ) -> bool {
        crate::navigation::is_css(resource)
            || self.surroundings.quirks && !resource.nosniff() && page == Some(url.origin())
    }

    pub(crate) fn blocking(&self) -> bool {
        self.blocking
    }

    // a script that another script put in the page holds nothing up
    pub(crate) fn added_later(mut self) -> Self {
        self.blocking = false;
        self
    }

    pub(crate) fn imported_by(mut self, module: &AppUrl) -> Self {
        self.referral.0 = Some(Box::new(module.clone()));
        self
    }

    pub(crate) fn requested_by(mut self, client: &(AppUrl, &'static str)) -> Self {
        self.referral.0 = Some(Box::new(client.0.clone()));
        if self.referral.1.is_empty() {
            self.referral.1 = client.1;
        }
        self
    }

    pub(crate) fn referral(&self) -> &Referral {
        &self.referral
    }

    // a module is always asked for with cors
    pub(crate) fn module(mut self) -> Self {
        self.credentials.get_or_insert("same-origin");
        self
    }

    pub(super) fn reads_across_origins(&self) -> bool {
        self.credentials.is_some()
    }

    // the mode and credentials a page on the open web makes the request with, or none when
    // nothing about the answer is checked; a digest would tell the page what is in an answer
    // it may not read, so without cors the answer has to be its own origin's
    pub(crate) fn request(&self) -> Option<(&'static str, &'static str)> {
        match self.credentials {
            Some(credentials) => Some(("cors", credentials)),
            None => (!self.integrity.is_empty()).then_some(("same-origin", "same-origin")),
        }
    }

    pub(crate) fn admit(&self, url: &AppUrl, bytes: &[u8]) -> Result<(), String> {
        match integrity_holds(&self.integrity, bytes) {
            true => Ok(()),
            false => Err(integrity_failure(url)),
        }
    }
}

pub(super) fn integrity_failure(url: &AppUrl) -> String {
    format!(
        "Failed to find a valid digest in the 'integrity' attribute for resource '{url}'. The \
         resource has been blocked."
    )
}

// where a load has been on its way to an answer, which decides what the page may learn of it. what
// one hop to another origin closes, a later one back home does not open again
#[derive(Clone, Debug, Default)]
pub(crate) struct Route {
    // the origin of a page on the open web
    page: Option<String>,
    crossed: bool,
    untimed: bool,
}

impl Route {
    pub(crate) fn new(page: Option<&str>) -> Self {
        Self {
            page: page.map(str::to_string),
            ..Self::default()
        }
    }

    pub(crate) fn page(&self) -> Option<&str> {
        self.page.as_deref()
    }

    pub(crate) fn crossed(&self) -> bool {
        self.crossed
    }

    // files on a disk are each of an origin of their own, whatever page they stand in
    pub(crate) fn go_to(&mut self, url: &AppUrl) {
        self.crossed |=
            (self.page.as_deref()).is_some_and(|page| page != url.origin() || url.is_local());
    }

    pub(crate) fn answered(&mut self, response: &ResourceResponse) {
        // the worker of the page is of its origin, whatever the address
        if let Some(answer) = response.worker_answer() {
            self.crossed = answer.kind == "opaque";
            self.untimed = self.crossed;
            return;
        }
        self.untimed |= self.crossed
            && !super::perf_entries::timing_allowed(
                header(response.headers(), "timing-allow-origin"),
                self.page.as_deref(),
            );
    }

    // shared is whether the servers let the page read what crossed
    pub(crate) fn describe(&self, load: &mut super::perf_entries::Load, shared: bool) {
        load.readable = !self.crossed || shared;
        load.timed = !self.untimed;
    }
}

// shared with the threads that fetch for the page
pub(super) type Preflights = Arc<Mutex<HashMap<String, Instant>>>;

// one fetch from a page on the open web, followed over its redirects
#[derive(Clone)]
pub(super) struct WebFetch {
    page: String,
    // what the origin header says, which turns to null once a redirect crosses two origins
    origin: String,
    mode: &'static str,
    credentials: &'static str,
    crossed: bool,
    // none for a request whose headers are the browser's own
    preflights: Option<Preflights>,
}

impl WebFetch {
    pub(super) fn new(page: String, policy: &RequestPolicy, preflights: Preflights) -> Self {
        Self {
            origin: page.clone(),
            page,
            mode: policy.mode,
            credentials: policy.credentials,
            crossed: false,
            preflights: Some(preflights),
        }
    }

    pub(super) fn without_preflight(self) -> Self {
        Self {
            preflights: None,
            ..self
        }
    }

    fn blocked(&self, url: &AppUrl, reason: &str) -> ScriptError {
        runtime_error(format!(
            "Access to '{url}' from origin '{}' has been blocked by CORS policy: {reason}",
            self.page
        ))
    }

    fn with_credentials(&self) -> bool {
        self.credentials == "include"
    }

    // readies one hop: what it may carry, and the preflight that asks for the rest
    pub(super) fn prepare(
        &mut self,
        request: ResourceRequest,
        provider: Option<&dyn ResourceProvider>,
        permitted: bool,
    ) -> Result<ResourceRequest, ScriptError> {
        let url = request.url().clone();
        self.crossed |= !permitted && url.origin() != self.page;
        if self.crossed && self.mode == "same-origin" {
            return Err(runtime_error(format!(
                "Fetch API cannot load {url}. Request mode is \"same-origin\" but the URL's \
                 origin is not same as the request origin {}.",
                self.page
            )));
        }
        let mut headers = request.headers().clone();
        headers.retain(|name, value| !is_forbidden_header(name, value));
        if self.crossed && self.mode == "cors" {
            self.preflight(&request, &headers, provider)?;
        }
        let terms = request.terms().cloned().unwrap_or(FetchTerms {
            mode: self.mode,
            credentials: self.credentials,
            redirect: "follow",
            integrity: String::new(),
            keepalive: false,
        });
        if (self.crossed && self.mode == "cors") || !matches!(request.method(), "GET" | "HEAD") {
            headers.insert("origin".to_string(), self.origin.clone());
        }
        let credentials = match self.credentials {
            "include" => true,
            "omit" => false,
            _ => !self.crossed,
        };
        ResourceRequest::new(url, request.method(), headers, request.body().to_vec())
            .map(|sent| {
                let sent = sent
                    .with_destination(request.destination())
                    .with_cache_mode(request.cache_mode().clone())
                    .with_credentials(credentials)
                    .for_mode(
                        match self.mode {
                            "cors" => RequestMode::Cors,
                            "same-origin" => RequestMode::SameOrigin,
                            _ => request.mode,
                        },
                        self.crossed,
                    )
                    .along_the_way_of(&request)
                    .referred_by(request.referral().clone())
                    .guarded(request.guards.iter().cloned())
                    .with_terms(terms);
                let sent = match request.is_past_worker() {
                    true => sent.past_worker(),
                    false => sent,
                };
                if self.crossed && self.page.starts_with("chrome-extension://") {
                    sent.framed_by(vec![self.page.clone()])
                } else {
                    sent
                }
            })
            .map_err(|error| runtime_error(error.to_string()))
    }

    // whether prepare would ask the server for leave first
    pub(super) fn asks_leave(&self, request: &ResourceRequest) -> bool {
        self.mode == "cors"
            && request.url().origin() != self.page
            && !(is_simple_method(request.method()) && unsafe_headers(request.headers()).is_empty())
    }

    fn preflight(
        &self,
        request: &ResourceRequest,
        headers: &BTreeMap<String, String>,
        provider: Option<&dyn ResourceProvider>,
    ) -> Result<(), ScriptError> {
        let Some(preflights) = &self.preflights else {
            return Ok(());
        };
        let names = unsafe_headers(headers);
        let method = request.method();
        if names.is_empty() && is_simple_method(method) {
            return Ok(());
        }
        let url = request.url();
        let key = format!(
            "{} {method} {url} {} {}",
            self.origin,
            self.with_credentials(),
            names.join(",")
        );
        let now = Instant::now();
        if preflights
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .is_some_and(|end| *end > now)
        {
            return Ok(());
        }
        let mut asked = BTreeMap::from([
            ("accept".to_string(), "*/*".to_string()),
            ("origin".to_string(), self.origin.clone()),
            (
                "access-control-request-method".to_string(),
                method.to_string(),
            ),
        ]);
        if !names.is_empty() {
            asked.insert(
                "access-control-request-headers".to_string(),
                names.join(","),
            );
        }
        let asked = ResourceRequest::new(url.clone(), "OPTIONS", asked, Vec::new())
            .map_err(|error| runtime_error(error.to_string()))?
            .with_destination(request.destination())
            .with_credentials(false)
            .for_mode(RequestMode::Cors, true)
            .along_the_way_of(request)
            .referred_by(request.referral().clone())
            .past_worker();
        let sent = crate::netlog::send();
        let answer = provider
            .map(|provider| provider.provide_response(&asked))
            .transpose()
            .map(Option::flatten);
        crate::netlog::record(sent, &asked, Some("Preflight"), || match &answer {
            Ok(Some(answer)) => Ok(crate::netlog::Reply::response(url, answer)),
            Ok(None) => Ok(crate::netlog::Reply::status(url, 404)),
            Err(error) => Err(error.to_string()),
        });
        let refused = |reason: &str| {
            self.blocked(
                url,
                &format!(
                    "Response to preflight request doesn't pass access control check: {reason}"
                ),
            )
        };
        let answer = answer
            .map_err(|error| runtime_error(error.to_string()))?
            .ok_or_else(|| refused("the host does not serve it."))?;
        let answered = answer.headers();
        if let Some(reason) = refusal(answered, &self.origin, self.with_credentials()) {
            return Err(refused(&reason));
        }
        if !(200..300).contains(&answer.status()) {
            return Err(refused("It does not have HTTP ok status."));
        }
        let wild = |item: &str| item == "*" && !self.with_credentials();
        if !is_simple_method(method)
            && !lists(header(answered, "access-control-allow-methods"), |item| {
                wild(item) || item == method
            })
        {
            return Err(self.blocked(
                url,
                &format!(
                    "Method {method} is not allowed by Access-Control-Allow-Methods in preflight \
                     response."
                ),
            ));
        }
        let allowed = header(answered, "access-control-allow-headers");
        for name in names {
            // the wildcard leaves out the header that carries a login
            if !lists(allowed, |item| {
                (wild(item) && name != "authorization") || item.eq_ignore_ascii_case(name)
            }) {
                return Err(self.blocked(
                    url,
                    &format!(
                        "Request header field {name} is not allowed by \
                         Access-Control-Allow-Headers in preflight response."
                    ),
                ));
            }
        }
        let seconds = header(answered, "access-control-max-age")
            .and_then(|age| age.parse::<u64>().ok())
            .unwrap_or(PREFLIGHT_SECONDS)
            .min(MAX_PREFLIGHT_SECONDS);
        let mut preflights = preflights.lock().unwrap_or_else(|e| e.into_inner());
        if preflights.len() >= MAX_PREFLIGHTS {
            preflights.retain(|_, end| *end > now);
        }
        if preflights.len() < MAX_PREFLIGHTS {
            preflights.insert(key, now + Duration::from_secs(seconds));
        }
        Ok(())
    }

    // whether the answer to a hop, a redirect included, may be used at all
    pub(super) fn check(
        &self,
        url: &AppUrl,
        response: Option<&ResourceResponse>,
    ) -> Result<(), ScriptError> {
        // the worker of the page answers for what it hands over
        if !self.crossed || response.is_some_and(|it| it.worker_answer().is_some()) {
            return Ok(());
        }
        let Some(response) = response else {
            return Err(runtime_error(format!("nothing answers at {url}")));
        };
        if self.mode == "cors"
            && let Some(reason) = refusal(response.headers(), &self.origin, self.with_credentials())
        {
            return Err(self.blocked(url, &reason));
        }
        Ok(())
    }

    // what the page is told of how an answer came to it
    pub(super) fn tainting<'a>(&self, response: &'a ResourceResponse) -> &'a str {
        match (response.worker_answer(), self.mode) {
            (Some(answer), _) => &answer.kind,
            _ if !self.crossed => "basic",
            (None, "no-cors") => "opaque",
            _ => "cors",
        }
    }

    fn sends_on(&self, response: &ResourceResponse, manual: bool) -> bool {
        self.tainting(response) == "opaqueredirect"
            || manual && crate::navigation::is_http_redirect(response.status())
    }

    // whether the page learns nothing of an answer but that it came
    pub(super) fn hides(&self, response: &ResourceResponse, manual: bool) -> bool {
        self.tainting(response) == "opaque" || self.sends_on(response, manual)
    }

    pub(super) fn accepts_extension_redirect(&self) -> bool {
        self.mode != "same-origin"
    }

    pub(super) fn redirect(&mut self, from: &AppUrl, to: &AppUrl) {
        if from.origin() != to.origin() && from.origin() != self.page {
            self.origin = "null".to_string();
        }
    }

    pub(super) fn filter(&self, resolved: ResolvedRuntimeResponse, manual: bool) -> Filtered {
        let response = resolved.response;
        let redirect = self.sends_on(&response, manual);
        if self.hides(&response, manual) {
            let url = resolved.url.to_string();
            return Filtered {
                url: if redirect { url.clone() } else { String::new() },
                hidden: Some(HiddenResponse {
                    url,
                    status: response.status(),
                    mime_type: response.mime_type().to_string(),
                    headers: response.headers().clone(),
                    body: response.into_body(),
                }),
                status: 0,
                mime: String::new(),
                headers: BTreeMap::new(),
                body: Vec::new(),
                redirected: false,
                status_text: String::new(),
                kind: if redirect { "opaqueredirect" } else { "opaque" }.into(),
            };
        }
        if let Some(answer) = response.worker_answer().cloned() {
            return Filtered {
                url: resolved.url.to_string(),
                hidden: None,
                status: response.status(),
                mime: response.mime_type().to_string(),
                headers: response.headers().clone(),
                body: response.into_body(),
                redirected: answer.redirected,
                status_text: answer.status_text,
                kind: answer.kind,
            };
        }
        let exposed = header(response.headers(), "access-control-expose-headers");
        let mut headers = response.headers().clone();
        headers.retain(|name, _| {
            let name = name.to_ascii_lowercase();
            !matches!(name.as_str(), "set-cookie" | "set-cookie2")
                && (!self.crossed
                    || matches!(
                        name.as_str(),
                        "cache-control"
                            | "content-language"
                            | "content-length"
                            | "content-type"
                            | "expires"
                            | "last-modified"
                            | "pragma"
                    )
                    || lists(exposed, |item| {
                        (item == "*" && !self.with_credentials())
                            || item.eq_ignore_ascii_case(&name)
                    }))
        });
        Filtered {
            url: resolved.url.to_string(),
            hidden: None,
            status: response.status(),
            mime: response.mime_type().to_string(),
            headers,
            redirected: resolved.redirected,
            status_text: String::new(),
            kind: self.tainting(&response).into(),
            body: response.into_body(),
        }
    }
}

// only the fields readable by script may cross a process boundary
pub(super) struct Filtered {
    pub(super) url: String,
    // what the page may hand on but not look into
    pub(super) hidden: Option<HiddenResponse>,
    pub(super) status: u16,
    pub(super) mime: String,
    pub(super) headers: BTreeMap<String, String>,
    pub(super) body: Vec<u8>,
    pub(super) redirected: bool,
    pub(super) status_text: String,
    pub(super) kind: String,
}

impl Filtered {
    // what script gets of a response it may not look into
    pub(super) fn opaque(kind: String, hidden: HiddenResponse) -> Value {
        let filtered = Self {
            url: match kind.as_str() {
                "opaqueredirect" => hidden.url.clone(),
                _ => String::new(),
            },
            hidden: Some(hidden),
            status: 0,
            mime: String::new(),
            headers: BTreeMap::new(),
            body: Vec::new(),
            redirected: false,
            status_text: String::new(),
            kind,
        };
        filtered.value(false)
    }

    pub(super) fn value(self, head: bool) -> Value {
        let package = self.url.starts_with("chrome-extension://");
        let mut response = response_data(
            self.url,
            self.status,
            if package {
                "OK".into()
            } else {
                self.status_text
            },
            self.mime,
            headers_handle(self.headers, false),
            (!head || package).then_some(self.body),
            ResponseMetadata {
                redirected: self.redirected,
                response_type: self.kind,
            },
        );
        response.hidden = self.hidden.map(Rc::new);
        Value::Response(Rc::new(response))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Origins(Rc<RefCell<Vec<ResourceRequest>>>);

    impl ResourceProvider for Origins {
        fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            self.0.borrow_mut().push(request.clone());
            let mut headers = BTreeMap::from([
                ("Content-Type".to_string(), "text/plain".to_string()),
                ("X-Seen".to_string(), "1".to_string()),
                ("X-Kept".to_string(), "2".to_string()),
                ("Set-Cookie".to_string(), "a=b".to_string()),
            ]);
            let mut allow = |origin: &str| {
                headers.insert(
                    "Access-Control-Allow-Origin".to_string(),
                    origin.to_string(),
                );
            };
            let mut status = 200;
            match request.url().path() {
                "/open" => allow("*"),
                "/named" => allow("https://page.example"),
                "/login" => {
                    allow("https://page.example");
                    headers.insert(
                        "Access-Control-Allow-Credentials".to_string(),
                        "true".to_string(),
                    );
                }
                "/asks" => {
                    allow("*");
                    for (name, value) in [
                        ("Access-Control-Allow-Methods", "PUT"),
                        ("Access-Control-Allow-Headers", "x-a"),
                        ("Access-Control-Expose-Headers", "x-seen"),
                    ] {
                        headers.insert(name.to_string(), value.to_string());
                    }
                }
                "/away" => {
                    status = 302;
                    headers.insert(
                        "Location".to_string(),
                        "https://other.example/secret".to_string(),
                    );
                }
                "/moved.js" => {
                    status = 302;
                    headers.insert(
                        "Location".to_string(),
                        "https://other.example/w.js".to_string(),
                    );
                }
                "/hop" => {
                    status = 302;
                    allow("*");
                    headers.insert(
                        "Location".to_string(),
                        "https://third.example/open".to_string(),
                    );
                }
                _ => {}
            }
            ResourceResponse::new(status, "text/plain", headers, b"body".to_vec()).map(Some)
        }
    }

    fn page() -> (ScriptRuntime, Rc<RefCell<Vec<ResourceRequest>>>) {
        let sent = Rc::new(RefCell::new(Vec::new()));
        let mut runtime = ScriptRuntime::with_context(
            Rc::new(RefCell::new(Document::parse("<p>x</p>").expect("document"))),
            Some(ResourceBundle::default()),
            Some(Rc::new(Origins(sent.clone()))),
            Some(AppUrl::parse_web("https://page.example/").expect("page url")),
            None,
            None,
            None,
        );
        runtime.set_web_policy(crate::navigation::isolation::PagePolicy::default(), true);
        runtime
            .execute(
                r#"
                const show = (name, asked) => asked.then(
                    (r) => r.text().then((body) => console.log(
                        name, r.type, r.status, body, r.headers.get("x-seen"), r.headers.get("x-kept"), r.headers.get("set-cookie"))),
                    (e) => console.log(name, e.name, e.message));
                "#,
            )
            .expect("helpers");
        (runtime, sent)
    }

    fn shown(source: &str) -> (Vec<String>, Vec<ResourceRequest>) {
        let (mut runtime, sent) = page();
        runtime.execute(source).expect("script");
        for _ in 0..4 {
            runtime.advance_time(20).expect("time");
        }
        let mut lines: Vec<_> = runtime
            .logs()
            .iter()
            .filter(|line| !line.contains("CORS policy") && !line.contains("Fetch API"))
            .cloned()
            .collect();
        // a refusal settles a tick before a body does, so order says nothing
        lines.sort_unstable();
        let sent = sent.borrow().clone();
        (lines, sent)
    }

    #[test]
    fn a_page_reads_another_origin_only_with_its_leave() {
        let (lines, _) = shown(
            r#"
            const other = "https://other.example";
            show("own", fetch("/secret"));
            show("secret", fetch(other + "/secret"));
            show("open", fetch(other + "/open"));
            show("named", fetch(other + "/named"));
            show("wildlogin", fetch(other + "/open", { credentials: "include" }));
            show("halflogin", fetch(other + "/named", { credentials: "include" }));
            show("login", fetch(other + "/login", { credentials: "include" }));
            show("nocors", fetch(other + "/secret", { mode: "no-cors" }));
            show("same", fetch(other + "/open", { mode: "same-origin" }));
            show("away", fetch("/away"));
            "#,
        );
        assert_eq!(
            lines,
            [
                "away TypeError Failed to fetch",
                "halflogin TypeError Failed to fetch",
                "login cors 200 body null null null",
                "named cors 200 body null null null",
                "nocors opaque 0  null null null",
                "open cors 200 body null null null",
                "own basic 200 body 1 2 null",
                "same TypeError Failed to fetch",
                "secret TypeError Failed to fetch",
                "wildlogin TypeError Failed to fetch",
            ]
            .map(String::from)
        );
    }

    #[test]
    fn unusual_requests_ask_first_and_are_not_sent_when_refused() {
        let (lines, sent) = shown(
            r#"
            const other = "https://other.example";
            show("put", fetch(other + "/asks", { method: "PUT", headers: { "X-A": "1" } }));
            show("delete", fetch(other + "/asks", { method: "DELETE" }));
            show("header", fetch(other + "/asks", { headers: { "X-B": "1" } }));
            show("json", fetch(other + "/open", { method: "POST", body: "{}", headers: { "Content-Type": "application/json" } }));
            "#,
        );
        assert_eq!(
            lines,
            [
                "delete TypeError Failed to fetch",
                "header TypeError Failed to fetch",
                "json TypeError Failed to fetch",
                "put cors 200 body 1 null null",
            ]
            .map(String::from)
        );
        assert_eq!(
            sent.iter().map(|r| r.method()).collect::<Vec<_>>(),
            ["OPTIONS", "PUT", "OPTIONS", "OPTIONS", "OPTIONS"]
        );
        assert!(!sent[0].sends_credentials());
        assert_eq!(
            sent[0]
                .headers()
                .get("access-control-request-headers")
                .map(String::as_str),
            Some("x-a")
        );
    }

    #[test]
    fn each_hop_says_whose_request_it_is_and_whether_it_carries_logins() {
        let (_, sent) = shown(
            r#"
            const other = "https://other.example";
            fetch("/a", { headers: { Origin: "https://forged.example", Cookie: "x=y" } });
            fetch("/b", { credentials: "omit" });
            fetch(other + "/open");
            fetch(other + "/login", { credentials: "include" });
            fetch(other + "/hop").catch(() => {});
            const xhr = new XMLHttpRequest();
            xhr.withCredentials = true;
            xhr.open("GET", other + "/login");
            xhr.send();
            "#,
        );
        let seen: Vec<_> = sent
            .iter()
            .map(|request| {
                assert!(!request.headers().contains_key("cookie"));
                (
                    request.url().to_string(),
                    request.headers().get("origin").cloned().unwrap_or_default(),
                    request.sends_credentials(),
                )
            })
            .collect();
        let page = "https://page.example";
        let expected = [
            ("https://page.example/a", "", true),
            ("https://page.example/b", "", false),
            ("https://other.example/open", page, false),
            ("https://other.example/login", page, true),
            ("https://other.example/hop", page, false),
            ("https://third.example/open", "null", false),
            ("https://other.example/login", page, true),
        ]
        .map(|(url, origin, credentials)| (url.to_string(), origin.to_string(), credentials));
        assert_eq!(seen, expected);
    }

    #[test]
    fn integrity_and_foreign_workers_and_modules_are_refused() {
        let (lines, _) = shown(
            r#"
            const digest = "sha256-Iw2DWNyOiJC0xY3utikS7i8gNXrpKlzIYbmOaP4xrLU=";
            show("whole", fetch("/x", { integrity: digest }));
            show("changed", fetch("/x", { integrity: digest.replace("Iw2", "Iw3") }));
            try { new Worker("https://other.example/w.js"); console.log("worker ran"); }
            catch (e) { console.log("worker", e.message.includes("cannot be accessed")); }
            const blob = URL.createObjectURL(new Blob(["b"], { type: "text/plain" }));
            const gone = URL.createObjectURL(new Blob(["g"]));
            URL.revokeObjectURL(gone);
            show("gone", fetch(gone));
            show("posted", fetch(blob, { method: "POST", body: "p" }));
            show("blob", fetch(blob));
            show("data", fetch(new Request("data:text/plain;charset=x,d#f")));
            fetch("data:;charset=x;base64,ZA==").then((r) => console.log("type", r.headers.get("content-type"), r.url));
            console.log("made at " + new URL(blob).origin);
            fetch("data:Text/HTML,h").then((r) => r.blob()).then((b) => console.log("kind", b.type));
            import("https://other.example/data.json", { with: { type: "json" } })
                .then(() => console.log("module ran"), () => console.log("module refused"));
            "#,
        );
        let lines: Vec<_> = lines
            .iter()
            .map(String::as_str)
            .filter(|line| !line.contains("integrity"))
            .collect();
        assert_eq!(
            lines,
            [
                "blob basic 200 b null null null",
                "changed TypeError Failed to fetch",
                "data basic 200 d null null null",
                "gone TypeError Failed to fetch",
                "kind text/html",
                "made at https://page.example",
                "module refused",
                "posted TypeError Failed to fetch",
                "type text/plain;charset=x data:;charset=x;base64,ZA==",
                "whole basic 200 body 1 2 null",
                "worker true",
            ]
        );
    }

    #[test]
    fn a_worker_script_moved_to_another_origin_never_runs() {
        let (mut runtime, sent) = page();
        runtime
            .execute(r#"new Worker("/moved.js").onerror = (e) => console.log("moved", e.type);"#)
            .expect("script");
        for _ in 0..5000 {
            if runtime.pump().expect("pump") > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            runtime.logs().last().map(String::as_str),
            Some("moved error")
        );
        assert!(
            sent.borrow()
                .iter()
                .all(|request| request.url().origin() == "https://page.example")
        );
    }

    #[test]
    fn a_request_reports_its_policy_and_refuses_what_no_page_may_ask() {
        let (lines, _) = shown(
            r#"
            const show2 = (r) => console.log(r.method, r.mode, r.credentials, r.referrer, r.redirect, r.cache, r.keepalive, r.duplex);
            show2(new Request("/a"));
            show2(new Request(new Request("/a", { mode: "no-cors", credentials: "omit", cache: "reload" })));
            show2(new Request("/a", { method: "patch", referrer: "/r", keepalive: 1 }));
            for (const init of [{ mode: "navigate" }, { mode: "bad" }, { method: "TRACE" },
                { method: "PUT", mode: "no-cors" }, { cache: "only-if-cached" }, { body: "x" }]) {
                try { new Request("/a", init); console.log("made"); } catch (e) { console.log(e.message.slice(30)); }
            }
            for (const mode of ["cors", "no-cors"]) {
                const { url, headers } = new Request("about:blank", { mode, headers: { cookie: "a", accept: "b" } });
                headers.append("sec-x", "1");
                headers.set("x-http-method", "GET, track");
                headers.append("x-own", "1");
                headers.append("accept", "c".repeat(127));
                console.log(url, mode, [...headers.keys()].join(), headers.get("accept").length);
            }
            fetch("about:blank").catch((e) => console.log(e.name));
            "#,
        );
        assert_eq!(
            lines,
            [
                " 'PUT' is unsupported in no-cors mode.",
                " 'TRACE' HTTP method is unsupported.",
                " 'only-if-cached' can be set only with 'same-origin' mode",
                " Cannot construct a Request with a RequestInit whose mode member is set as 'navigate'.",
                " Failed to read the 'mode' property from 'RequestInit': The provided value 'bad' is not a valid enum value of type RequestMode.",
                " Request with GET/HEAD method cannot have body.",
                "GET cors same-origin about:client follow default false half",
                "GET no-cors omit about:client follow reload false half",
                "TypeError",
                "about:blank cors accept,x-own 130",
                "about:blank no-cors accept 1",
                "patch cors same-origin https://page.example/r follow default true half",
            ]
            .map(String::from)
        );
    }
}
