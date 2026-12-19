use crate::csp::{Directive, Initiator, Policies};
use crate::css::{ColorScheme, Shared, StyleState, Stylesheet};
use crate::dom::{AccessibilityNode, Document, NodeId, ScriptSource, StylesheetSource};
use crate::font::FontSet;
use crate::image::{Image, Natural};
use crate::layout::{
    ImageLayer, LayoutDocument, RangeDrag, Size, ThumbDrag, layout_with_state as build_layout,
};
use crate::paint::Canvas;
use crate::script::{
    HostRuntimeInfo, KeyModifiers, LayoutInputs, ModuleSourceLoader, NavigationRequest,
    ScriptRuntime, StorageData, StorageHandle, ViewportMetrics, runtime_error,
};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

mod inspector;
mod menu;

#[derive(Clone, Debug)]
pub(crate) struct TouchEventPoint {
    pub(crate) identifier: i64,
    pub(crate) target: NodeId,
    pub(crate) client_x: f32,
    pub(crate) client_y: f32,
    pub(crate) radius_x: f32,
    pub(crate) radius_y: f32,
    pub(crate) rotation_angle: f32,
    pub(crate) force: f32,
}

// the milliseconds between frames while something animates, until a window says how often
// its display refreshes
pub(crate) const FRAME_INTERVAL: u64 = 16;

// whole milliseconds between frames for a display that refreshes so many times in a thousand
// seconds, never longer than the display's own interval so no refresh goes without a frame
pub(crate) fn frame_interval(millihertz: u32) -> u64 {
    (1_000_000 / u64::from(millihertz.max(1))).clamp(4, FRAME_INTERVAL)
}

pub const APP_ORIGIN: &str = "https://app.ceri.invalid";

// files the app grants pages, served as subresources only: no document ever loads from it
pub const FILES_ORIGIN: &str = "https://files.ceri.invalid";
// what a page opened from disk has for an origin
const LOCAL_ORIGIN: &str = "file://";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppUrl {
    files: bool,
    custom_origin: Option<String>,
    path: String,
    query: String,
    fragment: String,
}

impl AppUrl {
    pub fn parse(input: &str) -> Result<Self, NavigationError> {
        let scheme_end = input
            .find("://")
            .ok_or_else(|| NavigationError::InvalidUrl(input.to_string()))?;
        if !input[..scheme_end].eq_ignore_ascii_case("https") {
            return Err(NavigationError::InsecureScheme);
        }

        let remainder = &input[scheme_end + 3..];
        let authority_end = remainder.find(['/', '?', '#']).unwrap_or(remainder.len());
        let authority = &remainder[..authority_end];
        if authority.contains('@') {
            return Err(NavigationError::Credentials);
        }
        if authority.contains(':') {
            return Err(NavigationError::Port);
        }
        let files = if authority.eq_ignore_ascii_case(host_of(APP_ORIGIN)) {
            false
        } else if authority.eq_ignore_ascii_case(host_of(FILES_ORIGIN)) {
            true
        } else {
            return Err(NavigationError::WrongOrigin);
        };

        let target = &remainder[authority_end..];
        let (target, fragment) = target
            .split_once('#')
            .map_or((target, ""), |(target, fragment)| (target, fragment));
        let (raw_path, query) = target
            .split_once('?')
            .map_or((target, ""), |(path, query)| (path, query));
        let raw_path = if raw_path.is_empty() { "/" } else { raw_path };

        Ok(Self {
            files,
            custom_origin: None,
            path: decode_path(raw_path, files)?,
            query: query.to_string(),
            fragment: fragment.to_string(),
        })
    }

    pub fn parse_web(input: &str) -> Result<Self, NavigationError> {
        let trimmed = input.trim();
        let parsed = crate::weburl::Url::parse(trimmed, None)
            .ok_or_else(|| NavigationError::InvalidUrl(input.to_string()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(NavigationError::InsecureScheme);
        }
        if parsed.hostname().is_empty() {
            return Err(NavigationError::InvalidUrl(input.to_string()));
        }
        let origin = parsed.origin();
        // a server tells %2B from +, so a web address keeps its path as it was written
        let path = match parsed.pathname() {
            path if path.is_empty() => "/".to_string(),
            path => path,
        };
        let query = parsed.query().unwrap_or_default().to_string();
        let fragment = parsed
            .hash()
            .strip_prefix('#')
            .unwrap_or_default()
            .to_string();
        Ok(Self {
            files: false,
            custom_origin: Some(origin),
            path,
            query,
            fragment,
        })
    }

    // a file on this machine, which only a browser that opens local files navigates to and
    // only a page opened from one refers to: no http page can name one
    fn parse_local(input: &str) -> Result<Self, NavigationError> {
        let invalid = || NavigationError::InvalidUrl(input.to_string());
        let parsed = crate::weburl::Url::parse(input.trim(), None).ok_or_else(invalid)?;
        if parsed.scheme() != "file" {
            return Err(NavigationError::InsecureScheme);
        }
        if !matches!(parsed.hostname(), "" | "localhost") {
            return Err(NavigationError::WrongOrigin);
        }
        let path = String::from_utf8_lossy(&crate::weburl::percent_decode(&parsed.pathname()))
            .into_owned();
        // a path naming another machine would have this one sign in to it
        if !path.starts_with('/') || path.starts_with("//") || path.contains(['\\', '\0']) {
            return Err(invalid());
        }
        Ok(Self {
            files: false,
            custom_origin: Some(LOCAL_ORIGIN.to_string()),
            path,
            query: parsed.query().unwrap_or_default().to_string(),
            fragment: parsed
                .hash()
                .strip_prefix('#')
                .unwrap_or_default()
                .to_string(),
        })
    }

    // an http or https address, whose path is held still escaped
    fn is_web(&self) -> bool {
        self.custom_origin.is_some() && !self.is_local()
    }

    pub fn is_local(&self) -> bool {
        self.custom_origin.as_deref() == Some(LOCAL_ORIGIN)
    }

    // where the file a local url names is on disk
    fn local_path(&self) -> Option<PathBuf> {
        if !self.is_local() {
            return None;
        }
        #[cfg(windows)]
        {
            let bytes = self.path.as_bytes();
            let drive = bytes.len() >= 4
                && bytes[1].is_ascii_alphabetic()
                && bytes[2] == b':'
                && bytes[3] == b'/';
            drive.then(|| PathBuf::from(self.path[1..].replace('/', "\\")))
        }
        #[cfg(not(windows))]
        {
            Some(PathBuf::from(&self.path))
        }
    }

    pub fn origin(&self) -> &str {
        match &self.custom_origin {
            Some(origin) => origin.as_str(),
            None => match self.files {
                true => FILES_ORIGIN,
                false => APP_ORIGIN,
            },
        }
    }

    pub fn scheme(&self) -> &str {
        match &self.custom_origin {
            Some(origin) => origin.split("://").next().unwrap_or("https"),
            None => "https",
        }
    }

    pub fn host(&self) -> &str {
        self.origin()
            .split_once("://")
            .map_or(self.origin(), |(_, host)| host)
    }

    pub(crate) fn is_custom_origin(&self) -> bool {
        self.custom_origin.is_some()
    }

    pub fn is_files(&self) -> bool {
        self.files
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn fragment(&self) -> &str {
        &self.fragment
    }

    pub fn with_query_fragment(
        &self,
        query: impl Into<String>,
        fragment: impl Into<String>,
    ) -> Self {
        Self {
            files: self.files,
            custom_origin: self.custom_origin.clone(),
            path: self.path.clone(),
            query: query.into(),
            fragment: fragment.into(),
        }
    }

    pub fn with_path(&self, path: &str) -> Result<Self, NavigationError> {
        let path = if path.is_empty() { "/" } else { path };
        if self.is_local() {
            Self::parse_local(&format!("{LOCAL_ORIGIN}{path}"))
        } else if self.custom_origin.is_some() {
            Self::parse_web(&format!("{}{path}", self.origin()))
        } else {
            Self::parse(&format!("{}{path}", self.origin()))
        }
    }

    pub fn resolve(&self, reference: &str) -> Result<Self, NavigationError> {
        if self.custom_origin.is_some() {
            let trimmed = reference.trim();
            let local = self.is_local();
            if trimmed.starts_with("//") && !local {
                let candidate = format!("{}:{trimmed}", self.scheme());
                return Self::parse_web(&candidate);
            }
            if has_http_scheme_prefix(trimmed) {
                return Self::parse_web(trimmed);
            }
            let base_str = self.to_string();
            let base_web = crate::weburl::Url::parse(&base_str, None)
                .ok_or(NavigationError::InvalidUrl(base_str))?;
            let resolved = crate::weburl::Url::parse(trimmed, Some(&base_web))
                .ok_or_else(|| NavigationError::InvalidUrl(reference.to_string()))?;
            if local && resolved.scheme() == "file" {
                return Self::parse_local(&resolved.to_string());
            }
            return Self::parse_web(&resolved.to_string());
        }
        if reference.contains("://") {
            return Self::parse(reference);
        }
        let (target, fragment) = reference
            .split_once('#')
            .map_or((reference, ""), |(target, fragment)| (target, fragment));
        let (raw_path, query, query_present) = target
            .split_once('?')
            .map_or((target, "", false), |(path, query)| (path, query, true));
        // the reference is still escaped, so the base joins it escaped too
        let base = encode_path(&self.path, self.files);
        let path = if raw_path.is_empty() {
            base.to_string()
        } else if raw_path.starts_with('/') {
            raw_path.to_string()
        } else {
            let directory = if base.ends_with('/') {
                &*base
            } else {
                base.rsplit_once('/').map_or("/", |(directory, _)| {
                    if directory.is_empty() { "/" } else { directory }
                })
            };
            if directory == "/" {
                format!("/{raw_path}")
            } else {
                format!("{directory}/{raw_path}")
            }
        };
        Ok(Self {
            files: self.files,
            custom_origin: None,
            path: resolve_reference_path(&path, self.files)?,
            query: if query_present {
                query.to_string()
            } else if raw_path.is_empty() {
                self.query.clone()
            } else {
                String::new()
            },
            fragment: fragment.to_string(),
        })
    }
}

fn has_http_scheme_prefix(input: &str) -> bool {
    let lower_matches = |prefix: &str| {
        input
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    };
    lower_matches("http://") || lower_matches("https://")
}

impl fmt::Display for AppUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = match self.is_web() {
            true => self.path.as_str().into(),
            false => encode_path(&self.path, self.files),
        };
        write!(formatter, "{}{path}", self.origin())?;
        if !self.query.is_empty() {
            write!(formatter, "?{}", self.query)?;
        }
        if !self.fragment.is_empty() {
            write!(formatter, "#{}", self.fragment)?;
        }
        Ok(())
    }
}

// the characters a decoded path may hold that would end it or start an escape in a URL
fn encode_path(path: &str, files: bool) -> std::borrow::Cow<'_, str> {
    let colon = files && path.contains(':');
    match colon || path.contains(['%', '?', '#']) {
        true => {
            let path = path
                .replace('%', "%25")
                .replace('?', "%3F")
                .replace('#', "%23");
            match colon {
                true => path.replace(':', "%3A").into(),
                false => path.into(),
            }
        }
        false => path.into(),
    }
}

fn host_of(origin: &'static str) -> &'static str {
    origin.trim_start_matches("https://")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resource {
    mime_type: String,
    body: Vec<u8>,
}

impl Resource {
    pub fn new(mime_type: impl Into<String>, body: impl Into<Vec<u8>>) -> Self {
        Self {
            mime_type: mime_type.into(),
            body: body.into(),
        }
    }

    pub fn mime_type(&self) -> &str {
        &self.mime_type
    }

    pub fn body(&self) -> &[u8] {
        &self.body
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceResponse {
    status: u16,
    mime_type: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl ResourceResponse {
    pub fn new(
        status: u16,
        mime_type: impl Into<String>,
        headers: BTreeMap<String, String>,
        body: impl Into<Vec<u8>>,
    ) -> Result<Self, NavigationError> {
        if !(100..=599).contains(&status) {
            return Err(NavigationError::InvalidResponseStatus(status));
        }
        let mime_type = mime_type.into().trim().to_string();
        if mime_type.is_empty() {
            return Err(NavigationError::InvalidResponseMimeType);
        }
        Ok(Self {
            status,
            mime_type,
            headers: normalize_headers(headers)?,
            body: body.into(),
        })
    }

    pub(crate) fn from_resource(resource: Resource) -> Self {
        Self {
            status: 200,
            mime_type: resource.mime_type,
            headers: BTreeMap::new(),
            body: resource.body,
        }
    }

    pub fn status(&self) -> u16 {
        self.status
    }

    pub fn mime_type(&self) -> &str {
        &self.mime_type
    }

    pub fn headers(&self) -> &BTreeMap<String, String> {
        &self.headers
    }

    pub fn body(&self) -> &[u8] {
        &self.body
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResourceCacheMode {
    Default,
    NoStore,
    Reload,
    NoCache,
    ForceCache,
    OnlyIfCached,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceRequest {
    url: AppUrl,
    method: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
    cache_mode: ResourceCacheMode,
    top_level: bool,
}

impl ResourceRequest {
    pub fn new(
        url: AppUrl,
        method: impl Into<String>,
        headers: BTreeMap<String, String>,
        body: impl Into<Vec<u8>>,
    ) -> Result<Self, NavigationError> {
        let method = method.into().trim().to_ascii_uppercase();
        if method.is_empty() || !method.bytes().all(is_http_token_byte) {
            return Err(NavigationError::InvalidRequestMethod(method));
        }
        let normalized_headers = normalize_headers(headers)?;
        let body = body.into();
        if matches!(method.as_str(), "GET" | "HEAD") && !body.is_empty() {
            return Err(NavigationError::RequestBodyNotAllowed(method));
        }
        Ok(Self {
            url,
            method,
            headers: normalized_headers,
            body,
            cache_mode: ResourceCacheMode::Default,
            top_level: false,
        })
    }

    pub fn get(url: AppUrl) -> Self {
        Self {
            url,
            method: "GET".to_string(),
            headers: BTreeMap::new(),
            body: Vec::new(),
            cache_mode: ResourceCacheMode::Default,
            top_level: false,
        }
    }

    pub fn with_cache_mode(mut self, cache_mode: ResourceCacheMode) -> Self {
        self.cache_mode = cache_mode;
        self
    }

    pub fn with_top_level(mut self, top_level: bool) -> Self {
        self.top_level = top_level;
        self
    }

    pub fn is_top_level(&self) -> bool {
        self.top_level
    }

    pub fn url(&self) -> &AppUrl {
        &self.url
    }

    pub fn method(&self) -> &str {
        &self.method
    }

    pub fn headers(&self) -> &BTreeMap<String, String> {
        &self.headers
    }

    pub fn body(&self) -> &[u8] {
        &self.body
    }

    pub fn cache_mode(&self) -> &ResourceCacheMode {
        &self.cache_mode
    }
}

// a fetch outside the app origin, which the host allows or refuses on its own policy
#[derive(Clone, Debug, PartialEq, Eq)]
// what an outside request started with spawn_external reports, in this order: the head,
// any number of chunks of the body, then done, or a failure at any point
pub enum ExternalEvent {
    Head {
        status: u16,
        mime_type: String,
        headers: BTreeMap<String, String>,
    },
    Chunk(Vec<u8>),
    Done,
    Failed(String),
}

pub type ExternalReport = Box<dyn Fn(ExternalEvent) + Send>;

#[derive(Clone)]
pub struct ExternalRequest {
    url: String,
    method: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl ExternalRequest {
    pub fn new(
        url: impl Into<String>,
        method: impl Into<String>,
        headers: BTreeMap<String, String>,
        body: impl Into<Vec<u8>>,
    ) -> Result<Self, NavigationError> {
        let url = external_url(&url.into())?;
        let method = method.into().trim().to_ascii_uppercase();
        if method.is_empty() || !method.bytes().all(is_http_token_byte) {
            return Err(NavigationError::InvalidRequestMethod(method));
        }
        let body = body.into();
        if matches!(method.as_str(), "GET" | "HEAD") && !body.is_empty() {
            return Err(NavigationError::RequestBodyNotAllowed(method));
        }
        Ok(Self {
            url,
            method,
            headers: normalize_headers(headers)?,
            body,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn origin(&self) -> &str {
        let after_scheme = &self.url["https://".len()..];
        let authority = after_scheme
            .split_once('/')
            .map_or(after_scheme, |(authority, _)| authority);
        &self.url[..("https://".len() + authority.len())]
    }

    pub fn method(&self) -> &str {
        &self.method
    }

    pub fn headers(&self) -> &BTreeMap<String, String> {
        &self.headers
    }

    pub fn body(&self) -> &[u8] {
        &self.body
    }
}

// only absolute https targets without credentials or fragments can leave the app origin
// an absolute URL whose origin is not the app's own, a mailto: or tel: link included
fn outside_app(reference: &str) -> bool {
    crate::weburl::Url::parse(reference.trim(), None)
        .is_some_and(|url| ![APP_ORIGIN, FILES_ORIGIN].contains(&url.origin().as_str()))
}

pub fn external_url(reference: &str) -> Result<String, NavigationError> {
    let reference = reference.trim();
    let Some(rest) = reference.strip_prefix("https://") else {
        if reference.starts_with("http://") {
            return Err(NavigationError::InsecureScheme);
        }
        return Err(NavigationError::InvalidUrl(reference.to_string()));
    };
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    if authority.is_empty()
        || authority.contains('@')
        || reference.contains('#')
        || reference.contains('\0')
        || reference.chars().any(char::is_whitespace)
    {
        return Err(NavigationError::InvalidUrl(reference.to_string()));
    }
    if authority.eq_ignore_ascii_case(host_of(APP_ORIGIN))
        || authority.eq_ignore_ascii_case(host_of(FILES_ORIGIN))
    {
        return Err(NavigationError::WrongOrigin);
    }
    Ok(reference.to_string())
}

pub trait ResourceProvider {
    fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError>;

    // the default refuses, so an embedder opts into outside network access explicitly
    fn provide_external(
        &self,
        _request: &ExternalRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        Ok(None)
    }

    // starts an outside request off the page's thread, reporting the answer as it arrives;
    // false leaves the request to provide_external, answered in place
    fn spawn_external(&self, _request: &ExternalRequest, _report: ExternalReport) -> bool {
        false
    }

    fn provide_request(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<Resource>, NavigationError> {
        self.provide(request.url())
    }

    fn provide_response(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        self.provide_request(request)
            .map(|resource| resource.map(ResourceResponse::from_resource))
    }

    // what an audio or video URL names as a decoder reads it, a file in place or bytes the app
    // already holds; none fetches it
    fn media(&self, _url: &AppUrl) -> Option<crate::MediaSource> {
        None
    }

    // how a WebSocket to a ws or wss URL reaches its server; the connector runs off the page's
    // thread, and the default refuses, so a page has no sockets the embedder did not give it
    fn connect_socket(&self, _url: &str) -> Option<SocketConnector> {
        None
    }
}

// answers file urls from disk and leaves every other request to the embedder's provider
struct LocalFiles {
    inner: Option<Rc<dyn ResourceProvider>>,
}

fn read_local(url: &AppUrl) -> Result<Resource, NavigationError> {
    let missing = || NavigationError::ResourceNotFound(url.path().to_string());
    let path = url.local_path().ok_or_else(missing)?;
    if !fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
        return Err(missing());
    }
    let body = fs::read(&path).map_err(|_| missing())?;
    Ok(Resource::new(mime_type_for(&path), body))
}

impl ResourceProvider for LocalFiles {
    fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
        if url.is_local() {
            return read_local(url).map(Some);
        }
        self.inner
            .as_ref()
            .map_or(Ok(None), |inner| inner.provide(url))
    }

    fn provide_external(
        &self,
        request: &ExternalRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        self.inner
            .as_ref()
            .map_or(Ok(None), |inner| inner.provide_external(request))
    }

    fn spawn_external(&self, request: &ExternalRequest, report: ExternalReport) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.spawn_external(request, report))
    }

    fn provide_request(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<Resource>, NavigationError> {
        if request.url().is_local() {
            return match request.method() {
                "GET" => read_local(request.url()).map(Some),
                _ => Ok(None),
            };
        }
        self.inner
            .as_ref()
            .map_or(Ok(None), |inner| inner.provide_request(request))
    }

    fn provide_response(
        &self,
        request: &ResourceRequest,
    ) -> Result<Option<ResourceResponse>, NavigationError> {
        if request.url().is_local() {
            return self
                .provide_request(request)
                .map(|resource| resource.map(ResourceResponse::from_resource));
        }
        self.inner
            .as_ref()
            .map_or(Ok(None), |inner| inner.provide_response(request))
    }

    fn media(&self, url: &AppUrl) -> Option<crate::MediaSource> {
        if url.is_local() {
            return url
                .local_path()
                .filter(|path| path.is_file())
                .map(crate::MediaSource::File);
        }
        self.inner.as_ref()?.media(url)
    }

    fn connect_socket(&self, url: &str) -> Option<SocketConnector> {
        self.inner.as_ref()?.connect_socket(url)
    }
}

// a connected stream a WebSocket handshake runs over, and the Host header it names
pub struct SocketStream {
    pub(crate) stream: std::net::TcpStream,
    pub(crate) host: String,
}

impl SocketStream {
    pub fn new(stream: std::net::TcpStream, host: impl Into<String>) -> Self {
        Self {
            stream,
            host: host.into(),
        }
    }
}

pub type SocketConnector = Box<dyn FnOnce() -> io::Result<SocketStream> + Send>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilePickerRequest {
    name: String,
    multiple: bool,
    accept: Option<String>,
}

impl FilePickerRequest {
    pub fn new(name: impl Into<String>, multiple: bool, accept: Option<String>) -> Self {
        Self {
            name: name.into(),
            multiple,
            accept,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn multiple(&self) -> bool {
        self.multiple
    }

    pub fn accept(&self) -> Option<&str> {
        self.accept.as_deref()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSelection {
    name: String,
    mime_type: String,
    bytes: Vec<u8>,
    last_modified: i64,
}

impl FileSelection {
    pub fn new(
        name: impl Into<String>,
        mime_type: impl Into<String>,
        bytes: impl Into<Vec<u8>>,
        last_modified: i64,
    ) -> Result<Self, NavigationError> {
        let name = name.into();
        if name.is_empty()
            || matches!(name.as_str(), "." | "..")
            || name
                .chars()
                .any(|character| character.is_control() || matches!(character, '/' | '\\'))
        {
            return Err(NavigationError::InvalidFileName(name));
        }
        if last_modified < 0 {
            return Err(NavigationError::InvalidFileMetadata);
        }
        let mime_type = mime_type.into();
        if !mime_type.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
            return Err(NavigationError::InvalidFileMimeType);
        }
        Ok(Self {
            name,
            mime_type: mime_type.to_ascii_lowercase(),
            bytes: bytes.into(),
            last_modified,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn mime_type(&self) -> &str {
        &self.mime_type
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn last_modified(&self) -> i64 {
        self.last_modified
    }
}

pub trait FilePicker {
    fn pick_files(
        &self,
        request: &FilePickerRequest,
    ) -> Result<Option<Vec<FileSelection>>, NavigationError>;
}

pub trait ClipboardProvider {
    fn read_text(&self) -> Result<String, NavigationError>;

    fn write_text(&self, text: &str) -> Result<(), NavigationError>;

    // a picture on the clipboard as its type and encoded bytes, where the host can read one
    fn read_image(&self) -> Result<Option<(String, Vec<u8>)>, NavigationError> {
        Ok(None)
    }

    // puts an encoded picture on the clipboard in place of what was there
    fn write_image(&self, _mime_type: &str, _bytes: &[u8]) -> Result<(), NavigationError> {
        Err(NavigationError::Clipboard(
            "this clipboard takes text only".to_string(),
        ))
    }
}

// where a page's links and window.open go when they leave the app origin: the host decides what
// it opens, typically web, mail and phone links in the system's own handler; without one such a
// navigation fails, as it always did
pub trait LinkOpener {
    fn open(&self, url: &str);
}

// the modal alert, confirm and prompt a page asks for, titled with the page's title; without
// one a page goes on as headless Chrome does, with no answer from anyone
pub trait ScriptDialogs {
    fn alert(&self, title: &str, message: &str);

    fn confirm(&self, title: &str, message: &str) -> bool;

    // the text entered, none when the prompt is dismissed
    fn prompt(&self, title: &str, message: &str, default: &str) -> Option<String>;
}

#[derive(Clone, Debug, Default)]
pub struct ResourceBundle {
    // shared, as the bundle is every asset of the app and is handed to whatever loads one
    resources: Arc<BTreeMap<String, Resource>>,
}

impl ResourceBundle {
    pub fn from_directory(root: impl AsRef<Path>) -> io::Result<Self> {
        let root = fs::canonicalize(root)?;
        if !fs::metadata(&root)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "resource root is not a directory",
            ));
        }
        let mut resources = Self::default();
        let mut visited = BTreeSet::new();
        let mut budget = BundleBudget::default();
        collect_directory(&root, &root, &mut resources, &mut visited, &mut budget)?;
        Ok(resources)
    }

    pub fn insert(
        &mut self,
        path: &str,
        mime_type: &str,
        body: impl Into<Vec<u8>>,
    ) -> Result<(), NavigationError> {
        if mime_type.trim().is_empty() {
            return Err(NavigationError::InvalidResourcePath(
                "resource MIME type is empty".to_string(),
            ));
        }
        let path = normalize_resource_path(path)?;
        Arc::make_mut(&mut self.resources).insert(path, Resource::new(mime_type.trim(), body));
        Ok(())
    }

    pub fn resource(&self, path: &str) -> Option<&Resource> {
        let path = normalize_resource_path(path).ok()?;
        self.resources.get(&path)
    }

    // the bundle holds the app's own files; granted files come from the provider
    pub fn resource_at(&self, url: &AppUrl) -> Option<&Resource> {
        if url.is_files() || url.is_custom_origin() {
            None
        } else {
            self.resource(url.path())
        }
    }

    fn load(&self, url: &AppUrl) -> Result<Resource, NavigationError> {
        if url.is_files() {
            return Err(NavigationError::WrongOrigin);
        }
        if url.is_custom_origin() {
            return Err(NavigationError::ResourceNotFound(url.path().to_string()));
        }
        if let Some(resource) = self.resources.get(url.path()) {
            return Ok(resource.clone());
        }
        if is_extensionless_path(url.path())
            && let Some(resource) = self.resources.get("/index.html")
        {
            return Ok(resource.clone());
        }
        Err(NavigationError::ResourceNotFound(url.path().to_string()))
    }

    fn load_subresource(&self, url: &AppUrl) -> Result<Resource, NavigationError> {
        self.resource_at(url)
            .cloned()
            .ok_or_else(|| NavigationError::ResourceNotFound(url.path().to_string()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationStatus {
    Loaded,
    ErrorPage { status: u16 },
}

impl NavigationStatus {
    pub fn is_error(self) -> bool {
        matches!(self, Self::ErrorPage { .. })
    }

    pub fn status_code(self) -> u16 {
        match self {
            Self::Loaded => 200,
            Self::ErrorPage { status } => status,
        }
    }
}

impl fmt::Display for NavigationStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Loaded => formatter.write_str("loaded"),
            Self::ErrorPage { status } => write!(formatter, "app recovery page ({status})"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavigationFailure {
    pub url: AppUrl,
    pub status: u16,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NavigationError {
    InvalidUrl(String),
    InsecureScheme,
    WrongOrigin,
    Credentials,
    Port,
    InvalidPercentEncoding,
    EncodedSeparator,
    Backslash,
    NulByte,
    Colon,
    UnsafeCharacter,
    UnsafeWindowsName,
    InvalidFileName(String),
    InvalidFileMimeType,
    InvalidFileMetadata,
    DotSegment,
    EmptySegment,
    InvalidResourcePath(String),
    InvalidRequestMethod(String),
    InvalidRequestHeader(String),
    RequestBodyNotAllowed(String),
    InvalidResponseStatus(u16),
    InvalidResponseMimeType,
    HttpStatus { path: String, status: u16 },
    ResourceNotFound(String),
    ResourceProvider(String),
    FilePicker(String),
    Clipboard(String),
    Storage(String),
    UnsupportedMimeType { path: String, mime_type: String },
    InvalidUtf8(String),
    Script(String),
    Stylesheet(String),
    NoPage,
    NavigationLoop,
}

impl fmt::Display for NavigationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(input) => write!(formatter, "invalid app URL: {input}"),
            Self::InsecureScheme => formatter.write_str("only the HTTPS app origin is supported"),
            Self::WrongOrigin => formatter.write_str("URL is outside the app origin"),
            Self::Credentials => formatter.write_str("URL credentials are not allowed"),
            Self::Port => formatter.write_str("URL ports are not allowed"),
            Self::InvalidPercentEncoding => formatter.write_str("URL has invalid percent encoding"),
            Self::EncodedSeparator => {
                formatter.write_str("encoded path separators are not allowed")
            }
            Self::Backslash => formatter.write_str("backslashes are not allowed in app paths"),
            Self::NulByte => formatter.write_str("NUL bytes are not allowed in app paths"),
            Self::Colon => formatter.write_str("a files path must escape its colons"),
            Self::UnsafeCharacter => {
                formatter.write_str("unsafe characters are not allowed in app paths")
            }
            Self::UnsafeWindowsName => {
                formatter.write_str("unsafe Windows path names are not allowed")
            }
            Self::InvalidFileName(name) => {
                write!(formatter, "invalid selected file name: {name}")
            }
            Self::InvalidFileMimeType => {
                formatter.write_str("selected file MIME type contains invalid bytes")
            }
            Self::InvalidFileMetadata => formatter.write_str("selected file metadata is invalid"),
            Self::DotSegment => formatter.write_str("dot segments are not allowed in app paths"),
            Self::EmptySegment => formatter.write_str("empty path segments are not allowed"),
            Self::InvalidResourcePath(path) => write!(formatter, "invalid resource path: {path}"),
            Self::InvalidRequestMethod(method) => {
                write!(formatter, "invalid resource request method: {method}")
            }
            Self::InvalidRequestHeader(header) => {
                write!(formatter, "invalid resource request header: {header}")
            }
            Self::RequestBodyNotAllowed(method) => {
                write!(
                    formatter,
                    "resource request body is not allowed for {method}"
                )
            }
            Self::InvalidResponseStatus(status) => {
                write!(formatter, "invalid resource response status: {status}")
            }
            Self::InvalidResponseMimeType => {
                formatter.write_str("resource response MIME type is empty")
            }
            Self::HttpStatus { path, status } => {
                write!(formatter, "resource request returned HTTP {status}: {path}")
            }
            Self::ResourceNotFound(path) => write!(formatter, "resource not found: {path}"),
            Self::ResourceProvider(detail) => {
                write!(formatter, "resource provider failed: {detail}")
            }
            Self::FilePicker(detail) => write!(formatter, "file picker failed: {detail}"),
            Self::Clipboard(detail) => write!(formatter, "clipboard failed: {detail}"),
            Self::Storage(detail) => write!(formatter, "storage failed: {detail}"),
            Self::UnsupportedMimeType { path, mime_type } => {
                write!(
                    formatter,
                    "unsupported resource type for {path}: {mime_type}"
                )
            }
            Self::InvalidUtf8(path) => write!(formatter, "resource is not UTF-8: {path}"),
            Self::Script(detail) => write!(formatter, "script execution failed: {detail}"),
            Self::Stylesheet(detail) => write!(formatter, "stylesheet parsing failed: {detail}"),
            Self::NoPage => formatter.write_str("the browser has no loaded page"),
            Self::NavigationLoop => formatter.write_str("navigation exceeded the redirect limit"),
        }
    }
}

impl std::error::Error for NavigationError {}

const MAX_NAVIGATION_REDIRECTS: usize = 16;

fn recovery_status(error: &NavigationError) -> u16 {
    match error {
        NavigationError::HttpStatus { status, .. } => *status,
        NavigationError::ResourceProvider(_)
        | NavigationError::FilePicker(_)
        | NavigationError::Clipboard(_)
        | NavigationError::Storage(_) => 503,
        _ => 500,
    }
}

fn load_provider_resource(
    provider: &dyn ResourceProvider,
    url: &AppUrl,
) -> Result<Option<(AppUrl, Resource)>, NavigationError> {
    load_provider_request_at(provider, &ResourceRequest::get(url.clone()), 0)
}

fn load_provider_request_at(
    provider: &dyn ResourceProvider,
    request: &ResourceRequest,
    redirect_depth: usize,
) -> Result<Option<(AppUrl, Resource)>, NavigationError> {
    load_provider_document_at(provider, request, redirect_depth, None)
}

// a web document that came with an error status and a page of its own is the site's to show,
// as its not found page is; `served` takes that status
fn load_provider_document_at(
    provider: &dyn ResourceProvider,
    request: &ResourceRequest,
    redirect_depth: usize,
    served: Option<&Cell<u16>>,
) -> Result<Option<(AppUrl, Resource)>, NavigationError> {
    let Some(response) = provider.provide_response(request)? else {
        return Ok(None);
    };
    if is_http_redirect(response.status()) {
        if redirect_depth >= MAX_NAVIGATION_REDIRECTS {
            return Err(NavigationError::NavigationLoop);
        }
        let Some(location) = response.headers().get("location") else {
            return Err(NavigationError::HttpStatus {
                path: request.url().path().to_string(),
                status: response.status(),
            });
        };
        let target = request.url().resolve(location)?;
        let request = redirect_navigation_request(request, target, response.status())?;
        return load_provider_document_at(provider, &request, redirect_depth + 1, served);
    }
    let resource = Resource::new(response.mime_type().to_string(), response.body().to_vec());
    if !(200..300).contains(&response.status()) {
        let own_page = request.url().is_web() && !resource.body.is_empty() && is_html(&resource);
        match served.filter(|_| own_page) {
            Some(served) => served.set(response.status()),
            None => {
                return Err(NavigationError::HttpStatus {
                    path: request.url().path().to_string(),
                    status: response.status(),
                });
            }
        }
    }
    Ok(Some((request.url().clone(), resource)))
}

fn redirect_navigation_request(
    request: &ResourceRequest,
    target: AppUrl,
    status: u16,
) -> Result<ResourceRequest, NavigationError> {
    let rewrite_to_get = match status {
        303 => !matches!(request.method(), "GET" | "HEAD"),
        301 | 302 => request.method() == "POST",
        _ => false,
    };
    let (method, body) = if rewrite_to_get {
        ("GET", Vec::new())
    } else {
        (request.method(), request.body().to_vec())
    };
    let mut headers = request.headers().clone();
    if rewrite_to_get {
        headers.remove("content-length");
        headers.remove("content-type");
    }
    let cache_mode = request.cache_mode().clone();
    let top_level = request.is_top_level();
    ResourceRequest::new(target, method, headers, body).map(|request| {
        request
            .with_cache_mode(cache_mode)
            .with_top_level(top_level)
    })
}

pub(crate) fn is_http_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

struct LoadedResource {
    url: AppUrl,
    resource: Resource,
}

struct Page {
    document: Rc<RefCell<Document>>,
    runtime: Box<ScriptRuntime>,
    // the parsed stylesheet, shared with the runtime so script can lay out the document to
    // measure it
    layout_inputs: Rc<RefCell<LayoutInputs>>,
    // tracks the base stylesheet identity and user css last merged into layout_inputs
    applied_user_stylesheet: RefCell<Option<(SheetIdentity, Option<String>)>>,
    // the page clock time the last layout's animations next change what they show
    animation_wake: Cell<Option<u64>>,
    // the animated images of the document, each playing from when it was first decoded
    animated: RefCell<Vec<crate::animated::Animation>>,
    // the open menu of a closed select
    menu: Option<menu::Menu>,
    // decoded once per document and shared by every frame; failures are remembered too
}

impl Page {
    fn populate_custom_properties(&self, document: &Document, state: &mut StyleState) {
        self.layout_inputs
            .borrow()
            .stylesheet
            .clone()
            .populate_custom_properties(document, state);
    }
}

enum HistoryCommit {
    Push { state: String },
    Replace { state: String },
    Traverse { index: usize, state: String },
}

pub(crate) struct PrintInputs {
    pub(crate) document: Rc<RefCell<Document>>,
    pub(crate) stylesheet: Rc<Stylesheet>,
    pub(crate) fonts: Rc<FontSet>,
    pub(crate) sheet_texts: Vec<String>,
}

pub struct Browser {
    resources: ResourceBundle,
    resource_provider: Option<Rc<dyn ResourceProvider>>,
    file_picker: Option<Rc<dyn FilePicker>>,
    clipboard_provider: Option<Rc<dyn ClipboardProvider>>,
    script_dialogs: Option<Rc<dyn ScriptDialogs>>,
    link_opener: Option<Rc<dyn LinkOpener>>,
    audio_device: Option<Rc<dyn crate::AudioDevice>>,
    media_decoder: Option<Arc<dyn crate::MediaDecoder>>,
    time_zone: Option<Rc<dyn crate::TimeZone>>,
    // whether pages run by the real clock, as in a window, or by the steps a host takes
    real_time: bool,
    locale: Option<String>,
    // the policy the app sets on its own documents, over whatever they declare themselves
    content_security_policy: Option<String>,
    // the display the window is on, for screen, once the window has said
    display: Option<((f32, f32), [f32; 4])>,
    // the window shows the desktop wherever the page paints nothing
    see_through: bool,
    web_mode: bool,
    local_files: bool,
    zoom: f32,
    muted: bool,
    user_stylesheet: Option<String>,
    console_logs: std::collections::VecDeque<(String, String)>,
    last_script_ms: Cell<f64>,
    last_layout_ms: Cell<f64>,
    last_paint_ms: Cell<f64>,
    frame_count: Cell<u64>,
    last_navigation_failure: Option<NavigationFailure>,
    page: Option<Page>,
    current_url: Option<AppUrl>,
    history: Vec<AppUrl>,
    history_states: Vec<String>,
    history_document_ids: Vec<u64>,
    history_index: Option<usize>,
    current_document_id: Option<u64>,
    next_document_id: u64,
    inspection: inspector::Inspection,
    local_storage: StorageHandle,
    session_storage: StorageHandle,
    storage_directory: Option<PathBuf>,
    web_local_storages: RefCell<BTreeMap<String, StorageHandle>>,
    web_session_storages: RefCell<BTreeMap<String, StorageHandle>>,
    hovered_node: Option<NodeId>,
    // where the pointer last pressed, which is what the scrolling keys scroll
    pressed_at: Option<(f32, f32)>,
    // the scrollbar thumb under the pointer, which ::-webkit-scrollbar-thumb:hover matches
    hovered_thumb: Option<NodeId>,
    // query container sizes from the last layout, which container queries read
    container_sizes:
        std::cell::RefCell<Shared<std::collections::BTreeMap<NodeId, crate::media::ContainerSize>>>,
    // the pointer shape for the last pointer position
    cursor: crate::css::Cursor,
    host_runtime_info: Option<HostRuntimeInfo>,
    host_bridge: Option<crate::script::HostBridge>,
    waker: Option<crate::bridge::Waker>,
    frame_interval: u64,
    visible: bool,
    pointer_modifiers: KeyModifiers,
    viewport: ViewportMetrics,
    preferences: UserPreferences,
    fonts: Rc<FontSet>,
    // the word or block a multi-click selected, which a following drag extends by
    selection_unit: Option<SelectionUnit>,
    // hit testing, cursor lookup and paint after one input all read the same layout
    layout_cache: RefCell<Option<CachedLayout>>,
    // wall time and page clock of the last full layout, for expiring layout caches during idle animations
    last_full_layout: Cell<Option<(std::time::Instant, u64)>>,
    // the last frame and what it was painted from, so the next paints only what changed
    painted: RefCell<Option<Painted>>,
}

struct Painted {
    layout: Rc<LayoutDocument>,
    canvases: Vec<ImageLayer>,
    scale: f32,
    fonts: Rc<FontSet>,
    canvas: Arc<Canvas>,
    // the frame before `canvas`, kept while whoever was handed `canvas` still holds it, and
    // the areas that changed from it to `canvas`; the next frame is painted over it instead
    // of over a copy of `canvas`
    spare: Option<Arc<Canvas>>,
    behind: Vec<crate::layout::Rect>,
    planes: bool,
    generation: u64,
}

// a stylesheet compared by identity; holding it keeps the next sheet from reusing a replaced
// one's address while something keyed on it is kept
#[derive(Clone)]
pub(crate) struct SheetIdentity(Rc<Stylesheet>);

impl SheetIdentity {
    pub(crate) fn of(stylesheet: &Rc<Stylesheet>) -> Self {
        Self(stylesheet.clone())
    }

    pub(crate) fn sheet(&self) -> &Rc<Stylesheet> {
        &self.0
    }
}

impl PartialEq for SheetIdentity {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl LayoutKey {
    // names in the profile what moved when a frame could not reuse the last layout
    fn count_differences(&self, other: &Self) {
        let (last, next) = (&self.state, &other.state);
        let moved = [
            (
                self.document != other.document,
                "frame: layout key moved by document",
            ),
            (
                self.stylesheet != other.stylesheet,
                "frame: layout key moved by sheet",
            ),
            (
                self.viewport != other.viewport || self.scale != other.scale,
                "frame: layout key moved by viewport",
            ),
            (
                self.selections != other.selections,
                "frame: layout key moved by selection",
            ),
            (last.clock != next.clock, "frame: layout key moved by clock"),
            (
                last.scroll_offsets != next.scroll_offsets,
                "frame: layout key moved by scroll",
            ),
            (
                last.image_sizes != next.image_sizes,
                "frame: layout key moved by image sizes",
            ),
            (
                last.container_sizes != next.container_sizes,
                "frame: layout key moved by container sizes",
            ),
            (
                last.hovered != next.hovered || last.hovered_part != next.hovered_part,
                "frame: layout key moved by hover",
            ),
            (
                last.transitions != next.transitions
                    || last.animation_clocks != next.animation_clocks
                    || last.script_animations != next.script_animations,
                "frame: layout key moved by motion",
            ),
            (
                last.focused != next.focused
                    || last.focus_visible != next.focus_visible
                    || last.target != next.target
                    || last.active != next.active,
                "frame: layout key moved by focus",
            ),
            (
                last.text_selections != next.text_selections
                    || last.control_values != next.control_values,
                "frame: layout key moved by controls",
            ),
        ];
        for (_, name) in moved.into_iter().filter(|(differs, _)| *differs) {
            crate::profile::count(name);
        }
    }
}
// everything a layout is a pure function of
#[derive(PartialEq)]
struct LayoutKey {
    document: (Option<u64>, *const RefCell<Document>, u64),
    stylesheet: SheetIdentity,
    viewport: Size,
    scale: f32,
    state: StyleState,
    selections: Vec<crate::layout::ProseSpan>,
}

struct CachedLayout {
    key: LayoutKey,
    layout: Rc<LayoutDocument>,
    // the elements in motion, when all of it only repaints them
    motion: Option<BTreeSet<NodeId>>,
    // shared by layouts that differ only in where their scrollers are scrolled to
    generation: u64,
}

fn next_generation() -> u64 {
    static GENERATIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    GENERATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[derive(Clone, Copy)]
struct SelectionUnit {
    start: usize,
    end: usize,
    words: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UserPreferences {
    pub color_scheme: ColorScheme,
    pub reduced_motion: bool,
    // the palette the system forces on pages, as windows high contrast does
    pub forced_colors: Option<crate::css::SystemColors>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProseKey {
    Copy,
    SelectAll,
    Extend,
}

fn script_error(error: crate::script::ScriptError) -> NavigationError {
    NavigationError::Script(error.to_string())
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.drop_page();
    }
}

impl Browser {
    fn storage_for_origin(&self, origin: &str) -> (StorageHandle, StorageHandle) {
        if !self.web_mode {
            return (self.local_storage.clone(), self.session_storage.clone());
        }
        let local = {
            let mut locals = self.web_local_storages.borrow_mut();
            locals
                .entry(origin.to_string())
                .or_insert_with(|| {
                    let data = match &self.storage_directory {
                        Some(root) => {
                            let dir = root.join("origins").join(origin_storage_key(origin));
                            StorageData::load_from_directory(&dir)
                                .unwrap_or_else(|_| StorageData::new())
                        }
                        None => StorageData::new(),
                    };
                    Rc::new(RefCell::new(data))
                })
                .clone()
        };
        let session = {
            let mut sessions = self.web_session_storages.borrow_mut();
            sessions
                .entry(origin.to_string())
                .or_insert_with(|| Rc::new(RefCell::new(StorageData::new())))
                .clone()
        };
        (local, session)
    }

    // keeps by-value ScriptRuntime construction out of navigate_request's debug stack frame
    #[cfg_attr(debug_assertions, inline(never))]
    fn alloc_page_runtime(
        &self,
        document: Rc<RefCell<Document>>,
        url: AppUrl,
    ) -> Box<ScriptRuntime> {
        let (local_storage, session_storage) = self.storage_for_origin(url.origin());
        let mut runtime = Box::new(ScriptRuntime::with_resources_and_storage_and_runtime_info(
            document,
            self.resources.clone(),
            self.resource_provider.clone(),
            url,
            local_storage,
            session_storage,
            self.host_runtime_info.clone(),
        ));
        runtime.set_web_mode(self.web_mode);
        runtime
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn configure_page_runtime(
        &self,
        runtime: &mut ScriptRuntime,
        attach_bridge: bool,
        start_hidden: bool,
        inspecting: bool,
    ) {
        runtime.set_file_picker(self.file_picker.clone());
        runtime.set_clipboard_provider(self.clipboard_provider.clone());
        runtime.set_script_dialogs(self.script_dialogs.clone());
        runtime.set_audio(self.audio_device.clone(), self.waker.clone());
        runtime.set_host_muted(self.muted);
        runtime.set_media_decoder(self.media_decoder.clone(), self.waker.clone());
        runtime.set_socket_waker(self.waker.clone());
        if attach_bridge
            && !self.web_mode
            && let Some(bridge) = &self.host_bridge
        {
            runtime.set_host_bridge(bridge.clone(), APP_ORIGIN.to_string(), self.waker.clone());
        }
        if let Some(time_zone) = &self.time_zone {
            runtime.set_time_zone(time_zone.clone());
        }
        if self.real_time {
            runtime.follow_real_time();
        }
        if let Some(locale) = &self.locale {
            runtime.set_locale(locale.clone());
        }
        runtime.set_viewport_metrics(self.effective_viewport_metrics());
        runtime.set_frame_interval(self.frame_interval);
        if start_hidden {
            runtime.start_hidden(!self.visible);
        }
        runtime.set_pointer_modifiers(self.pointer_modifiers);
        if inspecting {
            runtime.capture_console();
            runtime.set_debugger(self.inspection.debug.clone());
        }
    }

    // keeps by-value ScriptRuntime construction out of install_error_page's debug stack frame
    #[cfg_attr(debug_assertions, inline(never))]
    fn alloc_error_runtime(&self, document: Rc<RefCell<Document>>) -> Box<ScriptRuntime> {
        Box::new(ScriptRuntime::with_storage_and_runtime_info(
            document,
            self.local_storage.clone(),
            self.session_storage.clone(),
            self.host_runtime_info.clone(),
        ))
    }

    fn flush_console_logs(&mut self) {
        const MAX_CONSOLE_ENTRIES: usize = 512;
        if let Some(page) = self.page.as_mut() {
            for entry in page.runtime.take_console_entries() {
                if self.console_logs.len() >= MAX_CONSOLE_ENTRIES {
                    self.console_logs.pop_front();
                }
                self.console_logs.push_back(entry);
            }
        }
    }

    // lets the page go and the cycles its script made with it
    #[cfg_attr(debug_assertions, inline(never))]
    fn drop_page(&mut self) {
        self.flush_console_logs();
        self.rest_layout_caches();
        crate::paint::forget_backdrop();
        crate::paint::forget_layers();
        if let Some(page) = self.page.take() {
            let Page { runtime, .. } = page;
            runtime.release_heap();
            crate::release_memory();
        }
    }

    pub fn new(resources: ResourceBundle) -> Self {
        crate::settle_allocator();
        Self {
            resources,
            resource_provider: None,
            file_picker: None,
            clipboard_provider: None,
            script_dialogs: None,
            link_opener: None,
            audio_device: None,
            media_decoder: None,
            time_zone: None,
            real_time: false,
            locale: None,
            content_security_policy: None,
            display: None,
            see_through: false,
            web_mode: false,
            local_files: false,
            zoom: 1.0,
            muted: false,
            user_stylesheet: None,
            console_logs: std::collections::VecDeque::new(),
            last_script_ms: Cell::new(0.0),
            last_layout_ms: Cell::new(0.0),
            last_paint_ms: Cell::new(0.0),
            frame_count: Cell::new(0),
            last_navigation_failure: None,
            page: None,
            current_url: None,
            history: Vec::new(),
            history_states: Vec::new(),
            history_document_ids: Vec::new(),
            history_index: None,
            current_document_id: None,
            next_document_id: 1,
            inspection: Default::default(),
            local_storage: Rc::new(RefCell::new(crate::script::StorageData::new())),
            session_storage: Rc::new(RefCell::new(crate::script::StorageData::new())),
            storage_directory: None,
            web_local_storages: RefCell::new(BTreeMap::new()),
            web_session_storages: RefCell::new(BTreeMap::new()),
            hovered_node: None,
            pressed_at: None,
            hovered_thumb: None,
            container_sizes: std::cell::RefCell::default(),
            cursor: crate::css::Cursor::Default,
            host_runtime_info: None,
            host_bridge: None,
            waker: None,
            frame_interval: FRAME_INTERVAL,
            visible: true,
            pointer_modifiers: KeyModifiers::default(),
            viewport: ViewportMetrics::default(),
            preferences: UserPreferences::default(),
            fonts: Rc::new(FontSet::builtin()),
            selection_unit: None,
            layout_cache: RefCell::new(None),
            last_full_layout: Cell::new(None),
            painted: RefCell::new(None),
        }
    }

    pub fn with_resource_provider(
        resources: ResourceBundle,
        resource_provider: Rc<dyn ResourceProvider>,
    ) -> Self {
        let mut browser = Self::new(resources);
        browser.resource_provider = Some(resource_provider);
        browser
    }

    pub fn with_storage_directory(mut self, directory: impl AsRef<Path>) -> io::Result<Self> {
        let directory = directory.as_ref();
        self.local_storage = Rc::new(RefCell::new(StorageData::load_from_directory(directory)?));
        self.storage_directory = Some(fs::canonicalize(directory)?);
        Ok(self)
    }

    pub fn with_web_mode(mut self, enabled: bool) -> Self {
        self.web_mode = enabled;
        self
    }

    pub fn is_web_mode(&self) -> bool {
        self.web_mode
    }

    // lets a browser in web mode navigate to file urls, whose pages load the files they refer
    // to from disk; call it after the resource provider is set. A page from the network still
    // cannot name a file, and no script reads one with fetch
    pub fn with_local_files(mut self, enabled: bool) -> Self {
        if enabled && !self.local_files {
            self.resource_provider = Some(Rc::new(LocalFiles {
                inner: self.resource_provider.take(),
            }));
        }
        self.local_files = enabled;
        self
    }

    pub fn with_file_picker(mut self, file_picker: Rc<dyn FilePicker>) -> Self {
        self.file_picker = Some(file_picker);
        self
    }

    pub fn with_clipboard_provider(
        mut self,
        clipboard_provider: Rc<dyn ClipboardProvider>,
    ) -> Self {
        self.clipboard_provider = Some(clipboard_provider);
        self
    }

    pub fn with_link_opener(mut self, opener: Rc<dyn LinkOpener>) -> Self {
        self.link_opener = Some(opener);
        self
    }

    pub fn with_script_dialogs(mut self, dialogs: Rc<dyn ScriptDialogs>) -> Self {
        self.script_dialogs = Some(dialogs);
        self
    }

    // the speakers a page's audio contexts play through; without one they keep time silently
    pub fn with_media_decoder(mut self, decoder: Arc<dyn crate::MediaDecoder>) -> Self {
        self.media_decoder = Some(decoder);
        self
    }

    pub fn with_audio_device(mut self, device: Rc<dyn crate::AudioDevice>) -> Self {
        self.audio_device = Some(device);
        self
    }

    // the local time zone scripts see through Date; without one, local time is UTC
    pub(crate) fn follow_real_time(&mut self) {
        self.real_time = true;
    }

    pub fn with_time_zone(mut self, time_zone: Rc<dyn crate::TimeZone>) -> Self {
        self.time_zone = Some(time_zone);
        self
    }

    // the default locale for Intl and navigator.language; without one, en-US
    pub fn with_locale(mut self, locale: String) -> Self {
        self.locale = Some(locale);
        self
    }

    // inline scripts and styles written into the app's own documents run under it, as the
    // app's bundled code
    // paints frames over nothing instead of white, for a transparent window
    pub fn set_see_through(&mut self, on: bool) {
        self.see_through = on;
    }

    pub fn with_see_through(mut self, enabled: bool) -> Self {
        self.see_through = enabled;
        self
    }

    pub fn with_content_security_policy(mut self, policy: impl Into<String>) -> Self {
        self.content_security_policy = Some(policy.into());
        self
    }

    pub fn with_host_runtime_info(mut self, info: HostRuntimeInfo) -> Self {
        self.host_runtime_info = Some(info);
        self
    }

    // gives each page a window.ceri that invokes commands through the router, as the
    // capabilities allow
    pub fn with_host_bridge(mut self, bridge: crate::script::HostBridge) -> Self {
        self.host_bridge = Some(bridge);
        self
    }

    // called from any thread when work for this browser arrives from outside it
    pub fn set_waker(&mut self, waker: crate::bridge::Waker) {
        self.waker = Some(waker);
    }

    // milliseconds until the page next has work of its own: a due timer, an animation
    // frame, or messages from its workers
    pub fn next_wake(&self) -> Option<u64> {
        let page = self.page.as_ref()?;
        // a hidden page shows no transition or animation, but its workers and media go on
        let motion = ((self.visible && self.in_transition())
            || page.runtime.has_live_workers()
            || page.runtime.media_playing())
        .then_some(self.frame_interval);
        // a stepped animation sleeps until its next step; a continuous one needs every frame
        let animation = page
            .animation_wake
            .get()
            .filter(|_| self.visible && !self.preferences.reduced_motion)
            .map(|at| match at.saturating_sub(page.runtime.now()) {
                0 => self.frame_interval,
                delay => delay,
            });
        let task = page.runtime.next_task_delay();
        let now = page.runtime.now();
        let images = page
            .animated
            .borrow()
            .iter()
            .filter(|animated| self.visible && animated.shown.get())
            .filter_map(|animated| animated.next_change(now))
            .min();
        motion
            .into_iter()
            .chain(animation)
            .chain(task)
            .chain(images)
            .min()
    }

    // an event from the host to the page's ceri.listen callbacks
    pub fn emit_event(&mut self, name: &str, payload: &str) -> Result<usize, NavigationError> {
        let delivered = {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            page.runtime
                .dispatch_host_event(name, payload)
                .map_err(|error| NavigationError::Script(error.to_string()))?
        };
        self.process_pending_navigation()?;
        Ok(delivered)
    }

    pub fn set_viewport(&mut self, viewport: Size, device_pixel_ratio: f32) {
        self.viewport = ViewportMetrics {
            width: viewport.width.max(0.0),
            height: viewport.height.max(0.0),
            device_pixel_ratio: if device_pixel_ratio.is_finite() && device_pixel_ratio > 0.0 {
                device_pixel_ratio
            } else {
                1.0
            },
        };
        let metrics = self.effective_viewport_metrics();
        if let Some(page) = self.page.as_mut() {
            page.runtime.set_viewport_metrics(metrics);
        }
        self.evaluate_media_queries();
    }

    pub fn zoom(&self) -> f32 {
        self.zoom
    }

    pub fn set_zoom(&mut self, zoom: f32) {
        if !zoom.is_finite() {
            return;
        }
        let zoom = zoom.clamp(0.25, 5.0);
        if (self.zoom - zoom).abs() < 1e-4 {
            return;
        }
        self.zoom = zoom;
        self.layout_cache.borrow_mut().take();
        self.painted.borrow_mut().take();
        if let Some(page) = &self.page {
            page.layout_inputs.borrow_mut().motion.forget_read();
        }
        let metrics = self.effective_viewport_metrics();
        if let Some(page) = self.page.as_mut() {
            page.runtime.set_viewport_metrics(metrics);
        }
        self.evaluate_media_queries();
    }

    fn effective_viewport(&self, viewport: Size) -> Size {
        if (self.zoom - 1.0).abs() < 1e-4 {
            viewport
        } else {
            Size {
                width: (viewport.width / self.zoom).max(1.0),
                height: (viewport.height / self.zoom).max(1.0),
            }
        }
    }

    fn effective_dpr(&self, device_pixel_ratio: f32) -> f32 {
        device_pixel_ratio * self.zoom
    }

    fn effective_viewport_metrics(&self) -> ViewportMetrics {
        if (self.zoom - 1.0).abs() < 1e-4 {
            self.viewport
        } else {
            ViewportMetrics {
                width: (self.viewport.width / self.zoom).max(1.0),
                height: (self.viewport.height / self.zoom).max(1.0),
                device_pixel_ratio: self.viewport.device_pixel_ratio * self.zoom,
            }
        }
    }

    fn unzoom_point(&self, x: f32, y: f32) -> (f32, f32) {
        if (self.zoom - 1.0).abs() < 1e-4 {
            (x, y)
        } else {
            (x / self.zoom, y / self.zoom)
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if let Some(page) = self.page.as_mut() {
            page.runtime.set_host_muted(muted);
        }
    }

    pub fn is_playing_audio(&self) -> bool {
        self.page
            .as_ref()
            .is_some_and(|page| page.runtime.is_playing_audio())
    }

    pub fn take_console_logs(&mut self) -> Vec<(String, String)> {
        self.flush_console_logs();
        self.console_logs.drain(..).collect()
    }

    pub fn frame_metrics_json(&self) -> String {
        let element_count = self.page.as_ref().map_or(0usize, |page| {
            let document = page.document.borrow();
            document
                .descendants(document.root())
                .filter(|&id| document.is_element(id))
                .count()
        });
        serde_json::json!({
            "scriptMs": self.last_script_ms.get(),
            "layoutMs": self.last_layout_ms.get(),
            "paintMs": self.last_paint_ms.get(),
            "elementCount": element_count,
            "frameCount": self.frame_count.get(),
            "zoom": self.zoom,
            "playingAudio": self.is_playing_audio(),
        })
        .to_string()
    }

    pub fn dom_tree_json(&self, max_depth: usize) -> String {
        let Some(page) = self.page.as_ref() else {
            return "null".to_string();
        };
        let document = page.document.borrow();
        let root = document
            .document_element()
            .unwrap_or_else(|| document.root());
        let mut budget = 1500usize;
        match dom_node_json(&document, root, 0, max_depth, &mut budget) {
            Some(tree) => tree.to_string(),
            None => "null".to_string(),
        }
    }

    pub fn inspect_node_json(&mut self, node_id: u64) -> String {
        let Some(page) = self.page.as_mut() else {
            return "null".to_string();
        };
        inspector::inspect_node_json(page, node_id)
    }

    // paces animation frames and the frames of anything in motion by the display's refresh
    pub fn set_display(&mut self, size: (f32, f32), available: [f32; 4]) {
        self.display = Some((size, available));
        if let Some(page) = self.page.as_mut() {
            page.runtime.set_display(size, available);
        }
    }

    pub fn display(&self) -> Option<((f32, f32), [f32; 4])> {
        self.display
    }

    pub(crate) fn clear_display(&mut self) {
        self.display = None;
        if let Some(page) = self.page.as_mut() {
            let (w, h) = (self.viewport.width, self.viewport.height);
            page.runtime.set_display((w, h), [0.0, 0.0, w, h]);
        }
    }

    pub fn set_refresh_rate(&mut self, millihertz: u32) {
        self.frame_interval = frame_interval(millihertz);
        if let Some(page) = self.page.as_mut() {
            page.runtime.set_frame_interval(self.frame_interval);
        }
    }

    pub(crate) fn frame_interval(&self) -> u64 {
        self.frame_interval
    }

    // whether the window shows the page; a hidden one fires visibilitychange, stops running
    // animation frames and wakes for no motion
    pub fn set_visible(&mut self, visible: bool) -> Result<(), NavigationError> {
        self.visible = visible;
        match self.page.as_mut() {
            Some(page) => page
                .runtime
                .set_visible(visible)
                .map_err(|error| NavigationError::Script(error.to_string())),
            None => Ok(()),
        }
    }

    pub fn device_pixel_ratio(&self) -> f32 {
        self.viewport.device_pixel_ratio
    }

    pub fn with_fonts(mut self, fonts: Rc<FontSet>) -> Self {
        self.fonts = fonts;
        self
    }

    pub fn set_user_preferences(&mut self, preferences: UserPreferences) {
        self.preferences = preferences;
        if let Some(page) = self.page.as_ref() {
            let mut inputs = page.layout_inputs.borrow_mut();
            inputs.extras.color_scheme = preferences.color_scheme;
            inputs.extras.reduced_motion = preferences.reduced_motion;
            inputs.extras.forced_colors = preferences.forced_colors;
        }
        self.evaluate_media_queries();
    }

    // media query lists answer again after the viewport or a preference changed
    fn evaluate_media_queries(&mut self) {
        if let Some(page) = self.page.as_mut()
            && let Err(error) = page.runtime.evaluate_media_queries()
        {
            page.runtime
                .report(format!("media query change listener failed: {error}"));
        }
    }

    // the page's stylesheet as its style elements and stylesheet links now stand
    fn stylesheet(&self, page: &Page) -> Rc<Stylesheet> {
        if let Some(page_url) = &self.current_url {
            let base = page
                .runtime
                .document_base()
                .unwrap_or_else(|| page_url.clone());
            refresh_stylesheet(
                &page.document.borrow(),
                &page.layout_inputs,
                &base,
                &|url: &AppUrl| self.load_subresource(url),
            );
        }
        let current = page.layout_inputs.borrow().stylesheet.clone();
        let current_id = SheetIdentity::of(&current);
        let applied = page.applied_user_stylesheet.borrow().clone();
        let needs_merge = match &self.user_stylesheet {
            Some(css) => match applied {
                Some((ref id, Some(ref prev_css))) => *id != current_id || prev_css != css,
                _ => true,
            },
            None => matches!(applied, Some((ref id, Some(_))) if *id == current_id),
        };
        if needs_merge {
            let mut inputs = page.layout_inputs.borrow_mut();
            let text = join_with_user_css(
                &joined_sheets(&inputs.sheets),
                self.user_stylesheet.as_deref(),
            );
            let (parsed, _) = page_sheet(&text, &inputs.sheets);
            let merged = Rc::new(parsed);
            inputs.stylesheet = merged.clone();
            *page.applied_user_stylesheet.borrow_mut() = self
                .user_stylesheet
                .as_ref()
                .map(|css| (SheetIdentity::of(&merged), Some(css.clone())));
            return merged;
        }
        current
    }

    fn layout_inputs(
        &self,
        stylesheet: Stylesheet,
        sheets: Vec<(SheetSource, String)>,
        document: &Document,
    ) -> Rc<RefCell<LayoutInputs>> {
        Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(stylesheet),
            sheets,
            sheets_version: document.version(),
            notes: Vec::new(),
            fonts: self.fonts.clone(),
            fonts_stamp: 0,
            extras: StyleState {
                color_scheme: self.preferences.color_scheme,
                reduced_motion: self.preferences.reduced_motion,
                forced_colors: self.preferences.forced_colors,
                ..StyleState::default()
            },
            motion: crate::motion::Motion::default(),
        }))
    }

    pub fn user_preferences(&self) -> UserPreferences {
        self.preferences
    }

    fn load_resource_request(
        &self,
        request: &ResourceRequest,
        served: &Cell<u16>,
    ) -> Result<LoadedResource, NavigationError> {
        let url = request.url();
        if self.web_mode || url.is_custom_origin() {
            if let Some(provider) = &self.resource_provider
                && let Some((loaded_url, resource)) =
                    load_provider_document_at(provider.as_ref(), request, 0, Some(served))?
            {
                return Ok(LoadedResource {
                    url: loaded_url,
                    resource,
                });
            }
            return Err(NavigationError::ResourceNotFound(url.path().to_string()));
        }
        match self.resources.load(url) {
            Ok(resource) => Ok(LoadedResource {
                url: url.clone(),
                resource,
            }),
            Err(NavigationError::ResourceNotFound(path)) => {
                if let Some(provider) = &self.resource_provider
                    && let Some((loaded_url, resource)) =
                        load_provider_request_at(provider.as_ref(), request, 0)?
                {
                    return Ok(LoadedResource {
                        url: loaded_url,
                        resource,
                    });
                }
                if is_extensionless_path(url.path())
                    && let Some(provider) = &self.resource_provider
                {
                    let shell_url = url.with_path("/index.html")?;
                    if let Some((_, resource)) =
                        load_provider_resource(provider.as_ref(), &shell_url)?
                    {
                        return Ok(LoadedResource {
                            url: url.clone(),
                            resource,
                        });
                    }
                }
                Err(NavigationError::ResourceNotFound(path))
            }
            Err(error) => Err(error),
        }
    }

    fn load_navigation_request(
        &self,
        request: &ResourceRequest,
        served: &Cell<u16>,
    ) -> Result<LoadedResource, NavigationError> {
        if request.method() == "GET" {
            return self.load_resource_request(request, served);
        }
        let Some(provider) = &self.resource_provider else {
            return Err(NavigationError::ResourceProvider(
                "non-GET navigation requires a resource provider".to_string(),
            ));
        };
        let Some((url, resource)) =
            load_provider_document_at(provider.as_ref(), request, 0, Some(served))?
        else {
            return Err(NavigationError::ResourceNotFound(
                request.url().path().to_string(),
            ));
        };
        Ok(LoadedResource { url, resource })
    }

    fn load_subresource(&self, url: &AppUrl) -> Result<Resource, NavigationError> {
        self.load_subresource_with_url(url)
            .map(|loaded| loaded.resource)
    }

    fn load_subresource_with_url(&self, url: &AppUrl) -> Result<LoadedResource, NavigationError> {
        let sent = crate::netlog::send();
        let loaded = self.find_subresource(url);
        crate::netlog::record(sent, &ResourceRequest::get(url.clone()), None, || {
            recorded(url, &loaded)
        });
        loaded
    }

    fn find_subresource(&self, url: &AppUrl) -> Result<LoadedResource, NavigationError> {
        find_subresource_in(&self.resources, self.resource_provider.as_deref(), url)
    }

    fn web_font_fetcher(&self) -> crate::font::WebFontFetcher {
        let resources = self.resources.clone();
        let provider = self.resource_provider.clone();
        let web_mode = self.web_mode;
        Rc::new(move |url: &str| {
            let parsed = if web_mode {
                AppUrl::parse_web(url).ok()?
            } else {
                AppUrl::parse(url).ok()?
            };
            let sent = crate::netlog::send();
            let loaded = find_subresource_in(&resources, provider.as_deref(), &parsed);
            crate::netlog::record(sent, &ResourceRequest::get(parsed.clone()), None, || {
                recorded(&parsed, &loaded)
            });
            loaded.ok().map(|loaded| loaded.resource.body)
        })
    }

    pub fn navigate(&mut self, input: &str) -> Result<NavigationStatus, NavigationError> {
        let url = if self.web_mode {
            match AppUrl::parse_web(input) {
                Err(NavigationError::InsecureScheme) if self.local_files => {
                    AppUrl::parse_local(input)?
                }
                parsed => parsed?,
            }
        } else {
            AppUrl::parse(input)?
        };
        self.navigate_url(
            url,
            HistoryCommit::Push {
                state: "null".to_string(),
            },
            0,
        )
    }

    fn navigate_url(
        &mut self,
        url: AppUrl,
        commit: HistoryCommit,
        redirect_depth: usize,
    ) -> Result<NavigationStatus, NavigationError> {
        self.navigate_request(
            ResourceRequest::get(url).with_top_level(true),
            commit,
            redirect_depth,
        )
    }

    fn navigate_request(
        &mut self,
        request: ResourceRequest,
        commit: HistoryCommit,
        redirect_depth: usize,
    ) -> Result<NavigationStatus, NavigationError> {
        let requested_url = request.url().clone();
        if requested_url.is_files() {
            return Err(NavigationError::WrongOrigin);
        }
        let sent = crate::netlog::send();
        let served = Cell::new(200);
        let loaded = self.load_navigation_request(&request, &served);
        let served = served.get();
        crate::netlog::record_navigation(sent, &request, self.next_document_id, || {
            let mut reply = recorded(&requested_url, &loaded)?;
            if loaded.is_ok() {
                reply.status = served;
            }
            Ok(reply)
        });
        let LoadedResource { url, resource } = match loaded {
            Ok(resource) => resource,
            Err(NavigationError::ResourceNotFound(path)) => {
                self.install_error_page(
                    &requested_url,
                    404,
                    &format!("resource not found: {path}"),
                );
                self.commit_new_document(requested_url, commit);
                return Ok(NavigationStatus::ErrorPage { status: 404 });
            }
            Err(error @ NavigationError::HttpStatus { .. }) => {
                let status = recovery_status(&error);
                self.install_error_page(&requested_url, status, &error.to_string());
                self.commit_new_document(requested_url, commit);
                return Ok(NavigationStatus::ErrorPage { status });
            }
            Err(error @ NavigationError::ResourceProvider(_)) => {
                self.install_error_page(&requested_url, 503, &error.to_string());
                self.commit_new_document(requested_url, commit);
                return Ok(NavigationStatus::ErrorPage { status: 503 });
            }
            Err(error) => return Err(error),
        };

        // a redirect may not land a document on the files origin either
        if url.is_files() {
            return Err(NavigationError::WrongOrigin);
        }
        if !is_html(&resource) {
            self.install_error_page(
                &url,
                415,
                &format!("unsupported top-level resource: {}", resource.mime_type),
            );
            self.commit_new_document(url, commit);
            return Ok(NavigationStatus::ErrorPage { status: 415 });
        }

        let source = match String::from_utf8(resource.body) {
            Ok(source) => source,
            Err(error) => {
                self.install_error_page(&url, 500, &format!("HTML resource is not UTF-8: {error}"));
                self.commit_new_document(url, commit);
                return Ok(NavigationStatus::ErrorPage { status: 500 });
            }
        };
        let document = match Document::parse(&source) {
            Ok(document) => Rc::new(RefCell::new(document)),
            Err(error) => {
                self.install_error_page(&url, 500, &error.to_string());
                self.commit_new_document(url, commit);
                return Ok(NavigationStatus::ErrorPage { status: 500 });
            }
        };
        let policies = self.document_policies(&url, &document.borrow());
        document
            .borrow_mut()
            .set_content_security_policy(policies.clone());
        let (stylesheet_sources, sheet_nodes, (script_sources, blocking_scripts)) = {
            let document = document.borrow();
            let nonce = |node| document.attribute(node, "nonce").map(str::to_string);
            let has = |node, name| document.attribute(node, name).is_some();
            // a classic script marked nomodule is for browsers without modules
            let mut scripts = document
                .script_elements()
                .into_iter()
                .filter(|(node, source)| {
                    !(matches!(source, ScriptSource::Inline(_) | ScriptSource::External(_))
                        && has(*node, "nomodule"))
                })
                .map(|(node, source)| (node, nonce(node), source))
                .collect::<Vec<_>>();
            // module scripts unless async, and classic scripts with src and defer, wait until
            // parsing ends and then run in document order
            let deferred = |(node, _, source): &(NodeId, _, ScriptSource)| match source {
                ScriptSource::InlineModule(_) | ScriptSource::ExternalModule(_) => {
                    !has(*node, "async")
                }
                ScriptSource::External(_) => has(*node, "defer") && !has(*node, "async"),
                _ => false,
            };
            scripts.sort_by_key(deferred);
            let blocking = scripts.iter().filter(|script| !deferred(script)).count();
            (
                sheet_sources(&document),
                document.stylesheet_elements(),
                (scripts, blocking),
            )
        };
        // a stylesheet that fails to load is left out and the page renders without it
        let load = |url: &AppUrl| self.load_subresource(url);
        let base = document_base(&url, &document.borrow());
        let mut failed_sheets = Vec::new();
        let mut parsed_links = Vec::new();
        let sheets = stylesheet_sources
            .into_iter()
            .zip(sheet_nodes)
            .map(|(source, (node, _))| {
                let text = load_sheet(&load, &base, &source, &policies).unwrap_or_else(|error| {
                    failed_sheets.push(format!("stylesheet failed to load: {error}"));
                    None
                });
                if matches!(source.1, StylesheetSource::External(_)) {
                    parsed_links.push((node, text.is_some()));
                }
                (source, text.unwrap_or_default())
            })
            .collect::<Vec<_>>();
        let mut runtime = self.alloc_page_runtime(document.clone(), url.clone());
        let inspecting = crate::devtools_serving() || self.inspection.attached();
        self.configure_page_runtime(&mut runtime, true, true, inspecting);
        for failure in failed_sheets {
            runtime.report(failure);
        }
        runtime.report_refusals();
        let css_text = join_with_user_css(&joined_sheets(&sheets), self.user_stylesheet.as_deref());
        let (parsed_stylesheet, dropped_rules) = page_sheet(&css_text, &sheets);
        for dropped in dropped_rules {
            runtime.report(format!("dropped CSS rule: {dropped}"));
        }
        self.fonts
            .set_web_font_fetcher(Some(self.web_font_fetcher()));
        load_web_fonts(&load, &self.fonts, &base, &parsed_stylesheet, &policies);
        runtime.report_refusals();
        let layout_inputs = self.layout_inputs(parsed_stylesheet, sheets, &document.borrow());
        runtime.set_layout_inputs(layout_inputs.clone());
        // scripts that run while the page parses see the entry it is about to commit
        let (history_length, history_index) = match &commit {
            HistoryCommit::Push { .. } => {
                let next = self.history_index.map_or(0, |index| index + 1);
                (next + 1, next)
            }
            HistoryCommit::Replace { .. } => self
                .history_index
                .map_or((1, 0), |index| (self.history.len(), index)),
            HistoryCommit::Traverse { index, .. } => (self.history.len(), *index),
        };
        runtime.set_history_position(history_length, history_index);
        runtime.load_document_images();
        runtime.queue_parsed_details_toggles();
        runtime.announce_parsed_links(parsed_links);
        if let HistoryCommit::Traverse { state, .. } = &commit {
            runtime
                .set_history_state_serialized(state)
                .map_err(|error| NavigationError::Script(error.to_string()))?;
        }
        let html = inspecting.then_some(source.as_str());
        if inspecting {
            self.announce_document(&url, &mut runtime);
        }
        let script_started = std::time::Instant::now();
        runtime.begin_loading();
        self.execute_scripts(
            &url,
            html,
            &script_sources,
            blocking_scripts,
            &policies,
            &mut runtime,
        );
        if let Err(error) = runtime.finish_parsing() {
            runtime.report(format!("page load events failed: {error}"));
        }
        if let Err(error) = runtime.apply_autofocus() {
            let error = NavigationError::Script(error.to_string());
            let status = recovery_status(&error);
            self.install_error_page(&url, status, &error.to_string());
            self.commit_new_document(url, commit);
            return Ok(NavigationStatus::ErrorPage { status });
        }
        self.last_script_ms
            .set(script_started.elapsed().as_secs_f64() * 1000.0);
        // drop script-time layout snapshot and dead initial-load temporaries before returning
        runtime.clear_measured();
        let _ = runtime.collect_garbage();
        crate::release_memory();
        self.persist_storage()?;

        let applied_user_stylesheet = RefCell::new(self.user_stylesheet.as_ref().map(|css| {
            (
                SheetIdentity::of(&layout_inputs.borrow().stylesheet),
                Some(css.clone()),
            )
        }));
        self.drop_page();
        self.page = Some(Page {
            document,
            runtime,
            layout_inputs,
            applied_user_stylesheet,
            animation_wake: Cell::new(None),
            animated: RefCell::default(),
            menu: None,
        });
        let answered = match served {
            200 => NavigationStatus::Loaded,
            status => NavigationStatus::ErrorPage { status },
        };
        self.last_navigation_failure = answered.is_error().then(|| NavigationFailure {
            url: url.clone(),
            status: served,
            detail: format!("the site answered HTTP {served} with a page of its own"),
        });
        self.hovered_node = None;
        self.pressed_at = None;
        self.hovered_thumb = None;
        self.commit_new_document(url, commit);
        Ok(self
            .follow_pending_navigations(redirect_depth)?
            .unwrap_or(answered))
    }

    pub fn current_url(&self) -> Option<&AppUrl> {
        self.current_url.as_ref()
    }

    pub fn current_url_string(&self) -> Option<String> {
        self.current_url.as_ref().map(ToString::to_string)
    }

    pub fn can_go_back(&self) -> bool {
        self.history_index.is_some_and(|index| index > 0)
    }

    pub fn can_go_forward(&self) -> bool {
        self.history_index
            .is_some_and(|index| index + 1 < self.history.len())
    }

    pub fn reload(&mut self) -> Result<NavigationStatus, NavigationError> {
        self.traverse_history(0)
    }

    pub fn set_user_stylesheet(&mut self, css: Option<String>) {
        if self.user_stylesheet == css {
            return;
        }
        self.user_stylesheet = css;
        self.layout_cache.borrow_mut().take();
        self.painted.borrow_mut().take();
        if let Some(page) = &self.page {
            page.layout_inputs.borrow_mut().motion.forget_read();
        }
        if let Some(page) = &self.page {
            let mut inputs = page.layout_inputs.borrow_mut();
            let text = join_with_user_css(
                &joined_sheets(&inputs.sheets),
                self.user_stylesheet.as_deref(),
            );
            let (parsed, _) = page_sheet(&text, &inputs.sheets);
            let merged = Rc::new(parsed);
            inputs.stylesheet = merged.clone();
            *page.applied_user_stylesheet.borrow_mut() = self
                .user_stylesheet
                .as_ref()
                .map(|css| (SheetIdentity::of(&merged), Some(css.clone())));
        }
    }

    pub fn evaluate_script(&mut self, source: &str) -> Result<String, String> {
        let started = std::time::Instant::now();
        let output = {
            let page = self
                .page
                .as_mut()
                .ok_or_else(|| NavigationError::NoPage.to_string())?;
            page.runtime
                .evaluate_script(source)
                .map_err(|error| error.to_string())?
        };
        self.last_script_ms
            .set(started.elapsed().as_secs_f64() * 1000.0);
        self.process_pending_navigation()
            .map_err(|error| error.to_string())?;
        Ok(output)
    }

    pub fn document_scroll_offset(&self) -> (f32, f32) {
        self.page
            .as_ref()
            .map_or((0.0, 0.0), |page| page.runtime.document_scroll_offset())
    }

    // a scroller whose content shrank stays where that left it, also once the content grows
    // again; until a page has loaded, the place it is to be restored to is kept instead
    // scrolls the focused field to its caret where that has moved since the last frame
    pub(crate) fn follow_caret(&mut self, viewport: Size) -> Result<(), NavigationError> {
        let moved = self
            .page
            .as_mut()
            .and_then(|page| page.runtime.take_caret_move());
        let Some((node, caret)) = moved else {
            return Ok(());
        };
        let offset = {
            let _fonts = crate::font::use_fonts(
                self.fonts.clone(),
                self.effective_dpr(self.viewport.device_pixel_ratio),
            );
            self.layout(viewport)?.caret_scroll(node, caret)
        };
        if let (Some(page), Some(offset)) = (self.page.as_mut(), offset) {
            page.runtime.set_scroll_offset(node, offset);
        }
        Ok(())
    }

    pub(crate) fn settle_scroll(&mut self, viewport: Size) -> Result<(), NavigationError> {
        let Some(page) = self
            .page
            .as_ref()
            .filter(|page| page.runtime.has_scrolled())
        else {
            return Ok(());
        };
        if !page.runtime.has_loaded() {
            return Ok(());
        }
        let layout = self.layout(viewport)?;
        if let Some(page) = self.page.as_mut() {
            page.runtime.settle_scroll(&layout);
        }
        Ok(())
    }

    pub fn set_document_scroll_offset(&mut self, x: f32, y: f32) {
        if self.page.is_none() {
            return;
        }
        let mut target = (
            if x.is_finite() { x.max(0.0) } else { 0.0 },
            if y.is_finite() { y.max(0.0) } else { 0.0 },
        );
        if self.viewport.width > 0.0 && self.viewport.height > 0.0 {
            let viewport = Size {
                width: self.viewport.width,
                height: self.viewport.height,
            };
            if let Ok(layout) = self.layout(viewport) {
                let (max_x, max_y) = crate::layout::scroll_limits(&layout.root);
                target.0 = target.0.clamp(0.0, max_x);
                target.1 = target.1.clamp(0.0, max_y);
            }
        }
        if let Some(page) = self.page.as_mut()
            && page.runtime.set_document_scroll_offset(target)
        {
            let root = page.document.borrow().root();
            let _ = page.runtime.dispatch_scroll(root);
        }
    }

    pub fn last_navigation_failure(&self) -> Option<&NavigationFailure> {
        self.last_navigation_failure.as_ref()
    }

    // a page with a running animation or transition needs a frame per clock tick
    pub fn has_active_animations(&self) -> bool {
        // animated images play whatever the motion preference, as in browsers
        let images = self.page.as_ref().is_some_and(|page| {
            let now = page.runtime.now();
            page.animated
                .borrow()
                .iter()
                .any(|animated| animated.shown.get() && animated.next_change(now).is_some())
        });
        if self.preferences.reduced_motion {
            return images;
        }
        let animating = self
            .page
            .as_ref()
            .is_some_and(|page| page.animation_wake.get().is_some());
        images || animating || self.in_transition()
    }

    // whether what moves on the page shows something new by now: a transition runs, an
    // animation has reached its next change, or an animated image plays. a stepping animation
    // between its steps asks for no frame, so the host sleeps until next_wake instead
    pub fn motion_due(&self) -> bool {
        let Some(page) = self.page.as_ref() else {
            return false;
        };
        let now = page.runtime.now();
        let images = page
            .animated
            .borrow()
            .iter()
            .any(|animated| animated.shown.get() && animated.next_change(now).is_some());
        if self.preferences.reduced_motion {
            return images;
        }
        let stepped = page.animation_wake.get().is_some_and(|at| at <= now);
        images || stepped || self.in_transition()
    }

    fn in_transition(&self) -> bool {
        self.page
            .as_ref()
            .is_some_and(|page| !page.layout_inputs.borrow().extras.transitions.is_empty())
    }

    // settles what the styles of this frame set in motion and tells the page's script of it,
    // with whatever its own reads of styles and boxes have set in motion since the last one
    pub fn sample_transitions(&mut self, viewport: Size) -> Result<bool, NavigationError> {
        let _profile = crate::profile::scope("frame: motion");
        let viewport = self.effective_viewport(viewport);
        let Some(page) = self.page.as_ref() else {
            return Ok(false);
        };
        self.stylesheet(page);
        {
            let extras = &mut page.layout_inputs.borrow_mut().extras;
            extras.hovered = self.hovered_node;
            extras.hovered_part = self.hovered_part();
            extras.container_sizes = self.container_sizes.borrow().clone();
        }
        let changed = page.runtime.settle_motion(viewport);
        let events = page.layout_inputs.borrow_mut().motion.take_events();
        if events.is_empty() {
            return Ok(changed);
        }
        let _profile = crate::profile::scope("script: motion events");
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        for event in events {
            page.runtime
                .dispatch_motion_event(event.node, event.kind, &event.name, event.elapsed)
                .map_err(script_error)?;
        }
        self.process_pending_navigation()?;
        Ok(true)
    }

    fn hovered_part(&self) -> Option<(NodeId, crate::css::PseudoElement)> {
        self.hovered_thumb
            .map(|node| (node, crate::css::PseudoElement::ScrollbarThumb))
    }

    // shows the engine's own recovery document, which a host uses after a failed restart
    pub fn show_recovery(&mut self, status: u16, detail: &str) {
        let url = self.current_url.clone().or_else(|| {
            if self.web_mode {
                AppUrl::parse_web("https://cerilium.invalid/").ok()
            } else {
                AppUrl::parse(&format!("{APP_ORIGIN}/")).ok()
            }
        });
        let Some(url) = url else {
            return;
        };
        self.install_error_page(&url, status, detail);
    }

    pub fn control_value(&self, node: NodeId) -> Option<String> {
        self.page
            .as_ref()
            .and_then(|page| page.runtime.control_value(node))
    }

    pub fn title(&self) -> Option<String> {
        self.page
            .as_ref()
            .and_then(|page| page.document.borrow().title())
    }

    // whether the page has an element shown fullscreen, which the window follows
    pub fn fullscreen(&self) -> bool {
        self.page
            .as_ref()
            .is_some_and(|page| page.runtime.fullscreen_requested())
    }

    pub fn accessibility_tree(&self) -> Option<AccessibilityNode> {
        self.page
            .as_ref()
            .map(|page| page.document.borrow().accessibility_tree())
    }

    pub fn history(&self) -> &[AppUrl] {
        &self.history
    }

    pub fn go(&mut self, delta: isize) -> Result<bool, NavigationError> {
        let before = self.history_index;
        self.traverse_history(delta)?;
        Ok(before != self.history_index)
    }

    pub fn back(&mut self) -> Result<bool, NavigationError> {
        self.go(-1)
    }

    pub fn forward(&mut self) -> Result<bool, NavigationError> {
        self.go(1)
    }

    pub fn document(&self) -> Result<Rc<RefCell<Document>>, NavigationError> {
        self.page
            .as_ref()
            .map(|page| page.document.clone())
            .ok_or(NavigationError::NoPage)
    }

    pub fn click_id(&mut self, id: &str) -> Result<bool, NavigationError> {
        let node = {
            let page = self.page.as_ref().ok_or(NavigationError::NoPage)?;
            page.document.borrow().find_element_by_id(id)
        };
        let Some(node) = node else {
            return Ok(false);
        };
        self.activate_node(node)
    }

    pub fn click_at(&mut self, viewport: Size, x: f32, y: f32) -> Result<bool, NavigationError> {
        self.click_at_with_count(viewport, x, y, 1)
    }

    // a host click that is the nth in a rapid series; the second also fires dblclick
    pub fn click_at_with_count(
        &mut self,
        viewport: Size,
        x: f32,
        y: f32,
        count: u32,
    ) -> Result<bool, NavigationError> {
        let (x, y) = self.unzoom_point(x, y);
        let hit = self.input_hit(viewport, x, y)?;
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        let Some(node) = page.runtime.click_target(hit) else {
            return Ok(false);
        };
        page.runtime.set_pointer_position(x, y);
        page.runtime.set_click_detail(count);
        let clicked = self.activate_node(node);
        let double = match self.page.as_mut() {
            Some(page)
                if count == 2 && clicked.is_ok() && page.document.borrow().is_connected(node) =>
            {
                page.runtime
                    .dispatch_node_event(node, "dblclick")
                    .map_err(script_error)
            }
            _ => Ok(false),
        };
        if let Some(page) = self.page.as_mut() {
            page.runtime.set_click_detail(1);
        }
        Ok(clicked? | double?)
    }

    // dispatches a cancelable wheel event at a point, returning (handled, default_prevented)
    pub fn wheel_at(
        &mut self,
        viewport: Size,
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
    ) -> Result<(bool, bool), NavigationError> {
        let (x, y) = self.unzoom_point(x, y);
        let delta_x = if delta_x.is_finite() { delta_x } else { 0.0 };
        let delta_y = if delta_y.is_finite() { delta_y } else { 0.0 };
        let hit = self.input_hit(viewport, x, y)?;
        let (handled, prevented) = {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            page.runtime.set_pointer_position(x, y);
            let target = hit.or_else(|| page.document.borrow().document_element());
            let Some(node) = target else {
                return Ok((false, false));
            };
            page.runtime
                .dispatch_wheel_event(node, delta_x, delta_y)
                .map_err(script_error)?
        };
        let navigated = self.process_pending_navigation()?.is_some();
        Ok((handled || navigated, prevented))
    }

    pub fn scroll_at(
        &mut self,
        viewport: Size,
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
    ) -> Result<bool, NavigationError> {
        match self.scroller_at(viewport, x, y, delta_x, delta_y)? {
            Some((node, delta_x, delta_y)) => self.scroll_by(viewport, node, delta_x, delta_y),
            None => Ok(false),
        }
    }

    // the scroller a scroll starting at a point takes hold of, and how far it may move it
    pub(crate) fn scroller_at(
        &mut self,
        viewport: Size,
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
    ) -> Result<Option<(NodeId, f32, f32)>, NavigationError> {
        let (x, y) = self.unzoom_point(x, y);
        Ok(self
            .layout(viewport)?
            .scroll_target(x, y, (delta_x, delta_y))
            .map(|(target, (delta_x, delta_y))| (target.node, delta_x, delta_y)))
    }

    pub(crate) fn scroll_by(
        &mut self,
        viewport: Size,
        node: NodeId,
        delta_x: f32,
        delta_y: f32,
    ) -> Result<bool, NavigationError> {
        let Some((target, _)) = self.layout(viewport)?.scroll_box(node) else {
            return Ok(false);
        };
        let delta_x = if delta_x.is_finite() { delta_x } else { 0.0 };
        let delta_y = if delta_y.is_finite() { delta_y } else { 0.0 };
        let offset = (
            (target.offset.0 + delta_x).clamp(0.0, target.max_x),
            (target.offset.1 + delta_y).clamp(0.0, target.max_y),
        );
        if offset == target.offset {
            return Ok(false);
        }
        let changed = {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            let changed = page.runtime.set_scroll_offset(target.node, offset);
            if changed {
                page.runtime
                    .dispatch_scroll(target.node)
                    .map_err(|error| NavigationError::Script(error.to_string()))?;
            }
            changed
        };
        if self.process_pending_navigation()?.is_some() {
            Ok(true)
        } else {
            Ok(changed)
        }
    }

    // returns the scrollbar thumb drag state under a pointer press
    pub fn thumb_at(&self, viewport: Size, x: f32, y: f32) -> Option<ThumbDrag> {
        let (x, y) = self.unzoom_point(x, y);
        let _fonts = crate::font::use_fonts(
            self.fonts.clone(),
            self.effective_dpr(self.viewport.device_pixel_ratio),
        );
        self.layout(viewport).ok()?.thumb_drag_at(x, y)
    }

    // whether a press at a point lands in an app-region drag area, which moves the window
    // instead of reaching the page
    pub fn drag_region_at(&self, viewport: Size, x: f32, y: f32) -> bool {
        let Some(page) = self.page.as_ref() else {
            return false;
        };
        let (x, y) = self.unzoom_point(x, y);
        let eff_viewport = self.effective_viewport(viewport);
        let _fonts = crate::font::use_fonts(
            self.fonts.clone(),
            self.effective_dpr(self.viewport.device_pixel_ratio),
        );
        let Some(node) = self.input_hit(viewport, x, y).ok().flatten() else {
            return false;
        };
        let document = page.document.borrow();
        let Some(element) = std::iter::once(node)
            .chain(document.ancestors(node))
            .find(|&node| document.element(node).is_some())
        else {
            return false;
        };
        let mut state = page.runtime.style_state(self.hovered_node);
        state.viewport_width = eff_viewport.width;
        state.viewport_height = eff_viewport.height;
        state.color_scheme = self.preferences.color_scheme;
        state.reduced_motion = self.preferences.reduced_motion;
        state.forced_colors = self.preferences.forced_colors;
        let _styles = crate::css::memoize_styles();
        self.stylesheet(page)
            .computed_style(&document, element, &state)
            .is_some_and(|(style, _)| style.drag_region)
    }

    // the element a press here would drag: the nearest one whose draggable is true, which by
    // default an image or a link is
    pub fn drag_source_at(&self, viewport: Size, x: f32, y: f32) -> Option<NodeId> {
        let page = self.page.as_ref()?;
        let (x, y) = self.unzoom_point(x, y);
        let _fonts = crate::font::use_fonts(
            self.fonts.clone(),
            self.effective_dpr(self.viewport.device_pixel_ratio),
        );
        let node = self.input_hit(viewport, x, y).ok()??;
        let document = page.document.borrow();
        std::iter::once(node)
            .chain(document.ancestors(node))
            .find(|&node| {
                let Some(element) = document.element(node) else {
                    return false;
                };
                match element.attr("draggable").map(str::to_ascii_lowercase) {
                    Some(value) if value == "true" => true,
                    Some(value) if value == "false" => false,
                    _ => {
                        element.namespace == crate::dom::Namespace::Html
                            && (element.name == "img"
                                || element.name == "a" && element.attr("href").is_some())
                    }
                }
            })
    }

    // dragstart reports where the press began, as Blink fires it with the press event
    pub fn start_drag(&mut self, source: NodeId, x: f32, y: f32) -> Result<bool, NavigationError> {
        let (x, y) = self.unzoom_point(x, y);
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        page.runtime.set_pointer_position(x, y);
        let handled = page
            .runtime
            .dispatch_drag_start(source)
            .map_err(|error| NavigationError::Script(error.to_string()))?;
        Ok(self.process_pending_navigation()?.is_some() || handled)
    }

    // moves a scrollbar thumb so the pointer stays grabbed at its press offset
    pub fn drag_thumb(
        &mut self,
        drag: &ThumbDrag,
        x: f32,
        y: f32,
    ) -> Result<bool, NavigationError> {
        let (x, y) = self.unzoom_point(x, y);
        // the thumb keeps the pointer's offset inside it from the press, so it
        // does not jump to center under the pointer
        let travel = (if drag.vertical {
            drag.track.height
        } else {
            drag.track.width
        } - drag.thumb_extent)
            .max(0.0);

        let pointer_along = (if drag.vertical { y } else { x })
            - if drag.vertical {
                drag.track.y
            } else {
                drag.track.x
            }
            - drag.grab;
        let offset_along = if travel > 0.0 && drag.max_offset > 0.0 {
            (pointer_along / travel).clamp(0.0, 1.0) * drag.max_offset
        } else if drag.vertical {
            drag.offset.1
        } else {
            drag.offset.0
        };
        self.scroll_from_bar(drag, offset_along)
    }

    // a press on a bar off its thumb scrolls a page or a line toward the pointer
    pub(crate) fn page_by_bar(&mut self, drag: &ThumbDrag) -> Result<bool, NavigationError> {
        let along = if drag.vertical {
            drag.offset.1
        } else {
            drag.offset.0
        };
        self.scroll_from_bar(drag, (along + drag.page).clamp(0.0, drag.max_offset))
    }

    fn scroll_from_bar(&mut self, drag: &ThumbDrag, along: f32) -> Result<bool, NavigationError> {
        let offset = if drag.vertical {
            (drag.offset.0, along)
        } else {
            (along, drag.offset.1)
        };
        if offset == drag.offset {
            return Ok(false);
        }
        let changed = {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            let changed = page.runtime.set_scroll_offset(drag.node, offset);
            if changed {
                page.runtime
                    .dispatch_scroll(drag.node)
                    .map_err(|error| NavigationError::Script(error.to_string()))?;
            }
            changed
        };
        if self.process_pending_navigation()?.is_some() {
            Ok(true)
        } else {
            Ok(changed)
        }
    }

    // a press on a range input starts dragging its thumb, which centers under a press on the
    // track at once and fires input
    pub(crate) fn press_range(
        &mut self,
        viewport: Size,
        x: f32,
        y: f32,
    ) -> Result<Option<RangeDrag>, NavigationError> {
        let (ux, uy) = self.unzoom_point(x, y);
        let drag = {
            let _fonts = crate::font::use_fonts(
                self.fonts.clone(),
                self.effective_dpr(self.viewport.device_pixel_ratio),
            );
            self.layout(viewport)?.range_drag_at(ux, uy)
        };
        let Some(mut drag) = drag else {
            return Ok(None);
        };
        let page = self.page.as_ref().ok_or(NavigationError::NoPage)?;
        drag.pressed = page.runtime.control_value(drag.node).unwrap_or_default();
        self.drag_range(&drag, x)?;
        Ok(Some(drag))
    }

    pub(crate) fn drag_range(&mut self, drag: &RangeDrag, x: f32) -> Result<bool, NavigationError> {
        let (x, _) = self.unzoom_point(x, 0.0);
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        let changed = page
            .runtime
            .drag_range(drag.node, drag.fraction(x))
            .map_err(|error| NavigationError::Script(error.to_string()))?;
        Ok(self.process_pending_navigation()?.is_some() || changed)
    }

    // the drag ended; change fires if the value moved since the press
    pub(crate) fn release_range(&mut self, drag: &RangeDrag) -> Result<(), NavigationError> {
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        page.runtime
            .release_range(drag.node, &drag.pressed)
            .map_err(|error| NavigationError::Script(error.to_string()))?;
        self.process_pending_navigation()?;
        Ok(())
    }

    // a pointer press or drag over a text control or prose moves or extends its selection;
    // a press that lands on neither clears the document selection
    pub fn select_at(
        &mut self,
        viewport: Size,
        x: f32,
        y: f32,
        extend: bool,
    ) -> Result<bool, NavigationError> {
        let (x, y) = self.unzoom_point(x, y);
        let layout = {
            let _fonts = crate::font::use_fonts(
                self.fonts.clone(),
                self.effective_dpr(self.viewport.device_pixel_ratio),
            );
            self.layout(viewport)?
        };
        if !extend {
            self.selection_unit = None;
        }
        if let Some((node, offset)) = layout.control_text_offset_at(x, y) {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            return page
                .runtime
                .select_control_offset(node, offset, extend)
                .map_err(script_error);
        }
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        let Some((node, offset)) = layout.prose_text_offset_at(x, y, extend) else {
            if !extend {
                page.runtime
                    .clear_document_selection()
                    .map_err(script_error)?;
            }
            return Ok(false);
        };
        let Some(unit) = self.selection_unit.filter(|_| extend) else {
            return page
                .runtime
                .select_prose_offset(node, offset, extend)
                .map_err(script_error);
        };
        // a drag after a multi-click grows by whole units from the clicked one
        let (anchor, focus) = {
            let document = page.document.borrow();
            let Some(position) = document.node_text_offset(node).map(|start| start + offset) else {
                return Ok(false);
            };
            let (word_start, word_end) = if unit.words {
                crate::selection::word_around(&document, node, offset)
                    .unwrap_or((position, position))
            } else {
                (position, position)
            };
            if position < unit.start {
                (unit.end, word_start)
            } else {
                (unit.start, word_end.max(unit.end))
            }
        };
        page.runtime
            .select_document_points(anchor, focus, false)
            .map_err(script_error)?;
        Ok(true)
    }

    // a double click selects the word under the pointer, a triple click its block
    pub fn select_unit_at(
        &mut self,
        viewport: Size,
        x: f32,
        y: f32,
        clicks: u32,
    ) -> Result<bool, NavigationError> {
        let (x, y) = self.unzoom_point(x, y);
        let layout = {
            let _fonts = crate::font::use_fonts(
                self.fonts.clone(),
                self.effective_dpr(self.viewport.device_pixel_ratio),
            );
            self.layout(viewport)?
        };
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        if let Some((node, offset)) = layout.control_text_offset_at(x, y) {
            let value = page.runtime.control_value(node).unwrap_or_default();
            let units = value.encode_utf16().collect::<Vec<_>>();
            let (start, end) = if clicks == 2 {
                crate::text::word_at(&units, offset)
            } else {
                (0, units.len())
            };
            return page
                .runtime
                .select_control_range(node, start, end)
                .map_err(script_error);
        }
        let Some((node, offset)) = layout.prose_text_offset_at(x, y, false) else {
            return Ok(false);
        };
        let bounds = {
            let document = page.document.borrow();
            if clicks == 2 {
                crate::selection::word_around(&document, node, offset)
            } else {
                document
                    .node_text_offset(node)
                    .map(|start| start + offset)
                    .and_then(|position| {
                        crate::selection::ProseText::new(&layout, &document).block_around(position)
                    })
            }
        };
        let Some((start, end)) = bounds else {
            return Ok(false);
        };
        self.selection_unit = Some(SelectionUnit {
            start,
            end,
            words: clicks == 2,
        });
        page.runtime
            .select_document_points(start, end, true)
            .map_err(script_error)?;
        Ok(true)
    }

    // the selected prose as a reader sees it, for the clipboard
    pub fn selected_text(&self, viewport: Size) -> Result<String, NavigationError> {
        let page = self.page.as_ref().ok_or(NavigationError::NoPage)?;
        let Some((anchor, focus)) = page.runtime.document_selection_points() else {
            return Ok(String::new());
        };
        let layout = {
            let _fonts = crate::font::use_fonts(
                self.fonts.clone(),
                self.effective_dpr(self.viewport.device_pixel_ratio),
            );
            self.layout(viewport)?
        };
        let document = page.document.borrow();
        Ok(crate::selection::ProseText::new(&layout, &document)
            .text_between(anchor.min(focus), anchor.max(focus)))
    }

    // copy, select-all and keyboard extension over prose while no text control has focus
    fn prose_key(
        &mut self,
        key: &str,
        modifiers: KeyModifiers,
    ) -> Result<Option<bool>, NavigationError> {
        let command = modifiers.control || modifiers.meta;
        let by_word = crate::script::word_modifier(modifiers);
        let page = self.page.as_ref().ok_or(NavigationError::NoPage)?;
        if (modifiers.alt && !by_word) || page.runtime.focused_text_control() {
            return Ok(None);
        }
        let points = page.runtime.document_selection_points();
        let action = match key {
            "c" | "C" if command && points.is_some_and(|(anchor, focus)| anchor != focus) => {
                ProseKey::Copy
            }
            _ if page.runtime.focused_list_box() => return Ok(None),
            "a" | "A" if command => ProseKey::SelectAll,
            "ArrowLeft" | "ArrowRight" | "Home" | "End" if modifiers.shift && points.is_some() => {
                ProseKey::Extend
            }
            _ => return Ok(None),
        };
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        let dispatch = page
            .runtime
            .dispatch_shortcut_keydown(key, modifiers)
            .map_err(script_error)?;
        if dispatch.default_prevented {
            return Ok(Some(dispatch.handled));
        }
        let viewport = Size {
            width: self.viewport.width,
            height: self.viewport.height,
        };
        if action == ProseKey::Copy {
            let text = self.selected_text(viewport)?;
            if let Some(clipboard) = &self.clipboard_provider {
                clipboard.write_text(&text)?;
            }
            return Ok(Some(true));
        }
        let layout = {
            let _fonts =
                crate::font::use_fonts(self.fonts.clone(), self.viewport.device_pixel_ratio);
            self.layout(viewport)?
        };
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        let selection = {
            let prose = crate::selection::ProseText::new(&layout, &page.document.borrow());
            match (action, points) {
                (ProseKey::SelectAll, _) => prose.bounds(),
                (_, Some((anchor, focus))) => {
                    let forward = matches!(key, "ArrowRight" | "End");
                    // Cmd with an arrow moves to the line edge on macOS
                    let focus = match key {
                        "Home" | "End" => prose.line_edge(focus, forward),
                        _ if by_word => prose.step_word(focus, forward),
                        _ if modifiers.meta && cfg!(target_os = "macos") => {
                            prose.line_edge(focus, forward)
                        }
                        _ => prose.step_character(focus, forward),
                    };
                    Some((anchor, focus))
                }
                _ => None,
            }
        };
        let Some((anchor, focus)) = selection else {
            return Ok(Some(dispatch.handled));
        };
        self.selection_unit = None;
        page.runtime
            .select_document_points(anchor, focus, action == ProseKey::SelectAll)
            .map_err(script_error)?;
        Ok(Some(true))
    }

    // a press or release of button 0 (primary), 1 (auxiliary) or 2 (secondary), which the
    // next pointer events report
    pub fn set_pointer_button(&mut self, button: i16, pressed: bool) {
        if let Some(page) = self.page.as_mut() {
            page.runtime.set_pointer_button(button, pressed);
        }
    }

    pub fn set_pointer_modifiers(&mut self, modifiers: KeyModifiers) {
        self.pointer_modifiers = modifiers;
        if let Some(page) = self.page.as_mut() {
            page.runtime.set_pointer_modifiers(modifiers);
        }
    }

    pub fn pointer_modifiers(&self) -> KeyModifiers {
        self.pointer_modifiers
    }

    pub fn cursor(&self) -> crate::css::Cursor {
        self.cursor
    }

    pub(crate) fn hit_test_element(
        &mut self,
        viewport: Size,
        x: f32,
        y: f32,
    ) -> Result<Option<NodeId>, NavigationError> {
        let (x, y) = self.unzoom_point(x, y);
        let hit = self.input_hit(viewport, x, y)?;
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        let target = page.runtime.pointer_target(hit).map_err(script_error)?;
        Ok(target.or_else(|| page.document.borrow().document_element()))
    }

    // dispatches a w3c-shaped touch event on target, returning (dispatched, default_prevented)
    #[cfg_attr(debug_assertions, inline(never))]
    pub(crate) fn dispatch_touch_event(
        &mut self,
        target: NodeId,
        event_type: &str,
        touches: &[TouchEventPoint],
        changed_touches: &[TouchEventPoint],
        modifiers: KeyModifiers,
    ) -> Result<(bool, bool), NavigationError> {
        use crate::script::NodeArgument;
        const DISPATCH_TOUCH_JS: &str = r#"(function(raw) {
            var data = JSON.parse(raw);
            var nodes = arguments;
            var self = this;
            var makeList = function(items) {
                var list = [];
                for (var i = 0; i < items.length; i++) {
                    var p = items[i];
                    list.push({
                        identifier: p.id,
                        target: nodes[p.t + 1] || self,
                        clientX: p.cx,
                        clientY: p.cy,
                        pageX: p.px,
                        pageY: p.py,
                        screenX: p.cx,
                        screenY: p.cy,
                        radiusX: p.rx,
                        radiusY: p.ry,
                        rotationAngle: p.rot,
                        force: p.force
                    });
                }
                list.item = function(idx) { return idx >= 0 && idx < this.length ? this[idx] : null; };
                return list;
            };
            var touches = makeList(data.touches);
            var changed = makeList(data.changed);
            var targetTouches = [];
            for (var i = 0; i < touches.length; i++) {
                if (touches[i].target === self) targetTouches.push(touches[i]);
            }
            targetTouches.item = function(idx) { return idx >= 0 && idx < this.length ? this[idx] : null; };
            var ev = new Event(data.type, { bubbles: true, cancelable: data.cancelable, composed: true });
            ev.touches = touches;
            ev.changedTouches = changed;
            ev.targetTouches = targetTouches;
            ev.altKey = data.alt;
            ev.ctrlKey = data.ctrl;
            ev.metaKey = data.meta;
            ev.shiftKey = data.shift;
            self.dispatchEvent(ev);
            return !!ev.defaultPrevented;
        })"#;

        let (dispatched, prevented) = {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            let doc_target = {
                let doc = page.document.borrow();
                if doc.contains(target) {
                    Some(target)
                } else {
                    doc.document_element()
                }
            };
            let Some(dispatch_node) = doc_target else {
                return Ok((false, false));
            };
            let (scroll_x, scroll_y) = page.runtime.document_scroll_offset();
            let mut node_list: Vec<NodeId> = Vec::new();
            let mut intern_node = |id: NodeId| -> usize {
                let resolved = if page.document.borrow().contains(id) {
                    id
                } else {
                    dispatch_node
                };
                if let Some(pos) = node_list.iter().position(|&n| n == resolved) {
                    pos
                } else {
                    node_list.push(resolved);
                    node_list.len() - 1
                }
            };
            let encode_list = |pts: &[TouchEventPoint], intern: &mut dyn FnMut(NodeId) -> usize| {
                pts.iter()
                    .map(|p| {
                        let t = intern(p.target);
                        serde_json::json!({
                            "id": p.identifier,
                            "t": t,
                            "cx": p.client_x,
                            "cy": p.client_y,
                            "px": p.client_x + scroll_x,
                            "py": p.client_y + scroll_y,
                            "rx": p.radius_x,
                            "ry": p.radius_y,
                            "rot": p.rotation_angle,
                            "force": p.force,
                        })
                    })
                    .collect::<Vec<_>>()
            };
            let touches_json = encode_list(touches, &mut intern_node);
            let changed_json = encode_list(changed_touches, &mut intern_node);
            let payload = serde_json::json!({
                "type": event_type,
                "cancelable": event_type != "touchcancel",
                "alt": modifiers.alt,
                "ctrl": modifiers.control,
                "meta": modifiers.meta,
                "shift": modifiers.shift,
                "touches": touches_json,
                "changed": changed_json,
            })
            .to_string();
            let mut args = Vec::with_capacity(1 + node_list.len());
            args.push(NodeArgument::Text(payload));
            for node in node_list {
                args.push(NodeArgument::Node(Some(node)));
            }
            let call = page
                .runtime
                .inspector_node_call(dispatch_node, DISPATCH_TOUCH_JS, args)
                .map_err(NavigationError::Script)?;
            (true, call.value.as_bool().unwrap_or(false))
        };
        let navigated = self.process_pending_navigation()?.is_some();
        Ok((dispatched || navigated, prevented))
    }

    pub fn dispatch_at(
        &mut self,
        viewport: Size,
        x: f32,
        y: f32,
        event: &str,
    ) -> Result<bool, NavigationError> {
        let started = std::time::Instant::now();
        let (x, y) = self.unzoom_point(x, y);
        let layout = self.layout(viewport)?;
        let node = self.input_hit(viewport, x, y)?;
        let moved_cursor = (event == "pointermove").then(|| layout.cursor_at(x, y));
        let thumb_changed = event == "pointermove" && {
            let thumb = layout
                .thumb_drag_at(x, y)
                .filter(|drag| drag.page == 0.0)
                .map(|drag| drag.node);
            std::mem::replace(&mut self.hovered_thumb, thumb) != thumb
        };
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        page.runtime.set_pointer_position(x, y);
        let hit = node;
        let node = page.runtime.pointer_target(node).map_err(script_error)?;
        // a press that reaches no element is dropped, so the profile says why, for a lost click
        if event == "pointerdown" {
            self.pressed_at = Some((x, y));
            crate::profile::count(match (hit, node) {
                (None, _) => "input: press hit no box",
                (Some(_), None) => "input: press target given up",
                _ => "input: press reached an element",
            });
        }
        let hover_changed = if event == "pointermove" && self.hovered_node != node {
            let previous = std::mem::replace(&mut self.hovered_node, node);
            page.runtime
                .dispatch_hover_change(previous, node)
                .map_err(|error| NavigationError::Script(error.to_string()))?;
            true
        } else {
            thumb_changed
        };
        if let Some(cursor) = moved_cursor {
            // hover rules can change the cursor, so a hover change reads it from the new styles
            self.cursor = if hover_changed {
                self.layout(viewport)?.cursor_at(x, y)
            } else {
                cursor
            };
        }
        // a press anywhere, even on no element, may close the auto popovers it is outside of
        if event == "pointerdown" {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            let target = node.or_else(|| page.runtime.document().borrow().document_element());
            if let Some(target) = target {
                page.runtime
                    .light_dismiss_popovers(target)
                    .map_err(|error| NavigationError::Script(error.to_string()))?;
            }
        }
        let Some(node) = node else {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            let chosen =
                event == "pointerup" && page.runtime.release_select().map_err(script_error)?;
            return Ok(hover_changed || chosen);
        };
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        let handled = {
            if event == "pointerdown" {
                page.runtime.note_pointer_press();
            }
            page.runtime
                .dispatch_pointer_event(node, event)
                .map_err(|error| NavigationError::Script(error.to_string()))?
        };
        self.last_script_ms
            .set(started.elapsed().as_secs_f64() * 1000.0);
        if self.process_pending_navigation()?.is_some() {
            Ok(true)
        } else {
            Ok(handled || hover_changed)
        }
    }

    pub fn key_down(&mut self, key: &str) -> Result<bool, NavigationError> {
        self.key_down_with_modifiers(key, KeyModifiers::default())
    }

    pub fn key_down_with_modifiers(
        &mut self,
        key: &str,
        modifiers: KeyModifiers,
    ) -> Result<bool, NavigationError> {
        self.key_down_with_code(key, None, modifiers, false)
    }

    // a keydown with the physical key code and auto-repeat flag, when the window reports them
    pub fn key_down_with_code(
        &mut self,
        key: &str,
        code: Option<&str>,
        modifiers: KeyModifiers,
        repeat: bool,
    ) -> Result<bool, NavigationError> {
        let handled = if let Some(handled) = self.prose_key(key, modifiers)? {
            handled
        } else {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            match code {
                Some(code) => page
                    .runtime
                    .key_down_with_code(key, code, modifiers, repeat),
                None => page.runtime.key_down_with_modifiers(key, modifiers),
            }
            .map_err(|error| NavigationError::Script(error.to_string()))?
        };
        if self.process_pending_navigation()?.is_some() {
            return Ok(true);
        }
        let moved = self.move_caret_by_line()?;
        let scrolled = self.scroll_by_key(key, modifiers)?;
        Ok(handled || moved || scrolled)
    }

    // up or down a line in a text area, as its lines were last laid out
    fn move_caret_by_line(&mut self) -> Result<bool, NavigationError> {
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        let Some(line_move) = page.runtime.take_line_move() else {
            return Ok(false);
        };
        let (caret, goal) = page.runtime.field_caret(line_move.node);
        let viewport = Size {
            width: self.viewport.width,
            height: self.viewport.height,
        };
        let (offset, x) = {
            let _fonts = crate::font::use_fonts(
                self.fonts.clone(),
                self.effective_dpr(self.viewport.device_pixel_ratio),
            );
            let layout = self.layout(viewport)?;
            let x = goal.or_else(|| layout.caret_x(line_move.node, caret));
            let offset =
                x.and_then(|x| layout.line_offset(line_move.node, caret, line_move.down, x));
            (offset, x)
        };
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        page.runtime
            .finish_line_move(line_move, offset, x)
            .map_err(script_error)
    }

    // the keys that scroll when the page had no use for them: what the focused element is in,
    // or what the pointer last pressed
    fn scroll_by_key(
        &mut self,
        key: &str,
        modifiers: KeyModifiers,
    ) -> Result<bool, NavigationError> {
        const LINE: f32 = 40.0;
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        if !page.runtime.take_unclaimed_key() || modifiers.alt || modifiers.meta {
            return Ok(false);
        }
        let viewport = Size {
            width: self.viewport.width,
            height: self.viewport.height,
        };
        let screen = viewport.height * 0.875;
        let (delta_x, delta_y) = match key {
            "Home" => (0.0, f32::MIN),
            "End" => (0.0, f32::MAX),
            _ if modifiers.control => return Ok(false),
            "ArrowUp" => (0.0, -LINE),
            "ArrowDown" => (0.0, LINE),
            "ArrowLeft" => (-LINE, 0.0),
            "ArrowRight" => (LINE, 0.0),
            "PageUp" => (0.0, -screen),
            "PageDown" => (0.0, screen),
            " " if modifiers.shift => (0.0, -screen),
            " " => (0.0, screen),
            _ => return Ok(false),
        };
        let focused = page.runtime.active_element();
        let middle = (viewport.width / 2.0, viewport.height / 2.0);
        let (x, y) = match focused {
            Some(node) => self
                .layout(viewport)?
                .find_node_boxes(node)
                .first()
                .map(|found| {
                    (
                        found.rect.x + found.rect.width / 2.0,
                        found.rect.y + found.rect.height / 2.0,
                    )
                }),
            None => self.pressed_at,
        }
        .filter(|&(x, y)| (0.0..viewport.width).contains(&x) && (0.0..viewport.height).contains(&y))
        .unwrap_or(middle);
        self.scroll_at(viewport, x, y, delta_x, delta_y)
    }

    pub(crate) fn press_prevented(&self) -> bool {
        self.page
            .as_ref()
            .is_some_and(|page| page.runtime.press_prevented())
    }

    pub fn key_up(
        &mut self,
        key: &str,
        code: &str,
        modifiers: KeyModifiers,
    ) -> Result<bool, NavigationError> {
        let handled = {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            page.runtime
                .key_up(key, code, modifiers)
                .map_err(|error| NavigationError::Script(error.to_string()))?
        };
        if self.process_pending_navigation()?.is_some() {
            Ok(true)
        } else {
            Ok(handled)
        }
    }

    pub fn insert_text(&mut self, text: &str) -> Result<bool, NavigationError> {
        let handled = {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            page.runtime
                .insert_text(text)
                .map_err(|error| NavigationError::Script(error.to_string()))?
        };
        if self.process_pending_navigation()?.is_some() {
            Ok(true)
        } else {
            Ok(handled)
        }
    }

    // clamps os ime byte offsets to valid utf-8 char boundaries in ascending order
    pub fn sanitize_ime_cursor_utf8(
        text: &str,
        cursor: Option<(usize, usize)>,
    ) -> Option<(usize, usize)> {
        let (raw_a, raw_b) = cursor?;
        let floor_boundary = |mut idx: usize| -> usize {
            if idx > text.len() {
                idx = text.len();
            }
            while idx > 0 && !text.is_char_boundary(idx) {
                idx -= 1;
            }
            idx
        };
        let a = floor_boundary(raw_a);
        let b = floor_boundary(raw_b);
        Some((a.min(b), a.max(b)))
    }

    // converts sanitized utf-8 byte cursor offsets into utf-16 code-unit offsets for dom selection apis
    pub fn ime_cursor_utf8_to_utf16(
        text: &str,
        cursor: Option<(usize, usize)>,
    ) -> Option<(usize, usize)> {
        let (start, end) = Self::sanitize_ime_cursor_utf8(text, cursor)?;
        let start_u16 = text[..start].encode_utf16().count();
        let end_u16 = start_u16 + text[start..end].encode_utf16().count();
        Some((start_u16, end_u16))
    }

    fn find_focused_control_rect(
        layout: &crate::layout::LayoutBox,
        ancestor_offset: (f32, f32),
        out: &mut Option<crate::layout::Rect>,
    ) {
        let rect = crate::layout::visual_rect_for(layout, ancestor_offset);
        if layout.control_focused {
            *out = Some(match *out {
                None => rect,
                Some(prev) => {
                    let x = prev.x.min(rect.x);
                    let y = prev.y.min(rect.y);
                    let right = prev.right().max(rect.right());
                    let bottom = prev.bottom().max(rect.bottom());
                    crate::layout::Rect {
                        x,
                        y,
                        width: (right - x).max(0.0),
                        height: (bottom - y).max(0.0),
                    }
                }
            });
        }
        let offset = crate::layout::visual_offset_for(layout, ancestor_offset);
        for child in &layout.children {
            Self::find_focused_control_rect(child, offset, out);
        }
    }

    pub fn composition_update(
        &mut self,
        text: &str,
        cursor: Option<(usize, usize)>,
    ) -> Result<bool, NavigationError> {
        let cursor = Self::sanitize_ime_cursor_utf8(text, cursor);
        let handled = {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            page.runtime
                .composition_update(text, cursor)
                .map_err(|error| NavigationError::Script(error.to_string()))?
        };
        if self.process_pending_navigation()?.is_some() {
            Ok(true)
        } else {
            Ok(handled)
        }
    }

    // returns the viewport-clamped css bounding box of the focused text control for os ime popups
    pub fn focused_ime_cursor_rect(&mut self, viewport: Size) -> Option<[f32; 4]> {
        if !self.page.as_ref()?.runtime.focused_text_control() {
            return None;
        }
        let tree = self.layout(viewport).ok()?;
        let mut bounds = None;
        Self::find_focused_control_rect(&tree.root, (0.0, 0.0), &mut bounds);
        let rect = bounds?;
        if !rect.x.is_finite()
            || !rect.y.is_finite()
            || !rect.width.is_finite()
            || !rect.height.is_finite()
        {
            return None;
        }
        let max_w = viewport.width.max(1.0);
        let max_h = viewport.height.max(1.0);
        let x = (rect.x * self.zoom).clamp(0.0, (max_w - 1.0).max(0.0));
        let y = (rect.y * self.zoom).clamp(0.0, (max_h - 1.0).max(0.0));
        let w = (rect.width * self.zoom).clamp(1.0, (max_w - x).max(1.0));
        let h = (rect.height * self.zoom).clamp(1.0, (max_h - y).max(1.0));
        Some([x, y, w, h])
    }

    pub fn composition_commit(&mut self, text: &str) -> Result<bool, NavigationError> {
        let handled = {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            page.runtime
                .composition_commit(text)
                .map_err(|error| NavigationError::Script(error.to_string()))?
        };
        if self.process_pending_navigation()?.is_some() {
            Ok(true)
        } else {
            Ok(handled)
        }
    }

    pub fn composition_cancel(&mut self) -> Result<bool, NavigationError> {
        let handled = {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            page.runtime
                .composition_cancel()
                .map_err(|error| NavigationError::Script(error.to_string()))?
        };
        if self.process_pending_navigation()?.is_some() {
            Ok(true)
        } else {
            Ok(handled)
        }
    }

    pub fn blur(&mut self) -> Result<bool, NavigationError> {
        let handled = {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            page.runtime
                .blur_focused()
                .map_err(|error| NavigationError::Script(error.to_string()))?
        };
        if self.process_pending_navigation()?.is_some() {
            Ok(true)
        } else {
            Ok(handled)
        }
    }

    pub fn advance_time(&mut self, milliseconds: u64) -> Result<usize, NavigationError> {
        self.advance(milliseconds, false)
    }

    // the time a live window found gone since its last tick, for which it draws one frame
    pub(crate) fn advance_tick(&mut self, milliseconds: u64) -> Result<usize, NavigationError> {
        self.advance(milliseconds, true)
    }

    fn advance(&mut self, milliseconds: u64, one_frame: bool) -> Result<usize, NavigationError> {
        let started = std::time::Instant::now();
        let executed = {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            let executed = match one_frame {
                true => page.runtime.advance_tick(milliseconds),
                false => page.runtime.advance_time(milliseconds),
            }
            .map_err(|error| NavigationError::Script(error.to_string()))?;
            page.runtime.report_refusals();
            executed
        };
        self.last_script_ms
            .set(started.elapsed().as_secs_f64() * 1000.0);
        self.process_pending_navigation()?;
        Ok(executed)
    }

    pub fn pump(&mut self) -> Result<usize, NavigationError> {
        let started = std::time::Instant::now();
        let processed = {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            let processed = page
                .runtime
                .pump()
                .map_err(|error| NavigationError::Script(error.to_string()))?;
            page.runtime.report_refusals();
            processed
        };
        self.last_script_ms
            .set(started.elapsed().as_secs_f64() * 1000.0);
        self.process_pending_navigation()?;
        Ok(processed)
    }

    pub fn console_logs(&mut self) -> &[String] {
        match &mut self.page {
            Some(page) => {
                page.runtime.report_refusals();
                page.runtime.logs()
            }
            None => &[],
        }
    }

    // the app's policy over its own documents, then any the document declares itself
    fn document_policies(&self, url: &AppUrl, document: &Document) -> Rc<Policies> {
        let mut policies = Policies::default();
        policies.set_self_origin(url.origin());
        if let Some(policy) = &self.content_security_policy {
            let scripts = document.script_elements();
            let stylesheets = document.stylesheet_elements();
            let inline = scripts
                .iter()
                .filter_map(|(_, source)| match source {
                    ScriptSource::Inline(text)
                    | ScriptSource::InlineModule(text)
                    | ScriptSource::ImportMap(text) => Some(text.as_str()),
                    _ => None,
                })
                .chain(stylesheets.iter().filter_map(|(_, source)| match source {
                    StylesheetSource::Inline(text) => Some(text.as_str()),
                    StylesheetSource::External(_) | StylesheetSource::Cssom(_) => None,
                }));
            policies.add_bundled(policy, inline);
        }
        for policy in document.meta_policies() {
            policies.add(&policy);
        }
        Rc::new(policies)
    }

    // the node a pointer at the point lands on, looking through inert content
    fn input_hit(&self, viewport: Size, x: f32, y: f32) -> Result<Option<NodeId>, NavigationError> {
        let layout = self.layout(viewport)?;
        Ok(match &self.page {
            Some(page) => {
                let document = page.document.borrow();
                layout.hit_test_where(x, y, |node| crate::layout::is_inert(&document, node))
            }
            None => layout.hit_test(x, y),
        })
    }

    pub fn layout(&self, viewport: Size) -> Result<Rc<LayoutDocument>, NavigationError> {
        let _profile = crate::profile::scope("frame: layout");
        let started = std::time::Instant::now();
        let viewport = self.effective_viewport(viewport);
        let (layout, cached) = self.layout_inner(viewport)?;
        if !cached {
            self.last_layout_ms
                .set(started.elapsed().as_secs_f64() * 1000.0);
        }
        Ok(layout)
    }

    fn layout_inner(&self, viewport: Size) -> Result<(Rc<LayoutDocument>, bool), NavigationError> {
        let page = self.page.as_ref().ok_or(NavigationError::NoPage)?;
        let eff_dpr = self.effective_dpr(self.viewport.device_pixel_ratio);
        let stylesheet = &self.stylesheet(page);
        let document = page.document.clone();
        let document = document.borrow();
        let mut style_state = page.runtime.style_state(self.hovered_node);
        style_state.hovered_part = self.hovered_part();
        style_state.viewport_width = viewport.width;
        style_state.viewport_height = viewport.height;
        style_state.color_scheme = self.preferences.color_scheme;
        style_state.reduced_motion = self.preferences.reduced_motion;
        style_state.forced_colors = self.preferences.forced_colors;
        style_state.clock = page.runtime.now();
        {
            let extras = &page.layout_inputs.borrow().extras;
            style_state.transitions = extras.transitions.clone();
            style_state.animation_clocks = extras.animation_clocks.clone();
        }
        let _fonts = crate::font::use_fonts(self.fonts.clone(), eff_dpr);
        // found once per change to the document's elements, not walked for on every frame
        let lists = page.runtime.element_lists();
        if !lists[2].is_empty() || !lists[3].is_empty() || !lists[4].is_empty() {
            let mut image_sizes = BTreeMap::new();
            if let Some(base) = self.current_url.as_ref() {
                let _profile = crate::profile::scope("frame: images");
                for &node in &lists[4] {
                    if page.runtime.image_deferred(node) {
                        continue;
                    }
                    let (source, density) = page
                        .runtime
                        .chosen_image_source(node)
                        .or_else(|| document.attribute(node, "src").map(|src| (src, 1.0)))
                        .unzip();
                    let image = source.and_then(|source| self.image_for(page, base, source));
                    if let (Some(image), Some(density)) = (image, density) {
                        image_sizes.insert(node, image.natural(density));
                    }
                }
            }
            for &node in &lists[2] {
                let size = crate::script::canvas_size(&document, node);
                image_sizes.insert(node, Natural::of(size));
            }
            for &node in &lists[3] {
                image_sizes.insert(node, Natural::of(page.runtime.video_size(node)));
            }
            style_state.image_sizes = Shared::from_value(image_sizes);
        }
        style_state.container_sizes = self.container_sizes.borrow().clone();
        let mut keyed_state = style_state.clone();
        // a page with nothing in motion lays out the same at any clock time
        if page.animation_wake.get().is_none() && keyed_state.transitions.is_empty() {
            keyed_state.clock = 0;
        }
        let mut key = LayoutKey {
            document: (
                self.current_document_id,
                Rc::as_ptr(&page.document),
                document.version(),
            ),
            stylesheet: SheetIdentity::of(stylesheet),
            viewport,
            scale: eff_dpr,
            state: keyed_state,
            selections: page.runtime.prose_selections(),
        };
        if let Some(cached) = self.layout_cache.borrow().as_ref()
            && cached.key == key
        {
            self.maybe_rest_layout_caches(style_state.clock);
            return Ok((cached.layout.clone(), true));
        }
        if let Some(cached) = self.layout_cache.borrow().as_ref() {
            cached.key.count_differences(&key);
        }
        let scrolled = self.layout_cache.borrow().as_ref().and_then(|cached| {
            let last = &cached.key;
            let scroll_only = last.document == key.document
                && last.stylesheet == key.stylesheet
                && last.viewport == key.viewport
                && last.scale == key.scale
                && last.selections == key.selections
                && last.state.eq_ignoring_scroll(&key.state);
            scroll_only
                .then(|| crate::layout::rescroll(&cached.layout, &key.state.scroll_offsets))?
                .map(|layout| (Rc::new(layout), cached.motion.clone(), cached.generation))
        });
        if let Some((layout, motion, generation)) = scrolled {
            *self.layout_cache.borrow_mut() = Some(CachedLayout {
                key,
                layout: layout.clone(),
                motion,
                generation,
            });
            return Ok((layout, false));
        }
        // an animation that steps, or one waiting out its delay, shows the same values until the
        // time it said it next changes, so the last layout stands until then
        let unchanged_until_wake = self.layout_cache.borrow().as_ref().and_then(|cached| {
            let last = &cached.key;
            let wake = page.animation_wake.get()?;
            let clock = last.state.clock;
            let same_but_clock = last.document == key.document
                && last.stylesheet == key.stylesheet
                && last.viewport == key.viewport
                && last.scale == key.scale
                && last.selections == key.selections
                && key.state.transitions.is_empty()
                && last.state.eq_ignoring_clock(&key.state);
            (same_but_clock && clock <= key.state.clock && key.state.clock < wake)
                .then(|| cached.layout.clone())
        });
        if let Some(layout) = unchanged_until_wake {
            self.maybe_rest_layout_caches(style_state.clock);
            return Ok((layout, true));
        }
        page.populate_custom_properties(&document, &mut style_state);
        let repainted = self.layout_cache.borrow().as_ref().and_then(|cached| {
            let last = &cached.key;
            let clock = last.state.clock;
            let clock_only = last.document == key.document
                && last.stylesheet == key.stylesheet
                && last.viewport == key.viewport
                && last.scale == key.scale
                && last.selections == key.selections
                && last.state.eq_ignoring_clock(&key.state);
            let nodes = cached.motion.as_ref().filter(|_| clock_only)?;
            let last_state = StyleState {
                clock,
                ..style_state.clone()
            };
            crate::layout::repaint_motion(
                &document,
                stylesheet,
                viewport,
                [&last_state, &style_state],
                (nodes, &cached.layout),
            )
            .map(|layout| (layout, cached.motion.clone()))
        });
        if let Some((layout, motion)) = repainted {
            page.animation_wake.set(
                crate::css::take_animation_wake()
                    .map(|delay| style_state.clock.saturating_add(delay)),
            );
            let layout = Rc::new(layout);
            *self.layout_cache.borrow_mut() = Some(CachedLayout {
                key,
                layout: layout.clone(),
                motion,
                generation: next_generation(),
            });
            self.maybe_rest_layout_caches(style_state.clock);
            return Ok((layout, false));
        }
        // a script that read a box since the document last changed has made this layout already
        let sheet_id = SheetIdentity::of(stylesheet);
        let measured =
            page.runtime
                .measured_layout(document.version(), sheet_id.clone(), &style_state);
        let reused = measured.is_some();
        let (mut layout, motion, wake_at, timeless) = match measured {
            Some((layout, wake_at, motion)) => {
                crate::profile::count("frame: layout taken from a script read");
                let timeless = wake_at.is_none() && style_state.transitions.is_empty();
                (layout, motion, wake_at, timeless)
            }
            None => {
                let reported = crate::css::clock_reads();
                crate::css::take_animation_wake();
                crate::css::record_motion();
                let mut layout = build_layout(&document, stylesheet, viewport, &style_state);
                // container queries read sizes from a layout, so a change in them lays out once more
                if stylesheet.reads_container_sizes() {
                    let measured = Shared::from_value(crate::layout::take_layout_containers());
                    if measured != style_state.container_sizes {
                        style_state.container_sizes = measured;
                        if stylesheet.has_container_queries() {
                            page.populate_custom_properties(&document, &mut style_state);
                            layout = build_layout(&document, stylesheet, viewport, &style_state);
                        }
                    }
                }
                let motion = crate::css::take_motion();
                let wake_at = crate::css::take_animation_wake()
                    .map(|delay| style_state.clock.saturating_add(delay));
                let timeless =
                    crate::css::clock_reads() == reported && style_state.transitions.is_empty();
                (Rc::new(layout), motion, wake_at, timeless)
            }
        };
        if stylesheet.reads_container_sizes() {
            *self.container_sizes.borrow_mut() = style_state.container_sizes.clone();
        }
        page.animation_wake.set(wake_at);
        // keep the cached key aligned with the animation wake discovered by this layout
        key.state.clock =
            if page.animation_wake.get().is_none() && style_state.transitions.is_empty() {
                0
            } else {
                style_state.clock
            };
        key.state.container_sizes = style_state.container_sizes.clone();
        page.layout_inputs.borrow_mut().extras = StyleState {
            hovered: self.hovered_node,
            hovered_part: style_state.hovered_part,
            color_scheme: style_state.color_scheme,
            reduced_motion: style_state.reduced_motion,
            forced_colors: style_state.forced_colors,
            transitions: style_state.transitions.clone(),
            animation_clocks: style_state.animation_clocks.clone(),
            image_sizes: style_state.image_sizes.clone(),
            container_sizes: style_state.container_sizes.clone(),
            ..StyleState::default()
        };
        if layout.prose_selections != key.selections {
            Rc::make_mut(&mut layout).prose_selections = key.selections.clone();
        }
        if let Some(base) = self.current_url.as_ref() {
            self.attach_image_layers(page, base, &document, &mut layout);
        }
        let layout_clock = style_state.clock;
        if !reused {
            page.runtime.adopt_measured_layout(
                document.version(),
                sheet_id,
                style_state,
                timeless,
                wake_at,
                motion.clone(),
                layout.clone(),
            );
        }
        self.last_full_layout
            .set(Some((std::time::Instant::now(), layout_clock)));
        *self.layout_cache.borrow_mut() = Some(CachedLayout {
            key,
            layout: layout.clone(),
            motion,
            generation: next_generation(),
        });
        Ok((layout, false))
    }

    pub fn paint(&self, viewport: Size) -> Result<Arc<Canvas>, NavigationError> {
        self.paint_scaled(viewport, 1.0)
    }

    fn rest_layout_caches(&self) {
        self.last_full_layout.set(None);
        crate::layout::forget_kept_answers();
        crate::css::forget_custom_property_passes();
        if let Some(page) = self.page.as_ref() {
            self.stylesheet(page).forget_cascades();
        }
    }

    // release layout and cascade caches after five idle layout seconds even while paint-only
    // animations keep producing frames so host rest() never fires
    fn maybe_rest_layout_caches(&self, clock: u64) {
        const LAYOUT_REST_AFTER: std::time::Duration = std::time::Duration::from_secs(5);
        const LAYOUT_REST_CLOCK_MS: u64 = 5_000;
        if let Some((at, layout_clock)) = self.last_full_layout.get()
            && at.elapsed() >= LAYOUT_REST_AFTER
            && clock.saturating_sub(layout_clock) >= LAYOUT_REST_CLOCK_MS
        {
            self.rest_layout_caches();
            crate::paint::forget_layers();
            crate::release_memory();
        }
    }

    // drops what is held only to make the next frame cheaper while frames follow each
    // other closely: the cached layout/paint state and layout answers kept from the last frame
    pub(crate) fn rest(&self) {
        self.layout_cache.borrow_mut().take();
        self.painted.borrow_mut().take();
        self.rest_layout_caches();
        crate::paint::forget_backdrop();
        crate::paint::forget_layers();
        crate::release_memory();
    }

    pub(crate) fn trim_runtime(&mut self) {
        self.rest();
        self.fonts.trim_caches();
        if let Some(page) = self.page.as_mut() {
            page.runtime.rest();
        }
        crate::release_memory();
        crate::trim_idle_memory();
    }

    pub fn paint_scaled(
        &self,
        viewport: Size,
        device_pixel_ratio: f32,
    ) -> Result<Arc<Canvas>, NavigationError> {
        self.paint_planes(viewport, device_pixel_ratio, false)
            .map(|(canvas, _)| canvas)
    }

    // with planes, a video a presenter can show under the canvas comes back as its frame and
    // where it goes, and the canvas leaves its box transparent
    // the canvas colour of the layout last made, for the window to show past a frame of an
    // earlier size
    pub(crate) fn canvas_color(&self) -> [u8; 3] {
        self.layout_cache
            .borrow()
            .as_ref()
            .map_or([255, 255, 255], |cached| {
                crate::paint::canvas_color(&cached.layout.root)
            })
    }

    pub(crate) fn paint_planes(
        &self,
        viewport: Size,
        device_pixel_ratio: f32,
        planes: bool,
    ) -> Result<(Arc<Canvas>, Vec<crate::paint::PlaneFrame>), NavigationError> {
        let _profile = crate::profile::scope("frame: paint");
        let layout = self.layout(viewport)?;
        let started = std::time::Instant::now();
        let device_pixel_ratio = self.effective_dpr(device_pixel_ratio);
        let mut canvases = self
            .page
            .as_ref()
            .map(|page| {
                let mut layers = page.runtime.canvas_layers();
                layers.extend(page.runtime.video_layers());
                layers.extend(animated_layers(page, &layout));
                layers
            })
            .unwrap_or_default();
        let _fonts = crate::font::use_fonts(self.fonts.clone(), device_pixel_ratio);
        let generation = self
            .layout_cache
            .borrow()
            .as_ref()
            .map_or(0, |cached| cached.generation);
        let mut painted = self.painted.borrow_mut();
        let reusable = |last: &Painted| {
            last.scale == device_pixel_ratio
                && last.planes == planes
                && Rc::ptr_eq(&last.fonts, &self.fonts)
        };
        let scrolled = painted
            .as_ref()
            .filter(|last| {
                reusable(last)
                    && last.generation == generation
                    && last.canvases.len() == canvases.len()
                    && last.canvases.iter().zip(&canvases).all(|(before, after)| {
                        before.node == after.node
                            && before.background == after.background
                            && Arc::ptr_eq(&before.image, &after.image)
                    })
            })
            .and_then(|last| crate::paint::scroll_repaint(&last.canvas, &last.layout, &layout));
        let damage = match painted.as_ref() {
            _ if scrolled.is_some() => crate::paint::Damage::Nothing,
            Some(last) if reusable(last) => crate::paint::damage(
                (&last.layout, &last.canvases),
                (&layout, &canvases),
                last.canvas.planes(),
            ),
            _ => crate::paint::Damage::Everything,
        };
        let base = if self.see_through {
            crate::css::Color::transparent()
        } else {
            crate::paint::BASE
        };
        let (mut canvas, mut spare, behind) = match (damage, painted.take()) {
            (crate::paint::Damage::Nothing, Some(mut last)) => match scrolled {
                Some(plan) => {
                    crate::paint::scroll(Arc::make_mut(&mut last.canvas), plan, &layout, &canvases);
                    (last.canvas, None, Vec::new())
                }
                None => (last.canvas, last.spare, last.behind),
            },
            (crate::paint::Damage::Areas(areas), Some(mut last)) => {
                let shown = last.canvas.revision().id;
                let spare = last
                    .spare
                    .take()
                    .filter(|spare| Arc::strong_count(spare) == 1);
                if let Some(canvas) = Arc::get_mut(&mut last.canvas) {
                    crate::paint::repaint_areas(canvas, &layout, &canvases, &areas);
                    (last.canvas, None, Vec::new())
                } else if let Some(mut spare) = spare {
                    // the frame before the last is let go of by now, so it catches up and
                    // the two swap
                    crate::paint::repaint_behind(
                        Arc::make_mut(&mut spare),
                        &layout,
                        &canvases,
                        (&last.behind, &areas),
                        shown,
                    );
                    (spare, Some(last.canvas), areas)
                } else {
                    let held = last.canvas.clone();
                    let canvas = Arc::make_mut(&mut last.canvas);
                    crate::paint::repaint_areas(canvas, &layout, &canvases, &areas);
                    (last.canvas, Some(held), areas)
                }
            }
            _ => (
                Arc::new(crate::paint::paint_frame(
                    &layout,
                    &canvases,
                    device_pixel_ratio,
                    planes,
                    base,
                )),
                None,
                Vec::new(),
            ),
        };
        let unread = |layer: &ImageLayer, canvas: &Canvas| {
            layer.image.pixels.len() < layer.image.width as usize * layer.image.height as usize
                && !canvas.planes().iter().any(|plane| plane.node == layer.node)
        };
        if let Some(page) = &self.page
            && canvases.iter().any(|layer| unread(layer, &canvas))
        {
            for layer in &mut canvases {
                if unread(layer, &canvas)
                    && let Some(image) = page.runtime.video_content(layer.node)
                {
                    layer.image = image;
                }
            }
            canvas = Arc::new(crate::paint::paint_frame(
                &layout,
                &canvases,
                device_pixel_ratio,
                planes,
                base,
            ));
            spare = None;
        }
        let shown = canvas
            .planes()
            .iter()
            .filter_map(|plane| {
                let layer = canvases
                    .iter()
                    .find(|layer| layer.node == plane.node && layer.background.is_none())?;
                let surface = self.page.as_ref()?.runtime.video_surface(plane.node);
                Some((plane.clone(), layer.image.clone(), surface))
            })
            .collect();
        if let Some(page) = &self.page {
            page.runtime.mark_planes(canvas.planes());
        }
        *painted = Some(Painted {
            layout,
            canvases,
            scale: device_pixel_ratio,
            fonts: self.fonts.clone(),
            canvas: canvas.clone(),
            spare,
            behind,
            planes,
            generation,
        });
        // the highlight and a select's menu go on a copy, so the kept frame repaints and scrolls
        // without them
        let canvas = match self.inspection.fills() {
            Some(fills) => Arc::new(canvas.overlaid(fills)),
            None => canvas,
        };
        let canvas = match self.page.as_ref().and_then(|page| page.menu.as_ref()) {
            Some(menu) => Arc::new(menu.drawn_over(&canvas, device_pixel_ratio)),
            None => canvas,
        };
        self.last_paint_ms
            .set(started.elapsed().as_secs_f64() * 1000.0);
        self.frame_count
            .set(self.frame_count.get().saturating_add(1));
        Ok((canvas, shown))
    }

    pub fn describe(&self, viewport: Size) -> Result<String, NavigationError> {
        Ok(self.layout(viewport)?.describe())
    }

    // renders the active document as a multi-page pdf 1.4 byte stream without mutating viewport
    pub fn print_pdf(&mut self, options: crate::host::PrintOptions) -> Result<Vec<u8>, String> {
        let _ = self.pump();
        let orig = self.viewport;
        let orig_size = Size {
            width: orig.width,
            height: orig.height,
        };
        let doc = crate::host::render_browser_print_pages(self, options);
        self.set_viewport(orig_size, orig.device_pixel_ratio);
        if orig_size.width > 0.0 && orig_size.height > 0.0 {
            let _ = self.layout(orig_size);
        }
        crate::host::encode_pdf(&doc?)
    }

    // active document, stylesheet, fonts, and raw sheet texts for paged print rendering
    pub(crate) fn print_inputs(&self) -> Result<PrintInputs, NavigationError> {
        let page = self.page.as_ref().ok_or(NavigationError::NoPage)?;
        let stylesheet = self.stylesheet(page);
        let sheet_texts = page
            .layout_inputs
            .borrow()
            .sheets
            .iter()
            .map(|(_, text)| text.clone())
            .collect();
        Ok(PrintInputs {
            document: page.document.clone(),
            stylesheet,
            fonts: self.fonts.clone(),
            sheet_texts,
        })
    }

    // paints one paginated layout page with this browser's fonts, images, and dynamic layers
    pub(crate) fn paint_print_page(
        &self,
        layout: LayoutDocument,
        render_scale: f32,
        base: crate::css::Color,
    ) -> Result<Canvas, NavigationError> {
        let page = self.page.as_ref().ok_or(NavigationError::NoPage)?;
        let document = page.document.borrow();
        let mut rc = Rc::new(layout);
        if let Some(base_url) = self.current_url.as_ref() {
            self.attach_image_layers(page, base_url, &document, &mut rc);
        }
        let mut canvases = page.runtime.canvas_layers();
        canvases.extend(page.runtime.video_layers());
        canvases.extend(animated_layers(page, &rc));
        let _fonts = crate::font::use_fonts(self.fonts.clone(), render_scale);
        Ok(crate::paint::paint_frame(
            &rc,
            &canvases,
            render_scale,
            false,
            base,
        ))
    }

    fn attach_image_layers(
        &self,
        page: &Page,
        base: &AppUrl,
        document: &Document,
        layout: &mut Rc<LayoutDocument>,
    ) {
        let mut sources = Vec::new();
        collect_image_sources(&layout.root, &mut sources);
        if sources.is_empty() {
            if !layout.images.is_empty() {
                Rc::make_mut(layout).images.clear();
            }
            return;
        }
        let mut images = Vec::with_capacity(sources.len());
        for (node, background) in sources {
            let reference = match background {
                Some(source) => crate::image::image_source_url(source).map(|url| url.to_string()),
                None if page.runtime.image_deferred(node) => None,
                None => page
                    .runtime
                    .chosen_image_source(node)
                    .map(|(reference, _)| reference)
                    .or_else(|| document.attribute(node, "src"))
                    .map(str::to_string),
            };
            let Some(image) =
                reference.and_then(|reference| self.image_for(page, base, &reference))
            else {
                continue;
            };
            images.push(ImageLayer {
                node,
                image,
                background,
            });
        }
        if layout.images != images {
            Rc::make_mut(layout).images = images;
        }
    }

    // decodes an image reference once per document, from data: URLs or app-origin resources
    fn image_for(&self, page: &Page, base: &AppUrl, reference: &str) -> Option<Arc<Image>> {
        let reference = reference.trim();
        let base = &page.runtime.document_base().unwrap_or_else(|| base.clone());
        let key = crate::script::image_key(base, reference)?;
        if let Some(cached) = page.runtime.image_cache().borrow().get(&key) {
            return cached.clone();
        }
        let _profile = crate::profile::scope("image: fetch and decode");
        let policies = page.document.borrow().content_security_policy().clone();
        let permitted =
            |url: &str| policies.permits(policies.url(Directive::Img, url, Initiator::default()));
        let held = crate::image::decode_data_url(&key).or_else(|| page.runtime.object_url(&key));
        let encoded = if let Some((mime_type, bytes)) = held {
            permitted(&key).then_some((mime_type, bytes))
        } else {
            base.resolve(reference)
                .ok()
                .filter(|url| permitted(&url.to_string()))
                .and_then(|url| self.load_subresource(&url).ok())
                .map(|resource| (resource.mime_type.clone(), resource.body().to_vec()))
        };
        let decoded = encoded
            .as_ref()
            .and_then(|(mime_type, bytes)| crate::image::decode_image(bytes, mime_type).ok())
            .map(Arc::new);
        if let (Some((_, bytes)), Some(image)) = (&encoded, &decoded)
            && let Some(animation) =
                crate::animated::Animation::new(bytes, image.clone(), page.runtime.now())
        {
            page.animated.borrow_mut().push(animation);
        }
        page.runtime
            .image_cache()
            .borrow_mut()
            .insert(key, decoded.clone());
        decoded
    }

    fn activate_node(&mut self, node: NodeId) -> Result<bool, NavigationError> {
        let started = std::time::Instant::now();
        let handled = {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            // a click the host makes for its user activates the page as a press would
            page.runtime.note_activation();
            page.runtime
                .click_node(node)
                .map_err(|error| NavigationError::Script(error.to_string()))?
        };
        self.last_script_ms
            .set(started.elapsed().as_secs_f64() * 1000.0);
        if self.process_pending_navigation()?.is_some() {
            Ok(true)
        } else {
            Ok(handled)
        }
    }

    fn process_pending_navigation(&mut self) -> Result<Option<NavigationStatus>, NavigationError> {
        self.persist_storage()?;
        self.follow_pending_navigations(0)
    }

    fn follow_pending_navigations(
        &mut self,
        redirect_depth: usize,
    ) -> Result<Option<NavigationStatus>, NavigationError> {
        let mut status = None;
        while let Some(request) = self
            .page
            .as_mut()
            .ok_or(NavigationError::NoPage)?
            .runtime
            .take_navigation_request()
        {
            status = Some(self.follow_navigation(request, redirect_depth)?);
        }
        Ok(status)
    }

    fn persist_storage(&self) -> Result<(), NavigationError> {
        self.local_storage
            .borrow()
            .persist()
            .map_err(|error| NavigationError::Storage(error.to_string()))?;
        for storage in self.web_local_storages.borrow().values() {
            storage
                .borrow()
                .persist()
                .map_err(|error| NavigationError::Storage(error.to_string()))?;
        }
        Ok(())
    }

    fn follow_navigation(
        &mut self,
        request: NavigationRequest,
        redirect_depth: usize,
    ) -> Result<NavigationStatus, NavigationError> {
        if redirect_depth >= MAX_NAVIGATION_REDIRECTS {
            return Err(NavigationError::NavigationLoop);
        }
        match request {
            NavigationRequest::Navigate {
                reference,
                replace_history,
            } => {
                let base = self.current_url.clone().ok_or(NavigationError::NoPage)?;
                // a javascript: link stays on the page, as void(0) and friends ask
                if reference
                    .trim_start()
                    .get(..11)
                    .is_some_and(|scheme| scheme.eq_ignore_ascii_case("javascript:"))
                {
                    return Ok(NavigationStatus::Loaded);
                }
                // the page stays where it is and a link out of the app opens outside it
                if !self.web_mode
                    && outside_app(&reference)
                    && let Some(opener) = &self.link_opener
                {
                    opener.open(reference.trim());
                    return Ok(NavigationStatus::Loaded);
                }
                let url = base.resolve(&reference)?;
                let commit = if replace_history {
                    HistoryCommit::Replace {
                        state: "null".to_string(),
                    }
                } else {
                    HistoryCommit::Push {
                        state: "null".to_string(),
                    }
                };
                self.navigate_url(url, commit, redirect_depth + 1)
            }
            NavigationRequest::Submit { request } => self.navigate_request(
                request.with_top_level(true),
                HistoryCommit::Push {
                    state: "null".to_string(),
                },
                redirect_depth + 1,
            ),
            NavigationRequest::PushState { reference, state } => {
                self.apply_state_navigation(reference, state, false)?;
                Ok(NavigationStatus::Loaded)
            }
            NavigationRequest::ReplaceState { reference, state } => {
                self.apply_state_navigation(reference, state, true)?;
                Ok(NavigationStatus::Loaded)
            }
            NavigationRequest::Traverse { delta } => self.traverse_history(delta),
            // window.open: a page outside the app opens in the host's handler; the app has one
            // window per page, so an app page opens nowhere new
            NavigationRequest::Open { reference } => {
                if self.web_mode {
                    let trimmed = reference.trim();
                    if !trimmed.is_empty()
                        && !trimmed
                            .get(..11)
                            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("javascript:"))
                        && let Some(opener) = &self.link_opener
                    {
                        let target = self
                            .current_url
                            .as_ref()
                            .and_then(|base| base.resolve(trimmed).ok())
                            .map(|url| url.to_string())
                            .unwrap_or_else(|| trimmed.to_string());
                        opener.open(&target);
                    }
                } else if outside_app(&reference)
                    && let Some(opener) = &self.link_opener
                {
                    opener.open(reference.trim());
                }
                Ok(NavigationStatus::Loaded)
            }
        }
    }

    fn apply_state_navigation(
        &mut self,
        reference: String,
        state: String,
        replace_history: bool,
    ) -> Result<(), NavigationError> {
        let base = self.current_url.clone().ok_or(NavigationError::NoPage)?;
        let url = base.resolve(&reference)?;
        let document_id = self.current_document_id.ok_or(NavigationError::NoPage)?;
        {
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            page.runtime.set_location(url.clone());
            page.runtime
                .set_history_state_serialized(&state)
                .map_err(|error| NavigationError::Script(error.to_string()))?;
        }
        let commit = if replace_history {
            HistoryCommit::Replace { state }
        } else {
            HistoryCommit::Push { state }
        };
        self.commit_navigation(url, commit, document_id);
        Ok(())
    }

    fn traverse_history(&mut self, delta: isize) -> Result<NavigationStatus, NavigationError> {
        let current = self.history_index.ok_or(NavigationError::NoPage)?;
        let target = current as isize + delta;
        if target < 0 || target >= self.history.len() as isize {
            return Ok(NavigationStatus::Loaded);
        }
        let target = target as usize;
        let url = self.history[target].clone();
        let state = self.history_states[target].clone();
        let document_id = self.history_document_ids[target];
        // history.go(0) and location.reload() load the current entry again
        if delta != 0 && self.current_document_id == Some(document_id) {
            self.history_index = Some(target);
            let old = self.current_url.replace(url.clone());
            {
                let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
                page.runtime.set_location(url);
                page.runtime
                    .set_history_position(self.history.len(), target);
                page.runtime
                    .set_history_state_serialized(&state)
                    .map_err(|error| NavigationError::Script(error.to_string()))?;
                page.runtime
                    .dispatch_popstate(&state)
                    .map_err(|error| NavigationError::Script(error.to_string()))?;
                if let Some(old) = old {
                    page.runtime
                        .traverse_to_fragment(&old)
                        .map_err(|error| NavigationError::Script(error.to_string()))?;
                }
            }
            self.process_pending_navigation()?;
            return Ok(NavigationStatus::Loaded);
        }
        self.navigate_url(
            url,
            HistoryCommit::Traverse {
                index: target,
                state,
            },
            0,
        )
    }

    fn allocate_document_id(&mut self) -> u64 {
        let document_id = self.next_document_id;
        self.next_document_id = self.next_document_id.saturating_add(1);
        document_id
    }

    fn commit_new_document(&mut self, url: AppUrl, commit: HistoryCommit) {
        let document_id = self.allocate_document_id();
        self.commit_navigation(url, commit, document_id);
    }

    fn commit_navigation(&mut self, url: AppUrl, commit: HistoryCommit, document_id: u64) {
        match commit {
            HistoryCommit::Push { state } => {
                let next = self.history_index.map_or(0, |index| index + 1);
                self.history.truncate(next);
                self.history_states.truncate(next);
                self.history_document_ids.truncate(next);
                self.history.push(url.clone());
                self.history_states.push(state);
                self.history_document_ids.push(document_id);
                self.history_index = Some(next);
            }
            HistoryCommit::Replace { state } => {
                if let Some(index) = self.history_index {
                    self.history[index] = url.clone();
                    self.history_states[index] = state;
                    self.history_document_ids[index] = document_id;
                } else {
                    self.history.push(url.clone());
                    self.history_states.push(state);
                    self.history_document_ids.push(document_id);
                    self.history_index = Some(0);
                }
            }
            HistoryCommit::Traverse { index, state } => {
                self.history[index] = url.clone();
                self.history_states[index] = state;
                self.history_document_ids[index] = document_id;
                self.history_index = Some(index);
            }
        }
        self.current_url = Some(url.clone());
        self.current_document_id = Some(document_id);
        let history_length = self.history.len();
        let history_index = self.history_index.unwrap_or(0);
        if let Some(page) = self.page.as_mut() {
            page.runtime
                .set_history_position(history_length, history_index);
        }
    }

    // a script that fails to load or run is reported and the rest of the page goes on, as in
    // browsers
    // html is the document's source while a debugger may want to know where in it each
    // script was written
    fn execute_scripts(
        &self,
        page: &AppUrl,
        html: Option<&str>,
        sources: &[(NodeId, Option<String>, ScriptSource)],
        // how many sources run before the parser is done, the rest after
        blocking: usize,
        policies: &Policies,
        runtime: &mut ScriptRuntime,
    ) {
        let base = &document_base(page, &runtime.document().borrow());
        let mut module_loader = PackagedModuleLoader {
            resources: &self.resources,
            provider: self.resource_provider.as_deref(),
            policies,
        };
        // modules run after classic scripts, so each kind keeps its own place in the source
        let mut cursors = [0, 0];
        for (index, (node, nonce, source)) in sources.iter().enumerate() {
            if index == blocking
                && let Err(error) = runtime.become_interactive()
            {
                runtime.report(format!("page load events failed: {error}"));
            }
            let element = Initiator {
                nonce: nonce.as_deref(),
                parser_inserted: true,
            };
            if let Some(html) = html {
                let origin = match source {
                    ScriptSource::Inline(text) | ScriptSource::InlineModule(text) => {
                        let cursor = &mut cursors
                            [usize::from(matches!(source, ScriptSource::InlineModule(_)))];
                        html.get(*cursor..)
                            .and_then(|rest| rest.find(text.as_str()))
                            .map(|found| {
                                *cursor += found + text.len();
                                let (line, column) = place_in(html, *cursor - text.len());
                                (page.to_string(), line, column)
                            })
                    }
                    ScriptSource::External(reference) => base
                        .resolve(reference)
                        .ok()
                        .map(|url| (url.to_string(), 0, 0)),
                    _ => None,
                };
                if let Some((url, line, column)) = origin {
                    runtime.set_script_origin(url, line, column);
                }
            }
            let classic = matches!(source, ScriptSource::Inline(_) | ScriptSource::External(_));
            runtime.set_current_script(classic.then_some(*node));
            if let Err(error) =
                self.execute_script(base, source, element, &mut module_loader, runtime)
            {
                runtime.report(format!("script failed to load: {error}"));
            }
            runtime.set_current_script(None);
            runtime.clear_script_origin();
        }
    }

    fn execute_script(
        &self,
        base: &AppUrl,
        source: &ScriptSource,
        element: Initiator,
        module_loader: &mut PackagedModuleLoader,
        runtime: &mut ScriptRuntime,
    ) -> Result<(), NavigationError> {
        let policies = module_loader.policies;
        let check = match source {
            ScriptSource::Inline(text)
            | ScriptSource::InlineModule(text)
            | ScriptSource::ImportMap(text) => {
                policies.inline(Directive::ScriptElem, text, element)
            }
            ScriptSource::External(reference) | ScriptSource::ExternalModule(reference) => {
                let trimmed = reference.trim();
                if trimmed
                    .get(..5)
                    .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
                {
                    policies.url(Directive::ScriptElem, trimmed, element)
                } else {
                    let url = base.resolve(reference)?;
                    policies.url(Directive::ScriptElem, &url.to_string(), element)
                }
            }
        };
        if !runtime.permits(check) {
            return Ok(());
        }
        let ran = match source {
            ScriptSource::Inline(source) => runtime.execute_reporting(source),
            ScriptSource::External(reference) => {
                let (label, resource) = if let Some((mime_type, body)) =
                    crate::image::decode_data_url(reference.trim())
                {
                    ("data:".to_string(), Resource::new(mime_type, body))
                } else {
                    let url = base.resolve(reference)?;
                    let resource = self.load_subresource(&url)?;
                    (url.path().to_string(), resource)
                };
                if !is_javascript(&resource) {
                    return Err(NavigationError::UnsupportedMimeType {
                        path: label,
                        mime_type: resource.mime_type,
                    });
                }
                let source = String::from_utf8(resource.body)
                    .map_err(|_| NavigationError::InvalidUtf8(label))?;
                runtime.execute_reporting(&source)
            }
            ScriptSource::ImportMap(source) => {
                runtime.add_import_map(source, base);
                Ok(())
            }
            ScriptSource::InlineModule(source) => {
                let key = runtime.inline_module_key();
                runtime.execute_module_reporting(source, base.clone(), Some(key), module_loader)
            }
            ScriptSource::ExternalModule(reference) => {
                let (loaded_url, key, resource) = if let Some((mime_type, body)) =
                    crate::image::decode_data_url(reference.trim())
                {
                    let key = Some(reference.trim().to_string());
                    (base.clone(), key, Resource::new(mime_type, body))
                } else {
                    let url = base.resolve(reference)?;
                    let LoadedResource { url, resource } = self.load_subresource_with_url(&url)?;
                    (url, None, resource)
                };
                if !is_javascript(&resource) {
                    return Err(NavigationError::UnsupportedMimeType {
                        path: loaded_url.path().to_string(),
                        mime_type: resource.mime_type,
                    });
                }
                let source = String::from_utf8(resource.body)
                    .map_err(|_| NavigationError::InvalidUtf8(loaded_url.path().to_string()))?;
                runtime.execute_module_reporting(&source, loaded_url, key, module_loader)
            }
        };
        ran.map_err(|error| NavigationError::Script(error.to_string()))
    }

    fn install_error_page(&mut self, url: &AppUrl, status: u16, detail: &str) {
        self.last_navigation_failure = Some(NavigationFailure {
            url: url.clone(),
            status,
            detail: detail.to_string(),
        });
        let source = error_page_source(status, &url.to_string(), detail);
        let document = Rc::new(RefCell::new(
            Document::parse(&source).expect("built-in recovery document should parse"),
        ));
        let sheets = sheet_sources(&document.borrow())
            .into_iter()
            .map(|source| {
                let text = match &source.1 {
                    StylesheetSource::Inline(text) | StylesheetSource::Cssom(text) => text.clone(),
                    StylesheetSource::External(_) => String::new(),
                };
                (source, text)
            })
            .collect::<Vec<_>>();
        let stylesheet = Stylesheet::parse_recovering(&joined_sheets(&sheets)).0;
        let layout_inputs = self.layout_inputs(stylesheet, sheets, &document.borrow());
        let mut runtime = self.alloc_error_runtime(document.clone());
        self.configure_page_runtime(&mut runtime, false, false, false);
        runtime.set_layout_inputs(layout_inputs.clone());
        self.drop_page();
        self.page = Some(Page {
            runtime,
            document,
            layout_inputs,
            applied_user_stylesheet: RefCell::new(None),
            animation_wake: Cell::new(None),
            animated: RefCell::default(),
            menu: None,
        });
    }
}

struct PackagedModuleLoader<'a> {
    resources: &'a ResourceBundle,
    provider: Option<&'a dyn ResourceProvider>,
    policies: &'a Policies,
}

impl ModuleSourceLoader for PackagedModuleLoader<'_> {
    fn load_module(
        &mut self,
        referrer: &AppUrl,
        reference: &str,
    ) -> Result<(AppUrl, String), crate::script::ScriptError> {
        let url = referrer
            .resolve(reference)
            .map_err(|error| runtime_error(error.to_string()))?;
        crate::script::permit_module(self.policies, &url)?;
        let sent = crate::netlog::send();
        let loaded = match self.resources.load_subresource(&url) {
            Ok(resource) => Ok(LoadedResource {
                url: url.clone(),
                resource,
            }),
            Err(NavigationError::ResourceNotFound(path)) => self
                .provider
                .map(|provider| load_provider_resource(provider, &url))
                .transpose()
                .and_then(|loaded| {
                    let (url, resource) = loaded
                        .flatten()
                        .ok_or(NavigationError::ResourceNotFound(path))?;
                    Ok(LoadedResource { url, resource })
                }),
            Err(error) => Err(error),
        };
        crate::netlog::record(
            sent,
            &ResourceRequest::get(url.clone()),
            Some("Script"),
            || recorded(&url, &loaded),
        );
        let LoadedResource { url, resource } = loaded.map_err(|error| match error {
            NavigationError::ResourceNotFound(path) => {
                runtime_error(format!("module {path} was not found"))
            }
            error => runtime_error(error.to_string()),
        })?;
        if !is_javascript(&resource) {
            return Err(runtime_error(format!(
                "module {} has unsupported MIME type {}",
                url.path(),
                resource.mime_type
            )));
        }
        let source = String::from_utf8(resource.body)
            .map_err(|_| runtime_error(format!("module {} is not UTF-8", url.path())))?;
        Ok((url, source))
    }
}

// what a load gave, as the network log keeps it
fn recorded(
    url: &AppUrl,
    loaded: &Result<LoadedResource, NavigationError>,
) -> Result<crate::netlog::Reply, String> {
    match loaded {
        Ok(loaded) => Ok(crate::netlog::Reply::resource(
            &loaded.url,
            &loaded.resource,
        )),
        Err(NavigationError::ResourceNotFound(_)) => Ok(crate::netlog::Reply::status(url, 404)),
        Err(NavigationError::HttpStatus { status, .. }) => {
            Ok(crate::netlog::Reply::status(url, *status))
        }
        Err(error) => Err(error.to_string()),
    }
}

fn is_html(resource: &Resource) -> bool {
    resource
        .mime_type
        .split(';')
        .next()
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/html"))
}

pub(crate) type LoadResource<'a> = &'a dyn Fn(&AppUrl) -> Result<Resource, NavigationError>;
// the last is the shadow root a sheet is inside, whose style rules reach that tree and its
// host and nothing in the page
pub(crate) type SheetSource = (
    Option<String>,
    StylesheetSource,
    Option<String>,
    Option<NodeId>,
);

// the stylesheet elements a document has, with their nonces and media, in tree order
pub(crate) fn sheet_sources(document: &Document) -> Vec<SheetSource> {
    document
        .stylesheet_elements()
        .into_iter()
        .map(|(node, source)| {
            // rules a script wrote into a link's sheet stand in for what the link loaded
            let source = match (&source, document.cssom_rules(node)) {
                (StylesheetSource::External(_), Some(rules)) => {
                    StylesheetSource::Cssom(rules.join("\n"))
                }
                _ => source,
            };
            let root = document.tree_root(node);
            let scoped = document.shadow_host(root).is_some().then_some(root);
            (
                document.attribute(node, "nonce").map(str::to_string),
                source,
                document.attribute(node, "media").map(str::to_string),
                scoped,
            )
        })
        .collect()
}

// a sheet's text with whatever it leaves open closed, so that joined to the others in one
// text it ends where it ends
fn sealed_sheet(mut text: String) -> String {
    let bytes = text.as_bytes();
    let mut closers = Vec::new();
    let mut quote = None;
    let mut comment = false;
    // whether a rule has begun at the top level without reaching its block, and with an @
    let mut prelude = None;
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        at += 1;
        if comment {
            if byte == b'*' && bytes.get(at) == Some(&b'/') {
                comment = false;
                at += 1;
            }
        } else if byte == b'\\' {
            at += 1;
        } else if let Some(open) = quote {
            // a string left open ends with its line
            if byte == open || byte == b'\n' {
                quote = None;
            }
        } else if byte == b'/' && bytes.get(at) == Some(&b'*') {
            comment = true;
            at += 1;
        } else {
            match byte {
                b'"' | b'\'' => quote = Some(byte),
                b'{' | b'(' | b'[' => {
                    if byte == b'{' && closers.is_empty() {
                        prelude = None;
                    }
                    closers.push(byte + 1 + u8::from(byte != b'('));
                }
                b'}' | b')' | b']' if closers.last() == Some(&byte) => {
                    closers.pop();
                }
                b';' if closers.is_empty() => prelude = None,
                _ if closers.is_empty() && prelude.is_none() && !byte.is_ascii_whitespace() => {
                    prelude = Some(byte == b'@');
                }
                _ => {}
            }
        }
    }
    if comment {
        text.push_str("*/");
    }
    text.extend(quote.map(char::from));
    text.extend(closers.into_iter().rev().map(char::from));
    match prelude {
        Some(true) => text.push(';'),
        Some(false) => text.push_str("{}"),
        None => {}
    }
    text
}

// the address a page's relative references resolve against: the first base element's href, or
// the page's own
pub(crate) fn document_base(url: &AppUrl, document: &Document) -> AppUrl {
    document
        .descendants(document.root())
        .find_map(|node| {
            let element = document
                .element(node)
                .filter(|element| element.name == "base")?;
            url.resolve(element.attr("href")?).ok()
        })
        .unwrap_or_else(|| url.clone())
}

// one style element's or stylesheet link's text with its imports spliced in, or none when the
// policy refuses it
fn load_sheet(
    load: LoadResource,
    base: &AppUrl,
    (nonce, source, _, _): &SheetSource,
    policies: &Policies,
) -> Result<Option<String>, NavigationError> {
    let element = Initiator {
        nonce: nonce.as_deref(),
        parser_inserted: true,
    };
    let text = match source {
        StylesheetSource::Cssom(text) => text.clone(),
        StylesheetSource::Inline(source) => {
            if !policies.permits(policies.inline(Directive::StyleElem, source, element)) {
                return Ok(None);
            }
            expand_imports(load, source.clone(), base, 0, policies)
        }
        StylesheetSource::External(reference) => {
            let url = base.resolve(reference)?;
            if !policies.permits(policies.url(Directive::StyleElem, &url.to_string(), element)) {
                return Ok(None);
            }
            let resource = load(&url)?;
            if !is_css(&resource) {
                return Err(NavigationError::UnsupportedMimeType {
                    path: url.path().to_string(),
                    mime_type: resource.mime_type,
                });
            }
            let text = String::from_utf8(resource.body)
                .map_err(|_| NavigationError::InvalidUtf8(url.path().to_string()))?;
            // urls in an external sheet are relative to it, not to the page
            let text = crate::css::absolutize_urls(&text, &|reference| {
                url.resolve(reference)
                    .ok()
                    .map(|absolute| absolute.to_string())
            });
            expand_imports(load, text, &url, 0, policies)
        }
    };
    Ok(Some(sealed_sheet(text)))
}

// a byte offset in a document as the devtools protocol's zero-based line and UTF-16 column
fn place_in(html: &str, offset: usize) -> (u32, u32) {
    let before = &html[..offset];
    let line = before.matches('\n').count() + before.matches('\r').count()
        - before.matches("\r\n").count();
    let start = before.rfind(['\n', '\r']).map_or(0, |found| found + 1);
    let column = before[start..].encode_utf16().count();
    (line as u32, column as u32)
}

// the sheets as one text, each inside its element's media query when that has one
// the page's sheet from its text, knowing which shadow tree each link inside one styles; a
// style element inside one is read from the tree itself
fn page_sheet(text: &str, sheets: &[(SheetSource, String)]) -> (Stylesheet, Vec<String>) {
    let (mut stylesheet, dropped) = Stylesheet::parse_recovering(text);
    stylesheet.set_tree_links(
        sheets
            .iter()
            .filter_map(|((_, source, media, root), text)| {
                let linked = matches!(source, StylesheetSource::External(_)) && !text.is_empty();
                let text = under_media(media.as_deref(), text.as_str().into())?;
                linked.then_some(((*root)?, text.into_owned()))
            })
            .collect(),
    );
    (stylesheet, dropped)
}

fn joined_sheets(sheets: &[(SheetSource, String)]) -> String {
    sheets
        .iter()
        .filter(|(_, text)| !text.is_empty())
        .filter_map(|((_, _, media, scoped), text)| {
            // a shadow tree's sheet still names keyframes and fonts for the page and tells
            // it what moves, while its style rules are held to a scope nothing is in
            let text: std::borrow::Cow<'_, str> = match scoped {
                Some(_) => format!("@scope (:not(*)) {{\n{text}\n}}").into(),
                None => text.as_str().into(),
            };
            under_media(media.as_deref(), text)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// a sheet's text held to its element's media attribute, or nothing where that is no query
fn under_media<'a>(
    media: Option<&str>,
    text: std::borrow::Cow<'a, str>,
) -> Option<std::borrow::Cow<'a, str>> {
    Some(match media.map(str::trim) {
        None | Some("") => text,
        Some(media) if media.eq_ignore_ascii_case("all") => text,
        // a query that could close the block around the sheet is not a query
        Some(media) if media.contains(['{', '}', ';']) => return None,
        Some(media) => format!("@media {media} {{\n{text}\n}}").into(),
    })
}

fn join_with_user_css(base: &str, user_css: Option<&str>) -> String {
    match user_css.map(str::trim).filter(|css| !css.is_empty()) {
        Some(css) if base.is_empty() => css.to_string(),
        Some(css) => format!("{base}\n{css}"),
        None => base.to_string(),
    }
}

fn origin_storage_key(origin: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in origin.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let slug: String = origin
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    format!("{slug}_{hash:016x}")
}

// splices each @import's stylesheet in place of the rule, inside the layer, supports and
// media conditions it names; one that fails to load is skipped, as a browser does
fn expand_imports(
    load: LoadResource,
    text: String,
    base: &AppUrl,
    depth: usize,
    policies: &Policies,
) -> String {
    const MAX_IMPORT_DEPTH: usize = 8;
    let (imports, statements, rest) = crate::css::leading_imports(&text);
    if imports.is_empty() {
        return text;
    }
    let mut expanded = statements;
    for import in imports {
        if depth >= MAX_IMPORT_DEPTH {
            continue;
        }
        let Ok(url) = base.resolve(&import.url) else {
            continue;
        };
        if !policies.permits(policies.url(
            Directive::StyleElem,
            &url.to_string(),
            Initiator::default(),
        )) {
            continue;
        }
        let Ok(resource) = load(&url) else {
            continue;
        };
        if !is_css(&resource) {
            continue;
        }
        let Ok(body) = String::from_utf8(resource.body) else {
            continue;
        };
        expanded.push_str(&import.open);
        expanded.push_str(&expand_imports(load, body, &url, depth + 1, policies));
        expanded.push_str(&import.close);
        expanded.push('\n');
    }
    expanded.push_str(&rest);
    expanded
}

fn find_subresource_in(
    resources: &ResourceBundle,
    provider: Option<&dyn ResourceProvider>,
    url: &AppUrl,
) -> Result<LoadedResource, NavigationError> {
    match resources.load_subresource(url) {
        Ok(resource) => Ok(LoadedResource {
            url: url.clone(),
            resource,
        }),
        Err(NavigationError::ResourceNotFound(path)) => {
            if let Some(provider) = provider
                && let Some((loaded_url, resource)) = load_provider_resource(provider, url)?
            {
                return Ok(LoadedResource {
                    url: loaded_url,
                    resource,
                });
            }
            Err(NavigationError::ResourceNotFound(path))
        }
        Err(error) => Err(error),
    }
}

// registers each @font-face rule's resolved and CSP-permitted sources; when a lazy fetcher is
// installed on the font set, bytes are fetched and decoded on first matching glyph
fn load_web_fonts(
    load: LoadResource,
    fonts: &FontSet,
    base: &AppUrl,
    stylesheet: &Stylesheet,
    policies: &Policies,
) {
    fonts.clear_web_faces();
    let fetcher = fonts.web_font_fetcher();
    for rule in stylesheet.font_faces() {
        let urls: Vec<AppUrl> = rule
            .sources
            .iter()
            .filter_map(|source| {
                let url = base.resolve(source).ok()?;
                let check = policies.url(Directive::Font, &url.to_string(), Initiator::default());
                policies.permits(check).then_some(url)
            })
            .collect();
        if urls.is_empty() {
            continue;
        }
        if let Some(fetcher) = fetcher.clone() {
            let url_strings: Vec<String> = urls.iter().map(ToString::to_string).collect();
            fonts.add_lazy_web_face(
                &rule.family,
                rule.used_for,
                rule.italic,
                rule.ranges.clone(),
                Rc::new(move || {
                    url_strings.iter().find_map(|url| {
                        let body = fetcher(url)?;
                        crate::font::FontFace::parse(body).ok().map(Rc::new)
                    })
                }),
            );
        } else if let Some(face) = urls.iter().find_map(|url| {
            let resource = load(url).ok()?;
            crate::font::FontFace::parse(resource.body).ok()
        }) {
            fonts.add_web_face(
                &rule.family,
                rule.used_for,
                rule.italic,
                rule.ranges.clone(),
                Rc::new(face),
            );
        }
    }
}

// the faces script loaded through FontFace and added to document.fonts, beside the sheet's own
fn add_script_fonts(document: &Document, inputs: &mut LayoutInputs) {
    let (fonts, stamp) = document.script_fonts();
    for font in fonts {
        inputs.fonts.add_web_face(
            &font.family,
            crate::font::FaceRange {
                weights: font.weights,
                stretch: None,
            },
            font.italic,
            Vec::new(),
            font.face.clone(),
        );
    }
    inputs.fonts_stamp = stamp;
}

// rebuilds the sheet once script added, removed or rewrote a style element or stylesheet link;
// a sheet still in place keeps the text it loaded with, and one that fails to load stays empty
pub(crate) fn refresh_stylesheet(
    document: &Document,
    inputs: &RefCell<LayoutInputs>,
    base: &AppUrl,
    load: LoadResource,
) {
    if inputs.borrow().sheets_version == document.version() {
        return;
    }
    let sources = sheet_sources(document);
    let mut inputs = inputs.borrow_mut();
    inputs.sheets_version = document.version();
    let fonts_changed = document.script_fonts().1 != inputs.fonts_stamp;
    if inputs.sheets.len() == sources.len()
        && inputs
            .sheets
            .iter()
            .zip(&sources)
            .all(|((old, _), source)| old == source)
    {
        if fonts_changed {
            let policies = document.content_security_policy().clone();
            let stylesheet = inputs.stylesheet.clone();
            load_web_fonts(load, &inputs.fonts, base, &stylesheet, &policies);
            add_script_fonts(document, &mut inputs);
        }
        return;
    }
    let _profile = crate::profile::scope("style: sheets read again");
    let policies = document.content_security_policy().clone();
    let mut sheets = Vec::with_capacity(sources.len());
    for source in sources {
        let text = match inputs.sheets.iter().find(|(old, _)| *old == source) {
            Some((_, text)) => text.clone(),
            None => load_sheet(load, base, &source, &policies)
                .unwrap_or_else(|error| {
                    inputs
                        .notes
                        .push(format!("stylesheet failed to load: {error}"));
                    None
                })
                .unwrap_or_default(),
        };
        sheets.push((source, text));
    }
    let (stylesheet, dropped) = page_sheet(&joined_sheets(&sheets), &sheets);
    inputs.notes.extend(
        dropped
            .into_iter()
            .map(|rule| format!("dropped CSS rule: {rule}")),
    );
    if stylesheet.font_faces() != inputs.stylesheet.font_faces() || fonts_changed {
        load_web_fonts(load, &inputs.fonts, base, &stylesheet, &policies);
        add_script_fonts(document, &mut inputs);
    }
    inputs.stylesheet = Rc::new(stylesheet);
    inputs.sheets = sheets;
}

pub(crate) fn is_css(resource: &Resource) -> bool {
    resource
        .mime_type
        .split(';')
        .next()
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/css"))
}

pub(crate) fn is_javascript(resource: &Resource) -> bool {
    resource.mime_type.split(';').next().is_some_and(|mime| {
        matches!(
            mime.trim().to_ascii_lowercase().as_str(),
            "text/javascript"
                | "application/javascript"
                | "application/x-javascript"
                | "text/x-javascript"
                | "application/ecmascript"
                | "text/ecmascript"
                | "application/x-ecmascript"
                | "text/x-ecmascript"
                | "text/jscript"
                | "text/livescript"
                | "application/javascript+module"
                | "text/javascript1.0"
                | "text/javascript1.1"
                | "text/javascript1.2"
                | "text/javascript1.3"
                | "text/javascript1.4"
                | "text/javascript1.5"
        )
    })
}

pub(crate) fn is_json(resource: &Resource) -> bool {
    resource
        .mime_type
        .split(';')
        .next()
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
}

// image elements and boxes with background or mask images, in tree order
// the current frame of each animated image the layout shows, in place of its first frame
fn animated_layers(page: &Page, layout: &LayoutDocument) -> Vec<ImageLayer> {
    let mut animated = page.animated.borrow_mut();
    if animated.is_empty() {
        return Vec::new();
    }
    let now = page.runtime.now();
    for animation in animated.iter() {
        animation.shown.set(false);
    }
    let mut layers = Vec::new();
    for layer in &layout.images {
        if let Some(animation) = animated
            .iter_mut()
            .find(|animation| Arc::ptr_eq(&animation.first, &layer.image))
        {
            animation.shown.set(true);
            layers.push(ImageLayer {
                node: layer.node,
                image: animation.frame_at(now),
                background: layer.background,
            });
        }
    }
    layers
}

fn collect_image_sources(
    layout: &crate::layout::LayoutBox,
    sources: &mut Vec<(NodeId, Option<crate::image::ImageSource>)>,
) {
    for layer in layout.backgrounds.iter().chain(&layout.masks) {
        if let crate::css::LayerImage::Url(source) = layer.image {
            sources.push((layout.node, Some(source)));
        }
    }
    if layout.tag == "img" {
        sources.push((layout.node, None));
    }
    for child in &layout.children {
        collect_image_sources(child, sources);
    }
}

fn error_page_source(status: u16, url: &str, detail: &str) -> String {
    format!(
        r#"<main id="recovery" data-status="{status}" style="margin: 32px; padding: 24px; color: #d7e3ec; background-color: #122332; border: 2px solid #e06c75"><h1>ceri recovery {status}</h1><p>{}</p><p>{}</p></main>"#,
        escape_html(url),
        escape_html(detail)
    )
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn normalize_resource_path(path: &str) -> Result<String, NavigationError> {
    if path.contains(['?', '#']) {
        return Err(NavigationError::InvalidResourcePath(path.to_string()));
    }
    let path = decode_path(path, false)
        .map_err(|error| NavigationError::InvalidResourcePath(format!("{path}: {error}")))?;
    Ok(if path == "/" {
        "/index.html".to_string()
    } else {
        path
    })
}

// a files path holds a file's own name, where an escaped colon is allowed outside windows
fn decode_path(raw_path: &str, files: bool) -> Result<String, NavigationError> {
    let path = decode_path_bytes(raw_path, files)?;
    validate_path(&path)?;
    Ok(path)
}

fn resolve_reference_path(raw_path: &str, files: bool) -> Result<String, NavigationError> {
    let path = decode_path_bytes(raw_path, files)?;
    if path == "/" {
        return Ok(path);
    }
    let mut segments = Vec::new();
    for segment in path
        .strip_prefix('/')
        .ok_or_else(|| NavigationError::InvalidUrl(path.clone()))?
        .split('/')
    {
        match segment {
            "" => return Err(NavigationError::EmptySegment),
            "." => {}
            ".." => {
                if segments.pop().is_none() {
                    return Err(NavigationError::DotSegment);
                }
            }
            segment => segments.push(segment),
        }
    }
    let mut normalized = format!("/{}", segments.join("/"));
    if path.ends_with('/') && normalized != "/" {
        normalized.push('/');
    }
    validate_path(&normalized)?;
    Ok(normalized)
}

fn decode_path_bytes(raw_path: &str, files: bool) -> Result<String, NavigationError> {
    if !raw_path.starts_with('/') {
        return Err(NavigationError::InvalidUrl(raw_path.to_string()));
    }
    let bytes = raw_path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut cursor = 0;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        if byte == b'%' {
            let high = bytes
                .get(cursor + 1)
                .and_then(|value| hex_value(*value))
                .ok_or(NavigationError::InvalidPercentEncoding)?;
            let low = bytes
                .get(cursor + 2)
                .and_then(|value| hex_value(*value))
                .ok_or(NavigationError::InvalidPercentEncoding)?;
            let value = (high << 4) | low;
            if value != b':' {
                reject_path_byte(value, true)?;
            }
            decoded.push(value);
            cursor += 3;
            continue;
        }
        // an app path may hold a colon, as vite's /@fs/D:/ paths do; the packaged files
        // refuse one on their own, and a files path names a colon escaped
        if files || byte != b':' {
            reject_path_byte(byte, false)?;
        }
        decoded.push(byte);
        cursor += 1;
    }
    String::from_utf8(decoded).map_err(|_| NavigationError::UnsafeCharacter)
}

fn reject_path_byte(byte: u8, encoded: bool) -> Result<(), NavigationError> {
    match byte {
        b'/' if encoded => Err(NavigationError::EncodedSeparator),
        b'\\' => Err(if encoded {
            NavigationError::EncodedSeparator
        } else {
            NavigationError::Backslash
        }),
        0 => Err(NavigationError::NulByte),
        b':' => Err(NavigationError::Colon),
        1..=31 | 127 => Err(NavigationError::UnsafeCharacter),
        b'<' | b'>' | b'"' | b'|' | b'?' | b'*' => Err(NavigationError::UnsafeCharacter),
        _ => Ok(()),
    }
}

fn validate_path(path: &str) -> Result<(), NavigationError> {
    if path == "/" {
        return Ok(());
    }
    for segment in path
        .strip_prefix('/')
        .ok_or_else(|| NavigationError::InvalidUrl(path.to_string()))?
        .split('/')
    {
        if segment.is_empty() {
            return Err(NavigationError::EmptySegment);
        }
        if matches!(segment, "." | "..") {
            return Err(NavigationError::DotSegment);
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            return Err(NavigationError::UnsafeWindowsName);
        }
        if is_windows_device_name(segment) {
            return Err(NavigationError::UnsafeWindowsName);
        }
    }
    Ok(())
}

fn is_extensionless_path(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .is_none_or(|name| !name.contains('.'))
}

fn is_windows_device_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment);
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || matches!(
            upper.strip_prefix("COM"),
            Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
        )
        || matches!(
            upper.strip_prefix("LPT"),
            Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
        )
}

// a packaged app is bounded, so a mistaken root cannot pull an entire disk into memory
const MAX_BUNDLE_FILES: usize = 20_000;
const MAX_BUNDLE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Default)]
struct BundleBudget {
    files: usize,
    bytes: u64,
}

impl BundleBudget {
    fn take(&mut self, bytes: u64) -> io::Result<()> {
        self.files += 1;
        self.bytes += bytes;
        if self.files > MAX_BUNDLE_FILES {
            return Err(io::Error::other(format!(
                "resource root holds more than {MAX_BUNDLE_FILES} files"
            )));
        }
        if self.bytes > MAX_BUNDLE_BYTES {
            return Err(io::Error::other(format!(
                "resource root holds more than {} MiB",
                MAX_BUNDLE_BYTES / (1024 * 1024)
            )));
        }
        Ok(())
    }
}

fn collect_directory(
    root: &Path,
    directory: &Path,
    resources: &mut ResourceBundle,
    visited: &mut BTreeSet<PathBuf>,
    budget: &mut BundleBudget,
) -> io::Result<()> {
    let canonical_directory = fs::canonicalize(directory)?;
    if !canonical_directory.starts_with(root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "resource directory escapes the bundle root",
        ));
    }
    if !visited.insert(canonical_directory) {
        return Ok(());
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| matches!(name, ".git" | "target"))
        {
            continue;
        }
        let canonical_path = fs::canonicalize(&path)?;
        if !canonical_path.starts_with(root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "resource path escapes the bundle root",
            ));
        }
        if canonical_path.is_dir() {
            collect_directory(root, &path, resources, visited, budget)?;
            continue;
        }
        if !canonical_path.is_file() {
            continue;
        }
        let relative = path.strip_prefix(root).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "resource path is not relative to the bundle root",
            )
        })?;
        let url_path = relative_url_path(relative)?;
        budget.take(entry.metadata()?.len())?;
        let body = fs::read(&path)?;
        resources
            .insert(&url_path, mime_type_for(&path), body)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    }
    Ok(())
}

fn relative_url_path(path: &Path) -> io::Result<String> {
    let mut segments = Vec::new();
    for component in path.components() {
        let std::path::Component::Normal(component) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "resource path contains a non-normal component",
            ));
        };
        let segment = component.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "resource path is not valid UTF-8",
            )
        })?;
        segments.push(segment);
    }
    if segments.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "resource path is empty",
        ));
    }
    Ok(format!("/{}", segments.join("/")))
}

pub fn mime_type_for(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match extension.as_str() {
        "css" => "text/css",
        "htm" | "html" => "text/html",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "wasm" => "application/wasm",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "mp4" | "m4v" => "video/mp4",
        "m4a" => "audio/mp4",
        "mp3" => "audio/mpeg",
        "aac" => "audio/aac",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "ogv" => "video/ogg",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        _ => "application/octet-stream",
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn is_http_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

pub(crate) fn normalize_headers(
    headers: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, NavigationError> {
    let mut normalized = BTreeMap::new();
    for (name, value) in headers {
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() || !name.bytes().all(is_http_token_byte) {
            return Err(NavigationError::InvalidRequestHeader(name));
        }
        let value = value.trim().to_string();
        if value
            .bytes()
            .any(|byte| matches!(byte, b'\r' | b'\n' | 0..=31 | 127))
        {
            return Err(NavigationError::InvalidRequestHeader(name));
        }
        normalized.insert(name, value);
    }
    Ok(normalized)
}

#[cfg_attr(debug_assertions, inline(never))]
fn dom_node_json(
    document: &Document,
    node: NodeId,
    depth: usize,
    max_depth: usize,
    budget: &mut usize,
) -> Option<serde_json::Value> {
    if *budget == 0 {
        return None;
    }
    *budget -= 1;
    if let Some(element) = document.element(node) {
        let mut attrs = serde_json::Map::new();
        for (name, value) in &element.attrs {
            if attrs.len() >= 16 {
                break;
            }
            attrs.insert(name.clone(), serde_json::Value::String(value.clone()));
        }
        let child_ids = document.children(node);
        let mut obj = serde_json::Map::new();
        obj.insert("id".to_string(), serde_json::json!(node.raw()));
        obj.insert("tag".to_string(), serde_json::json!(element.name));
        if !attrs.is_empty() {
            obj.insert("attrs".to_string(), serde_json::Value::Object(attrs));
        }
        if depth < max_depth {
            let mut children = Vec::new();
            for &child in child_ids {
                if *budget == 0 {
                    break;
                }
                if let Some(child_json) =
                    dom_node_json(document, child, depth + 1, max_depth, budget)
                {
                    children.push(child_json);
                }
            }
            if !children.is_empty() {
                obj.insert("children".to_string(), serde_json::Value::Array(children));
            }
        } else if !child_ids.is_empty() {
            obj.insert("childCount".to_string(), serde_json::json!(child_ids.len()));
        }
        return Some(serde_json::Value::Object(obj));
    }
    if document.is_text(node)
        && let Some(text) = document.text(node)
    {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            let snippet = if trimmed.chars().count() > 120 {
                let end = trimmed
                    .char_indices()
                    .nth(120)
                    .map_or(trimmed.len(), |(idx, _)| idx);
                format!("{}...", &trimmed[..end])
            } else {
                trimmed.to_string()
            };
            return Some(serde_json::json!({ "text": snippet }));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::{Color, Cursor};
    use std::cell::RefCell;
    use std::rc::Rc;

    struct MemoryProvider {
        resources: BTreeMap<String, Resource>,
    }

    impl ResourceProvider for MemoryProvider {
        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(self.resources.get(url.path()).cloned())
        }
    }

    struct FailingProvider;

    impl ResourceProvider for FailingProvider {
        fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Err(NavigationError::ResourceProvider(
                "transport unavailable".to_string(),
            ))
        }
    }

    struct StatusProvider {
        status: u16,
        paths: Rc<RefCell<Vec<String>>>,
    }

    impl ResourceProvider for StatusProvider {
        fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            self.paths
                .borrow_mut()
                .push(request.url().path().to_string());
            ResourceResponse::new(
                self.status,
                "text/html",
                BTreeMap::new(),
                b"upstream status".to_vec(),
            )
            .map(Some)
        }
    }

    // a page at site.test and pictures at cdn.test that answer cors as their names say
    struct CorsImageProvider {
        origins: Rc<RefCell<Vec<String>>>,
    }

    impl ResourceProvider for CorsImageProvider {
        fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            let origin = request.headers().get("origin").cloned();
            let path = request.url().path().to_string();
            if path == "/" {
                return ResourceResponse::new(200, "text/html", BTreeMap::new(), CORS_IMAGE_PAGE)
                    .map(Some);
            }
            self.origins
                .borrow_mut()
                .push(format!("{path}:{}", origin.as_deref().unwrap_or("-")));
            let allowed = match path.as_str() {
                "/echo.png" => origin,
                "/other.png" => Some("https://elsewhere.test".to_string()),
                _ => None,
            };
            let headers = allowed
                .map(|allowed| ("access-control-allow-origin".to_string(), allowed))
                .into_iter()
                .collect();
            let bytes = std::fs::read(format!(
                "{}/tests/fixtures/rgb8.png",
                env!("CARGO_MANIFEST_DIR")
            ))
            .expect("image fixture should exist");
            ResourceResponse::new(200, "image/png", headers, bytes).map(Some)
        }
    }

    const CORS_IMAGE_PAGE: &str = r#"<script>
      const results = {};
      const attempt = (name, source, cors) => new Promise((resolve) => {
        const image = new Image();
        if (cors) image.crossOrigin = "anonymous";
        image.onload = () => {
          const context = document.createElement("canvas").getContext("2d");
          context.drawImage(image, 0, 0);
          try { context.getImageData(0, 0, 1, 1); results[name] = "clean"; } catch (error) { results[name] = error.name; }
          resolve();
        };
        image.onerror = () => { results[name] = "error"; resolve(); };
        image.src = source;
      });
      Promise.all([
        attempt("a", "https://cdn.test/echo.png", true),
        attempt("b", "https://cdn.test/none.png", true),
        attempt("c", "https://cdn.test/echo.png?plain", false),
        attempt("d", "https://cdn.test/other.png", true),
      ]).then(() => { globalThis.noted = ["a", "b", "c", "d"].map((name) => results[name]).join("|"); });
    </script>"#;

    struct RedirectProvider {
        location: String,
        paths: Rc<RefCell<Vec<String>>>,
    }

    impl ResourceProvider for RedirectProvider {
        fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            let path = request.url().path().to_string();
            self.paths.borrow_mut().push(path.clone());
            match path.as_str() {
                "/" => {
                    let mut headers = BTreeMap::new();
                    headers.insert("Location".to_string(), self.location.clone());
                    ResourceResponse::new(302, "text/html", headers, Vec::new()).map(Some)
                }
                "/login" => ResourceResponse::new(
                    200,
                    "text/html",
                    BTreeMap::new(),
                    b"<p id='status'>login</p>".to_vec(),
                )
                .map(Some),
                _ => Ok(None),
            }
        }
    }

    struct ModuleRedirectProvider;

    impl ResourceProvider for ModuleRedirectProvider {
        fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            let response = match request.url().path() {
                "/" => ResourceResponse::new(
                    200,
                    "text/html",
                    BTreeMap::new(),
                    br#"<p id="status">idle</p><script type="module" src="/entry.js"></script>"#
                        .to_vec(),
                ),
                "/entry.js" => {
                    let mut headers = BTreeMap::new();
                    headers.insert("Location".to_string(), "/modules/entry.js".to_string());
                    ResourceResponse::new(302, "text/javascript", headers, Vec::new())
                }
                "/modules/entry.js" => ResourceResponse::new(
                    200,
                    "text/javascript",
                    BTreeMap::new(),
                    br#"import { message } from "./message.js"; document.getElementById("status").textContent = message;"#
                        .to_vec(),
                ),
                "/modules/message.js" => ResourceResponse::new(
                    200,
                    "text/javascript",
                    BTreeMap::new(),
                    br#"export const message = "redirected";"#.to_vec(),
                ),
                _ => return Ok(None),
            }?;
            Ok(Some(response))
        }
    }

    struct ShellProvider;

    impl ResourceProvider for ShellProvider {
        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok((url.path() == "/index.html")
                .then(|| Resource::new("text/html", b"<p id='status'>shell</p>".to_vec())))
        }
    }

    struct RequestProvider {
        resources: BTreeMap<String, Resource>,
        requests: Rc<RefCell<Vec<ResourceRequest>>>,
    }

    impl ResourceProvider for RequestProvider {
        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(self.resources.get(url.path()).cloned())
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            self.requests.borrow_mut().push(request.clone());
            let Some(resource) = self.provide(request.url())? else {
                return Ok(None);
            };
            let mut headers = BTreeMap::new();
            headers.insert("X-Provider".to_string(), "yes".to_string());
            ResourceResponse::new(
                201,
                resource.mime_type().to_string(),
                headers,
                resource.body().to_vec(),
            )
            .map(Some)
        }
    }

    struct FormProvider {
        requests: Rc<RefCell<Vec<ResourceRequest>>>,
        multipart: bool,
    }

    struct UploadProvider {
        requests: Rc<RefCell<Vec<ResourceRequest>>>,
    }

    impl ResourceProvider for UploadProvider {
        fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            self.requests.borrow_mut().push(request.clone());
            match (request.method(), request.url().path()) {
                ("GET", "/") => ResourceResponse::new(
                    200,
                    "text/html",
                    BTreeMap::new(),
                    br#"<form action="/upload" method="post" enctype="multipart/form-data"><input id="file" name="upload" type="file" accept="text/plain"><button id="submit" type="submit">send</button></form><p id="status">idle</p><script>const input = document.getElementById("file"); const status = document.getElementById("status"); input.addEventListener("change", () => { const file = input.files.item(0); status.textContent = input.files.length + "|" + file.name + "|" + file.type + "|" + file.lastModified; });</script>"#.to_vec(),
                )
                .map(Some),
                ("POST", "/upload") => ResourceResponse::new(
                    200,
                    "text/html",
                    BTreeMap::new(),
                    br#"<p id="status">uploaded</p>"#.to_vec(),
                )
                .map(Some),
                _ => Ok(None),
            }
        }
    }

    struct StaticFilePicker {
        requests: Rc<RefCell<Vec<FilePickerRequest>>>,
        selection: Option<Vec<FileSelection>>,
    }

    impl FilePicker for StaticFilePicker {
        fn pick_files(
            &self,
            request: &FilePickerRequest,
        ) -> Result<Option<Vec<FileSelection>>, NavigationError> {
            self.requests.borrow_mut().push(request.clone());
            Ok(self.selection.clone())
        }
    }

    struct MemoryClipboard {
        text: Rc<RefCell<String>>,
        writes: Rc<RefCell<Vec<String>>>,
    }

    impl ClipboardProvider for MemoryClipboard {
        fn read_text(&self) -> Result<String, NavigationError> {
            Ok(self.text.borrow().clone())
        }

        fn write_text(&self, text: &str) -> Result<(), NavigationError> {
            self.writes.borrow_mut().push(text.to_string());
            *self.text.borrow_mut() = text.to_string();
            Ok(())
        }
    }

    struct DeniedClipboard;

    impl ClipboardProvider for DeniedClipboard {
        fn read_text(&self) -> Result<String, NavigationError> {
            Err(NavigationError::Clipboard("permission denied".to_string()))
        }

        fn write_text(&self, _text: &str) -> Result<(), NavigationError> {
            Err(NavigationError::Clipboard("permission denied".to_string()))
        }
    }

    impl ResourceProvider for FormProvider {
        fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            self.requests.borrow_mut().push(request.clone());
            match (request.method(), request.url().path()) {
                ("GET", "/") => {
                    let enctype = if self.multipart {
                        " enctype=\"multipart/form-data\""
                    } else {
                        ""
                    };
                    ResourceResponse::new(
                        200,
                        "text/html",
                        BTreeMap::new(),
                        format!(
                            "<form action=\"/submit\" method=\"post\"{enctype}><input name=\"q\" value=\"rust browser\"><button id=\"submit\" type=\"submit\">send</button></form>"
                        )
                        .into_bytes(),
                    )
                    .map(Some)
                }
                ("POST", "/submit") => {
                    if self.multipart {
                        return ResourceResponse::new(
                            200,
                            "text/html",
                            BTreeMap::new(),
                            br#"<p id="status">multipart posted</p>"#.to_vec(),
                        )
                        .map(Some);
                    }
                    let mut headers = BTreeMap::new();
                    headers.insert("Location".to_string(), "/result.html".to_string());
                    ResourceResponse::new(303, "text/html", headers, Vec::new()).map(Some)
                }
                ("GET", "/result.html") => ResourceResponse::new(
                    200,
                    "text/html",
                    BTreeMap::new(),
                    br#"<p id="status">posted</p>"#.to_vec(),
                )
                .map(Some),
                _ => Ok(None),
            }
        }
    }

    // the pages these tests build lay out from the viewport's corner, as most apps reset it
    const PAGE_RESET: &str = "<style>body { margin: 0 }</style>";

    fn bundle(shell: &str) -> ResourceBundle {
        let mut resources = ResourceBundle::default();
        resources
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                format!("{PAGE_RESET}{shell}").into_bytes(),
            )
            .expect("shell should be accepted");
        resources
    }

    #[test]
    fn loads_a_packaged_directory_without_build_outputs() {
        let resources =
            ResourceBundle::from_directory(env!("CARGO_MANIFEST_DIR")).expect("root should load");
        assert_eq!(
            resources
                .resource("/demo.css")
                .expect("demo stylesheet should be packaged")
                .mime_type(),
            "text/css"
        );
        assert_eq!(
            resources
                .resource("/demo.js")
                .expect("demo script should be packaged")
                .mime_type(),
            "text/javascript"
        );
        assert!(
            resources
                .resource("/target/debug/ceri-engine.exe")
                .is_none()
        );
    }

    #[test]
    fn engine_made_objects_belong_to_their_interfaces() {
        let mut browser = Browser::new(bundle(
            r#"<canvas id="c"></canvas><input id="f" type="file"><p id='status'>idle</p><script>
              const context = document.getElementById("c").getContext("2d");
              const checks = [
                history instanceof History, navigator instanceof Navigator,
                performance instanceof Performance, performance instanceof EventTarget,
                matchMedia("(min-width: 1px)") instanceof MediaQueryList,
                document.getElementById("f").files instanceof FileList,
                context instanceof CanvasRenderingContext2D,
                context.measureText("a") instanceof TextMetrics,
                indexedDB instanceof IDBFactory, navigator.locks instanceof LockManager,
                document.createTreeWalker(document.body) instanceof TreeWalker,
                document.createNodeIterator(document.body) instanceof NodeIterator,
                Object.prototype.toString.call(history),
              ];
              try { new History(); } catch (error) { checks.push(error.name); }
              const stored = new StorageEvent("storage", { key: "k", newValue: "v" });
              checks.push(stored.key, stored.oldValue, stored.newValue, stored.url === "");
              checks.push(new FormDataEvent("formdata", { formData: new FormData() }).formData instanceof FormData);
              navigator.locks.request("x", (lock) => {
                checks.push(lock instanceof Lock);
                requestIdleCallback((deadline) => {
                  checks.push(deadline instanceof IdleDeadline);
                  document.getElementById("status").textContent = checks.join("|");
                });
              });
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/index.html")
            .expect("packaged document should load");
        browser.advance_time(100).expect("time should advance");
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some(
                "true|true|true|true|true|true|true|true|true|true|true|true|[object History]|\
                 TypeError|k||v|true|true|true|true"
            )
        );
    }

    #[test]
    fn declarative_shadow_roots_attach_on_load_and_through_set_html_unsafe() {
        let mut browser = Browser::new(bundle(
            r##"<div id="host"><template shadowrootmode="open"><b>inside</b><slot></slot></template>light</div>
            <div id="later"></div><div id="plain"></div><p id='status'>idle</p><script>
              const host = document.getElementById("host");
              const later = document.getElementById("later");
              later.setHTMLUnsafe('<span id="s"><template shadowrootmode="closed"><i>hidden</i></template></span>');
              document.getElementById("plain").innerHTML = '<span><template shadowrootmode="open"></template></span>';
              const span = later.querySelector("#s");
              host.shadowRoot.setHTMLUnsafe("<em>swapped</em>");
              document.getElementById("status").textContent = [
                host.shadowRoot.mode, host.shadowRoot.innerHTML, host.textContent.trim(),
                span.shadowRoot, span.querySelector("template"),
                document.querySelector("#plain template") !== null,
              ].join("|");
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/index.html")
            .expect("packaged document should load");
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("open|<em>swapped</em>|light|||true")
        );
    }

    #[test]
    fn a_viewport_that_changes_size_fires_resize_at_the_next_rendering_step() {
        let mut browser = Browser::new(bundle(
            r#"<p id='status'>idle</p><script>
              const seen = [];
              addEventListener("resize", () => seen.push("window:" + innerWidth));
              visualViewport.addEventListener("resize", () => {
                seen.push("visual:" + visualViewport.width + "x" + visualViewport.height);
                document.getElementById("status").textContent = seen.join("|");
              });
              seen.push(visualViewport instanceof VisualViewport, visualViewport instanceof EventTarget, visualViewport.scale);
            </script>"#,
        ));
        browser.set_viewport(
            Size {
                width: 400.0,
                height: 300.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/index.html")
            .expect("packaged document should load");
        browser.advance_time(16).expect("first rendering step");
        browser
            .advance_time(16)
            .expect("a quiet step fires nothing");
        browser.set_viewport(
            Size {
                width: 500.0,
                height: 320.0,
            },
            1.0,
        );
        browser.advance_time(16).expect("the step after a resize");
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("true|true|1|window:500|visual:500x320")
        );
    }

    #[test]
    fn view_transitions_run_the_update_and_settle_in_order() {
        let mut browser = Browser::new(bundle(
            r#"<p id='status'>idle</p><script>
              const seen = [];
              const status = document.getElementById("status");
              const first = document.startViewTransition(async () => { seen.push("update"); status.dataset.step = "1"; });
              seen.push(first instanceof ViewTransition, document.activeViewTransition === first, "started");
              first.updateCallbackDone.then(() => seen.push("done"));
              first.ready.then(() => seen.push("ready"));
              first.finished.then(() => {
                seen.push("finished", document.activeViewTransition);
                const skipped = document.startViewTransition(() => seen.push("second update"));
                skipped.skipTransition();
                skipped.ready.catch((error) => seen.push(error.name));
                skipped.finished.then(() => {
                  const failing = document.startViewTransition({ update() { throw new RangeError("no"); } });
                  failing.ready.catch(() => {});
                  failing.finished.catch(() => {});
                  failing.updateCallbackDone.catch((error) => {
                    seen.push(error.name);
                    status.textContent = seen.join("|");
                  });
                });
              });
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/index.html")
            .expect("packaged document should load");
        for _ in 0..4 {
            browser.advance_time(16).expect("rendering step");
        }
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some(
                "true|true|started|update|done|ready|finished||AbortError|second update|RangeError"
            )
        );
    }

    #[test]
    fn svg_bounding_boxes_are_in_each_element_s_own_user_space() {
        let mut browser = Browser::new(bundle(
            r##"<svg id="s" width="100" height="100" viewBox="0 0 50 50"><g id="g" transform="translate(5 5)">
              <rect id="r" x="10" y="10" width="20" height="5" transform="scale(2)"/>
              <path id="p" d="M0 0 C 0 20 20 20 20 0"/><use id="u" href="#r" x="1"/></g>
              <defs><linearGradient id="l"></linearGradient></defs></svg>
            <p id='status'>idle</p><script>
              const box = (id) => { const b = document.getElementById(id).getBBox(); return [b.x, b.y, b.width, b.height].join(","); };
              document.getElementById("status").textContent = [
                box("r"), box("p"), box("u"), box("g"), box("s"),
                document.getElementById("s") instanceof SVGSVGElement,
                document.getElementById("r") instanceof SVGGraphicsElement,
                document.getElementById("l") instanceof SVGGraphicsElement,
                document.getElementById("r").getBBox() instanceof DOMRect,
              ].join("|");
            </script>"##,
        ));
        browser.set_viewport(
            Size {
                width: 400.0,
                height: 300.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/index.html")
            .expect("packaged document should load");
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("10,10,20,5|0,0,20,15|21,20,40,10|0,0,61,30|5,5,61,30|true|true|false|true")
        );
    }

    #[test]
    fn browser_pumps_a_packaged_worker_without_a_loopback_server() {
        let mut resources = bundle(
            r#"<p id='status'>idle</p><script>
              const status = document.getElementById("status");
              const worker = new Worker("/worker.js");
              worker.onmessage = (event) => { status.textContent = event.data; };
              worker.postMessage("ready");
            </script>"#,
        );
        resources
            .insert(
                "/worker.js",
                "text/javascript",
                br#"self.onmessage = (event) => { postMessage(event.data + "!"); };"#.to_vec(),
            )
            .expect("worker resource should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/index.html")
            .expect("packaged document should load");
        for _ in 0..5000 {
            if browser.pump().expect("worker pump should execute") > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("ready!")
        );
    }

    #[test]
    fn browser_pumps_a_provider_worker_without_a_loopback_server() {
        let mut provider_resources = BTreeMap::new();
        provider_resources.insert(
            "/index.html".to_string(),
            Resource::new(
                "text/html",
                br#"<p id='status'>idle</p><script>
                  const status = document.getElementById("status");
                  const worker = new Worker("/worker.js");
                  worker.onmessage = (event) => { status.textContent = event.data; };
                  worker.postMessage("provider");
                </script>"#
                    .to_vec(),
            ),
        );
        provider_resources.insert(
            "/worker.js".to_string(),
            Resource::new(
                "text/javascript",
                br#"self.onmessage = (event) => { postMessage(event.data + "!"); };"#.to_vec(),
            ),
        );
        let mut browser = Browser::with_resource_provider(
            ResourceBundle::default(),
            Rc::new(MemoryProvider {
                resources: provider_resources,
            }),
        );
        browser
            .navigate("https://app.ceri.invalid/index.html")
            .expect("provider document should load");
        for _ in 0..5000 {
            if browser.pump().expect("worker pump should execute") > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("provider!")
        );
    }

    #[test]
    fn provider_worker_loads_module_imports_and_fetches_subresources() {
        let mut provider_resources = BTreeMap::new();
        provider_resources.insert(
            "/index.html".to_string(),
            Resource::new(
                "text/html",
                br#"<p id='status'>idle</p><script>
                  const status = document.getElementById("status");
                  const worker = new Worker("/worker.js", { type: "module" });
                  worker.addEventListener("message", (event) => { status.textContent = event.data; });
                  worker.addEventListener("error", (event) => { status.textContent = "error:" + event.message; });
                  worker.postMessage("provider");
                </script>"#
                .to_vec(),
            ),
        );
        provider_resources.insert(
            "/worker.js".to_string(),
            Resource::new(
                "text/javascript",
                br#"import { suffix } from "./worker-child.js";
                self.addEventListener("message", (event) => {
                  fetch("./worker-data.txt")
                    .then((response) => response.text())
                    .then((body) => postMessage(suffix(event.data) + ":" + body));
                });"#
                    .to_vec(),
            ),
        );
        provider_resources.insert(
            "/worker-child.js".to_string(),
            Resource::new(
                "text/javascript",
                b"export function suffix(value) { return value + '!'; }".to_vec(),
            ),
        );
        provider_resources.insert(
            "/worker-data.txt".to_string(),
            Resource::new("text/plain", b"remote".to_vec()),
        );
        let mut browser = Browser::with_resource_provider(
            ResourceBundle::default(),
            Rc::new(MemoryProvider {
                resources: provider_resources,
            }),
        );
        browser
            .navigate("https://app.ceri.invalid/index.html")
            .expect("provider document should load");
        for _ in 0..5000 {
            if browser.pump().expect("worker pump should execute") > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("provider!:remote")
        );
    }

    #[test]
    fn classic_provider_worker_imports_scripts_without_a_loopback_server() {
        let mut provider_resources = BTreeMap::new();
        provider_resources.insert(
            "/index.html".to_string(),
            Resource::new(
                "text/html",
                br#"<p id='status'>idle</p><script>
                  const status = document.getElementById("status");
                  const worker = new Worker("/worker.js");
                  worker.onmessage = (event) => { status.textContent = event.data; };
                  worker.postMessage("classic");
                </script>"#
                    .to_vec(),
            ),
        );
        provider_resources.insert(
            "/worker.js".to_string(),
            Resource::new(
                "text/javascript",
                b"importScripts('./worker-helper.js');".to_vec(),
            ),
        );
        provider_resources.insert(
            "/worker-helper.js".to_string(),
            Resource::new(
                "text/javascript",
                b"self.onmessage = (event) => { postMessage(event.data + '!'); };".to_vec(),
            ),
        );
        let mut browser = Browser::with_resource_provider(
            ResourceBundle::default(),
            Rc::new(MemoryProvider {
                resources: provider_resources,
            }),
        );
        browser
            .navigate("https://app.ceri.invalid/index.html")
            .expect("provider document should load");
        for _ in 0..5000 {
            if browser.pump().expect("worker pump should execute") > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("classic!")
        );
    }

    #[test]
    fn browser_instantiates_provider_wasm_without_a_loopback_server() {
        let wasm = vec![
            0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x01, 0x07, 0x01, 0x60, 0x02, 0x7f,
            0x7f, 0x01, 0x7f, 0x03, 0x02, 0x01, 0x00, 0x07, 0x07, 0x01, 0x03, 0x61, 0x64, 0x64,
            0x00, 0x00, 0x0a, 0x09, 0x01, 0x07, 0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b,
        ];
        let mut provider_resources = BTreeMap::new();
        provider_resources.insert(
            "/index.html".to_string(),
            Resource::new(
                "text/html",
                br#"<p id='status'>idle</p><script>
                  const status = document.getElementById("status");
                  fetch("/add.wasm")
                    .then((response) => response.arrayBuffer())
                    .then((bytes) => WebAssembly.instantiate(bytes))
                    .then((result) => { status.textContent = result.instance.exports.add(2, 3); });
                </script>"#
                    .to_vec(),
            ),
        );
        provider_resources.insert(
            "/add.wasm".to_string(),
            Resource::new("application/wasm", wasm),
        );
        let mut browser = Browser::with_resource_provider(
            ResourceBundle::default(),
            Rc::new(MemoryProvider {
                resources: provider_resources,
            }),
        );
        browser
            .navigate("https://app.ceri.invalid/index.html")
            .expect("provider document should load");
        for _ in 0..300 {
            browser.pump().expect("Wasm page task should execute");
            let ready = browser.document().ok().and_then(|document| {
                let document = document.borrow();
                let status = document.find_element_by_id("status")?;
                (document.element_text_content(status).as_deref() == Some("5")).then_some(())
            });
            if ready.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("5")
        );
    }

    #[test]
    fn parses_app_urls_without_a_loopback_authority() {
        let url = AppUrl::parse("HTTPS://APP.CERI.INVALID/docs/intro%2Ehtml?q=rust#top")
            .expect("app URL should parse");
        assert_eq!(url.path(), "/docs/intro.html");
        assert_eq!(url.query(), "q=rust");
        assert_eq!(url.fragment(), "top");
        assert_eq!(
            url.to_string(),
            "https://app.ceri.invalid/docs/intro.html?q=rust#top"
        );
    }

    #[test]
    fn external_requests_leave_the_app_origin_only_when_the_host_allows_them() {
        use std::collections::BTreeMap;

        struct SingleOrigin;

        impl ResourceProvider for SingleOrigin {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }

            fn provide_external(
                &self,
                request: &ExternalRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                if request.origin() != "https://api.example.test" {
                    return Ok(None);
                }
                ResourceResponse::new(
                    200,
                    "application/json",
                    BTreeMap::new(),
                    br#"{"ok":true}"#.to_vec(),
                )
                .map(Some)
            }
        }

        assert_eq!(
            external_url("https://api.example.test/v1/items?page=2")
                .expect("an https target should be accepted"),
            "https://api.example.test/v1/items?page=2"
        );
        assert!(matches!(
            external_url("http://api.example.test"),
            Err(NavigationError::InsecureScheme)
        ));
        assert!(matches!(
            external_url("https://app.ceri.invalid/data"),
            Err(NavigationError::WrongOrigin)
        ));
        assert!(external_url("https://user:pass@api.example.test").is_err());
        assert!(external_url("https://api.example.test/#fragment").is_err());

        let request = ExternalRequest::new(
            "https://api.example.test/v1/items",
            "post",
            BTreeMap::from([("content-type".to_string(), "application/json".to_string())]),
            b"{}".to_vec(),
        )
        .expect("a post request should build");
        assert_eq!(request.method(), "POST");
        assert_eq!(request.origin(), "https://api.example.test");
        let response = SingleOrigin
            .provide_external(&request)
            .expect("the allowed origin should answer")
            .expect("a response should exist");
        assert_eq!(response.status(), 200);

        let refused = ExternalRequest::new(
            "https://other.example.test/v1",
            "GET",
            BTreeMap::new(),
            Vec::new(),
        )
        .expect("a get request should build");
        assert!(
            SingleOrigin
                .provide_external(&refused)
                .expect("a refusal is not an error")
                .is_none()
        );

        // the default provider refuses every outside origin
        struct PackagedOnly;
        impl ResourceProvider for PackagedOnly {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }
        }
        assert!(
            PackagedOnly
                .provide_external(&request)
                .expect("the default refusal is not an error")
                .is_none()
        );
    }

    #[test]
    fn resolves_same_origin_resource_references() {
        let base = AppUrl::parse("https://app.ceri.invalid/docs/index.html?q=rust#top")
            .expect("base URL should parse");
        assert_eq!(
            base.resolve("theme.css")
                .expect("relative URL should resolve")
                .path(),
            "/docs/theme.css"
        );
        assert_eq!(
            base.resolve("../theme.css")
                .expect("parent URL should resolve")
                .path(),
            "/theme.css"
        );
        assert_eq!(
            base.resolve("/assets/app.js")
                .expect("root URL should resolve")
                .path(),
            "/assets/app.js"
        );
        assert_eq!(
            base.resolve("/")
                .expect("root navigation should resolve")
                .path(),
            "/"
        );
        let query = base.resolve("?version=2").expect("query should resolve");
        assert_eq!(query.path(), "/docs/index.html");
        assert_eq!(query.query(), "version=2");
        assert_eq!(query.fragment(), "");
        let fragment = base.resolve("#section").expect("fragment should resolve");
        assert_eq!(fragment.path(), "/docs/index.html");
        assert_eq!(fragment.query(), "q=rust");
        assert_eq!(fragment.fragment(), "section");
        assert_eq!(
            base.resolve("https://other.invalid/app.js")
                .expect_err("cross-origin URL should fail"),
            NavigationError::WrongOrigin
        );
    }

    #[test]
    fn rejects_cross_origin_and_unsafe_paths() {
        for (input, expected) in [
            ("http://app.ceri.invalid/", NavigationError::InsecureScheme),
            ("https://other.invalid/", NavigationError::WrongOrigin),
            (
                "https://app.ceri.invalid/%2e%2e/private",
                NavigationError::DotSegment,
            ),
            (
                "https://app.ceri.invalid/assets%2fapp.js",
                NavigationError::EncodedSeparator,
            ),
        ] {
            assert_eq!(
                AppUrl::parse(input).expect_err("URL should be rejected"),
                expected
            );
        }
    }

    #[test]
    fn navigates_between_packaged_html_resources() {
        let mut resources = bundle("<p id='status'>home</p>");
        resources
            .insert(
                "/about.html",
                "text/html",
                b"<p id='status'>about</p>".to_vec(),
            )
            .expect("about page should be accepted");
        let mut browser = Browser::new(resources);

        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("home should load"),
            NavigationStatus::Loaded
        );
        assert_eq!(browser.current_url().unwrap().path(), "/");
        assert_eq!(browser.history().len(), 1);
        assert_eq!(
            {
                let document = browser.document().unwrap();
                let document = document.borrow();
                document.element_text_content(document.node_at(&[0, 1]))
            }
            .as_deref(),
            Some("home")
        );

        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/about.html")
                .expect("about should load"),
            NavigationStatus::Loaded
        );
        assert_eq!(browser.current_url().unwrap().path(), "/about.html");
        assert_eq!(browser.history().len(), 2);
    }

    #[test]
    fn validates_resource_requests_before_the_provider_boundary() {
        let url = AppUrl::parse("https://app.ceri.invalid/api").expect("request URL should parse");
        let mut headers = BTreeMap::new();
        headers.insert("X-Trace".to_string(), "lab".to_string());
        let request = ResourceRequest::new(url, "post", headers, br#"{"ok":true}"#.to_vec())
            .expect("request should be accepted");
        assert_eq!(request.method(), "POST");
        assert_eq!(request.headers().get("x-trace"), Some(&"lab".to_string()));
        assert_eq!(request.body(), br#"{"ok":true}"#);
        assert_eq!(
            ResourceRequest::new(
                request.url().clone(),
                "GET",
                BTreeMap::new(),
                b"body".to_vec()
            )
            .expect_err("GET bodies should be rejected"),
            NavigationError::RequestBodyNotAllowed("GET".to_string())
        );
        let mut response_headers = BTreeMap::new();
        response_headers.insert("Content-Type".to_string(), "application/json".to_string());
        let response = ResourceResponse::new(
            201,
            "application/json; charset=utf-8",
            response_headers,
            br#"{"ok":true}"#.to_vec(),
        )
        .expect("response should be accepted");
        assert_eq!(response.status(), 201);
        assert_eq!(
            response.headers().get("content-type"),
            Some(&"application/json".to_string())
        );
        assert_eq!(
            ResourceResponse::new(99, "text/plain", BTreeMap::new(), Vec::new())
                .expect_err("invalid response statuses should be rejected"),
            NavigationError::InvalidResponseStatus(99)
        );
    }

    #[test]
    fn activates_nested_links_without_a_loopback_server() {
        let mut resources = bundle(
            r#"<main><a id="go" href="/about.html"><span id="label">open</span></a><p id="status">home</p></main>"#,
        );
        resources
            .insert(
                "/about.html",
                "text/html",
                br#"<p id="status">about</p>"#.to_vec(),
            )
            .expect("about page should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("home should load");
        assert!(
            browser
                .click_id("label")
                .expect("nested link should activate")
        );
        assert_eq!(browser.current_url().unwrap().path(), "/about.html");
        assert_eq!(browser.history().len(), 2);
        let document = browser.document().expect("about document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("about")
        );
    }

    fn element_text(browser: &Browser, id: &str) -> String {
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let node = document
            .find_element_by_id(id)
            .expect("element should exist");
        document.text_content(node)
    }

    #[test]
    fn a_nonce_set_through_the_property_lets_a_script_past_the_policy() {
        let mut browser = Browser::new(bundle(
            r#"<meta http-equiv="Content-Security-Policy" content="script-src 'nonce-abc'">
            <p id="out"></p>
            <script nonce="abc">
                const out = document.getElementById("out");
                const seen = [];
                for (const nonce of ["abc", "wrong"]) {
                    const script = document.createElement("script");
                    script.nonce = nonce;
                    script.text = `document.getElementById("out").dataset.${nonce} = "ran"`;
                    seen.push(script.nonce, script.getAttribute("nonce"), script.text.length > 0);
                    out.after(script);
                }
                const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
                svg.setAttribute("nonce", "n");
                const marked = document.createElement("div");
                marked.setAttribute("nonce", "first");
                marked.nonce = "own";
                const own = marked.nonce;
                marked.setAttribute("nonce", "second");
                seen.push(svg.nonce, own, marked.nonce, document.currentScript.nonce);
                globalThis.noted = seen.join("|");
            </script>"#,
        ));
        browser.navigate("https://app.ceri.invalid/").unwrap();
        browser.pump().unwrap();
        assert_eq!(
            browser
                .evaluate_script(
                    "[noted, document.getElementById('out').dataset.abc, document.getElementById('out').dataset.wrong].join('|')"
                )
                .unwrap(),
            "abc||true|wrong||true|n|own|second|abc|ran|"
        );
        let refused = browser.console_logs().to_vec();
        assert_eq!(refused.len(), 1);
        // the hash of the script that carries the wrong nonce
        assert!(refused[0].contains("sha256-GhC4lBmw/oMeeTd3oQGsPJ4J+9+4PnBTo9Ju3uyyeuU="));
    }

    #[test]
    fn a_meta_policy_refuses_what_it_does_not_list_and_logs_each_refusal() {
        let mut browser = Browser::new(bundle(
            r#"<meta http-equiv="Content-Security-Policy" content="default-src 'self'; script-src 'self' 'nonce-abc'">
            <p id="out">idle</p><p id="box" style="color: red"></p>
            <button id="press" onclick="document.getElementById('out').textContent = 'pressed'">press</button>
            <img src="https://files.ceri.invalid/a.png" width="4" height="4">
            <script>document.getElementById("out").textContent = "inline ran";</script>
            <script nonce="abc">
                const notes = [];
                try { new Function("return 1"); notes.push("function ran"); } catch (error) { notes.push(error.name); }
                fetch("https://example.com/feed").then(
                    () => notes.push("fetched"),
                    (error) => notes.push(error.name),
                ).then(() => { document.getElementById("out").textContent = notes.join(","); });
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser.pump().expect("the fetch should settle");
        assert!(browser.click_id("press").expect("click should dispatch"));
        assert_eq!(element_text(&browser, "out"), "EvalError,TypeError");
        let document = browser.document().expect("document should exist");
        let boxed = document.borrow().find_element_by_id("box").expect("box");
        assert!(document.borrow().style_blocked(boxed));
        browser
            .paint(Size {
                width: 100.0,
                height: 60.0,
            })
            .expect("page should paint");
        let logs = browser.console_logs().to_vec();
        let script = "\"script-src 'self' 'nonce-abc'\".";
        let has = |prefix: &str| logs.iter().any(|line| line.starts_with(prefix));
        assert!(
            has(&format!(
                "Refused to execute inline script because it violates the following Content \
                 Security Policy directive: {script} Either the 'unsafe-inline' keyword, a hash \
                 ('sha256-"
            )),
            "{logs:?}"
        );
        assert!(
            has(&format!(
                "Refused to execute inline event handler because it violates the following \
                 Content Security Policy directive: {script}"
            )),
            "{logs:?}"
        );
        assert!(
            has(
                "Refused to apply inline style because it violates the following Content \
                 Security Policy directive: \"default-src 'self'\"."
            ),
            "{logs:?}"
        );
        for line in [
            format!(
                "Refused to evaluate a string as JavaScript because 'unsafe-eval' is not an \
                 allowed source of script in the following Content Security Policy directive: \
                 {script}"
            ),
            "Refused to connect to 'https://example.com/feed' because it violates the following \
             Content Security Policy directive: \"default-src 'self'\". Note that 'connect-src' \
             was not explicitly set, so 'default-src' is used as a fallback."
                .to_string(),
            "Refused to load the image 'https://files.ceri.invalid/a.png' because it violates the \
             following Content Security Policy directive: \"default-src 'self'\". Note that \
             'img-src' was not explicitly set, so 'default-src' is used as a fallback."
                .to_string(),
        ] {
            assert_eq!(
                logs.iter().filter(|logged| **logged == line).count(),
                1,
                "{line} in {logs:?}"
            );
        }
    }

    #[test]
    fn an_app_policy_runs_bundled_inline_code_and_still_refuses_eval() {
        let mut browser = Browser::new(bundle(
            r#"<p id="out">idle</p><script>
                let note;
                try { new Function("return 1"); note = "ran"; } catch (error) { note = error.name; }
                document.getElementById("out").textContent = note;
            </script>"#,
        ))
        .with_content_security_policy("default-src 'self'");
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(element_text(&browser, "out"), "EvalError");
        assert_eq!(
            browser.console_logs(),
            [
                "Refused to evaluate a string as JavaScript because 'unsafe-eval' is not an allowed \
              source of script in the following Content Security Policy directive: \
              \"default-src 'self'\"."
            ]
        );
    }

    #[test]
    fn label_click_activates_associated_control_without_a_loopback_server() {
        let mut browser = Browser::new(bundle(
            r#"<label id="name-label" for="name">Name</label><input id="name"><p id="status">idle</p><script>
                const input = document.getElementById("name");
                input.addEventListener("focus", () => {
                    document.getElementById("status").textContent = "focused:" + document.activeElement.id;
                });
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("label page should load");
        assert!(
            browser
                .click_id("name-label")
                .expect("label click should activate the input")
        );
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("focused:name")
        );
    }

    #[test]
    fn navigation_applies_autofocus_after_script_startup_without_a_loopback_server() {
        let mut browser = Browser::new(bundle(
            r#"<div autofocus>ignored</div><input id="name" autofocus><p id="status">idle</p><script>
                document.getElementById("name").addEventListener("focus", () => {
                    document.getElementById("status").textContent = "focused:" + document.activeElement.id;
                });
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("autofocus page should load");
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("focused:name")
        );
    }

    #[test]
    fn readonly_navigation_control_rejects_host_edits_without_a_loopback_server() {
        let mut browser = Browser::new(bundle(
            r#"<input id="name" value="rust" readonly><p id="status">idle</p><script>
                const input = document.getElementById("name");
                input.addEventListener("focus", () => { document.getElementById("status").textContent = "focused"; });
                input.addEventListener("input", () => { document.getElementById("status").textContent = "edited"; });
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("readonly page should load");
        assert!(
            browser
                .click_id("name")
                .expect("readonly control should focus")
        );
        assert!(
            !browser
                .insert_text("!")
                .expect("readonly control should reject host text")
        );
        assert!(
            !browser
                .key_down("Backspace")
                .expect("readonly control should reject deletion")
        );
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("focused")
        );
    }

    #[test]
    fn maxlength_navigation_control_caps_host_text_without_a_loopback_server() {
        let mut browser = Browser::new(bundle(
            r#"<input id="name" maxlength="4" value="ab"><p id="status">idle</p><script>
                const input = document.getElementById("name");
                input.addEventListener("input", (event) => {
                    document.getElementById("status").textContent = event.data + "|" + input.value;
                });
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("maxlength page should load");
        assert!(
            browser
                .click_id("name")
                .expect("maxlength control should focus")
        );
        assert!(
            browser
                .insert_text("😀x")
                .expect("host text should stop at maxlength")
        );
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("😀|😀ab")
        );
    }

    #[test]
    fn invalid_form_submission_stays_on_packaged_page_without_a_loopback_server() {
        let mut resources = bundle(
            r#"<form action="/done.html"><input id="name" required><button id="submit" type="submit">send</button></form><p id="status">idle</p><script>
                const form = document.querySelector("form");
                const name = document.getElementById("name");
                name.addEventListener("invalid", () => { document.getElementById("status").textContent = "invalid"; });
                form.addEventListener("submit", () => { document.getElementById("status").textContent = "submitted"; });
            </script>"#,
        );
        resources
            .insert(
                "/done.html",
                "text/html",
                br#"<p id="status">done</p>"#.to_vec(),
            )
            .expect("destination page should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("validation page should load");
        assert!(
            browser
                .click_id("submit")
                .expect("invalid submit click should dispatch")
        );
        assert_eq!(browser.current_url().unwrap().path(), "/");
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("invalid")
        );
        assert!(browser.click_id("name").expect("name input should focus"));
        assert!(
            browser
                .insert_text("Ceri")
                .expect("required value should accept host text")
        );
        assert!(
            browser
                .click_id("submit")
                .expect("valid submit click should navigate")
        );
        assert_eq!(browser.current_url().unwrap().path(), "/done.html");
    }

    #[test]
    fn click_default_navigation_respects_prevent_default() {
        let mut browser = Browser::new(bundle(
            r#"<a id="go" href="/about.html"><span id="label">open</span></a><p id="status">home</p><script>
                const link = document.getElementById("go");
                const status = document.getElementById("status");
                link.addEventListener("click", (event) => {
                    event.preventDefault();
                    status.textContent = event.defaultPrevented;
                });
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("home should load");
        assert!(browser.click_id("label").expect("click should dispatch"));
        assert_eq!(browser.current_url().unwrap().path(), "/");
        assert_eq!(browser.history().len(), 1);
        let document = browser.document().expect("home document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("true")
        );
    }

    #[test]
    fn location_replace_navigates_and_replaces_history() {
        let mut resources = bundle(
            r#"<button id="go">open</button><p id="status">home</p><script>
                document.getElementById("go").addEventListener("click", () => {
                    window.location.replace("/about.html");
                });
            </script>"#,
        );
        resources
            .insert(
                "/about.html",
                "text/html",
                br#"<p id="status">about</p>"#.to_vec(),
            )
            .expect("about page should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("home should load");
        assert!(
            browser
                .click_id("go")
                .expect("location replace should navigate")
        );
        assert_eq!(browser.current_url().unwrap().path(), "/about.html");
        assert_eq!(browser.history().len(), 1);
        assert_eq!(browser.history()[0].path(), "/about.html");
    }

    #[test]
    fn location_reload_loads_a_fresh_document_and_keeps_the_entry_state() {
        let mut browser = Browser::new(bundle(
            r#"<button id="go">reload</button><p id="status"></p><script>
                document.getElementById("status").textContent = JSON.stringify(history.state);
                document.getElementById("go").addEventListener("click", () => {
                    history.replaceState({ draft: 6 }, "");
                    history.pushState({ draft: 7 }, "");
                    location.reload();
                });
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("home should load");
        let first = browser.document().expect("home document should exist");
        assert!(browser.click_id("go").expect("reload should navigate"));
        let second = browser.document().expect("reloaded document should exist");
        assert!(!Rc::ptr_eq(&first, &second));
        assert_eq!(browser.history().len(), 2);
        let status = second
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            second.borrow().element_text_content(status).as_deref(),
            Some(r#"{"draft":7}"#)
        );
    }

    #[test]
    fn location_assignment_navigates_with_push_history() {
        let mut resources = bundle(
            r#"<button id="go">open</button><script>
                document.getElementById("go").addEventListener("click", () => {
                    window.location = "/about.html";
                });
            </script>"#,
        );
        resources
            .insert(
                "/about.html",
                "text/html",
                br#"<p id="status">about</p>"#.to_vec(),
            )
            .expect("about page should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("home should load");
        assert!(
            browser
                .click_id("go")
                .expect("location assignment should navigate")
        );
        assert_eq!(browser.current_url().unwrap().path(), "/about.html");
        assert_eq!(browser.history().len(), 2);
    }

    #[test]
    fn spa_history_push_state_and_popstate_keep_the_document() {
        let mut browser = Browser::new(bundle(
            r#"<button id="push">push</button><button id="back">back</button><p id="status">home</p><script>
                const status = document.getElementById("status");
                window.addEventListener("popstate", (event) => {
                    if (event.state === null) {
                        status.textContent = location.pathname + "|none";
                    } else {
                        status.textContent = location.pathname + "|" + event.state.view;
                    }
                });
                document.getElementById("push").addEventListener("click", () => {
                    window.history.pushState({ view: "details" }, "", "/details");
                    status.textContent = location.pathname + "|" + window.history.state.view + "/" + window.history.length;
                });
                document.getElementById("back").addEventListener("click", () => {
                    window.history.back();
                });
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("home should load");
        let home_document = browser.document().expect("home document should exist");
        assert!(browser.click_id("push").expect("pushState should run"));
        assert_eq!(browser.current_url().unwrap().path(), "/details");
        assert_eq!(browser.history().len(), 2);
        assert!(Rc::ptr_eq(
            &home_document,
            &browser
                .document()
                .expect("SPA document should remain loaded")
        ));
        let status = browser
            .document()
            .expect("SPA document should exist")
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            browser
                .document()
                .expect("SPA document should exist")
                .borrow()
                .element_text_content(status)
                .as_deref(),
            Some("/details|details/2")
        );
        assert!(browser.click_id("back").expect("history.back should run"));
        assert_eq!(browser.current_url().unwrap().path(), "/");
        assert!(Rc::ptr_eq(
            &home_document,
            &browser
                .document()
                .expect("SPA document should remain loaded")
        ));
        assert_eq!(
            browser
                .document()
                .expect("SPA document should exist")
                .borrow()
                .element_text_content(status)
                .as_deref(),
            Some("/|none")
        );
        assert!(browser.forward().expect("history forward should run"));
        assert_eq!(browser.current_url().unwrap().path(), "/details");
        assert_eq!(
            browser
                .document()
                .expect("SPA document should exist")
                .borrow()
                .element_text_content(status)
                .as_deref(),
            Some("/details|details")
        );
    }

    #[test]
    fn history_replace_state_updates_the_current_entry() {
        let mut browser = Browser::new(bundle(
            r#"<button id="replace">replace</button><p id="status">home</p><script>
                const status = document.getElementById("status");
                document.getElementById("replace").addEventListener("click", () => {
                    history.replaceState({ view: "settings" }, "", "/settings");
                    status.textContent = window.history.state.view + "/" + window.history.length;
                });
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("home should load");
        assert!(
            browser
                .click_id("replace")
                .expect("replaceState should run")
        );
        assert_eq!(browser.current_url().unwrap().path(), "/settings");
        assert_eq!(browser.history().len(), 1);
        let document = browser.document().expect("SPA document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("settings/1")
        );
    }

    #[test]
    fn history_traversal_reloads_different_documents() {
        let mut resources =
            bundle(r#"<a id="about" href="/about.html">about</a><p id="status">home</p>"#);
        resources
            .insert(
                "/about.html",
                "text/html",
                br#"<p id="status">about</p>"#.to_vec(),
            )
            .expect("about page should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("home should load");
        assert!(
            browser
                .click_id("about")
                .expect("about link should activate")
        );
        assert_eq!(browser.current_url().unwrap().path(), "/about.html");
        assert!(browser.back().expect("history back should run"));
        assert_eq!(browser.current_url().unwrap().path(), "/");
        let document = browser.document().expect("home document should reload");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("home")
        );
        assert!(browser.forward().expect("history forward should run"));
        assert_eq!(browser.current_url().unwrap().path(), "/about.html");
        let document = browser.document().expect("about document should reload");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("about")
        );
    }

    #[test]
    fn storage_survives_full_document_navigation() {
        let mut resources = bundle(
            r#"<a id="next" href="/next.html">next</a><script>
                localStorage.setItem("token", "ready");
                sessionStorage.setItem("draft", "open");
            </script>"#,
        );
        resources
            .insert(
                "/next.html",
                "text/html",
                br#"<p id="status"></p><script>
                    const status = document.getElementById("status");
                    status.textContent = localStorage.getItem("token") + "|" + sessionStorage.getItem("draft");
                </script>"#
                    .to_vec(),
            )
            .expect("next page should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("home should load");
        assert!(browser.click_id("next").expect("next link should activate"));
        let document = browser.document().expect("next document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("ready|open")
        );
    }

    #[test]
    fn cache_storage_survives_full_document_navigation_without_a_loopback_server() {
        let mut resources = bundle(
            r#"<a id="next" href="/next.html">next</a><script>
                async function seed() {
                    const cache = await caches.open("shell");
                    await cache.put("/offline.txt", new Response("stored", { status: 203 }));
                }
                seed();
            </script>"#,
        );
        resources
            .insert(
                "/next.html",
                "text/html",
                br#"<p id="status"></p><script>
                    async function readCache() {
                        const response = await caches.match("/offline.txt");
                        document.getElementById("status").textContent = response.status + "|" + await response.text();
                    }
                    readCache();
                </script>"#
                    .to_vec(),
            )
            .expect("next page should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("home should load");
        assert!(browser.click_id("next").expect("next link should activate"));
        let document = browser.document().expect("next document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("203|stored")
        );
    }

    #[test]
    fn indexed_db_survives_full_document_navigation_without_a_loopback_server() {
        let mut resources = bundle(
            r#"<a id="next" href="/next.html">next</a><script>
                const open = indexedDB.open("notes", 1);
                open.onupgradeneeded = event => {
                    event.target.result.createObjectStore("notes", { keyPath: "id" });
                };
                open.onsuccess = event => {
                    event.target.result
                        .transaction("notes", "readwrite")
                        .objectStore("notes")
                        .put({ id: "persist", value: "yes" });
                };
            </script>"#,
        );
        resources
            .insert(
                "/next.html",
                "text/html",
                br#"<p id="status"></p><script>
                    const open = indexedDB.open("notes");
                    open.onsuccess = event => {
                        const request = event.target.result
                            .transaction("notes")
                            .objectStore("notes")
                            .get("persist");
                        request.onsuccess = event => {
                            document.getElementById("status").textContent = event.target.result.value;
                        };
                    };
                </script>"#
                    .to_vec(),
            )
            .expect("next page should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("home should load");
        assert!(browser.click_id("next").expect("next link should activate"));
        let document = browser.document().expect("next document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("yes")
        );
    }

    #[test]
    fn persistent_storage_survives_browser_restart_without_a_loopback_server() {
        let storage_root = std::env::temp_dir().join(format!(
            "ceri-engine-storage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock should be after the epoch")
                .as_nanos()
        ));
        let seed_resources = bundle(
            r#"<script>
                localStorage.setItem("token", "disk");
                caches.open("shell").then(cache =>
                    cache.put("/offline.txt", new Response("cached", { status: 207 }))
                );
                const open = indexedDB.open("notes", 1);
                open.onupgradeneeded = event => {
                    event.target.result.createObjectStore("notes", { keyPath: "id" });
                };
                open.onsuccess = event => {
                    event.target.result
                        .transaction("notes", "readwrite")
                        .objectStore("notes")
                        .put({
                            id: "record",
                            value: "db",
                            bytes: new Uint8Array([1, 2]),
                            map: new Map([["kind", "structured"]]),
                            blob: new Blob(["blob"], { type: "text/plain" }),
                            file: new File(["file"], "report.txt", { type: "text/file" })
                        });
                };
            </script>"#,
        );
        let read_resources = bundle(
            r#"<p id="status"></p><script>
                const open = indexedDB.open("notes");
                open.onsuccess = event => {
                    const request = event.target.result
                        .transaction("notes")
                        .objectStore("notes")
                        .get("record");
                    request.onsuccess = event => {
                        caches.match("/offline.txt").then(response => {
                            const statusCode = response.status;
                            response.text().then(text => {
                                document.getElementById("status").textContent =
                                    localStorage.getItem("token") + "|" + event.target.result.value +
                                    "|" + event.target.result.bytes[1] + "|" +
                                    event.target.result.map.size + "|" + event.target.result.blob.type +
                                    "|" + event.target.result.file.name + "|" + statusCode + ":" + text;
                            });
                        });
                    };
                };
            </script>"#,
        );
        {
            let mut browser = Browser::new(seed_resources)
                .with_storage_directory(&storage_root)
                .expect("persistent storage should initialize");
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("seed page should load");
        }
        assert!(storage_root.join("storage.bin").is_file());
        {
            let mut browser = Browser::new(read_resources)
                .with_storage_directory(&storage_root)
                .expect("persistent storage should reopen");
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("read page should load");
            let document = browser.document().expect("read document should exist");
            let status = document
                .borrow()
                .find_element_by_id("status")
                .expect("status should exist");
            assert_eq!(
                document.borrow().element_text_content(status).as_deref(),
                Some("disk|db|2|1|text/plain|report.txt|207:cached")
            );
        }
        std::fs::remove_dir_all(&storage_root).expect("test storage should be cleaned up");
    }

    #[test]
    fn persistent_storage_rejects_corrupt_snapshots() {
        let storage_root = std::env::temp_dir().join(format!(
            "ceri-engine-storage-corrupt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock should be after the epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&storage_root).expect("test storage root should be created");
        std::fs::write(storage_root.join("storage.bin"), b"corrupt")
            .expect("corrupt snapshot should be written");
        let result = Browser::new(bundle("<p>page</p>")).with_storage_directory(&storage_root);
        assert!(result.is_err());
        std::fs::remove_dir_all(&storage_root).expect("test storage should be cleaned up");
    }

    #[test]
    fn seeded_local_storage_reaches_pages_once() {
        let storage_root =
            std::env::temp_dir().join(format!("ceri-engine-storage-seed-{}", std::process::id()));
        let seed = |value: &str| {
            let value = value.to_string();
            crate::script::seed_local_storage(&storage_root, move || {
                Ok(vec![("view".to_string(), value)])
            })
            .expect("seeding should work")
        };
        assert!(seed("{\"zoom\":3}"));
        assert!(!seed("{\"zoom\":1}"));
        let mut browser = Browser::new(bundle(
            r#"<p id="out"></p><script>
                document.getElementById("out").textContent = localStorage.getItem("view");
            </script>"#,
        ))
        .with_storage_directory(&storage_root)
        .expect("seeded storage should open");
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(element_text(&browser, "out"), "{\"zoom\":3}");
        std::fs::remove_dir_all(&storage_root).expect("test storage should be cleaned up");
    }

    #[test]
    fn an_svg_class_name_reads_its_prototype_methods() {
        let mut browser = Browser::new(bundle(r#"<svg id="s" class="a"></svg>"#));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const c = document.getElementById('s').className;
                    [String(c), c.toString(), Object.prototype.toString.call(c), c.baseVal, c.hasOwnProperty('baseVal')].join('|')"#
                )
                .expect("class name should read"),
            "[object SVGAnimatedString]|[object SVGAnimatedString]|[object SVGAnimatedString]|a|false"
        );
    }

    #[test]
    fn part_and_sandbox_are_token_lists() {
        let mut browser = Browser::new(bundle(
            r#"<div id="d" part="a b"></div><iframe id="f" sandbox="allow-scripts"></iframe>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const r = [], d = document.getElementById('d'), f = document.getElementById('f');
r.push(String(d.part), d.part.length, d.part === d.part, d.part instanceof DOMTokenList, d.part.contains('b'));
d.part.add('c'); d.part.remove('a'); r.push(d.getAttribute('part'));
d.part = 'x y'; r.push(d.getAttribute('part'), d.part.value);
try { d.part.supports('x'); r.push('ok'); } catch (e) { r.push(e.name); }
r.push(typeof f.sandbox, String(f.sandbox), f.sandbox.supports('allow-forms'), f.sandbox.supports('allow-bogus'), f.sandbox.supports('ALLOW-FORMS'));
f.sandbox = 'allow-forms'; r.push(f.getAttribute('sandbox'));
f.sandbox.toggle('allow-popups'); r.push(f.getAttribute('sandbox'), [...f.sandbox].join('+'));
const p = document.createElement('p'); r.push(p.part.length, p.getAttribute('part'), p.sandbox);
const c = document.createElement('i'); c.classList = 'q w'; r.push(c.className);
r.join('|')"#
                )
                .expect("token lists should read"),
            "a b|2|true|true|true|b c|x y|x y|TypeError|object|allow-scripts|true|false|true|allow-forms|allow-forms allow-popups|allow-forms+allow-popups|0|||q w"
        );
    }

    #[test]
    fn iterator_concat_opens_each_iterable_in_turn() {
        let mut browser = Browser::new(bundle("<p>concat</p>"));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const log = [];
                    const tracked = (name, values) => ({ [Symbol.iterator]() {
                        log.push('open ' + name);
                        let i = 0;
                        return {
                            next() { return i < values.length ? { value: values[i++], done: false } : { done: true }; },
                            return() { log.push('close ' + name); return {}; },
                        };
                    } });
                    const errors = [() => Iterator.concat('ab'), () => Iterator.concat(1), () => Iterator.concat({})].map(f => {
                        try { f(); return 'none'; } catch (e) { return e.name; }
                    });
                    const lazy = Iterator.concat(tracked('a', [1]), tracked('b', [2]));
                    log.push('made');
                    lazy.next();
                    lazy.next();
                    const closing = Iterator.concat(tracked('c', [1, 2]));
                    closing.next();
                    closing.return();
                    Iterator.concat(tracked('d', [1])).return();
                    [[...Iterator.concat([1, 2], new Set([3]))].join(), log.join('/'), JSON.stringify(closing.next()),
                     JSON.stringify(Iterator.concat().next()), Object.prototype.toString.call(Iterator.concat()),
                     Iterator.concat([1, 2, 3]).map(x => x * 2).toArray().join(), Iterator.concat.length, ...errors].join(' | ')"#
                )
                .expect("concat should run"),
            "1,2,3 | made/open a/open b/open c/close c | {\"done\":true} | {\"done\":true} | \
             [object Iterator Helper] | 2,4,6 | 0 | TypeError | TypeError | TypeError"
        );
    }

    #[test]
    fn relative_times_follow_locale_style_and_number_format() {
        let mut browser = Browser::new(bundle("<p>times</p>"));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const r = (l, o) => new Intl.RelativeTimeFormat(l, o);
                    [r('en', { style: 'short' }).format(-5, 'minutes'), r('en', { style: 'narrow' }).format(2, 'hour'),
                     r('en', { numeric: 'auto' }).format(0, 'minute'), r('en', { style: 'short', numeric: 'auto' }).format(-1, 'year'),
                     r('de', { numeric: 'auto' }).format(-1, 'day'), r('de', { numeric: 'auto' }).format(2, 'day'), r('fr').format(-3, 'week'),
                     r('ru').format(-2, 'day'), r('ru').format(-5, 'day'), r('ja').format(1, 'month'), r('en').format(1234.5, 'day'),
                     r('en').formatToParts(-1234, 'days').map(p => p.type + ':' + (p.unit || '-')).join(' '),
                     JSON.stringify(r('en-GB', { style: 'short' }).resolvedOptions())].join(' | ')"#
                )
                .expect("times should format"),
            "5 min. ago | in 2h | this minute | last yr. | gestern | übermorgen | il y a 3 semaines | \
             2 дня назад | 5 дней назад | 1 か月後 | in 1,234.5 days | \
             integer:day group:day integer:day literal:- | \
             {\"locale\":\"en-GB\",\"style\":\"short\",\"numeric\":\"always\",\"numberingSystem\":\"latn\"}"
        );
    }

    #[test]
    fn date_ranges_collapse_the_fields_both_ends_share() {
        let mut browser = Browser::new(bundle("<p>dates</p>"));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const D = (...a) => new Date(Date.UTC(...a));
                    const a = D(2024, 2, 5, 14, 7);
                    const f = o => new Intl.DateTimeFormat('en-US', Object.assign({ timeZone: 'UTC' }, o));
                    const md = f({ month: 'short', day: 'numeric' });
                    const errors = [() => md.formatRange(a), () => md.formatRange(NaN, a)].map(g => {
                        try { g(); return 'none'; } catch (e) { return e.name; }
                    });
                    [md.formatRange(a, D(2024, 2, 5, 20)), md.formatRange(a, D(2024, 2, 9)), md.formatRange(a, D(2025, 0, 2)),
                     f({ dateStyle: 'medium' }).formatRange(a, D(2024, 3, 9)), f({ dateStyle: 'full' }).formatRange(a, D(2024, 2, 9)),
                     f({ dateStyle: 'short' }).formatRange(a, D(2024, 2, 9)), f({ year: 'numeric', month: 'long' }).formatRange(a, D(2024, 3, 9)),
                     f({ hour: 'numeric', minute: '2-digit' }).formatRange(a, D(2024, 2, 5, 14, 45)),
                     f({ timeStyle: 'short' }).formatRange(a, D(2024, 2, 5, 9)), f({ timeStyle: 'short' }).formatRange(a, D(2024, 2, 9, 10)),
                     f({ dateStyle: 'medium', timeStyle: 'short' }).formatRange(a, D(2024, 2, 5, 15, 15)),
                     md.formatRangeToParts(a, D(2024, 2, 9)).map(p => p.type + ':' + p.source).join(' '), ...errors]
                        .join(' | ').replace(/\u2013/g, '-')"#
                )
                .expect("ranges should format"),
            "Mar 5 | Mar 5 - 9 | Mar 5, 2024 - Jan 2, 2025 | Mar 5 - Apr 9, 2024 | \
             Tuesday, March 5 - Saturday, March 9, 2024 | 3/5/24 - 3/9/24 | March - April 2024 | \
             2:07 - 2:45 PM | 2:07 PM - 9:00 AM | 3/5/2024, 2:07 PM - 3/9/2024, 10:00 AM | \
             Mar 5, 2024, 2:07 - 3:15 PM | month:shared literal:shared day:startRange literal:shared day:endRange | \
             TypeError | RangeError"
        );
    }

    #[test]
    fn zero_takes_no_sign_and_short_months_keep_their_abbreviation() {
        let mut browser = Browser::new(bundle("<p>zero</p>"));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const n = o => new Intl.NumberFormat('en-US', o).format;
                    const d = (l, o) => new Intl.DateTimeFormat(l, Object.assign({ timeZone: 'UTC' }, o)).format(Date.UTC(2024, 3, 9));
                    [n({ signDisplay: 'exceptZero', minimumFractionDigits: 2 })(0), n({ signDisplay: 'negative', style: 'currency', currency: 'USD' })(-0.001),
                     n({ signDisplay: 'exceptZero', notation: 'scientific' })(0), d('de-DE', { month: 'short', day: 'numeric' }),
                     d('lt-LT', { weekday: 'long', month: 'short', day: 'numeric', year: 'numeric' })].join(' | ')"#
                )
                .expect("values should format"),
            "0.00 | $0.00 | 0E0 | 9. Apr. | 2024 m. bal. 9 d., antradienis"
        );
    }

    #[test]
    fn number_formats_take_sign_rounding_currency_and_notation_options() {
        let mut browser = Browser::new(bundle("<p>numbers</p>"));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const n = (o, v, l = 'en-US') => new Intl.NumberFormat(l, o).format(v);
                    const modes = ['ceil', 'floor', 'trunc', 'halfEven'].map(mode =>
                        [2.5, -2.5, 3.5, -0.001].map(v => n({ maximumFractionDigits: 0, roundingMode: mode }, v)).join(','));
                    [...modes,
                     [5, -5, 0, -0].map(v => n({ signDisplay: 'exceptZero' }, v)).join(','),
                     [5, -0].map(v => n({ signDisplay: 'always' }, v)).join(','),
                     n({ style: 'currency', currency: 'USD', currencySign: 'accounting' }, -5),
                     n({ style: 'currency', currency: 'EUR', currencyDisplay: 'code' }, 5),
                     n({ style: 'currency', currency: 'CAD', currencyDisplay: 'narrowSymbol' }, 5),
                     n({ style: 'currency', currency: 'CHF' }, 5),
                     [12345, 0.000123, 9.9999].map(v => n({ notation: 'scientific' }, v)).join(','),
                     n({ notation: 'engineering' }, 1234567),
                     n({ minimumFractionDigits: 2, trailingZeroDisplay: 'stripIfInteger' }, 5),
                     n({}, 1234567.89, 'en-IN')].join(' | ')"#
                )
                .expect("numbers should format"),
            "3,-2,4,-0 | 2,-3,3,-1 | 2,-2,3,-0 | 2,-2,4,-0 | +5,-5,0,0 | +5,-0 | ($5.00) | \
             EUR\u{a0}5.00 | $5.00 | CHF\u{a0}5.00 | 1.235E4,1.23E-4,1E1 | 1.235E6 | 5 | 12,34,567.89"
        );
    }

    #[test]
    fn number_format_units_read_in_english_forms() {
        let mut browser = Browser::new(bundle("<p>units</p>"));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const f = (unit, display, n) => new Intl.NumberFormat('en', { style: 'unit', unit, unitDisplay: display }).format(n);
                    const errors = [{ style: 'unit' }, { style: 'unit', unit: 'parsec' }].map(o => {
                        try { new Intl.NumberFormat('en', o); return 'none'; } catch (e) { return e.name; }
                    });
                    const resolved = new Intl.NumberFormat('en', { style: 'unit', unit: 'meter' }).resolvedOptions();
                    [f('kilometer', 'short', 5), f('day', 'short', 1), f('day', 'short', 5), f('foot', 'long', 1), f('foot', 'long', 5),
                     f('celsius', 'short', -5), f('hour', 'narrow', 5), f('kilometer-per-hour', 'long', 1), f('mile-per-hour', 'short', 5),
                     f('megabyte-per-second', 'narrow', 2.5), f('kilogram', 'long', 1.5),
                     JSON.stringify(new Intl.NumberFormat('en', { style: 'unit', unit: 'kilometer-per-hour' }).formatToParts(5)),
                     resolved.style + '/' + resolved.unit + '/' + resolved.unitDisplay, ...errors].join(' | ')"#
                )
                .expect("units should format"),
            "5 km | 1 day | 5 days | 1 foot | 5 feet | -5\u{b0}C | 5h | 1 kilometer per hour | 5 mph | 2.5MB/s | \
             1.5 kilograms | [{\"type\":\"integer\",\"value\":\"5\"},{\"type\":\"literal\",\"value\":\" \"},\
             {\"type\":\"unit\",\"value\":\"km/h\"}] | unit/meter/short | TypeError | RangeError"
        );
    }

    #[test]
    fn number_ranges_format_like_icu() {
        let mut browser = Browser::new(bundle("<p>ranges</p>"));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const en = new Intl.NumberFormat('en');
                    const usd = new Intl.NumberFormat('en', { style: 'currency', currency: 'USD' });
                    const errors = [() => en.formatRange(NaN, 1), () => en.formatRange(1)].map(f => {
                        try { f(); return 'none'; } catch (e) { return e.name; }
                    });
                    [en.formatRange(1, 5), en.formatRange(3, 3), en.formatRange(-5, -1), en.formatRange(1000, 5000),
                     usd.formatRange(3, 5), usd.formatRange(3, 3),
                     new Intl.NumberFormat('en', { style: 'percent' }).formatRange(0.1, 0.2),
                     new Intl.NumberFormat('en', { style: 'unit', unit: 'kilometer' }).formatRange(1, 5),
                     new Intl.NumberFormat('de', { style: 'currency', currency: 'EUR' }).formatRange(3, 5),
                     en.formatRange(1n, 5n), en.format(12n),
                     en.formatRangeToParts(1, 5).map(p => p.type + ':' + p.value + ':' + p.source).join(' '),
                     ...errors].join(' | ').replace(/\u2013/g, '-')"#
                )
                .expect("ranges should format"),
            "1-5 | ~3 | -5 - -1 | 1,000-5,000 | $3.00 - $5.00 | ~$3.00 | 10% - 20% | 1-5 km | \
             3,00-5,00\u{a0}\u{20ac} | 1-5 | 12 | integer:1:startRange literal:-:shared integer:5:endRange | \
             RangeError | TypeError"
        );
    }

    #[test]
    fn grid_templates_read_back_as_used_track_sizes() {
        let mut browser = Browser::new(bundle(
            r#"<style>
            body { margin: 0; } .g { display: grid; width: 300px; line-height: 18px; }
            #a { grid-template-columns: repeat(3, 1fr); gap: 0 30px; }
            #b { grid-template-columns: [left] 100px [mid] 1fr [right]; grid-template-rows: 50px auto; }
            #c { grid-template-columns: repeat(auto-fit, 100px); }
            #d { grid-template-columns: 100px; grid-auto-columns: 50px; }
            #e { display: none; grid-template-columns: 100px 1fr; }
            #f { grid-template-columns: 100px 1fr; }
            #h { grid-template-columns: 1fr 2fr; grid-template-rows: repeat(2, 40px); grid-auto-rows: 10px; }
            </style>
            <div class="g" id="a"><i>1</i><i>2</i><i>3</i></div>
            <div class="g" id="b"><i>1</i><i>2</i><i>3</i></div>
            <div class="g" id="c"><i>1</i></div>
            <div class="g" id="d"><i>1</i><i style="grid-column: 3">2</i></div>
            <div class="g" id="e"><i>1</i></div>
            <div id="f"><i>1</i></div>
            <div class="g" id="h"><i>1</i><i>2</i><i>3</i><i>4</i><i>5</i><i>6</i></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const all = [...'abcdefh'].map(id => {
                        const s = getComputedStyle(document.getElementById(id));
                        return s.gridTemplateColumns + ' / ' + s.getPropertyValue('grid-template-rows');
                    });
                    const one = document.getElementById('b');
                    all.concat([getComputedStyle(one).gridTemplateRows]).join(' | ')"#
                )
                .expect("styles should read"),
            "80px 80px 80px / 18px | [left] 100px [mid] 200px [right] / 50px 18px | \
             100px 0px 0px / 18px | 100px 50px 50px / 18px | 100px 1fr / none | \
             100px 1fr / none | 100px 200px / 40px 40px 10px | 50px 18px"
        );
    }

    #[test]
    fn form_controls_override_form_members_and_group_radios() {
        let mut browser = Browser::new(bundle(
            r#"<form id="f" action="/go"><input name="action" value="A"><input name="id" value="I"><input type="radio" name="r" value="1"><input type="radio" name="r" value="2" checked></form>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const f = document.getElementById('f');
                    const read = form => form.action.value + form['id'].value + form.r.value;
                    let hot = '';
                    for (let i = 0; i < 200; i++) hot = read(f);
                    [hot, 'r' in f, 'nope' in f, Object.prototype.toString.call(f.elements.r), f.elements.r instanceof NodeList,
                     f.elements.namedItem('r').length, f.elements.r[0].value, f.elements.action.value].join(',')"#
                )
                .expect("controls should read"),
            "AI2,true,false,[object RadioNodeList],true,2,1,A"
        );
    }

    #[test]
    fn computed_content_reads_as_double_quoted_strings() {
        let mut browser = Browser::new(bundle(
            r#"<style>
            body:after { content: 'desktop'; display: none; }
            #a::before { content: "x" attr(data-k) counter(c) OPEN-QUOTE; }
            #b::before { content: "a\"b" "c" / 'alt'; }
            #c::after { content: url(img.png); }
            #d { content: "own"; }
            </style><div id="a" data-k="K"></div><div id="b"></div><div id="c"></div><div id="d"></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const read = (id, pseudo) => getComputedStyle(document.getElementById(id), pseudo).content;
                    const style = getComputedStyle(document.body, ':after');
                    [style.content, style.cssText === '', read('a', '::before'), read('b', '::before'),
                     read('c', '::after'), read('d'), getComputedStyle(document.getElementById('d')).getPropertyValue('content')].join(' | ')"#
                )
                .expect("content should read"),
            r#""desktop" | true | "xK" counter(c) open-quote | "a\"bc" / "alt" | url("https://app.ceri.invalid/img.png") | "own" | "own""#
        );
    }

    #[test]
    fn computed_styles_resolve_accent_size_bounds_and_containers() {
        let mut browser = Browser::new(bundle(
            r#"<style>
            #a { accent-color: red; container: card / inline-size; min-width: min(10px, 5vw); max-width: max(10px, 10vw); max-height: min(50%, 20px); }
            #b { accent-color: auto; color: blue; container-type: size; min-height: max(2em, 10px); }
            </style><div id="a"></div><div id="b"></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const read = id => {
                        const s = getComputedStyle(document.getElementById(id));
                        return ['accent-color', 'container-name', 'container-type', 'min-width', 'max-width', 'max-height', 'min-height']
                            .map(p => s.getPropertyValue(p)).join(' / ');
                    };
                    const single = getComputedStyle(document.getElementById('a'));
                    [read('a'), read('b'), single.maxWidth, single.accentColor].join(' | ')"#
                )
                .expect("styles should read"),
            "rgb(255, 0, 0) / card / inline-size / 10px / 80px / min(50%, 20px) / 0px | \
             auto / none / size / 0px / none / none / 32px | 80px | rgb(255, 0, 0)"
        );
    }

    #[test]
    fn transition_longhands_read_from_the_shorthand() {
        let mut browser = Browser::new(bundle(
            r#"<style>
            #a { transition: opacity 0.3s ease-in 0.1s; }
            #b { transition: transform 200ms cubic-bezier(0.1, 0.7, 1, 0.1), color 1s; }
            #c { transition: 0.5s; text-decoration: underline 3px; }
            #d { transition: --x 1s steps(4, end) allow-discrete; }
            #e { transition: opacity 1s; transition-duration: 2s; }
            #f { transition-duration: 4s; transition: all 300ms linear; }
            #g { transition: none; }
            #h { transition: opacity 1s cubic-bezier(.4,0,.2,1); }
            #i { transition: opacity 1s step-start; }
            #k { transition: inherit; container: inherit; }
            </style><div id="a"></div><div id="b"></div><div id="c"></div><div id="d"></div><div id="e"></div><div id="f"></div><div id="g"></div>
            <div id="h"><div id="k"></div></div><div id="i"></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const t = [];
                    for (const id of 'abcdefghik') {
                        const s = getComputedStyle(document.getElementById(id));
                        t.push(['property', 'duration', 'timing-function', 'delay', 'behavior']
                            .map(p => s.getPropertyValue('transition-' + p)).join(' / '));
                    }
                    t.push(getComputedStyle(document.getElementById('c')).textDecorationThickness);
                    t.join(' | ')"#
                )
                .expect("styles should read"),
            "opacity / 0.3s / ease-in / 0.1s / normal | \
             transform, color / 0.2s, 1s / cubic-bezier(0.1, 0.7, 1, 0.1), ease / 0s, 0s / normal, normal | \
             all / 0.5s / ease / 0s / normal | \
             --x / 1s / steps(4) / 0s / allow-discrete | \
             opacity / 2s / ease / 0s / normal | \
             all / 0.3s / linear / 0s / normal | \
             none / 0s / ease / 0s / normal | \
             opacity / 1s / cubic-bezier(0.4, 0, 0.2, 1) / 0s / normal | \
             opacity / 1s / steps(1, start) / 0s / normal | \
             opacity / 1s / cubic-bezier(0.4, 0, 0.2, 1) / 0s / normal | 3px"
        );
    }

    #[test]
    fn collections_and_forms_find_elements_by_name() {
        let mut browser = Browser::new(bundle(
            r#"<div id="d"><span id="sp">a</span><i name="nm">b</i></div><form id="f" name="ff"><input name="user"><input id="pw"></form>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const d = document.getElementById('d'), f = document.getElementById('f');
                    let hot = 0;
                    for (let i = 0; i < 300; i++) if (f.user && f.user.name === 'user') hot++;
                    [d.children.sp.id, d.children.namedItem('nm').tagName, f.elements.user.name, f.elements.pw.id,
                     f.elements.namedItem('user').name, document.forms.ff.id, document.forms.f.id, f.pw.id, hot,
                     'sp' in d.children, d.children instanceof HTMLCollection, typeof d.children.forEach,
                     Object.prototype.toString.call(document.forms), d.children.nope].join(',')"#
                )
                .expect("names should read"),
            "sp,I,user,pw,user,f,f,pw,300,true,true,undefined,[object HTMLCollection],"
        );
    }

    #[test]
    fn element_collections_follow_the_document() {
        let mut browser = Browser::new(bundle(
            r#"<div id="d"><span class="x">a</span><b class="x">b</b></div><form id="f"><input name="a"></form>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const d = document.getElementById('d'), f = document.getElementById('f');
                    const tags = d.getElementsByTagName('span'), classes = document.getElementsByClassName('x');
                    const controls = f.elements, named = document.getElementsByName('a'), query = d.querySelectorAll('span');
                    const span = d.appendChild(document.createElement('span'));
                    const input = f.appendChild(document.createElement('input'));
                    input.name = 'a';
                    const grown = [tags.length, controls.length, named.length, query.length, tags[1] === span];
                    let passes = 0;
                    while (classes.length && passes++ < 10) classes[0].classList.remove('x');
                    [...grown, classes.length, passes].join(',')"#
                )
                .expect("collections should read"),
            "2,2,2,1,true,0,2"
        );
    }

    #[test]
    fn computed_styles_measure_rem_rlh_and_lh_against_the_page() {
        let mut browser = Browser::new(bundle(
            r#"<style>html { font-size: 20px; line-height: 30px }</style>
            <div id="f" style="line-height: 10px; padding-left: 10lh; margin-top: 2rlh; width: 0">f</div>
            <div id="g" style="font-size: 2rem; margin-left: 1rem; padding-top: 1lh">g</div>"#,
        ));
        browser.set_viewport(
            Size {
                width: 800.0,
                height: 600.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const f = getComputedStyle(document.getElementById('f')), g = getComputedStyle(document.getElementById('g'));
                    [f.paddingLeft, f.marginTop, g.fontSize, g.marginLeft, g.paddingTop].join(',')"#
                )
                .expect("values should read"),
            "100px,60px,40px,20px,30px"
        );
    }

    #[test]
    fn line_height_units_measure_the_element_and_root_lines() {
        let mut browser = Browser::new(bundle(
            r#"<style>html { font-size: 16px; line-height: 24px } #c, #d { line-height: 30px }</style>
            <div id="a" style="width: 2lh">a</div>
            <div id="b" style="width: 3rlh; line-height: 10px">b</div>
            <div id="c" style="width: calc(1lh + 1px)">c</div>
            <div id="d"><p id="e" style="width: 2lh; margin: 0">e</p></div>
            <div id="f" style="line-height: 10px; padding-left: 10lh; width: 0">f</div>"#,
        ));
        browser.set_viewport(
            Size {
                width: 800.0,
                height: 600.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"['a', 'b', 'c', 'e', 'f'].map((id) => document.getElementById(id).getBoundingClientRect().width).join(',')"#
                )
                .expect("sizes should read"),
            "48,72,31,60,100"
        );
    }

    #[test]
    fn unwrapped_text_keeps_its_min_content_across_inline_elements() {
        let mut browser = Browser::new(bundle(
            r#"<style>.m { width: min-content; white-space: nowrap } .f { display: flex; width: 100px } .f > div { width: 90px; white-space: nowrap } .f > p { min-width: 80px; margin: 0 }</style>
            <div class="m" id="split">ab<span>c</span> d<span>e</span> f</div>
            <div class="m" id="whole">abc de f</div>
            <div style="width: min-content" id="wraps">ab<span>c</span> d<span>e</span> f</div>
            <div class="f"><div id="item">ab<span>c</span> d</div><p></p></div>
            <div class="m" id="short">abc d</div>
            <div class="m" id="broken">abc de f<br>g</div>
            <div style="width: max-content" id="widest">abc de f<br>g</div>"#,
        ));
        browser.set_viewport(
            Size {
                width: 800.0,
                height: 600.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const w = (id) => document.getElementById(id).getBoundingClientRect().width;
                    [w('split') === w('whole'), w('wraps') < w('whole'), w('item') === w('short'), w('short') < 90, w('broken') === w('whole'), w('widest') === w('whole')].join(',')"#
                )
                .expect("sizes should read"),
            "true,true,true,true,true,true"
        );
    }

    #[test]
    fn inner_and_outer_text_write_lines_with_breaks() {
        let mut browser = Browser::new(bundle(
            r#"<div id="w">a<span id="s">old</span>b</div><div id="d"></div><div id="e">x</div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const r = [];
                    const d = document.getElementById('d'); d.innerText = 'a\nb\r\nc\rd\n'; r.push(d.innerHTML, d.childNodes.length);
                    const e = document.getElementById('e'); e.innerText = ''; r.push(e.innerHTML, e.childNodes.length);
                    const s = document.getElementById('s'); r.push(s.outerText); s.outerText = 'p\nq';
                    const w = document.getElementById('w'); r.push(w.innerHTML, w.childNodes.length, w.firstChild.data, w.lastChild.data);
                    const lone = document.createElement('i'); try { lone.outerText = 'z'; r.push('set'); } catch (err) { r.push(err.name); }
                    const empty = document.createElement('div'); empty.innerHTML = 'm<b>x</b>n'; empty.firstElementChild.outerText = ''; r.push(empty.innerHTML, empty.childNodes.length);
                    r.join('|')"#
                )
                .expect("text should write"),
            "a<br>b<br>c<br>d<br>|8||0|old|ap<br>qb|3|ap|qb|NoModificationAllowedError|mn|1"
        );
    }

    #[test]
    fn pointer_events_list_their_coalesced_and_predicted_events() {
        let mut browser = Browser::new(bundle(
            r#"<div id="pad" style="height: 100px"></div><script>
            globalThis.seen = [];
            document.getElementById("pad").addEventListener("pointermove", (event) => {
                const list = event.getCoalescedEvents();
                seen.push(list.length, list[0] === event, event.getPredictedEvents().length);
            });
            </script>"#,
        ));
        let viewport = Size {
            width: 800.0,
            height: 600.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser
            .dispatch_at(viewport, 10.0, 10.0, "pointermove")
            .expect("pointer move should dispatch");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const r = [];
                    const e = new PointerEvent('pointermove', {clientX: 3});
                    r.push(e.getCoalescedEvents().length, e.getPredictedEvents().length, e.altitudeAngle, e.azimuthAngle, e.persistentDeviceId, PointerEvent.prototype.getCoalescedEvents.length);
                    const inner = new PointerEvent('pointermove', {clientX: 9});
                    const w = new PointerEvent('pointermove', {coalescedEvents: [inner], predictedEvents: [inner, inner]});
                    const c = w.getCoalescedEvents(); r.push(c.length, c[0] === inner, w.getPredictedEvents().length, Array.isArray(c), c === w.getCoalescedEvents());
                    r.concat(seen).join(',')"#
                )
                .expect("events should read"),
            "0,0,1.5707963267948966,0,0,0,1,true,2,true,false,1,true,0"
        );
    }

    #[test]
    fn tag_name_lookups_by_namespace_and_slots_of_text() {
        let mut browser = Browser::new(bundle(
            r#"<div id="d"><svg><linearGradient id="g"></linearGradient><foreignObject><span></span></foreignObject></svg><DIV></DIV><math><mi></mi></math></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const d = document.getElementById('d'), H = 'http://www.w3.org/1999/xhtml', S = 'http://www.w3.org/2000/svg';
                    const n = (l) => l.length;
                    const host = document.createElement('div'); const root = host.attachShadow({mode: 'open'}); root.innerHTML = '<slot></slot>'; const t = document.createTextNode('x'); host.appendChild(t);
                    [n(d.getElementsByTagName('linearGradient')), n(d.getElementsByTagName('div')), n(d.getElementsByTagName('DIV')), n(d.getElementsByTagName('SPAN')),
                    n(d.getElementsByTagNameNS(S, '*')), n(d.getElementsByTagNameNS('*', 'span')), n(d.getElementsByTagNameNS(S, 'linearGradient')), n(d.getElementsByTagNameNS(H, 'div')), n(d.getElementsByTagNameNS(null, '*')), n(d.getElementsByTagNameNS('', 'div')), n(document.getElementsByTagNameNS('*', '*')) > 5,
                    t.assignedSlot === root.querySelector('slot'), document.createTextNode('y').assignedSlot].join(',')"#
                )
                .expect("lookups should read"),
            "1,1,1,1,3,1,1,1,0,0,true,true,"
        );
    }

    #[test]
    fn caret_position_and_range_from_a_point() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } p { margin: 0 }</style><p><span id="p">abcdefghij</span></p><div style="height: 50px"></div><input id="i" value="hello world" style="border: 0; padding: 0; font: inherit">"#,
        ));
        browser.set_viewport(
            Size {
                width: 800.0,
                height: 600.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const r = [];
                    const w = document.getElementById('p').getBoundingClientRect().width / 10;
                    const pos = document.caretPositionFromPoint(w * 3.2, 10); r.push(pos.offsetNode.nodeName, pos.offset, Object.prototype.toString.call(pos), pos.getClientRect().left === w * 3);
                    const range = document.caretRangeFromPoint(w * 3.7, 10); r.push(range.startContainer.nodeName, range.startOffset, range.collapsed, range instanceof Range);
                    const ir = document.getElementById('i').getBoundingClientRect();
                    const ip = document.caretPositionFromPoint(ir.x + w * 4.2, ir.y + 5); r.push(ip.offsetNode.nodeName, ip.offset);
                    const irange = document.caretRangeFromPoint(ir.x + w * 4.2, ir.y + 5); r.push(irange.startContainer.nodeName, irange.startOffset);
                    r.push(document.caretPositionFromPoint(-5, -5), document.caretRangeFromPoint(5000, 5));
                    const far = document.caretPositionFromPoint(700, 10); r.push(far.offsetNode.nodeName, far.offset);
                    r.join(',')"#
                )
                .expect("carets should read"),
            "#text,3,[object CaretPosition],true,#text,4,true,true,INPUT,4,BODY,2,,,#text,10"
        );
    }

    #[test]
    fn scroll_into_view_if_needed_leaves_a_visible_box_and_centers_a_hidden_one() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } div { height: 100px }</style><div style="height: 2000px"></div><div id="a"></div><div style="height: 2000px"></div>"#,
        ));
        browser.set_viewport(
            Size {
                width: 800.0,
                height: 600.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const a = document.getElementById('a'); const r = [innerHeight];
                    a.scrollIntoViewIfNeeded(); r.push(scrollY);
                    a.scrollIntoViewIfNeeded(); r.push(scrollY);
                    scrollTo(0, 2000 - innerHeight + 40); a.scrollIntoViewIfNeeded(); r.push(scrollY);
                    scrollTo(0, 0); a.scrollIntoViewIfNeeded(false); r.push(scrollY);
                    scrollTo(0, 4000); a.scrollIntoViewIfNeeded(false); r.push(scrollY);
                    r.join(',')"#
                )
                .expect("scrolls should read"),
            "600,1750,1750,1500,1500,2000"
        );
    }

    #[test]
    fn a_focus_inside_a_shadow_tree_shows_as_its_host() {
        let mut browser = Browser::new(bundle(
            r#"<div id="h"></div><div id="h2"></div><input id="o">"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const h = document.getElementById('h'), root = h.attachShadow({mode: 'open'});
                    root.innerHTML = '<div id="inner"></div>';
                    const inner = root.getElementById('inner'), nested = inner.attachShadow({mode: 'closed'});
                    nested.innerHTML = '<input id="deep">';
                    const deep = nested.querySelector('input');
                    const other = document.getElementById('h2').attachShadow({mode: 'open'});
                    const r = [root.activeElement, document.activeElement.tagName];
                    deep.focus();
                    r.push(document.activeElement.id, root.activeElement.id, nested.activeElement.id, other.activeElement);
                    document.getElementById('o').focus();
                    r.push(document.activeElement.id, root.activeElement, nested.activeElement, 'activeElement' in ShadowRoot.prototype);
                    r.join(',')"#
                )
                .expect("focus should read"),
            ",BODY,h,inner,deep,,o,,,true"
        );
    }

    #[test]
    fn legacy_event_initializers_fill_their_fields() {
        let mut browser = Browser::new(bundle("<p>a</p>"));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const r = [];
                    const m = document.createEvent('MouseEvent'); m.initMouseEvent('click', true, true, window, 2, 10, 11, 12, 13, true, false, true, false, 1, document.body);
                    r.push(m.type, m.bubbles, m.cancelable, m.view === window, m.detail, m.screenX, m.screenY, m.clientX, m.clientY, m.x, m.y, m.pageX, m.ctrlKey, m.altKey, m.shiftKey, m.metaKey, m.button, m.buttons, m.which, m.relatedTarget === document.body);
                    const k = document.createEvent('KeyboardEvent'); k.initKeyboardEvent('keydown', true, false, window, 'a', 3, true, true, false, true);
                    r.push(k.type, k.bubbles, k.key, k.location, k.ctrlKey, k.altKey, k.shiftKey, k.metaKey, k.code, k.keyCode, k.repeat);
                    const u = document.createEvent('UIEvent'); u.initUIEvent('u', false, true, null, 7); r.push(u.type, u.cancelable, u.detail, u.view);
                    r.push(KeyboardEvent.DOM_KEY_LOCATION_NUMPAD, k.DOM_KEY_LOCATION_LEFT, typeof MouseEvent.prototype.initMouseEvent, MouseEvent.prototype.initMouseEvent.length, KeyboardEvent.prototype.initKeyboardEvent.length, UIEvent.prototype.initUIEvent.length);
                    const km = document.createEvent('KeyboardEvent'); km.initKeyboardEvent('keyup'); r.push(km.key, km.location, km.bubbles);
                    let seen = ''; document.body.addEventListener('click', (event) => seen = event.type + event.clientX); document.body.dispatchEvent(m); r.push(seen);
                    const c = new MouseEvent('m', {clientX: 5, clientY: 6}); r.push(c.x, c.y, c.pageX, c.offsetX, c.screenX);
                    r.join(',')"#
                )
                .expect("events should read"),
            "click,true,true,true,2,10,11,12,13,12,13,12,true,false,true,false,1,0,2,true,keydown,true,,3,true,true,false,true,,0,false,u,true,7,,3,1,function,1,1,1,,0,false,click12,5,6,5,5,0"
        );
    }

    #[test]
    fn select_textarea_and_button_report_type_labels_and_size() {
        let mut browser = Browser::new(bundle(
            r#"<label for="t">T</label><label>S <select id="s"></select></label><textarea id="t" cols="0" rows="5">ab&#x1F600;</textarea><button id="b" type="RESET"></button><button id="c" type="bogus"></button><select id="m" multiple></select>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const t = document.getElementById('t'), s = document.getElementById('s'), b = document.getElementById('b');
                    const r = [t.type, s.type, document.getElementById('m').type, b.type, document.getElementById('c').type, document.createElement('button').type, t.cols, t.rows, t.textLength, t.labels.length, s.labels.length, b.labels.length];
                    t.cols = 0; r.push(t.getAttribute('cols')); t.rows = 7; r.push(t.rows); b.type = 'Button'; r.push(b.type, b.getAttribute('type'));
                    r.join(',')"#
                )
                .expect("controls should read"),
            "textarea,select-one,select-multiple,reset,submit,submit,20,5,4,1,1,0,20,7,button,Button"
        );
    }

    #[test]
    fn prefixes_and_default_namespaces_follow_the_declarations() {
        let mut browser = Browser::new(bundle(
            r#"<div id="d"><span id="s"></span></div><svg id="g" xmlns:xlink="http://www.w3.org/1999/xlink"><rect id="r"/></svg>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const s = document.getElementById('s'), r = document.getElementById('r'), t = document.createTextNode('x');
                    s.appendChild(t);
                    const xml = new DOMParser().parseFromString('<r xmlns:a="urn:a"><a:x/></r>', 'application/xml').documentElement;
                    [s.lookupPrefix('urn:q'), s.lookupPrefix(null), s.lookupPrefix(''), r.lookupPrefix('http://www.w3.org/1999/xlink'), t.lookupPrefix('http://www.w3.org/1999/xlink'), document.lookupPrefix('urn:q'), xml.lookupNamespaceURI('a'), xml.lookupPrefix('urn:a'), xml.firstChild.lookupPrefix('urn:a'), s.isDefaultNamespace('http://www.w3.org/1999/xhtml'), s.isDefaultNamespace(null), s.isDefaultNamespace(''), r.isDefaultNamespace('http://www.w3.org/2000/svg'), document.isDefaultNamespace('http://www.w3.org/1999/xhtml'), document.createDocumentFragment().isDefaultNamespace(null), t.isDefaultNamespace('http://www.w3.org/1999/xhtml')].join(',')"#
                )
                .expect("namespaces should read"),
            ",,,xlink,,,urn:a,a,a,true,false,false,true,true,true,true"
        );
    }

    #[test]
    fn anchor_iframe_and_text_field_attributes_reflect() {
        let mut browser = Browser::new(bundle(
            r#"<a id="a" hreflang="en" type="text/html" ping="/p">x<b>y</b></a>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const a = document.getElementById('a'), f = document.createElement('iframe'), t = document.createElement('textarea'), i = document.createElement('input');
                    const r = [a.hreflang, a.type, a.ping, a.text];
                    a.text = 'z'; r.push(a.innerHTML, a.hreflang = 'fr', a.getAttribute('hreflang'));
                    f.srcdoc = '<p>q</p>'; t.dirName = 'd'; i.dirName = 'e';
                    r.push(f.getAttribute('srcdoc'), t.getAttribute('dirname'), i.getAttribute('dirname'), document.createElement('a').text, document.createElement('iframe').srcdoc);
                    r.join(',')"#
                )
                .expect("attributes should read"),
            "en,text/html,/p,xy,z,fr,fr,<p>q</p>,d,e,,"
        );
    }

    #[test]
    fn form_submit_skips_validation_and_the_submit_event() {
        let mut resources = bundle(
            r#"<form id="search" action="/results.html" target="_self" accept-charset="utf-8"><input name="q" value="ceri"><input name="need" required></form><script>
            document.getElementById("search").addEventListener("submit", () => sessionStorage.setItem("fired", "yes"));
            </script>"#,
        );
        resources
            .insert(
                "/results.html",
                "text/html",
                br#"<p id="status"></p><script>document.getElementById("status").textContent = location.search + "|" + sessionStorage.getItem("fired");</script>"#.to_vec(),
            )
            .expect("results page should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("form page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const form = document.getElementById("search"); [form.length, form.target, form.acceptCharset].join(",")"#
                )
                .expect("form should read"),
            "2,_self,utf-8"
        );
        browser
            .evaluate_script(r#"document.getElementById("search").submit()"#)
            .expect("submit should run");
        assert_eq!(browser.current_url().unwrap().path(), "/results.html");
        let document = browser.document().expect("results document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("?q=ceri&need=|null")
        );
    }

    #[test]
    fn form_get_submission_navigates_packaged_origin_without_a_listener() {
        let mut resources = bundle(
            r#"<form id="search" action="/results.html" method="get"><input name="q" value="rust browser"><button id="submit" type="submit">search</button></form>"#,
        );
        resources
            .insert(
                "/results.html",
                "text/html",
                br#"<p id="status"></p><script>document.getElementById("status").textContent = location.search;</script>"#.to_vec(),
            )
            .expect("results page should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("search page should load");
        assert!(
            browser
                .click_id("submit")
                .expect("submit click should dispatch")
        );
        assert_eq!(browser.current_url().unwrap().path(), "/results.html");
        assert_eq!(browser.current_url().unwrap().query(), "q=rust+browser");
        let document = browser.document().expect("results document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("?q=rust+browser")
        );
    }

    #[test]
    fn form_post_submission_uses_provider_body_and_follows_a_same_origin_redirect() {
        let requests = Rc::new(RefCell::new(Vec::new()));
        let provider = Rc::new(FormProvider {
            requests: requests.clone(),
            multipart: false,
        });
        let mut browser = Browser::with_resource_provider(ResourceBundle::default(), provider);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("form page should load");
        assert!(
            browser
                .click_id("submit")
                .expect("submit click should dispatch")
        );
        assert_eq!(browser.current_url().unwrap().path(), "/result.html");
        let document = browser.document().expect("result document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("posted")
        );

        let requests = requests.borrow();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].method(), "GET");
        assert_eq!(requests[1].method(), "POST");
        assert_eq!(
            requests[1].headers().get("content-type"),
            Some(&"application/x-www-form-urlencoded".to_string())
        );
        assert_eq!(requests[1].body(), b"q=rust+browser");
        assert_eq!(requests[2].method(), "GET");
        assert!(requests[2].body().is_empty());
    }

    #[test]
    fn multipart_form_submission_reuses_the_deterministic_form_data_encoder() {
        let requests = Rc::new(RefCell::new(Vec::new()));
        let provider = Rc::new(FormProvider {
            requests: requests.clone(),
            multipart: true,
        });
        let mut browser = Browser::with_resource_provider(ResourceBundle::default(), provider);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("multipart form page should load");
        assert!(
            browser
                .click_id("submit")
                .expect("multipart submit should dispatch")
        );
        let document = browser.document().expect("multipart result should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("multipart status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("multipart posted")
        );

        let requests = requests.borrow();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].method(), "POST");
        let content_type = requests[1]
            .headers()
            .get("content-type")
            .expect("multipart content type should be present");
        assert_eq!(
            content_type,
            "multipart/form-data; boundary=----ceri-form-data-boundary"
        );
        let body = String::from_utf8(requests[1].body().to_vec())
            .expect("deterministic multipart body should be UTF-8 for text fields");
        assert!(body.contains("Content-Disposition: form-data; name=\"q\""));
        assert!(body.contains("\r\n\r\nrust browser\r\n"));
        assert!(body.ends_with("------ceri-form-data-boundary--\r\n"));
    }

    #[test]
    fn file_picker_selection_reaches_file_list_and_multipart_submission() {
        let requests = Rc::new(RefCell::new(Vec::new()));
        let picker_requests = Rc::new(RefCell::new(Vec::new()));
        let selection =
            FileSelection::new("report.txt", "text/plain", b"file payload".to_vec(), 123)
                .expect("file selection should be valid");
        let picker = Rc::new(StaticFilePicker {
            requests: picker_requests.clone(),
            selection: Some(vec![selection]),
        });
        let provider = Rc::new(UploadProvider {
            requests: requests.clone(),
        });
        let mut browser = Browser::with_resource_provider(ResourceBundle::default(), provider)
            .with_file_picker(picker);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("upload page should load");
        assert!(
            browser
                .click_id("file")
                .expect("file picker should activate")
        );
        let document = browser.document().expect("upload document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("1|report.txt|text/plain|123")
        );
        let picker_requests = picker_requests.borrow();
        assert_eq!(picker_requests.len(), 1);
        assert_eq!(picker_requests[0].name(), "upload");
        assert!(!picker_requests[0].multiple());
        assert_eq!(picker_requests[0].accept(), Some("text/plain"));
        drop(picker_requests);

        assert!(browser.click_id("submit").expect("upload should submit"));
        let document = browser.document().expect("upload result should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("upload result status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("uploaded")
        );
        let requests = requests.borrow();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].method(), "POST");
        assert_eq!(
            requests[1].headers().get("content-type"),
            Some(&"multipart/form-data; boundary=----ceri-form-data-boundary".to_string())
        );
        let body = String::from_utf8(requests[1].body().to_vec())
            .expect("text upload body should be UTF-8");
        assert!(
            body.contains(
                "Content-Disposition: form-data; name=\"upload\"; filename=\"report.txt\""
            )
        );
        assert!(body.contains("Content-Type: text/plain\r\n\r\nfile payload\r\n"));
    }

    #[test]
    fn exec_command_edits_text_controls_and_copies_after_a_press() {
        let text = Rc::new(RefCell::new(String::new()));
        let writes = Rc::new(RefCell::new(Vec::new()));
        let provider = Rc::new(MemoryClipboard {
            text: text.clone(),
            writes: writes.clone(),
        });
        let mut browser = Browser::new(bundle(
            r#"<input id="field" value="abc"><button id="copy">copy</button><p id="status">idle</p><script>
                const field = document.getElementById("field");
                const seen = [];
                field.addEventListener("input", () => seen.push("input:" + field.value));
                field.focus();
                field.setSelectionRange(3, 3);
                seen.push(document.execCommand("insertText", false, "de"));
                seen.push(document.execCommand("delete"), field.value);
                field.setSelectionRange(0, 0);
                seen.push(document.execCommand("forwardDelete"), field.value);
                seen.push(document.queryCommandSupported("copy"), document.queryCommandEnabled("copy"));
                seen.push(document.execCommand("copy"), document.execCommand("bold"));
                document.getElementById("copy").addEventListener("click", () => {
                    field.focus();
                    document.execCommand("selectAll");
                    seen.push(document.execCommand("copy"));
                    document.getElementById("status").textContent = seen.join("|");
                });
            </script>"#,
        ))
        .with_clipboard_provider(provider);
        browser
            .navigate("https://app.ceri.invalid/index.html")
            .expect("packaged document should load");
        browser.click_id("copy").expect("click should run");
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some(
                "input:abcde|true|input:abcd|true|abcd|input:bcd|true|bcd|true|false|false|false|true"
            )
        );
        assert_eq!(writes.borrow().as_slice(), ["bcd"]);
    }

    #[test]
    fn clipboard_provider_backing_navigator_clipboard_reads_and_writes_text() {
        let text = Rc::new(RefCell::new("initial".to_string()));
        let writes = Rc::new(RefCell::new(Vec::new()));
        let provider = Rc::new(MemoryClipboard {
            text: text.clone(),
            writes: writes.clone(),
        });
        let mut browser = Browser::new(bundle(
            r#"<p id="status">idle</p><script>
                const status = document.getElementById("status");
                const same = navigator.clipboard === window.navigator.clipboard;
                navigator.clipboard.writeText("copied").then(() => navigator.clipboard.readText()).then(value => {
                    status.textContent = typeof navigator + "|" + same + "|" + value;
                });
            </script>"#,
        ))
        .with_clipboard_provider(provider);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("clipboard page should load");
        let document = browser.document().expect("clipboard document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("clipboard status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("object|true|copied")
        );
        assert_eq!(writes.borrow().as_slice(), ["copied"]);
        assert_eq!(text.borrow().as_str(), "copied");
    }

    #[test]
    fn clipboard_items_write_pictures_and_text_and_read_back() {
        #[derive(Default)]
        struct Board {
            text: RefCell<String>,
            image: RefCell<Option<(String, Vec<u8>)>>,
        }
        struct Shared(Rc<Board>);
        impl ClipboardProvider for Shared {
            fn read_text(&self) -> Result<String, NavigationError> {
                Ok(self.0.text.borrow().clone())
            }
            fn write_text(&self, text: &str) -> Result<(), NavigationError> {
                *self.0.text.borrow_mut() = text.to_string();
                *self.0.image.borrow_mut() = None;
                Ok(())
            }
            fn read_image(&self) -> Result<Option<(String, Vec<u8>)>, NavigationError> {
                Ok(self.0.image.borrow().clone())
            }
            fn write_image(&self, mime_type: &str, bytes: &[u8]) -> Result<(), NavigationError> {
                *self.0.image.borrow_mut() = Some((mime_type.to_string(), bytes.to_vec()));
                Ok(())
            }
        }
        let board = Rc::new(Board::default());
        let mut browser = Browser::new(bundle(
            r#"<p id="status">idle</p><script>
                const seen = [];
                const show = () => (document.getElementById("status").textContent = seen.join("|"));
                const later = new Promise((resolve) => setTimeout(() => resolve(new Blob([new Uint8Array([7, 8])], { type: "image/png" })), 5));
                const item = new ClipboardItem({ "image/png": later, "text/plain": "caption" });
                seen.push(item.types.join(","));
                navigator.clipboard.write([item])
                    .then(() => navigator.clipboard.read())
                    .then((items) => {
                        seen.push(items.length, items[0].types.join(","));
                        return items[0].getType("image/png");
                    })
                    .then((blob) => blob.arrayBuffer())
                    .then((buffer) => {
                        seen.push(new Uint8Array(buffer).join(","));
                        return navigator.clipboard.write([new ClipboardItem({ "text/plain": "words" })]);
                    })
                    .then(() => navigator.clipboard.readText())
                    .then((text) => {
                        seen.push(text);
                        return navigator.clipboard.write([]);
                    })
                    .catch((error) => seen.push(error.name))
                    .then(() => {
                        try { new ClipboardItem({}); } catch (error) { seen.push(error.name); }
                        show();
                    });
            </script>"#,
        ))
        .with_clipboard_provider(Rc::new(Shared(board.clone())));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser.advance_time(10).expect("time should pass");
        assert_eq!(
            element_text(&browser, "status"),
            "image/png,text/plain|1|image/png|7,8|words|DataError|TypeError"
        );
        assert_eq!(board.text.borrow().as_str(), "words");
    }

    #[test]
    fn element_animate_moves_a_box_finishes_and_cancels() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } #box { width: 10px; height: 10px }</style>
            <div id="box"></div><button id="go">go</button><p id="status">idle</p><script>
                const box = document.getElementById("box");
                const seen = [];
                const show = () => (document.getElementById("status").textContent = seen.join("|"));
                const grow = box.animate([{ width: "10px" }, { width: "110px" }], { duration: 100, fill: "forwards" });
                seen.push(grow.playState, grow.currentTime, document.getAnimations().length,
                    box.getAnimations()[0] === grow, grow instanceof Animation, String(grow));
                grow.onfinish = (event) => (seen.push("finish:" + event.type + ":" + grow.playState + ":" + grow.currentTime), show());
                grow.finished.then((done) => (seen.push("promise:" + (done === grow)), show()));
                const fade = box.animate({ opacity: [0, 1] }, 1000);
                fade.oncancel = (event) => (seen.push("cancel:" + event.currentTime), show());
                fade.finished.catch((error) => (seen.push("rejected:" + error.name), show()));
                document.getElementById("go").addEventListener("click", () => {
                    fade.pause();
                    seen.push(fade.playState, fade.currentTime);
                    fade.cancel();
                    seen.push(fade.playState, fade.currentTime, document.getAnimations().length);
                    show();
                });
                show();
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 300.0,
            height: 200.0,
        };
        let width = |browser: &Browser| {
            let layout = browser.layout(viewport).expect("layout");
            find_box(&layout.root, "div").expect("box").rect.width
        };
        assert_eq!(width(&browser), 10.0);
        assert_eq!(
            element_text(&browser, "status"),
            "running|0|1|true|true|[object Animation]"
        );
        browser.advance_time(50).expect("time should pass");
        assert_eq!(width(&browser), 60.0);
        browser.advance_time(60).expect("time should pass");
        // held at its last keyframe, as fill forwards asks
        assert_eq!(width(&browser), 110.0);
        assert_eq!(
            element_text(&browser, "status"),
            "running|0|1|true|true|[object Animation]|promise:true|finish:finish:finished:100"
        );
        browser
            .click_id("go")
            .expect("the button should take the click");
        browser.advance_time(1).expect("time should pass");
        assert!(
            element_text(&browser, "status")
                .ends_with("|paused|110|idle||1|rejected:AbortError|cancel:null"),
            "{}",
            element_text(&browser, "status")
        );
    }

    #[test]
    fn screen_reports_the_display_or_the_viewport_until_one_is_known() {
        let mut browser = Browser::new(bundle(
            r#"<button id="go">read</button><p id="status">idle</p><script>
                window.read = () => {
                    const s = screen;
                    document.getElementById("status").textContent = [
                        s.width, s.height, s.availLeft, s.availTop, s.availWidth, s.availHeight,
                        s.colorDepth, s.orientation.type, s === screen, window.screen === s,
                    ].join("|");
                };
                read();
                document.getElementById("go").addEventListener("click", read);
            </script>"#,
        ));
        browser.set_viewport(
            Size {
                width: 400.0,
                height: 300.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser
            .click_id("go")
            .expect("the button should take the click");
        assert_eq!(
            element_text(&browser, "status"),
            "400|300|0|0|400|300|24|landscape-primary|true|true"
        );
        browser.set_display((1080.0, 1920.0), [0.0, 0.0, 1080.0, 1872.0]);
        browser
            .click_id("go")
            .expect("the button should take the click");
        assert_eq!(
            element_text(&browser, "status"),
            "1080|1920|0|0|1080|1872|24|portrait-primary|true|true"
        );
    }

    #[test]
    fn the_clipboard_keys_fire_their_events_and_a_handler_can_take_them_over() {
        struct PictureClipboard {
            text: Rc<RefCell<String>>,
        }
        impl ClipboardProvider for PictureClipboard {
            fn read_text(&self) -> Result<String, NavigationError> {
                Ok(self.text.borrow().clone())
            }
            fn write_text(&self, text: &str) -> Result<(), NavigationError> {
                *self.text.borrow_mut() = text.to_string();
                Ok(())
            }
            fn read_image(&self) -> Result<Option<(String, Vec<u8>)>, NavigationError> {
                Ok(Some(("image/png".to_string(), vec![1, 2, 3])))
            }
        }
        let text = Rc::new(RefCell::new("from outside".to_string()));
        let mut browser = Browser::new(bundle(
            r#"<input id="field" value="kept"><p id="status">idle</p><p id="value"></p><script>
                const seen = [];
                const show = () => (document.getElementById("status").textContent = seen.join("|"));
                let take = true;
                addEventListener("paste", (event) => {
                    const data = event.clipboardData;
                    const file = data.items[1].getAsFile();
                    let heard = "";
                    data.items[0].getAsString((value) => (heard = value));
                    seen.push(event.constructor.name, event.bubbles && event.cancelable,
                        data.getData("text"), data.types.join(","), data.items.length,
                        data.items[1].kind + ":" + data.items[1].type, file.name + ":" + file.size,
                        data.files.length, heard, data.items[0].getAsFile());
                    data.setData("text/plain", "ignored");
                    seen.push(data.getData("text/plain"));
                    if (take) event.preventDefault();
                    take = false;
                    show();
                });
                addEventListener("copy", (event) => {
                    event.clipboardData.setData("text/plain", "set by the page");
                    event.preventDefault();
                    seen.push("copy");
                    show();
                });
                addEventListener("cut", () => (seen.push("cut seen"), show()));
                const field = document.getElementById("field");
                field.addEventListener("input", () => {
                    document.getElementById("value").textContent = field.value;
                });
                field.focus();
            </script>"#,
        ))
        .with_clipboard_provider(Rc::new(PictureClipboard { text: text.clone() }));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let control = KeyModifiers {
            control: true,
            ..KeyModifiers::default()
        };
        assert!(browser.key_down_with_modifiers("v", control).unwrap());
        assert_eq!(
            element_text(&browser, "status"),
            "ClipboardEvent|true|from outside|text/plain,Files|2|file:image/png|image.png:3|1|from outside||from outside"
        );
        // the handler took the paste, so the field kept its text; the copy it took writes
        // what it set
        assert!(browser.key_down_with_modifiers("c", control).unwrap());
        assert_eq!(text.borrow().as_str(), "set by the page");
        assert!(element_text(&browser, "status").ends_with("|copy"));
        // left alone, a paste goes into the field as before
        assert!(browser.key_down_with_modifiers("v", control).unwrap());
        assert_eq!(element_text(&browser, "value"), "set by the pagekept");
    }

    #[test]
    fn computed_style_follows_custom_properties_and_disabled_state_written_between_reads() {
        let mut browser = Browser::new(bundle(
            r#"<style>:root { --tint: rgb(1, 2, 3) } input { color: var(--tint) } input:disabled { color: rgb(9, 9, 9) }</style><fieldset id="set"><input id="field"></fieldset><p id="status">idle</p><script>
                const field = document.getElementById("field");
                const read = () => getComputedStyle(field).color;
                const before = read();
                document.documentElement.style.setProperty("--tint", "rgb(4, 5, 6)");
                const tinted = read();
                document.getElementById("set").disabled = true;
                const disabled = read();
                document.getElementById("set").disabled = false;
                document.getElementById("status").textContent = [before, tinted, disabled, read()].join("|");
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("computed style page should load");
        assert_eq!(
            element_text(&browser, "status"),
            "rgb(1, 2, 3)|rgb(4, 5, 6)|rgb(9, 9, 9)|rgb(4, 5, 6)"
        );
    }

    #[test]
    fn bound_functions_made_alike_keep_their_own_properties_apart() {
        let mut browser = Browser::new(bundle(
            r#"<p id="status">idle</p><script>
                function add(a, b, c) { return a + b + c; }
                const first = add.bind(null, 1);
                const second = add.bind(null, 2);
                Object.defineProperty(first, "name", { value: "mine" });
                second.extra = 1;
                const third = add.bind(null, 3);
                document.getElementById("status").textContent = [
                    first.name, second.name, third.name, first.length, add.bind(null, 1, 2).length,
                    "extra" in third, second(1, 1), third(0, 0),
                ].join("|");
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("bind page should load");
        assert_eq!(
            element_text(&browser, "status"),
            "mine|bound add|bound add|2|1|false|4|3"
        );
    }

    #[test]
    fn closures_of_one_function_keep_their_own_properties_apart() {
        let mut browser = Browser::new(bundle(
            r#"<p id="status">idle</p><script>
                const make = () => (a, b) => a + b;
                const [first, second, third] = [make(), make(), make()];
                Object.defineProperty(first, "name", { value: "renamed" });
                delete second.length;
                third.extra = 1;
                document.getElementById("status").textContent = [
                    first.name, second.name, third.name, first.length, second.length, third.length,
                    Object.getOwnPropertyNames(third).join("+"), "extra" in first,
                    Object.getOwnPropertyNames(make()).join("+"),
                ].join("|");
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("closure page should load");
        assert_eq!(
            element_text(&browser, "status"),
            "renamed|||2|0|2|length+name+extra|false|length+name"
        );
    }

    #[test]
    fn property_reads_follow_each_object_past_what_they_found_last() {
        let mut browser = Browser::new(bundle(
            r#"<p id="status">idle</p><script>
                const read = (o) => o.x;
                const seen = [];
                const a = { x: 1, y: 2 };
                seen.push(read(a), read(a));
                seen.push(read({ x: 3, y: 4 }));
                seen.push(read({ y: 5, x: 6 }));
                delete a.x;
                seen.push(read(a));
                const b = { x: 7 };
                read(b);
                Object.defineProperty(b, "x", { get() { return 8; } });
                seen.push(read(b));
                const c = { x: 9 };
                read(c);
                seen.push(read(new Proxy(c, { get() { return 10; } })));
                c.x = 11;
                seen.push(read(c));
                document.getElementById("status").textContent = seen.join(",");
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("property page should load");
        assert_eq!(element_text(&browser, "status"), "1,1,3,6,,8,10,11");
    }

    #[test]
    fn for_let_loops_copy_their_bindings_only_where_a_function_can_see_them() {
        let mut browser = Browser::new(bundle(
            r#"<p id="status">idle</p><script>
                const bodies = [];
                for (let i = 0; i < 3; i++) bodies.push(() => i);
                const updates = [];
                for (let i = 0; i < 3; updates.push(() => i), i++);
                let first;
                for (let i = 0, f = () => i; i < 3; i++) first = f;
                let plain = 0;
                for (let i = 0; i < 1000; i++) plain += i;
                const evals = [];
                for (let i = 0; i < 2; i++) eval("evals.push(() => i)");
                document.getElementById("status").textContent = [
                    bodies.map((f) => f()).join(","), updates.map((f) => f()).join(","),
                    first(), plain, evals.map((f) => f()).join(","),
                ].join("|");
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("loop page should load");
        assert_eq!(element_text(&browser, "status"), "0,1,2|1,2,3|0|499500|0,1");
    }

    #[test]
    fn computed_style_objects_made_alike_stay_apart() {
        let mut browser = Browser::new(bundle(
            r#"<style>#a { color: rgb(1, 2, 3) } #b { color: rgb(4, 5, 6) }</style><p id="a">a</p><p id="b">b</p><p id="status">idle</p><script>
                const first = getComputedStyle(document.getElementById("a"));
                const second = getComputedStyle(document.getElementById("b"));
                const third = getComputedStyle(document.getElementById("a"));
                second.extra = 1;
                delete third.color;
                document.getElementById("status").textContent = [
                    first.color, second.color, third.color, first.extra,
                    Object.keys(first).length === Object.keys(second).length - 1,
                ].join("|");
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("computed style page should load");
        assert_eq!(
            element_text(&browser, "status"),
            "rgb(1, 2, 3)|rgb(4, 5, 6)|rgb(1, 2, 3)||true"
        );
    }

    #[test]
    fn computed_style_resolves_times_urls_and_transforms_as_chrome_does() {
        let mut browser = Browser::new(bundle(
            r#"<style>#box { width: 100px; height: 40px; transition-duration: 1s, 250ms; animation-delay: 1500ms; background-image: url("a.png"), none; transform: translate(10px, 50%) rotate(45deg); } #flat { transform: none } #deep { transform: translateZ(5px) }</style><div id="box"></div><div id="flat"></div><div id="deep"></div><p id="status">idle</p><script>
                const style = (id) => getComputedStyle(document.getElementById(id));
                document.getElementById("status").textContent = [
                    style("box").transitionDuration, style("box").animationDelay, style("box").backgroundImage,
                    style("box").transform, style("flat").transform, style("deep").transform,
                ].join("|");
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("computed style page should load");
        assert_eq!(
            element_text(&browser, "status"),
            "1s, 0.25s|1.5s|url(\"https://app.ceri.invalid/a.png\"), none|matrix(0.707107, 0.707107, -0.707107, 0.707107, 10, 20)|none|matrix3d(1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 5, 1)"
        );
    }

    #[test]
    fn a_style_write_starts_the_transition_a_rule_declares() {
        let mut browser = Browser::new(bundle(
            r#"<style>#box { width: 100px; transition: width 100ms linear }</style><div id="box"></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 800.0,
            height: 600.0,
        };
        for (script, width) in [
            ("", "100"),
            ("box.style.width = '200px'", "150"),
            ("", "200"),
        ] {
            browser.evaluate_script(script).expect("script");
            browser.sample_transitions(viewport).expect("motion");
            browser.advance_time(50).expect("time");
            browser.sample_transitions(viewport).expect("motion");
            let shown = browser
                .evaluate_script("document.getElementById('box').offsetWidth")
                .expect("width");
            assert_eq!(shown, width);
        }
    }

    #[test]
    fn a_change_after_a_read_of_a_style_or_a_box_starts_a_transition() {
        let mut browser = Browser::new(bundle(
            r#"<style>.t { width: 100px; transition: width 100ms linear } .late { transition: opacity 100ms linear; opacity: 0 } .shown { transition: opacity 100ms linear; opacity: 1 } @starting-style { .shown { opacity: 0 } } .back { width: 100px; transition: width 100ms linear -50ms }</style><div id="kept" style="opacity: 1"></div><script>
            const seen = [], make = (name) => {
                const box = document.createElement("div");
                box.className = name;
                for (const kind of ["transitionrun", "transitionstart", "transitionend", "transitioncancel"]) box.addEventListener(kind, (event) => seen.push(name + kind.slice(10) + event.elapsedTime));
                document.body.append(box);
                return box;
            };
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 800.0,
            height: 600.0,
        };
        let mut sample = |script: &str, time: u64| {
            let value = browser.evaluate_script(script).expect("script");
            browser.sample_transitions(viewport).expect("motion");
            browser.advance_time(time).expect("time");
            browser.sample_transitions(viewport).expect("motion");
            value
        };
        // a box made, read and changed in one task moves from what was read, and its events wait
        // for the frame
        assert_eq!(
            sample(
                "const box = make('t'); box.offsetWidth; box.style.width = '200px'; box.offsetWidth + ' ' + seen",
                50
            ),
            "100 "
        );
        assert_eq!(
            sample("box.offsetWidth + ' ' + seen.splice(0)", 0),
            "150 trun0,tstart0"
        );
        // going back takes the half it had come
        assert_eq!(
            sample("box.style.width = ''; getComputedStyle(box).width", 25),
            "150px"
        );
        assert_eq!(sample("getComputedStyle(box).width", 25), "125px");
        assert_eq!(
            sample("box.offsetWidth + ' ' + seen.splice(0)", 0),
            "100 tcancel0.05,trun0,tstart0,tend0.05"
        );
        // the transition can come with the value it moves to
        assert_eq!(
            sample(
                "kept.className = 'late'; kept.style.opacity = ''; getComputedStyle(kept).opacity",
                50
            ),
            "1"
        );
        assert_eq!(sample("getComputedStyle(kept).opacity", 50), "0.5");
        // a delay below zero starts it part way, and one longer than the duration not at all
        assert_eq!(
            sample(
                "const back = make('back'); back.offsetWidth; back.style.width = '200px'; back.offsetWidth",
                0
            ),
            "150"
        );
        assert_eq!(
            sample("seen.splice(0).join()", 100),
            "backrun0.05,backstart0.05"
        );
        assert_eq!(
            sample(
                "back.style.transitionDelay = '-1s'; back.style.width = '300px'; back.offsetWidth + ' ' + seen.splice(0)",
                0
            ),
            "300 backend0.1"
        );
        // one with no box before moves only from its @starting-style
        assert_eq!(
            sample(
                "const shown = make('shown'), hidden = make('t'); hidden.style.display = 'none'; getComputedStyle(shown).opacity",
                50
            ),
            "0"
        );
        assert_eq!(
            sample(
                "hidden.style.display = ''; hidden.style.width = '200px'; getComputedStyle(shown).opacity + ' ' + hidden.offsetWidth",
                0
            ),
            "0.5 200"
        );
    }

    #[test]
    fn a_transition_set_with_the_value_it_moves_to_runs_after_the_page_has_rested() {
        let mut browser = Browser::new(bundle(r#"<div id="box" style="opacity: 1">text</div>"#));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 800.0,
            height: 600.0,
        };
        browser.sample_transitions(viewport).expect("motion");
        browser.layout(viewport).expect("layout");
        browser.rest();
        browser
            .evaluate_script("box.style.transition = 'opacity 100ms linear'; box.style.opacity = 0")
            .expect("script");
        browser.sample_transitions(viewport).expect("motion");
        browser.advance_time(50).expect("time");
        browser.sample_transitions(viewport).expect("motion");
        let shown = browser
            .evaluate_script("getComputedStyle(box).opacity")
            .expect("opacity");
        assert_eq!(shown, "0.5");
    }

    #[test]
    fn an_animation_stops_with_its_box_and_plays_again_with_the_next() {
        let mut browser = Browser::new(bundle(
            r#"<style>@keyframes grow { from { width: 0 } } #box { width: 100px; opacity: .2; animation: grow 100ms linear }</style><div id="holder"><div id="box"></div></div><script>
            const seen = [];
            for (const kind of ["start", "end", "cancel"]) box.addEventListener("animation" + kind, () => seen.push(kind));
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 800.0,
            height: 600.0,
        };
        for (script, time, expected) in [
            ("getComputedStyle(box).opacity", 50, "0.2"),
            ("getComputedStyle(box).width", 0, "50px"),
            (
                "holder.style.display = 'none'; getComputedStyle(box).width",
                50,
                "100px",
            ),
            (
                "holder.style.display = ''; getComputedStyle(box).width",
                50,
                "0px",
            ),
            ("getComputedStyle(box).width", 50, "50px"),
            ("seen.join()", 0, "start,cancel,start,end"),
        ] {
            let shown = browser.evaluate_script(script).expect("script");
            assert_eq!(shown, expected, "{script}");
            browser.sample_transitions(viewport).expect("motion");
            browser.advance_time(time).expect("time");
            browser.sample_transitions(viewport).expect("motion");
        }
    }

    #[test]
    fn motion_that_only_style_attributes_declare_runs_and_fires_its_events() {
        let mut browser = Browser::new(bundle(
            r#"<style>@keyframes grow { from { width: 0 } }</style><div id="box" style="width: 100px; transition: height 100ms linear; height: 0"></div><script>
            const box = document.getElementById("box"), seen = [];
            for (const kind of ["transitionrun", "transitionend", "animationstart", "animationend"]) box.addEventListener(kind, () => seen.push(kind));
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 800.0,
            height: 600.0,
        };
        let mut sample = |script: &str| {
            let value = browser.evaluate_script(script).expect("script");
            browser.sample_transitions(viewport).expect("motion");
            browser.advance_time(50).expect("time");
            browser.sample_transitions(viewport).expect("motion");
            value
        };
        sample("");
        sample("box.style.height = '80px'; box.style.animation = 'grow 100ms linear'");
        assert_eq!(sample("box.offsetWidth + ' ' + box.offsetHeight"), "50 40");
        sample("");
        assert_eq!(
            sample("seen.sort().join()"),
            "animationend,animationstart,transitionend,transitionrun"
        );
    }

    #[test]
    fn an_animated_box_grows_inside_a_flex_column_in_a_fixed_grid_row() {
        let mut browser = Browser::new(bundle(
            r#"<style>@keyframes open { from { height: 0 } } #grid { display: grid; height: 400px; grid-template: 56px 1fr / 240px 1fr } main { display: flex; flex-direction: column } #box { height: 40px; animation: open 200ms linear }</style><div id="grid"><header></header><nav></nav><main><div><div id="box"></div></div></main></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("animated page should load");
        let viewport = Size {
            width: 800.0,
            height: 600.0,
        };
        let mut heights = Vec::new();
        for _ in 0..4 {
            browser.sample_transitions(viewport).expect("motion");
            browser.layout(viewport).expect("layout");
            heights.push(
                browser
                    .evaluate_script("document.getElementById('box').offsetHeight")
                    .expect("height"),
            );
            browser.advance_time(100).expect("time");
        }
        assert_eq!(heights, ["0", "20", "40", "40"]);
    }

    #[test]
    fn computed_animation_and_transition_read_whole_and_in_parts() {
        let mut browser = Browser::new(bundle(
            r#"<style>#one { animation: up .2s ease-out } #two { animation: .3s linear 1s infinite alternate both paused up, x 2s } #three { animation-name: up; animation-delay: 1s } #four { transition: all .15s cubic-bezier(.4,0,.2,1), opacity 0s 2s } #five { transition: none }</style><div id="one"></div><div id="two"></div><div id="three"></div><div id="four"></div><div id="five"></div><p id="status">idle</p><script>
                const style = (id) => getComputedStyle(document.getElementById(id));
                const two = style("two");
                document.getElementById("status").textContent = [
                    style("one").animationName, style("one").animationDuration, style("one").animation,
                    two.animationName, two.animationDelay, two.animationFillMode, two.animationPlayState, two.animation,
                    style("three").animation, style("four").transition, style("four").animation, style("five").transition,
                ].join("|");
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("computed animation page should load");
        assert_eq!(
            element_text(&browser, "status"),
            "up|0.2s|0.2s ease-out up|up, x|1s, 0s|both, none|paused, running|0.3s linear 1s infinite alternate both paused up, 2s x|0s 1s up|0.15s cubic-bezier(0.4, 0, 0.2, 1), opacity 0s 2s|none|none"
        );
    }

    #[test]
    fn script_measures_layout_computed_style_and_media_queries() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } #box { position: relative; width: 100px; height: 40px; padding: 10px; border: 2px solid red; margin: 5px 0 0 8px; color: rgb(10, 20, 30) } #inner { height: 10px } @media (max-width: 500px) { #box { width: 50px } }</style><div id="box"><div id="inner"></div></div><p id="status">idle</p><script>
                const box = document.getElementById("box");
                const inner = document.getElementById("inner");
                const rect = box.getBoundingClientRect();
                const style = getComputedStyle(box);
                globalThis.wide = matchMedia("(min-width: 600px)");
                globalThis.changes = [];
                wide.addEventListener("change", (event) => changes.push(event.matches + ":" + event.media + ":" + wide.matches));
                wide.onchange = () => changes.push("handler");
                document.getElementById("status").textContent = [
                    rect.x, rect.y, rect.width, rect.height, box.offsetWidth, box.clientWidth,
                    box.clientTop, inner.offsetTop, inner.offsetParent === box, style.width,
                    style.paddingLeft, style.getPropertyValue("border-top-width"), style.color,
                    style.display, style.position, wide.matches, wide.media, wide instanceof EventTarget,
                ].join(",");
            </script>"#,
        ));
        browser.set_viewport(
            Size {
                width: 800.0,
                height: 600.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("measuring page should load");
        let document = browser.document().expect("document should exist");
        let status = |document: &Rc<RefCell<Document>>| {
            let document = document.borrow();
            let node = document.find_element_by_id("status").expect("status");
            document.element_text_content(node)
        };
        assert_eq!(
            status(&document).as_deref(),
            Some(
                "8,5,124,64,124,120,2,10,true,100px,10px,2px,rgb(10, 20, 30),block,relative,true,(min-width: 600px),true"
            )
        );
        browser.set_viewport(
            Size {
                width: 400.0,
                height: 600.0,
            },
            1.0,
        );
        let page = browser.page.as_mut().expect("page should be loaded");
        page.runtime
            .execute(
                r#"document.getElementById("status").textContent = changes.join("|") + "," + document.getElementById("box").offsetWidth;"#,
            )
            .expect("measurement after resize should run");
        assert_eq!(
            status(&document).as_deref(),
            Some("handler|false:(min-width: 600px):false,74")
        );
    }

    #[test]
    fn scroll_sizes_count_end_padding_and_leave_out_borders() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } .scroller { overflow: auto; width: 100px; height: 100px; padding: 10px; border: 4px solid red } .block { width: 300px; height: 300px; margin: 0 7px 5px 0; flex: none } .line { display: inline-block; width: 300px; height: 20px } #plain { width: 50px; height: 20px; border: 3px solid red } #visible { position: relative; width: 50px; height: 20px; padding: 6px; border: 4px solid red } #visible > div { position: absolute; left: 0; top: 0; width: 80px; height: 30px; margin: 0 5px 5px 0 }</style><div class="scroller" id="block"><div class="block"></div></div><div class="scroller" id="flex" style="display: flex"><div class="block"></div></div><div class="scroller" id="line"><span class="line"></span></div><div id="plain"></div><div id="visible"><div></div></div><p id="status">idle</p><script>
                document.getElementById("status").textContent = ["block", "flex", "line", "plain", "visible"]
                    .map((id) => {
                        const box = document.getElementById(id);
                        return [box.scrollWidth, box.scrollHeight, box.clientWidth, box.clientHeight].join("x");
                    })
                    .join(",");
            </script>"#,
        ));
        browser.set_viewport(
            Size {
                width: 800.0,
                height: 600.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("scroll size page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        // what chromium reports for the same markup
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("327x325x105x105,327x325x105x105,320x105x120x105,50x20x50x20,80x32x62x32")
        );
    }

    #[test]
    fn paint_only_motion_keeps_the_last_layout_and_matches_a_full_one() {
        let viewport = Size {
            width: 200.0,
            height: 120.0,
        };
        let page = |rules: &str| {
            let mut browser = Browser::new(bundle(&format!(
                "<style>@keyframes glow {{ 50% {{ box-shadow: 0 0 0 4px #0000ff; border-color: #00ff00; background-color: #ffff00 }} }} #dot {{ width: 20px; height: 20px; border: 2px solid #000000; box-shadow: 0 0 0 4px #ff0000 }} {rules}</style><div id=\"dot\"></div><p>text</p>"
            )));
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("motion page should load");
            browser.sample_transitions(viewport).expect("first frame");
            browser.layout(viewport).expect("first layout");
            browser
        };
        let mut browser = page("#dot { animation: glow 1000ms linear infinite }");
        for _ in 0..3 {
            // a mark a full layout would not keep
            let marked = {
                let mut cache = browser.layout_cache.borrow_mut();
                let cached = cache.as_mut().expect("a cached layout");
                assert!(cached.motion.is_some());
                let mut layout = (*cached.layout).clone();
                layout.root.tag = "#marked".to_string();
                cached.layout = Rc::new(layout);
                cached.layout.root.clone()
            };
            browser.advance_time(120).expect("animation frame");
            let mut fast = (*browser.layout(viewport).expect("fast layout")).clone();
            assert_eq!(fast.root.tag, "#marked");
            assert_ne!(fast.root, marked);
            *browser.layout_cache.borrow_mut() = None;
            let full = browser.layout(viewport).expect("full layout");
            fast.root.tag = full.root.tag.clone();
            assert_eq!(fast, *full);
        }
        let browser =
            page("@keyframes grow { to { width: 40px } } #dot { animation: grow 1000ms infinite }");
        let cache = browser.layout_cache.borrow();
        assert!(cache.as_ref().expect("a cached layout").motion.is_none());
    }

    #[test]
    fn performance_timeline_idle_callbacks_and_event_target_objects() {
        let mut browser = Browser::new(bundle(
            r#"<p id="status">idle</p><script>
                const seen = [];
                performance.mark("start");
                const start = performance.now(), date = Date.now();
                while (performance.now() - start < 2 || Date.now() === date);
                setTimeout(() => {
                    performance.mark("end");
                    const measure = performance.measure("span", "start", "end");
                    seen.push(performance.now() >= 25, measure.duration > 2 && measure.duration <= performance.now(), performance.getEntriesByType("mark").length, typeof performance.timeOrigin);
                    requestIdleCallback((deadline) => {
                        const left = deadline.timeRemaining(); seen.push("idle:" + (left > 0 && left <= 50) + ":" + deadline.didTimeout);
                        document.getElementById("status").textContent = seen.join(",");
                    });
                    cancelIdleCallback(requestIdleCallback(() => seen.push("cancelled")));
                }, 25);
                class Bus extends EventTarget {
                    ping() { return this.dispatchEvent(new CustomEvent("ping", { detail: 3, cancelable: true })); }
                }
                const bus = new Bus();
                bus.addEventListener("ping", (event) => { seen.push("ping:" + event.detail + ":" + (event.target === bus)); event.preventDefault(); });
                seen.push(bus instanceof EventTarget, bus.ping());
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("timing page should load");
        browser.advance_time(30).expect("timers should run");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("ping:3:true,true,false,true,true,2,number,idle:true:false")
        );
    }

    #[test]
    fn resize_and_intersection_observers_report_at_the_rendering_step() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } #box { width: 100px; height: 50px; padding: 5px } #far { margin-top: 2000px; height: 10px }</style><div id="box"></div><div id="far"></div><p id="status">idle</p><script>
                globalThis.log = [];
                const resize = new ResizeObserver((entries) => entries.forEach((entry) =>
                    log.push("resize:" + entry.contentRect.width + "x" + entry.contentRect.height + ":" + entry.borderBoxSize[0].inlineSize)));
                resize.observe(document.getElementById("box"));
                const visible = new IntersectionObserver((entries) => entries.forEach((entry) =>
                    log.push("io:" + entry.target.id + ":" + entry.isIntersecting + ":" + entry.intersectionRatio)), { threshold: [0, 1] });
                visible.observe(document.getElementById("box"));
                visible.observe(document.getElementById("far"));
                globalThis.report = () => document.getElementById("status").textContent = log.join(",");
            </script>"#,
        ));
        browser.set_viewport(
            Size {
                width: 800.0,
                height: 600.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("observer page should load");
        browser.advance_time(16).expect("first rendering step");
        let page = browser.page.as_mut().expect("page should be loaded");
        page.runtime
            .execute(r#"document.getElementById("box").style.width = "50px";"#)
            .expect("resize should apply");
        browser.advance_time(16).expect("second rendering step");
        browser.advance_time(16).expect("quiet rendering step");
        let page = browser.page.as_mut().expect("page should be loaded");
        page.runtime
            .execute("report();")
            .expect("report should run");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("resize:100x50:110,io:box:true:1,io:far:false:0,resize:50x50:60")
        );
    }

    #[test]
    fn intersection_observers_all_read_one_layout_before_their_callbacks() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } div { height: 10px }</style><div id="one"></div><div id="two"></div><div id="three"></div><p id="status">idle</p><script>
                globalThis.log = [];
                const watch = (id, callback) => {
                    const observer = new IntersectionObserver(callback);
                    observer.observe(document.getElementById(id));
                    return observer;
                };
                let third;
                watch("one", () => {
                    log.push("one");
                    const tall = document.createElement("section");
                    tall.style.height = "5000px";
                    document.body.prepend(tall);
                    third.disconnect();
                });
                watch("two", (entries) => log.push("two:" + entries[0].isIntersecting));
                third = watch("three", () => log.push("three"));
                globalThis.report = () => document.getElementById("status").textContent = log.join(",");
            </script>"#,
        ));
        browser.set_viewport(
            Size {
                width: 800.0,
                height: 600.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("observer page should load");
        browser.advance_time(16).expect("rendering step");
        let page = browser.page.as_mut().expect("page should be loaded");
        page.runtime
            .execute("report();")
            .expect("report should run");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("one,two:true")
        );
    }

    #[test]
    fn xml_http_request_loads_packaged_resources_from_a_task() {
        let mut resources = bundle(
            r#"<p id="status">idle</p><script>
                const log = [];
                const xhr = new XMLHttpRequest();
                xhr.onreadystatechange = () => log.push("state:" + xhr.readyState);
                xhr.addEventListener("load", (event) => log.push("load:" + xhr.status + ":" + xhr.response.answer + ":" + event.loaded + ":" + xhr.getResponseHeader("Content-Type")));
                xhr.onloadend = () => {
                    log.push("end:" + (xhr instanceof EventTarget) + ":" + XMLHttpRequest.DONE);
                    document.getElementById("status").textContent = log.join(",");
                };
                xhr.open("GET", "/data.json");
                xhr.responseType = "json";
                xhr.send();
                log.push("sent:" + xhr.readyState);
                const sync = new XMLHttpRequest();
                sync.open("GET", "/data.json", false);
                sync.send();
                log.push("sync:" + sync.status + ":" + sync.responseText.length);
                const missing = new XMLHttpRequest();
                missing.open("GET", "/missing.json", false);
                missing.send();
                log.push("missing:" + missing.status);
                try { missing.setRequestHeader("x", "y"); } catch (error) { log.push(error.name); }
            </script>"#,
        );
        resources
            .insert(
                "/data.json",
                "application/json",
                br#"{"answer":42}"#.to_vec(),
            )
            .expect("data should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("request page should load");
        browser
            .advance_time(0)
            .expect("the response task should run");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some(
                "state:1,sent:1,sync:200:13,missing:404,InvalidStateError,state:2,state:3,state:4,load:200:42:13:application/json,end:true:4"
            )
        );
    }

    // ten frames a second for a second, each four by two and as red as ten times its number
    struct Reel;

    struct ReelReader(usize);

    impl crate::MediaDecoder for Reel {
        fn open(&self, source: &crate::MediaSource) -> Result<Box<dyn crate::VideoReader>, String> {
            match source {
                crate::MediaSource::Bytes { body, .. } if &body[..] == b"reel" => {
                    Ok(Box::new(ReelReader(0)))
                }
                _ => Err("not a reel".into()),
            }
        }

        fn can_play(&self, mime_type: &str) -> &'static str {
            if mime_type == "video/mp4" {
                "maybe"
            } else {
                ""
            }
        }
    }

    impl crate::VideoReader for ReelReader {
        fn info(&self) -> crate::MediaInfo {
            crate::MediaInfo {
                duration: 1.0,
                width: 4,
                height: 2,
            }
        }

        fn seek(&mut self, seconds: f64) -> Result<(), String> {
            self.0 = (seconds * 10.0).floor() as usize;
            Ok(())
        }

        fn read(&mut self) -> Result<Option<crate::VideoFrame>, String> {
            if self.0 == 10 {
                return Ok(None);
            }
            let red = (self.0 * 20) as u8;
            let frame = crate::VideoFrame {
                time: self.0 as f64 / 10.0,
                width: 4,
                height: 2,
                bgra: [0, 0, red, 0].repeat(8),
                surface: None,
            };
            self.0 += 1;
            Ok(Some(frame))
        }
    }

    // the reel as a gpu decoder gives it, each frame a surface that holds its rows
    struct SurfaceReel;

    struct SurfaceReader(Box<dyn crate::VideoReader>);

    struct Rows(Vec<u8>);

    impl crate::VideoSurface for Rows {
        fn shared_handle(&self) -> isize {
            0
        }

        fn read(&self) -> Result<Vec<u8>, String> {
            Ok(self.0.clone())
        }
    }

    impl crate::MediaDecoder for SurfaceReel {
        fn open(&self, source: &crate::MediaSource) -> Result<Box<dyn crate::VideoReader>, String> {
            Ok(Box::new(SurfaceReader(Reel.open(source)?)))
        }
    }

    impl crate::VideoReader for SurfaceReader {
        fn info(&self) -> crate::MediaInfo {
            self.0.info()
        }

        fn seek(&mut self, seconds: f64) -> Result<(), String> {
            self.0.seek(seconds)
        }

        fn read(&mut self) -> Result<Option<crate::VideoFrame>, String> {
            Ok(self.0.read()?.map(|mut frame| {
                frame.surface = Some(Arc::new(Rows(std::mem::take(&mut frame.bgra))));
                frame
            }))
        }
    }

    // runs a page whose video frames come from another thread until its status is set
    fn play_until_status(browser: &mut Browser) -> String {
        for _ in 0..2000 {
            browser.pump().expect("media should pump");
            browser.advance_time(16).expect("tasks should run");
            let document = browser.document().expect("document");
            let document = document.borrow();
            let status = document.find_element_by_id("status").expect("status");
            let text = document.element_text_content(status).unwrap_or_default();
            if !text.is_empty() {
                return text;
            }
            drop(document);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("the page never reported");
    }

    #[test]
    fn an_indeterminate_checkbox_paints_a_dash_until_it_is_clicked() {
        let resources = bundle(
            r#"<style>body { margin: 0 } input { margin: 0; width: 20px; height: 20px; display: block } input:indeterminate { accent-color: rgb(0, 200, 0) }</style><input id="box" type="checkbox"><script>document.getElementById("box").indeterminate = true;</script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("checkbox page should load");
        let size = Size {
            width: 60.0,
            height: 40.0,
        };
        let canvas = browser.paint(size).expect("page should paint");
        assert_eq!(pixel_at(&canvas, 10, 10), [255, 255, 255, 255], "the dash");
        assert_eq!(
            pixel_at(&canvas, 10, 4),
            [0, 200, 0, 255],
            "filled, as :indeterminate"
        );
        browser.click_id("box").expect("click should run");
        let canvas = browser.paint(size).expect("page should paint");
        assert_eq!(
            pixel_at(&canvas, 10, 4),
            [0, 117, 255, 255],
            "checked, no longer indeterminate"
        );
        assert_ne!(
            pixel_at(&canvas, 6, 10),
            [255, 255, 255, 255],
            "the dash is gone"
        );
    }

    #[cfg(feature = "media")]
    #[test]
    fn a_video_plays_its_frames_to_the_end_by_the_page_clock() {
        let mut resources = bundle(
            r#"<video id="v" src="/reel.mp4" muted style="display: block; width: 40px; height: 20px"></video><p id="status"></p><script>
                const log = [];
                const v = document.getElementById("v");
                log.push(v instanceof HTMLVideoElement, v.paused, v.readyState, isNaN(v.duration), v.canPlayType("video/mp4"), v.muted);
                for (const name of ["loadstart", "durationchange", "loadedmetadata", "loadeddata", "canplay", "ratechange", "play", "playing", "pause", "ended", "emptied"]) {
                    v.addEventListener(name, () => log.push(name + "@" + v.currentTime.toFixed(1)));
                }
                v.addEventListener("loadeddata", () => {
                    log.push(v.videoWidth + "x" + v.videoHeight, v.duration, v.readyState, v.networkState);
                    v.playbackRate = 2;
                    v.play().then(() => log.push("played"));
                }, { once: true });
                v.onended = () => {
                    log.push(v.paused + ":" + v.ended);
                    document.getElementById("status").textContent = log.join(",");
                };
            </script>"#,
        );
        resources
            .insert("/reel.mp4", "video/mp4", b"reel".to_vec())
            .expect("video should be accepted");
        let mut browser = Browser::new(resources).with_media_decoder(Arc::new(Reel));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("video page should load");
        assert_eq!(
            play_until_status(&mut browser),
            "true,true,0,true,maybe,true,loadstart@0.0,durationchange@0.0,loadedmetadata@0.0,loadeddata@0.0,4x2,1,4,1,canplay@0.0,ratechange@0.0,play@0.0,playing@0.0,played,pause@1.0,ended@1.0,true:true"
        );
        let canvas = browser
            .paint(Size {
                width: 100.0,
                height: 60.0,
            })
            .expect("page should paint");
        assert_eq!(pixel_at(&canvas, 20, 10), [180, 0, 0, 255]);
    }

    #[cfg(feature = "media")]
    #[test]
    fn a_video_frame_callback_runs_once_with_the_frame_shown_and_quality_counts_frames() {
        let mut resources = bundle(
            r#"<video id="v" src="/reel.mp4" muted style="display: block; width: 40px; height: 20px"></video><p id="status"></p><script>
                const log = [];
                const v = document.getElementById("v");
                const cancelled = v.requestVideoFrameCallback(() => log.push("cancelled ran"));
                v.cancelVideoFrameCallback(cancelled);
                let calls = 0;
                v.requestVideoFrameCallback((now, frame) => {
                    calls++;
                    log.push(typeof now, frame.width + "x" + frame.height, frame.presentedFrames >= 1, frame.mediaTime >= 0, frame.expectedDisplayTime >= frame.presentationTime);
                });
                try { v.requestVideoFrameCallback(1); } catch (error) { log.push(error.name); }
                v.play();
                v.onended = () => {
                    const quality = v.getVideoPlaybackQuality();
                    log.push(calls, quality.totalVideoFrames > 1, quality.droppedVideoFrames, quality.corruptedVideoFrames);
                    document.getElementById("status").textContent = log.join(",");
                };
            </script>"#,
        );
        resources
            .insert("/reel.mp4", "video/mp4", b"reel".to_vec())
            .expect("video should be accepted");
        let mut browser = Browser::new(resources).with_media_decoder(Arc::new(Reel));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("video page should load");
        assert_eq!(
            play_until_status(&mut browser),
            "TypeError,number,4x2,true,true,true,1,true,0,0"
        );
    }

    #[cfg(feature = "media")]
    #[test]
    fn a_playing_video_shown_as_a_plane_leaves_its_box_clear_and_new_frames_unpainted() {
        let mut resources = bundle(
            r#"<video id="v" src="/reel.mp4" muted style="display: block; width: 40px; height: 20px"></video><div id="cover" style="position: absolute; left: 8px; top: 8px; width: 10px; height: 10px; background: rgba(0, 0, 255, 0.6)"></div><p id="status"></p><script>
                const v = document.getElementById("v");
                v.onplaying = () => document.getElementById("status").textContent = "playing";
                v.play();
            </script>"#,
        );
        resources
            .insert("/reel.mp4", "video/mp4", b"reel".to_vec())
            .expect("video should be accepted");
        let mut browser = Browser::new(resources).with_media_decoder(Arc::new(SurfaceReel));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("video page should load");
        assert_eq!(play_until_status(&mut browser), "playing");
        let viewport = Size {
            width: 100.0,
            height: 60.0,
        };
        let (canvas, planes) = browser
            .paint_planes(viewport, 1.0, true)
            .expect("page should paint");
        let [(plane, frame, Some(_))] = &planes[..] else {
            panic!("the video should be one plane, not {}", planes.len());
        };
        assert_eq!(
            (plane.size, plane.bounds, plane.origin, plane.scale),
            ((4, 2), [0, 0, 40, 20], (0.0, 0.0), (10.0, 10.0))
        );
        assert_eq!(pixel_at(&canvas, 30, 15), [0, 0, 0, 0]);
        assert_eq!(pixel_at(&canvas, 10, 10), [0, 0, 153, 153]);
        assert_eq!(pixel_at(&canvas, 60, 20)[3], 255);
        let mut next = None;
        for _ in 0..2000 {
            browser.pump().expect("media should pump");
            browser.advance_time(16).expect("tasks should run");
            let (again, planes) = browser
                .paint_planes(viewport, 1.0, true)
                .expect("page should paint");
            // frames decoded since the video became a plane leave their surfaces unread
            if planes
                .first()
                .is_some_and(|(_, image, _)| !Arc::ptr_eq(image, frame) && image.pixels.is_empty())
            {
                next = Some((again, planes));
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let (again, planes) = next.expect("a new frame should arrive");
        assert_eq!(again.revision(), canvas.revision());
        assert_eq!(planes[0].0, *plane);
        let document = browser.document().expect("document");
        let cover = document
            .borrow()
            .find_element_by_id("cover")
            .expect("cover");
        document.borrow_mut().set_attribute(
            cover,
            "style",
            "position: absolute; left: 8px; top: 8px; width: 10px; height: 10px; background: rgba(255, 0, 0, 0.6)".to_string(),
        );
        let (covered, planes) = browser
            .paint_planes(viewport, 1.0, true)
            .expect("page should paint");
        assert_ne!(covered.revision(), canvas.revision());
        assert_eq!(planes.len(), 1);
        assert_eq!(planes[0].0, *plane);
        assert_eq!(pixel_at(&covered, 10, 10), [153, 0, 0, 153]);
        assert_eq!(pixel_at(&covered, 30, 15), [0, 0, 0, 0]);
        let painted = browser.paint(viewport).expect("page should paint");
        assert_eq!(pixel_at(&painted, 30, 15)[3], 255);
        assert_ne!(pixel_at(&painted, 30, 15)[0], 0);
    }

    #[cfg(feature = "media")]
    #[test]
    fn a_rounded_video_plane_gives_up_its_box_by_corner_coverage() {
        let mut resources = bundle(
            r#"<video id="v" src="/reel.mp4" muted style="display: block; width: 40px; height: 20px; border-radius: 10px"></video><p id="status"></p><script>
                const v = document.getElementById("v");
                v.onplaying = () => document.getElementById("status").textContent = "playing";
                v.play();
            </script>"#,
        );
        resources
            .insert("/reel.mp4", "video/mp4", b"reel".to_vec())
            .expect("video should be accepted");
        let mut browser = Browser::new(resources).with_media_decoder(Arc::new(Reel));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("video page should load");
        assert_eq!(play_until_status(&mut browser), "playing");
        let viewport = Size {
            width: 100.0,
            height: 60.0,
        };
        let (canvas, planes) = browser
            .paint_planes(viewport, 1.0, true)
            .expect("page should paint");
        assert_eq!(planes.len(), 1);
        assert_eq!(planes[0].0.bounds, [0, 0, 40, 20]);
        assert_eq!(pixel_at(&canvas, 20, 10), [0, 0, 0, 0]);
        assert_eq!(pixel_at(&canvas, 0, 0)[3], 255);
        let edge = pixel_at(&canvas, 2, 3)[3];
        assert!(0 < edge && edge < 255, "{edge}");
    }

    #[cfg(feature = "media")]
    #[test]
    fn a_detached_video_seeks_to_the_frame_drawn_into_a_canvas() {
        let mut resources = bundle(
            r#"<p id="status"></p><script>
                const log = [];
                const v = document.createElement("video");
                v.preload = "auto";
                v.addEventListener("loadeddata", () => {
                    v.addEventListener("seeking", () => log.push("seeking:" + v.seeking + ":" + v.currentTime));
                    v.addEventListener("seeked", () => {
                        const canvas = document.createElement("canvas");
                        canvas.width = 4;
                        canvas.height = 2;
                        const ctx = canvas.getContext("2d");
                        ctx.drawImage(v, 0, 0);
                        log.push("seeked:" + v.seeking + ":" + v.currentTime, Array.from(ctx.getImageData(1, 1, 1, 1).data).join(" "));
                        v.removeAttribute("src");
                        v.load();
                        log.push("emptied:" + v.networkState + ":" + v.readyState + ":" + isNaN(v.duration));
                        const broken = document.createElement("video");
                        broken.onerror = () => broken.play().catch((error) => {
                            log.push("error:" + broken.error.code + ":" + broken.networkState + ":" + error.name);
                            document.getElementById("status").textContent = log.join(",");
                        });
                        broken.src = "/missing.mp4";
                    }, { once: true });
                    v.currentTime = 0.55;
                }, { once: true });
                v.src = "/reel.mp4";
            </script>"#,
        );
        resources
            .insert("/reel.mp4", "video/mp4", b"reel".to_vec())
            .expect("video should be accepted");
        let mut browser = Browser::new(resources).with_media_decoder(Arc::new(Reel));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("video page should load");
        assert_eq!(
            play_until_status(&mut browser),
            "seeking:true:0.55,seeked:false:0.55,100 0 0 255,emptied:0:0:true,error:4:3:NotSupportedError"
        );
    }

    #[cfg(feature = "media")]
    #[test]
    fn an_audio_element_streams_a_wave_file_through_its_clock() {
        let mut resources = bundle(
            r#"<p id="status"></p><script>
                const log = [];
                const a = new Audio();
                log.push(a instanceof HTMLAudioElement, Audio.prototype === HTMLAudioElement.prototype, a.preload, a.videoWidth, a.canPlayType("audio/WAV; codecs=1"), a.canPlayType("audio/ogg"));
                Object.assign(a, { preload: "auto", src: "/tone.wav" });
                a.onloadedmetadata = () => {
                    log.push("meta:" + a.duration);
                    a.currentTime = 0.25;
                };
                a.onseeked = () => {
                    log.push("seeked:" + a.currentTime);
                    a.volume = 0.5;
                    a.playbackRate = 2;
                    a.play().then(() => log.push("played"));
                };
                a.onended = () => {
                    log.push("ended:" + a.currentTime + ":" + a.paused);
                    a.removeAttribute("src");
                    a.load();
                    log.push("released:" + a.networkState + ":" + isNaN(a.duration));
                    const broken = new Audio("/missing.wav");
                    broken.onerror = () => {
                        log.push("error:" + broken.error.code + ":" + broken.error.message);
                        document.getElementById("status").textContent = log.join(",");
                    };
                };
            </script>"#,
        );
        let mut wave = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x40\x1f\0\0".to_vec();
        wave.extend(std::iter::repeat_n([0x00, 0x10], 4000).flatten());
        resources
            .insert("/tone.wav", "audio/wav", wave)
            .expect("sound should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("audio page should load");
        assert_eq!(
            play_until_status(&mut browser),
            "true,true,auto,,maybe,,meta:0.5,seeked:0.25,played,ended:0.5:true,released:0:true,error:4:MEDIA_ELEMENT_ERROR: Format error"
        );
    }

    #[test]
    fn images_load_from_a_task_with_natural_sizes_and_decode() {
        let mut resources = bundle(
            r#"<p id="status">idle</p><img id="parsed" src="/shot.png"><script>
                const log = [];
                const parsed = document.getElementById("parsed");
                parsed.onload = () => log.push("parsed:" + parsed.naturalWidth);
                const img = new Image(4);
                log.push([img instanceof HTMLImageElement, Image.prototype === HTMLImageElement.prototype, img.getAttribute("width"), img.complete].join(":"));
                img.crossOrigin = "anonymous";
                log.push(img.crossOrigin + ":" + img.decoding);
                img.src = "/shot.png";
                log.push("set:" + img.complete + ":" + img.naturalWidth);
                img.addEventListener("load", () => log.push("load:" + img.naturalWidth + "x" + img.naturalHeight + ":" + img.complete + ":" + img.currentSrc));
                img.decode().then(() => {
                    log.push("decoded:" + img.naturalWidth);
                    const again = new Image();
                    again.src = "/shot.png";
                    log.push("cached:" + again.complete + ":" + again.naturalWidth);
                    const missing = new Image();
                    missing.onerror = () => log.push("error:" + missing.complete + ":" + missing.naturalWidth);
                    missing.src = "/missing.png";
                    missing.decode().catch((error) => {
                        log.push(error.name);
                        document.getElementById("status").textContent = log.join(",");
                    });
                });
                const holder = document.createElement("div");
                holder.innerHTML = '<img src="/shot.png">';
                holder.firstChild.onload = () => log.push("inner");
                const replaced = new Image();
                replaced.src = "/shot.png";
                replaced.decode().catch((error) => log.push("replaced:" + error.name));
                replaced.removeAttribute("src");
                log.push("removed:" + replaced.complete);
            </script>"#,
        );
        let (mime_type, png) = crate::image::decode_data_url("data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAA0AAAAHCAIAAABcElBNAAAAJHRFWHRDb21tZW50AGFuY2lsbGFyeSBjaHVua3MgYXJlIHNraXBwZWQXJBj8AAAAQElEQVR42mNgYNAQZjVW47Kz5Pf0EQmJl4wvkstqVS6dodGwWrd7n9G0i+YLn9isYWSXNxVm5SaImNjleYlBzHx2erxCwNKhtwAAAEFJREFUPAQRC0g5KzdBxKA8O9NsQYnn0vqYVV3566c2bVkwdefqFfu27T588NyJMw/PXv9y6RH79beMWrvKiPEHAPIZMLzOFGjtAAAAAElFTkSuQmCC").expect("fixture");
        resources
            .insert("/shot.png", &mime_type, png)
            .expect("image should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("image page should load");
        for _ in 0..4 {
            browser.advance_time(0).expect("image tasks should run");
        }
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some(
                "true:true:4:true,anonymous:auto,set:false:0,removed:true,replaced:EncodingError,parsed:13,load:13x7:true:https://app.ceri.invalid/shot.png,decoded:13,cached:true:13,inner,error:true:0,EncodingError"
            )
        );
    }

    #[test]
    fn canvases_draw_loaded_images_and_refuse_broken_ones() {
        let mut resources = bundle(
            r#"<p id="status">idle</p><script>
                const canvas = document.createElement("canvas");
                canvas.width = 13;
                canvas.height = 7;
                const ctx = canvas.getContext("2d");
                const img = new Image();
                img.src = "/shot.png";
                ctx.drawImage(img, 0, 0);
                const before = ctx.getImageData(2, 3, 1, 1).data[3];
                img.onload = () => {
                    ctx.drawImage(img, 0, 0, 13, 7);
                    const missing = new Image();
                    missing.onerror = () => {
                        let refused = "drawn";
                        try { ctx.drawImage(missing, 0, 0); } catch (error) { refused = error.name; }
                        const pixel = Array.from(ctx.getImageData(2, 3, 1, 1).data).join(" ");
                        document.getElementById("status").textContent = [before, pixel, refused].join(",");
                    };
                    missing.src = "/missing.png";
                };
            </script>"#,
        );
        let (mime_type, png) = crate::image::decode_data_url("data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAA0AAAAHCAIAAABcElBNAAAAJHRFWHRDb21tZW50AGFuY2lsbGFyeSBjaHVua3MgYXJlIHNraXBwZWQXJBj8AAAAQElEQVR42mNgYNAQZjVW47Kz5Pf0EQmJl4wvkstqVS6dodGwWrd7n9G0i+YLn9isYWSXNxVm5SaImNjleYlBzHx2erxCwNKhtwAAAEFJREFUPAQRC0g5KzdBxKA8O9NsQYnn0vqYVV3566c2bVkwdefqFfu27T588NyJMw/PXv9y6RH79beMWrvKiPEHAPIZMLzOFGjtAAAAAElFTkSuQmCC").expect("fixture");
        let expected = crate::image::decode_image(&png, &mime_type)
            .expect("fixture should decode")
            .pixel(2, 3);
        resources
            .insert("/shot.png", &mime_type, png)
            .expect("image should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("canvas page should load");
        for _ in 0..4 {
            browser.advance_time(0).expect("image tasks should run");
        }
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(expected.alpha, 255);
        assert_eq!(
            document.element_text_content(status),
            Some(format!(
                "0,{} {} {} 255,InvalidStateError",
                expected.red, expected.green, expected.blue
            ))
        );
    }

    #[test]
    fn the_document_location_and_screen_belong_to_their_interfaces() {
        let mut browser = Browser::new(bundle("<p>a</p>"));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const d2 = document.implementation.createHTMLDocument('x'), d3 = new DOMParser().parseFromString('<a/>', 'text/html');
                    [document instanceof HTMLDocument, document instanceof Document, Object.prototype.toString.call(document), HTMLDocument.prototype.__proto__ === Document.prototype, d2 instanceof HTMLDocument, d3 instanceof HTMLDocument, document.constructor.name, typeof HTMLDocument.prototype.open, 'title' in HTMLDocument.prototype,
                    location instanceof Location, Object.prototype.toString.call(location), screen instanceof Screen, Object.prototype.toString.call(screen), screen.orientation instanceof ScreenOrientation, typeof screen.width, 'width' in Screen.prototype, typeof location.reload].join(',')"#
                )
                .expect("document should read"),
            "true,true,[object HTMLDocument],true,true,true,HTMLDocument,function,true,true,[object Location],true,[object Screen],true,number,true,function"
        );
    }

    #[test]
    fn option_builds_an_option_and_observer_entries_belong_to_their_interfaces() {
        let mut browser = Browser::new(bundle(
            r#"<div id="d" style="height:10px"></div><select id="s"></select><p id="out"></p><script>
            const r = [];
            const o = new Option('a', 'b', false, true), p = new Option('x', undefined, true), q = new Option();
            r.push(o instanceof HTMLOptionElement, o.text, o.value, o.selected, o.defaultSelected, p.value, p.selected, p.defaultSelected, q.outerHTML, Option.prototype === HTMLOptionElement.prototype, Option.name, Option.length);
            document.getElementById('s').add(o); document.getElementById('s').add(p); r.push(document.getElementById('s').value);
            r.push('intersectionRatio' in IntersectionObserverEntry.prototype, 'isIntersecting' in IntersectionObserverEntry.prototype, 'contentRect' in ResizeObserverEntry.prototype, 'addedNodes' in MutationRecord.prototype);
            try { new IntersectionObserverEntry({}); r.push('constructed'); } catch (e) { r.push(e.constructor.name); }
            try { IntersectionObserverEntry.prototype.intersectionRatio; r.push('read'); } catch (e) { r.push(e.constructor.name); }
            const done = [];
            new MutationObserver(list => done.push('m:' + (list[0] instanceof MutationRecord) + ':' + Object.prototype.toString.call(list[0]))).observe(document.getElementById('d'), { attributes: true });
            document.getElementById('d').setAttribute('title', 't');
            new IntersectionObserver(list => { done.push('i:' + (list[0] instanceof IntersectionObserverEntry) + ':' + list[0].isIntersecting); }).observe(document.getElementById('d'));
            new ResizeObserver(list => { done.push('r:' + (list[0] instanceof ResizeObserverEntry) + ':' + list[0].contentRect.height); }).observe(document.getElementById('d'));
            globalThis.report = () => r.join(',') + ' ' + done.sort().join(' ');
            </script>"#,
        ));
        browser.set_viewport(
            Size {
                width: 800.0,
                height: 600.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser.advance_time(16).expect("rendering step");
        assert_eq!(
            browser
                .evaluate_script("report()")
                .expect("output should read"),
            "true,a,b,true,false,x,false,true,<option></option>,true,Option,0,b,true,true,true,true,TypeError,TypeError i:true:true m:true:[object MutationRecord] r:true:10"
        );
    }

    #[test]
    fn a_stretched_size_fills_the_containing_block_less_the_margins() {
        let mut browser = Browser::new(bundle(
            r#"<style>body{margin:0}.p{width:300px;height:200px;display:flex;flex-direction:column;align-items:flex-start}.c{margin:10px}</style>
            <div class="p"><div class="c" id="a" style="width:stretch">a</div><div class="c" id="b" style="width:-webkit-fill-available;padding:0 5px;border:2px solid">b</div><div class="c" id="e" style="width:stretch;box-sizing:border-box;padding:0 5px">e</div></div>
            <div style="width:300px;height:100px"><div id="c" style="height:stretch;margin:5px;display:inline-block">c</div></div><div style="width:300px;height:100px"><div id="f" style="height:50%;display:inline-block">c</div><div id="g" style="height:calc(100% - 10px);display:inline-block">c</div><div id="h" style="height:stretch;margin:5px">c</div><div id="i" style="float:left;height:40%">c</div></div>
            <span id="d" style="display:inline-block;width:stretch">d</span>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"['a','b','e','c','d','f','g','h','i'].map(id => { const e = document.getElementById(id); return e.offsetWidth + 'x' + e.offsetHeight; }).join(' ') + ' ' + getComputedStyle(document.getElementById('a')).width"#
                )
                .expect("sizes should read"),
            "280x20 280x24 280x20 12x90 800x20 12x50 12x90 290x100 12x40 280px"
        );
    }

    #[test]
    fn a_container_resized_by_script_restyles_what_it_holds() {
        let mut browser = Browser::new(bundle(
            r#"<style>.box { container-type: inline-size; width: 300px } .inner { color: rgb(0, 0, 255) }
            @container (min-width: 400px) { .inner { color: rgb(255, 0, 0) } }</style>
            <div class="box" id="box"><p><span class="inner" id="inner">a</span></p></div><span class="inner" id="outer">b</span>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"(() => {
                    const inner = getComputedStyle(document.getElementById('inner'));
                    const outer = getComputedStyle(document.getElementById('outer'));
                    const before = [inner.color, outer.color];
                    document.getElementById('box').style.width = '450px';
                    return [...before, outer.color, inner.color].join('|');
                    })()"#
                )
                .expect("styles should read"),
            "rgb(0, 0, 255)|rgb(0, 0, 255)|rgb(0, 0, 255)|rgb(255, 0, 0)"
        );
    }

    #[test]
    fn child_lists_stay_the_same_object_and_follow_the_tree() {
        let mut browser = Browser::new(bundle(
            r#"<form id="f"><input name="a"></form><div id="d"><b>1</b></div><div id="r"><i>1</i><i>2</i><i>3</i><i>4</i></div><div id="e"><i>1</i><i>2</i><i>3</i><i>4</i></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"(() => {
                    const r = [];
                    const d = document.getElementById('d');
                    const kids = d.childNodes, els = d.children;
                    r.push(d.childNodes === kids, d.children === els, kids !== els);
                    d.appendChild(document.createElement('b'));
                    d.appendChild(document.createTextNode('t'));
                    r.push(kids.length, els.length, kids.item(2).nodeName, els[1].nodeName);
                    const q = document.querySelectorAll('b');
                    d.appendChild(document.createElement('b'));
                    r.push(q.length, document.querySelectorAll('b') === q);
                    const root = document.getElementById('r'); let n = 0;
                    for (const k of root.childNodes) { root.removeChild(k); n++; }
                    r.push(n, root.childNodes.length);
                    const e = document.getElementById('e'); n = 0;
                    e.childNodes.forEach(k => { e.removeChild(k); n++; });
                    r.push(n, e.childNodes.length);
                    const f = document.createElement('div'); f.innerHTML = '<i></i><i></i>'; n = 0;
                    for (const k of f.children) { if (n++ < 3) f.appendChild(document.createElement('b')); }
                    r.push(n, Array.from(f.children).length, [...f.childNodes].length, typeof f.childNodes[5]);
                    return r.join(',');
                    })()"#
                )
                .expect("lists should read"),
            "true,true,true,3,2,#text,B,2,false,2,2,2,2,5,5,5,undefined"
        );
    }

    #[test]
    fn logical_declarations_and_svg_geometry_reach_computed_style() {
        let mut browser = Browser::new(bundle(
            r#"<style>#b { contain-intrinsic-height: 50px } #b2 { contain-intrinsic-block-size: 70px } #b2 { contain-intrinsic-height: 60px }</style><div id="a" style="contain-intrinsic-block-size: 100px; overscroll-behavior-inline: contain"></div><div id="b" style="contain-intrinsic-block-size: 80px"></div><div id="b2"></div><div id="v" style="writing-mode: vertical-rl; contain-intrinsic-block-size: 9px; margin-inline-start: 3px"></div><svg><rect id="ra" x="1" y="2" rx="3" ry="4"/><use id="u" x="1" y="2"/><text id="t" x="1" y="2">a</text><ellipse id="e" cx="1" cy="2" rx="3" ry="4"/><circle id="c" cx="10%" r="1e1" stroke-width="2" stroke-dashoffset="3" stroke="currentcolor" color="red" fill="blue"/></svg>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"(() => {
const g = id => getComputedStyle(document.getElementById(id));
const r = [];
const a = g('a'); r.push(a.containIntrinsicBlockSize, a.containIntrinsicHeight, a.overscrollBehaviorInline, a.overscrollBehaviorX, g('b').containIntrinsicHeight, g('b2').containIntrinsicHeight, g('v').containIntrinsicWidth, g('v').containIntrinsicHeight, g('v').marginTop);
for (const id of ['ra','u','t','e','c']) { const c = g(id); r.push(id + ':' + [c.x, c.y, c.rx, c.ry, c.cx, c.cy, c.r].join(' ')); }
const c = g('c'); r.push(c.strokeWidth, c.strokeDashoffset, c.stroke, c.fill, c.getPropertyValue('r'), c.getPropertyValue('stroke'));
return r.join(' | ');
})()"#
                )
                .expect("styles should read"),
            "100px | 100px | contain | contain | 80px | 60px | 9px | none | 3px | \
             ra:1px 2px 3px 4px 0px 0px 0px | u:1px 2px auto auto 0px 0px 0px | \
             t:0px 0px auto auto 0px 0px 0px | e:0px 0px 3px 4px 1px 2px 0px | \
             c:0px 0px auto auto 10% 0px 10px | 2px | 3px | rgb(255, 0, 0) | rgb(0, 0, 255) | \
             10px | rgb(255, 0, 0)"
        );
    }

    #[test]
    fn an_inline_longhand_reads_from_the_shorthand_that_set_it() {
        let mut browser = Browser::new(bundle(r#"<div id="t"></div>"#));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const cases = [['margin','1px 2px','margin-left'],['padding','1px','padding-top'],['border','1px solid red','border-left-color'],['border','1px solid red','border-top-style'],['border','thick','border-top-style'],['border','dashed','border-bottom-width'],['border','dashed','border-right-color'],['border-top','2px dotted','border-top-width'],['border-style','solid dotted','border-left-style'],['background','red','background-color'],['flex','1','flex-basis'],['gap','3px','row-gap'],['inset','1px 2px','left'],['border-radius','4px','border-top-left-radius'],['outline','2px dotted blue','outline-style'],['outline','2px dotted blue','outline-color'],['border-width','1px 2px','border-right-width'],['border-color','red blue','border-left-color']];
                    const t = document.getElementById('t');
                    const r = cases.map(([sh, v, lh]) => { t.removeAttribute('style'); t.style.setProperty(sh, v); return t.style.getPropertyValue(lh); });
                    t.removeAttribute('style'); t.style.margin = '3px'; t.style.paddingLeft = '4px'; r.push(t.style.marginTop, t.style.paddingLeft, t.style.paddingTop);
                    const flex = ['none','auto','1 1 10px','2 3','0','10px','1 0 auto'].map(v => { t.removeAttribute('style'); t.style.flex = v; return t.style.flexBasis + '/' + t.style.flexGrow + '/' + t.style.flexShrink; });
                    r.join(',') + ' | ' + flex.join(',')"#
                )
                .expect("styles should read"),
            "2px,1px,red,solid,none,medium,currentcolor,2px,dotted,red,0%,3px,2px,4px,dotted,blue,2px,blue,3px,4px, \
             | auto/0/0,auto/1/1,10px/1/1,0%/2/3,0%/0/1,10px/1/1,auto/1/0"
        );
    }

    #[test]
    fn newer_pseudo_elements_keep_the_rest_of_a_selector_list() {
        let mut browser = Browser::new(bundle(
            r#"<style>#a, details::details-content { color: rgb(0, 128, 0) } #b, select::picker(select) { color: rgb(0, 0, 255) } #c, div::highlight { color: rgb(255, 0, 0) }</style>
            <p id="a">a</p><p id="b">b</p><p id="c">c</p>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const names = ['::details-content','::checkmark','::picker-icon','::picker(select)','::column','::scroll-marker','::scroll-marker-group','::scroll-button(left)','::search-text','::highlight(x)','::highlight'];
                    [...'abc'].map(id => getComputedStyle(document.getElementById(id)).color).join(' | ') + ' || ' + names.map(n => CSS.supports('selector(div' + n + ')')).join(' ')"#
                )
                .expect("styles should read"),
            "rgb(0, 128, 0) | rgb(0, 0, 255) | rgb(0, 0, 0) || true true true true true true true true true true false"
        );
    }

    #[test]
    fn the_fullscreen_element_matches_the_fullscreen_pseudo_class() {
        let mut browser = Browser::new(bundle(
            r#"<style>#box:fullscreen { color: rgb(0, 128, 0) } #box:-webkit-full-screen { background-color: rgb(0, 0, 255) } :fullscreen #inner { color: rgb(255, 0, 0) }</style>
            <div id="box"><span id="inner">x</span></div><button id="go">go</button><script>
                document.getElementById("go").addEventListener("click", () => document.getElementById("box").requestFullscreen());
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let read = |browser: &mut Browser| {
            browser
                .evaluate_script(
                    r#"(() => {
                        const s = id => getComputedStyle(document.getElementById(id));
                        return [s('box').color, s('box').backgroundColor, s('inner').color, document.querySelectorAll(':fullscreen').length].join(' | ');
                    })()"#,
                )
                .expect("styles should read")
        };
        assert_eq!(
            read(&mut browser),
            "rgb(0, 0, 0) | rgba(0, 0, 0, 0) | rgb(0, 0, 0) | 0"
        );
        browser.set_pointer_button(0, true);
        browser.click_id("go").expect("click should run");
        browser.set_pointer_button(0, false);
        assert_eq!(
            read(&mut browser),
            "rgb(0, 128, 0) | rgb(0, 0, 255) | rgb(255, 0, 0) | 1"
        );
        browser
            .key_down_with_modifiers("Escape", KeyModifiers::default())
            .expect("escape should run");
        assert_eq!(
            read(&mut browser),
            "rgb(0, 0, 0) | rgba(0, 0, 0, 0) | rgb(0, 0, 0) | 0"
        );
    }

    #[test]
    fn fullscreen_follows_requests_made_after_a_press_and_escape_leaves_it() {
        let mut browser = Browser::new(bundle(
            r#"<p id="status">idle</p><button id="go">go</button><script>
                const seen = [];
                const note = (...items) => { seen.push(...items); document.getElementById("status").textContent = seen.join(","); };
                document.addEventListener("fullscreenchange", () => note("change:" + (document.fullscreenElement ? document.fullscreenElement.tagName : "none")));
                document.documentElement.requestFullscreen().catch((error) => note(error.name));
                document.getElementById("go").addEventListener("click", () => {
                    document.documentElement.requestFullscreen().then(() => note("granted", document.fullscreen, document.fullscreenEnabled));
                });
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert!(
            !browser.fullscreen(),
            "a request without a press is refused"
        );
        browser.set_pointer_button(0, true);
        browser.click_id("go").expect("click should run");
        browser.set_pointer_button(0, false);
        assert!(browser.fullscreen());
        browser
            .key_down_with_modifiers("Escape", KeyModifiers::default())
            .expect("escape should run");
        assert!(!browser.fullscreen());
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("TypeError,change:HTML,granted,true,true,change:none")
        );
    }

    #[test]
    fn rules_from_the_cssom_and_adopted_sheets_style_the_page() {
        let mut browser = Browser::new(bundle(
            r#"<style id="s"></style><p class="css-1" id="p">x</p><p class="made" id="q">y</p><x-card id="card"></x-card><p id="status">idle</p><script>
                const sheet = document.getElementById("s").sheet;
                sheet.insertRule(".css-1{color:rgb(0, 128, 0)}", sheet.cssRules.length);
                const made = new CSSStyleSheet();
                made.replaceSync(".made { color: rgb(0, 0, 255) }");
                document.adoptedStyleSheets = [made];
                const root = document.getElementById("card").attachShadow({ mode: "open" });
                root.innerHTML = '<span id="inside">z</span>';
                const shadowSheet = new CSSStyleSheet();
                shadowSheet.replaceSync("span { color: rgb(255, 0, 0) }");
                root.adoptedStyleSheets = [shadowSheet];
                const color = (element) => getComputedStyle(element).color;
                const before = [color(document.getElementById("p")), color(document.getElementById("q")), color(root.getElementById("inside"))];
                shadowSheet.replaceSync("span { color: rgb(1, 2, 3) }");
                sheet.disabled = true;
                before.push(color(root.getElementById("inside")), color(document.getElementById("p")));
                document.getElementById("status").textContent = before.join("|");
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("rgb(0, 128, 0)|rgb(0, 0, 255)|rgb(255, 0, 0)|rgb(1, 2, 3)|rgb(0, 0, 0)")
        );
    }

    #[test]
    fn shadow_roots_render_slots_scope_styles_and_retarget_events() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } .label { color: rgb(255, 0, 0) } x-card { display: block }</style><x-card id="card"><span class="label" id="title" slot="title">Title</span><span class="label" id="text">body text</span></x-card><p id="status">idle</p><script>
                const card = document.getElementById("card");
                const root = card.attachShadow({ mode: "open" });
                root.innerHTML = '<style>:host { padding: 4px } .label { color: rgb(0, 0, 255) } :host h2 { margin: 0; height: 20px }</style><h2 class="label"><slot name="title"></slot></h2><div id="inner"><slot></slot></div>';
                const heading = root.querySelector("h2");
                const inner = root.getElementById("inner");
                const log = [];
                card.addEventListener("click", (event) => log.push("host:" + event.target.id + ":" + event.composedPath().length));
                inner.addEventListener("click", (event) => log.push("inner:" + event.target.id));
                document.getElementById("text").click();
                heading.click();
                const style = (element) => getComputedStyle(element).color;
                document.getElementById("status").textContent = [
                    card.shadowRoot === root, root.host === card, root.mode, root instanceof ShadowRoot,
                    card.querySelector("h2"), card.children.length,
                    style(heading), style(document.getElementById("title")), getComputedStyle(card).paddingTop,
                    heading.offsetHeight, inner.offsetHeight > 0,
                    document.getElementById("title").assignedSlot === root.querySelector("slot[name=title]"),
                    root.querySelector("slot:not([name])").assignedNodes().length,
                    heading.getRootNode() === root, heading.getRootNode({ composed: true }) === document,
                    log.join("|"),
                ].join(",");
            </script>"#,
        ));
        browser.set_viewport(
            Size {
                width: 400.0,
                height: 300.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("shadow page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some(
                "true,true,open,true,,2,rgb(0, 0, 255),rgb(255, 0, 0),4px,20,true,true,1,true,true,inner:text|host:text:9|host:card:7"
            )
        );
    }

    #[test]
    fn links_out_of_the_app_go_to_the_host_and_the_page_stays() {
        struct Recorded(RefCell<Vec<String>>);
        impl LinkOpener for Recorded {
            fn open(&self, url: &str) {
                self.0.borrow_mut().push(url.to_string());
            }
        }
        let page = r##"<a id="out" href="https://example.com/page">out</a><a id="mail" href="mailto:hi@example.com">mail</a><a id="void" href="javascript:void(0)">void</a><p id="status">idle</p><script>
            document.getElementById("status").textContent = [window.open("https://example.com/new"), window.open("/inner"), window.open()].join(",");
        </script>"##;
        let opened = Rc::new(Recorded(RefCell::new(Vec::new())));
        let mut browser = Browser::new(bundle(page)).with_link_opener(opened.clone());
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser
            .click_id("out")
            .expect("an outside link should not fail");
        browser
            .click_id("mail")
            .expect("a mail link should not fail");
        browser
            .click_id("void")
            .expect("a javascript: link should not fail");
        browser
            .page
            .as_mut()
            .expect("page")
            .runtime
            .execute(r#"location.href = "https://example.org/";"#)
            .expect("script should run");
        browser
            .process_pending_navigation()
            .expect("an outside location should not fail");
        assert_eq!(
            *opened.0.borrow(),
            [
                "https://example.com/new",
                "https://example.com/page",
                "mailto:hi@example.com",
                "https://example.org/"
            ]
        );
        assert_eq!(
            browser
                .current_url
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("https://app.ceri.invalid/"),
            "the page stays, and window.open of an app page opens nothing"
        );
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status");
        assert_eq!(document.borrow().text_content(status), ",,");

        let mut bare = Browser::new(bundle(page));
        bare.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert!(
            bare.click_id("out").is_err(),
            "without an opener it fails as before"
        );
    }

    #[test]
    fn popovers_show_hide_and_dismiss_as_chrome_does() {
        let mut browser = Browser::new(bundle(
            r##"<body style="margin: 0"><button id="opener" popovertarget="a" style="position: fixed; left: 0; top: 0; width: 40px; height: 20px">a</button><div id="a" popover style="width: 100px; height: 40px">A<div id="inner" popover>inner</div></div><div id="b" popover>B</div><div id="m" popover="manual">M</div><p id="status"></p><script>
                const $ = (id) => document.getElementById(id);
                const out = [];
                const log = [];
                for (const id of ["a", "b", "inner"]) {
                    $(id).addEventListener("toggle", (event) => log.push(id + ":" + event.oldState + ">" + event.newState));
                }
                $("a").showPopover();
                $("m").showPopover();
                $("inner").showPopover();
                out.push($("a").matches(":popover-open"), $("inner").matches(":popover-open"), document.querySelectorAll(":popover-open").length);
                $("b").showPopover();
                out.push($("a").matches(":popover-open"), $("inner").matches(":popover-open"), $("m").matches(":popover-open"));
                out.push(getComputedStyle($("b")).position, getComputedStyle($("a")).display);
                $("b").addEventListener("beforetoggle", (event) => { if (event.newState === "open") event.preventDefault(); });
                $("b").hidePopover();
                $("b").showPopover();
                out.push($("b").matches(":popover-open"));
                $("opener").click();
                out.push($("a").matches(":popover-open"));
                $("status").textContent = out.join(" ");
                setTimeout(() => { $("status").textContent += " | " + log.join(" "); }, 0);
            </script></body>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser.advance_time(10).expect("tasks should run");
        let status = |browser: &mut Browser| {
            let document = browser.document().expect("document should exist");
            let document = document.borrow();
            let status = document.find_element_by_id("status").expect("status");
            document.text_content(status)
        };
        assert_eq!(
            status(&mut browser),
            "true true 3 false false true fixed none false true | inner:closed>closed b:closed>closed a:closed>open"
        );
        let open = |browser: &mut Browser, id: &str| {
            let document = browser.document().expect("document should exist");
            let node = document.borrow().find_element_by_id(id).expect("popover");
            browser
                .page
                .as_ref()
                .expect("page")
                .runtime
                .selector_state(None)
                .popovers
                .contains(&node)
        };
        let viewport = Size {
            width: 400.0,
            height: 300.0,
        };
        // a press on the button that opens it keeps it open; a press elsewhere closes it
        browser
            .dispatch_at(viewport, 10.0, 10.0, "pointerdown")
            .expect("press should dispatch");
        assert!(open(&mut browser, "a"), "the invoker counts as inside");
        browser
            .dispatch_at(viewport, 390.0, 290.0, "pointerdown")
            .expect("press should dispatch");
        assert!(!open(&mut browser, "a"), "a press outside dismisses");
        assert!(open(&mut browser, "m"), "a manual popover stays");
        browser
            .page
            .as_mut()
            .expect("page")
            .runtime
            .execute(r#"document.getElementById("a").showPopover();"#)
            .expect("script should run");
        browser.key_down("Escape").expect("escape should dispatch");
        assert!(
            !open(&mut browser, "a"),
            "escape closes the top auto popover"
        );
        assert!(open(&mut browser, "m"));
    }

    #[test]
    fn ranges_measure_the_text_and_elements_they_select() {
        let mut browser = Browser::new(bundle(
            r##"<body style="margin: 8px; user-select: none"><p id="p">Hello <b id="b">bold world</b> and more</p><div id="w" style="width: 60px">one two three four</div><p id="status"></p><script>
                const t = document.getElementById("p").firstChild, b = document.getElementById("b");
                const word = document.getElementById("b").getBoundingClientRect();
                const out = [];
                let r = document.createRange(); r.setStart(t, 1); r.setEnd(t, 4);
                const part = r.getBoundingClientRect();
                out.push(r.getClientRects().length, part.width > 0, part.height > 0);
                r = document.createRange(); r.setStart(t, 2); r.setEnd(b.nextSibling, 3);
                const rects = [...r.getClientRects()];
                out.push(rects.length, rects[1].left === word.left && rects[1].width === word.width, rects[2].width === rects[1].width);
                const bound = r.getBoundingClientRect();
                out.push(bound.left === rects[0].left && bound.right === rects[3].right);
                r = document.createRange(); r.setStart(t, 3); r.setEnd(t, 3);
                out.push(r.getClientRects().length, r.getBoundingClientRect().width);
                r = document.createRange(); r.selectNodeContents(document.getElementById("w").firstChild);
                const lines = [...r.getClientRects()];
                out.push(lines.length > 1, lines.every((line, index) => index === 0 || line.top > lines[index - 1].top));
                document.getElementById("status").textContent = out.join(" ");
            </script></body>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.text_content(status),
            "1 true true 4 true true true 1 0 true true"
        );
    }

    #[test]
    fn themed_checkboxes_radios_and_sliders_sit_on_their_border_edge() {
        let mut browser = Browser::new(bundle(
            r##"<body style="margin: 0"><div>Xy<span id="plain" style="display: inline-block; width: 13px; height: 13px"></span><input id="radio" type="radio" style="margin: 0 0 10px 0"><input id="box" type="checkbox" style="margin: 0 0 10px 0"><input id="range" type="range" style="margin: 0 0 10px 0"><input id="flat" type="checkbox" style="margin: 0 0 10px 0; appearance: none; width: 13px; height: 13px"></div><p id="status"></p><script>
                const bottom = (id) => document.getElementById(id).getBoundingClientRect().bottom;
                const plain = bottom("plain");
                document.getElementById("status").textContent = ["radio", "box", "range", "flat"]
                    .map((id) => bottom(id) - plain).join(" ");
            </script></body>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(document.text_content(status), "0 0 0 -10");
    }

    #[test]
    fn text_at_a_font_size_of_zero_takes_no_room_and_draws_nothing() {
        let mut browser = Browser::new(bundle(
            r##"<body style="margin: 0; background: #000; color: #fff; font: 20px/1.5 sans-serif"><div id="gone" style="font-size: 0">hidden <span id="em" style="display: inline-block; width: 2em; height: 2em"></span></div><div id="back" style="font-size: 0"><b id="shown" style="font-size: 20px">shown</b></div><p id="status"></p><script>
                const box = (id) => document.getElementById(id).getBoundingClientRect();
                const style = (id) => getComputedStyle(document.getElementById(id));
                document.getElementById("status").textContent = [
                    style("gone").fontSize, box("gone").height, box("em").width,
                    style("shown").fontSize, box("back").height > 0,
                ].join(" ");
            </script></body>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let canvas = browser
            .paint(Size {
                width: 200.0,
                height: 100.0,
            })
            .expect("page should paint");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(document.text_content(status), "0px 0 0 20px true");
        drop(canvas);
    }

    #[test]
    fn forced_colours_replace_what_the_author_chose_unless_it_is_a_system_colour() {
        let page = r##"<style>
            body { color: #123456; background: #abcdef }
            #plain { color: red; background: blue; border: 2px solid green; box-shadow: 0 0 4px red }
            #clear { background: transparent }
            #kept { forced-color-adjust: none; color: red }
            #named { color: GrayText; border: 1px solid Highlight }
            #flag { width: 1px }
            @media (forced-colors: active) { #flag { width: 7px } }
            @media (prefers-contrast: more) { #flag { height: 9px } }
            </style>
            <p id="plain">a <b id="inner">b</b></p><p id="clear">c</p><p id="kept">d <b id="under">e</b></p>
            <p id="named">f</p><a id="link" href="/x" style="color: purple">g</a>
            <button id="press" style="color: red; background: pink">h</button><div id="flag"></div>
            <p id="status"></p><script>
            window.read = () => {
                const style = (id) => getComputedStyle(document.getElementById(id));
                const flag = document.getElementById("flag").getBoundingClientRect();
                document.getElementById("status").textContent = [
                    style("plain").color, style("plain").backgroundColor, style("plain").borderTopColor,
                    style("plain").boxShadow, style("inner").color, style("clear").backgroundColor,
                    style("kept").color, style("under").color, style("named").color,
                    style("named").borderTopColor, style("link").color, style("press").color,
                    style("press").backgroundColor, flag.width + "x" + flag.height,
                    matchMedia("(forced-colors: active)").matches,
                ].join("|");
            };
            read();
            setInterval(read, 10);
            </script>"##;
        let mut browser = Browser::new(bundle(page));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let status = |browser: &mut Browser| {
            browser.advance_time(20).expect("the page reads its styles");
            let document = browser.document().expect("document should exist");
            let document = document.borrow();
            let status = document.find_element_by_id("status").expect("status");
            document.text_content(status)
        };
        let (red, blue, green) = ("rgb(255, 0, 0)", "rgb(0, 0, 255)", "rgb(0, 128, 0)");
        assert_eq!(
            status(&mut browser),
            format!(
                "{red}|{blue}|{green}|rgb(255, 0, 0) 0px 0px 4px 0px|{red}|rgba(0, 0, 0, 0)|{red}|{red}|rgb(128, 128, 128)|rgb(0, 120, 215)|rgb(128, 0, 128)|{red}|rgb(255, 192, 203)|1x0|false"
            )
        );
        browser.set_user_preferences(UserPreferences {
            forced_colors: Some(crate::css::SystemColors::high_contrast()),
            ..UserPreferences::default()
        });
        let (white, black) = ("rgb(255, 255, 255)", "rgb(0, 0, 0)");
        // the palette's grey and highlight stand where the author named them, a link and a
        // button take their own pair, and what forced-color-adjust: none covers is left alone
        assert_eq!(
            status(&mut browser),
            format!(
                "{white}|{black}|{white}|none|{white}|rgba(0, 0, 0, 0)|{red}|{red}|rgb(63, 242, 63)|rgb(26, 235, 255)|rgb(255, 255, 0)|{white}|{black}|7x9|true"
            )
        );
    }

    #[test]
    fn a_canvas_measures_at_its_own_size_before_the_page_first_lays_out() {
        let mut browser = Browser::new(bundle(
            r#"<body style="margin: 0"><canvas id="c" width="300" height="120" style="display: block"></canvas><canvas id="wide" width="300" height="120" style="display: block; width: 100px"></canvas><p id="status"></p><script>
                const size = (id) => {
                    const canvas = document.getElementById(id);
                    const box = canvas.getBoundingClientRect();
                    return [box.width, box.height, canvas.clientWidth, canvas.clientHeight].join("x");
                };
                document.getElementById("status").textContent = size("c") + " " + size("wide");
            </script></body>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.text_content(status),
            "300x120x300x120 100x40x100x40"
        );
    }

    #[test]
    fn a_control_takes_its_own_font_and_line_height_where_the_page_sets_others() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { font: italic bold 20px/1.45 Georgia, serif }</style><button id="press">B</button><input id="field"><p id="status">idle</p><script>
                const read = (id) => {
                    const style = getComputedStyle(document.getElementById(id));
                    return [style.fontStyle, style.fontWeight, style.fontSize, style.lineHeight, style.fontFamily].join(" ");
                };
                document.getElementById("status").textContent = read("press") + "|" + read("field");
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        let control = "normal 400 13.3333px normal Arial";
        assert_eq!(
            document.element_text_content(status),
            Some(format!("{control}|{control}"))
        );
    }

    #[test]
    fn computed_fonts_serialize_and_element_from_point_hits_as_chrome_does() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0; font: 13px/1.4 "Lucida Grande", Lucida Sans Unicode, sans-serif } #head { height: 20px; font-size: 10px; letter-spacing: .06em } button { font: inherit } .same { font-family: inherit }</style><div id="head">A</div><button id="press">B</button><span class="same" id="note">C</span><p id="status">idle</p><script>
                const style = (id) => getComputedStyle(document.getElementById(id));
                document.getElementById("status").textContent = [
                    style("head").fontFamily, style("head").letterSpacing, style("press").fontFamily,
                    style("note").fontFamily, style("note").lineHeight,
                    document.elementFromPoint(2, 2).id, document.elementFromPoint(-1, 2),
                    document.elementFromPoint(390, 290).tagName,
                ].join("|");
            </script>"#,
        ));
        browser.set_viewport(
            Size {
                width: 400.0,
                height: 300.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("font page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        let family = r#""Lucida Grande", "Lucida Sans Unicode", sans-serif"#;
        assert_eq!(
            document.element_text_content(status),
            Some(format!(
                "{family}|0.6px|{family}|{family}|18.2px|head||HTML"
            ))
        );
    }

    #[test]
    fn visibility_hit_lists_and_scrolling_into_view_follow_the_layout() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0; font: 16px/20px sans-serif } div { margin: 0 }</style><div id="outer" style="height: 50px; overflow: auto"><div id="spacer" style="height: 200px"></div><div id="target" style="height: 20px">t</div></div><div id="hidden" style="display: none">h</div><div id="faded" style="opacity: 0"><span id="inner">x</span></div><div id="invisible" style="visibility: hidden">i</div><div style="height: 1000px"></div><div id="far">far</div><p id="status">idle</p><script>
                const $ = (id) => document.getElementById(id);
                const hits = document.elementsFromPoint(2, 2).map((element) => element.id || element.tagName).join(" ");
                const visible = [
                    $("hidden").checkVisibility(), $("inner").checkVisibility(),
                    $("inner").checkVisibility({ checkOpacity: true }), $("invisible").checkVisibility(),
                    $("invisible").checkVisibility({ visibilityProperty: true }),
                ].join(" ");
                $("target").scrollIntoView();
                const first = [$("outer").scrollTop, scrollY].join(" ");
                $("far").scrollIntoView({ block: "end" });
                $("status").textContent = [hits, visible, first, Math.round($("far").getBoundingClientRect().bottom)].join("|");
            </script>"#,
        ));
        browser.set_viewport(
            Size {
                width: 400.0,
                height: 300.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("spacer outer BODY HTML|false true false true false|170 30|300")
        );
    }

    #[test]
    fn styles_script_adds_rewrites_and_removes_apply_as_they_change() {
        let mut resources = bundle(
            r##"<div id="box" style="height: 10px"></div><p id="status">idle</p><script>
                const box = document.getElementById("box");
                const read = () => getComputedStyle(box).color + "/" + getComputedStyle(box).marginLeft;
                const log = [read()];
                const style = document.createElement("style");
                style.textContent = "#box { color: rgb(1, 2, 3) }";
                document.head.appendChild(style);
                log.push(read());
                const link = document.createElement("link");
                link.rel = "stylesheet";
                link.href = "/late.css";
                document.head.appendChild(link);
                log.push(read());
                style.textContent = "#box { color: rgb(4, 5, 6) }";
                log.push(read());
                link.remove();
                log.push(read());
                document.getElementById("status").textContent = log.join(",");
                setTimeout(() => {
                    const wide = document.createElement("style");
                    wide.textContent = "#box { width: 37px }";
                    document.head.append(wide);
                }, 5);
            </script>"##,
        );
        resources
            .insert(
                "/late.css",
                "text/css",
                b"#box { margin-left: 3px }".to_vec(),
            )
            .expect("stylesheet should be accepted");
        let mut browser = Browser::new(resources);
        let viewport = Size {
            width: 400.0,
            height: 300.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().expect("document should exist");
        let (status, target) = {
            let document = document.borrow();
            let status = document.find_element_by_id("status").expect("status");
            (
                document.element_text_content(status),
                document.find_element_by_id("box").expect("box"),
            )
        };
        assert_eq!(
            status.as_deref(),
            Some(
                "rgb(0, 0, 0)/0px,rgb(1, 2, 3)/0px,rgb(1, 2, 3)/3px,rgb(4, 5, 6)/3px,rgb(4, 5, 6)/0px"
            )
        );
        let hit = |browser: &Browser, x| browser.layout(viewport).expect("layout").hit_test(x, 5.0);
        assert_eq!(hit(&browser, 300.0), Some(target));
        browser.advance_time(10).expect("timer should run");
        assert_eq!(hit(&browser, 30.0), Some(target));
        assert_ne!(hit(&browser, 300.0), Some(target));
    }

    #[test]
    fn cascade_honours_importance_source_order_colors_and_level_four_selectors() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                body { margin: 0 }
                #a { color: rgb(10 20 30 / 50%); border: 2px solid currentColor; background-color: color-mix(in srgb, red, blue) }
                #a { margin-top: 3px; margin: 7px; }
                #a { margin-left: 9px }
                #a { padding-top: 1px !important } div#a { padding-top: 5px }
                .box:is(.x, .y) { width: 10px } .box:where(#a) { width: 99px }
                li:nth-child(2n of .odd) { color: hsl(120 100% 25%) }
                ul:has(> li.odd) { color: rebeccapurple }
            </style>
            <div id="a" class="box x" data-x="one two" lang="en-GB" data-y="abc">box</div>
            <ul id="list"><li class="odd">1</li><li>2</li><li class="odd" id="third">3</li><li></li></ul>
            <input id="field" placeholder="type"><a id="link" href="https://ceri.example/doc.pdf">doc</a>
            <p id="status">idle</p>
            <script>
                const a = document.getElementById("a");
                const style = getComputedStyle(a);
                const checks = [
                    style.color, style.borderTopColor, style.backgroundColor, style.marginTop, style.marginLeft,
                    style.paddingTop, style.width,
                    getComputedStyle(document.getElementById("third")).color,
                    getComputedStyle(document.getElementById("list")).color,
                ];
                const selectors = [
                    ["#a", "[data-x~=two]"], ["#a", "[lang|=en]"], ["#a", "[data-y=ABC i]"], ["#a", "[data-y=ABC]"],
                    ["#link", "[href^=https][href$='.pdf'][href*=ceri]"], ["#link", "a:any-link"], ["#link", "a:visited"],
                    ["#field", "input:placeholder-shown:read-write:optional"], ["#list", "ul:has(> li:empty)"],
                    ["#third", "li:last-of-type"], ["#third", "li:nth-last-child(2)"], ["#third", "li:nth-of-type(3)"],
                    ["#list", ":not(:has(+ p))"], ["#a", "div:is(.nope, .x):not(.y)"],
                ];
                for (const [id, selector] of selectors) checks.push(document.querySelector(id).matches(selector));
                document.getElementById("status").textContent = checks.join("|");
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("cascade page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document
            .find_element_by_id("status")
            .unwrap_or_else(|| panic!("{:?}", browser.last_navigation_failure()));
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some(
                "rgba(10, 20, 30, 0.5)|rgba(10, 20, 30, 0.5)|rgb(128, 0, 128)|7px|9px|1px|10px|rgb(0, 128, 0)|rgb(102, 51, 153)|true|true|true|false|true|true|false|true|true|false|true|true|true|true"
            )
        );
    }

    #[test]
    fn block_layout_sizes_boxes_centers_auto_margins_and_collapses_margins() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                body { margin: 0 }
                #c { width: 300px }
                .bb { box-sizing: border-box; width: 100px; padding: 10px; border: 5px solid black }
                .center { width: 100px; margin: 0 auto }
                .max { max-width: 120px; margin-left: auto; margin-right: auto }
                .min { width: 10px; min-width: 50px }
                .a { margin-bottom: 20px; height: 10px }
                .b { margin-top: 30px; height: 10px }
                .neg { margin-top: -5px; height: 10px }
                #fixed { height: 200px }
                .pct { height: 50% }
            </style>
            <div id="c"><div id="bb" class="bb">x</div><div id="center" class="center"></div><div id="max" class="max"></div><div id="min" class="min"></div><div id="a" class="a"></div><div id="b" class="b"></div><div id="neg" class="neg"></div></div>
            <div id="fixed"><div id="pct" class="pct"></div></div><div id="loose"><div id="pct2" class="pct"></div></div>
            <p id="status">idle</p>
            <script>
                const box = (id) => document.getElementById(id).getBoundingClientRect();
                document.getElementById("status").textContent = [
                    box("bb").width, box("bb").height, box("center").x, box("max").width, box("max").x,
                    box("min").width, box("a").y, box("b").y, box("neg").y, box("pct").height, box("pct2").height,
                ].join(",");
            </script>"##,
        ));
        browser.set_viewport(
            Size {
                width: 400.0,
                height: 600.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("box model page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("100,50,100,120,90,50,50,90,95,100,0")
        );
    }

    #[test]
    fn a_selected_option_matches_checked() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                i { display: inline }
                label:has([value=auto]:not(:checked)) .auto { display: none }
                label:has([value=dark]:not(:checked)) .dark { display: none }
            </style>
            <label id="theme"><i class="dark">d</i><i class="auto">a</i><select id="pick"><option value="dark">Dark</option><option value="auto" selected>Auto</option></select></label>
            <select id="first"><option id="lead">one</option><option>two</option></select>
            <p id="status">idle</p>
            <script>
                const q = (s) => document.querySelector(s);
                const shown = () => [".dark", ".auto"].map((s) => getComputedStyle(q(s)).display).join(" ");
                const before = [q("[value=auto]").matches(":checked"), q("[value=dark]").matches(":checked"), q("#lead").matches(":checked"), shown()];
                q("#pick").value = "dark";
                document.getElementById("status").textContent =
                    [...before, q("[value=dark]").matches(":checked"), q("[value=auto]").matches(":checked"), shown()].join(",");
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("true,false,true,none inline,true,false,inline none")
        );
    }

    #[test]
    fn an_absolutely_positioned_flex_child_sits_where_a_sole_item_would() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                body { margin: 0 }
                .f { display: flex; position: relative; width: 200px; height: 100px }
                .f > b { position: absolute; width: 20px; height: 20px }
            </style>
            <div class="f" id="c1" style="align-items: center; justify-content: center"><b id="a1"></b></div>
            <div class="f" id="c2" style="justify-content: flex-end"><b id="a2"></b></div>
            <div class="f" id="c3" style="flex-direction: column; align-items: flex-end; justify-content: center"><b id="a3"></b></div>
            <div class="f" id="c4" style="flex-direction: row-reverse"><b id="a4"></b></div>
            <div class="f" id="c5" style="padding: 10px; align-items: center"><b id="a5" style="left: 5px"></b></div>
            <div class="f" id="c6" style="align-items: center"><b id="a6" style="align-self: flex-end; margin: 4px"></b></div>
            <div class="f" id="c7" style="padding: 10px"><span>text</span><b id="a7"></b></div>
            <p id="status">idle</p>
            <script>
                const at = (k) => {
                    const c = document.getElementById("c" + k).getBoundingClientRect();
                    const a = document.getElementById("a" + k).getBoundingClientRect();
                    return (a.x - c.x) + " " + (a.y - c.y);
                };
                document.getElementById("status").textContent = [1, 2, 3, 4, 5, 6, 7].map(at).join(",");
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("90 40,180 0,180 40,180 0,5 50,4 76,10 10")
        );
    }

    #[test]
    fn a_kept_line_break_after_an_inline_element_starts_a_new_line_in_max_content() {
        let mut browser = Browser::new(bundle(
            r##"<style>body { margin: 0; font: 10px monospace } pre { margin: 0; width: max-content }</style>
            <pre id="a">aaaa
bb
cc</pre>
            <pre id="b"><code><span>aaaa</span>
<span>bb</span>
cc</code></pre>
            <pre id="c"><code><span>aaaa</span> x
<span>bb</span> y
</code></pre>
            <pre id="d"><span>aa</span>aa
bb</pre>
            <div id="e" style="white-space: pre-line; width: max-content"><span>aaaa</span>
<span>bb</span></div>
            <p id="status">idle</p>
            <script>
                const unit = document.getElementById("a").getBoundingClientRect().width / 4;
                const r = (id) => id + "=" + document.getElementById(id).getBoundingClientRect().width / unit;
                document.getElementById("status").textContent = ["a", "b", "c", "d", "e"].map(r).join(" ");
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("a=4 b=4 c=6 d=4 e=4")
        );
    }

    #[test]
    fn a_negative_margin_narrows_a_shrink_to_fit_parent() {
        let mut browser = Browser::new(bundle(
            r##"<style>
              body { margin: 0 }
              .k { margin-inline: -8px; width: 100px; height: 10px }
            </style>
            <div id="a" style="display: flex; width: max-content"><div class="k" id="ak"></div></div>
            <div id="b" style="width: max-content"><div class="k"></div></div>
            <div style="display: flex"><div id="c" style="display: flex"><div class="k"></div></div></div>
            <div style="display: flex"><div id="d" style="display: flex; position: relative; gap: 4px"><b style="position: absolute">i</b><div class="k"></div></div></div>
            <div id="e" style="display: inline-flex"><div class="k"></div></div>
            <p id="status">idle</p>
            <script>
                const r = (id) => id + "=" + document.getElementById(id).getBoundingClientRect().width;
                document.getElementById("status").textContent = ["a", "ak", "b", "c", "d", "e"].map(r).join(" ");
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("a=84 ak=100 b=84 c=84 d=84 e=84")
        );
    }

    #[test]
    fn a_flex_item_keeps_a_content_keyword_min_width() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                body { margin: 0 }
                .row { display: flex; width: 300px; height: 10px }
                .row > .wide { width: 300px }
                .row > .kept { overflow: hidden; flex: 0 1 0 }
                i { display: inline-block; width: 60px; height: 10px }
            </style>
            <div class="row"><div class="wide" id="a"></div><div class="kept" id="fit" style="min-width: fit-content"><i></i><wbr><i></i><wbr><i></i></div></div>
            <div class="row"><div class="wide"></div><div class="kept" id="min" style="min-width: min-content"><i></i><wbr><i></i><wbr><i></i></div></div>
            <div class="row"><div class="wide"></div><div class="kept" id="max" style="min-width: max-content"><i></i><wbr><i></i><wbr><i></i></div></div>
            <div class="row" style="width: 100px"><div class="wide"></div><div class="kept" id="room" style="min-width: fit-content"><i></i><wbr><i></i><wbr><i></i></div></div>
            <div class="row"><div class="wide"></div><div class="kept" id="auto"><i></i><wbr><i></i><wbr><i></i></div></div>
            <p id="status">idle</p>
            <script>
                const width = (id) => document.getElementById(id).getBoundingClientRect().width;
                document.getElementById("status").textContent =
                    ["a", "fit", "min", "max", "room", "auto"].map(width).join(",");
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("120,180,60,180,100,0")
        );
    }

    #[test]
    fn flex_layout_grows_shrinks_wraps_aligns_and_wraps_text_in_anonymous_items() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                body { margin: 0 }
                .row { display: flex; width: 300px }
                .row > div { height: 10px }
                #grow > .a { flex: 1 } #grow > .b { flex: 2 }
                #shrink > div { width: 200px } #shrink > .c { flex-shrink: 0 }
                #wrap { flex-wrap: wrap; width: 100px; gap: 5px 10px } #wrap > div { width: 40px }
                #just { justify-content: space-between } #just > div { width: 50px }
                #evenly { justify-content: space-evenly } #evenly > div { width: 60px }
                #auto > .push { margin-left: auto; width: 50px }
                #col { display: flex; flex-direction: column; height: 100px; width: 100px } #col > .g { flex: 1 }
                #rev { flex-direction: row-reverse } #rev > div { width: 50px }
                #order > div { width: 30px } #order > .first { order: -1 }
                #center { align-items: center; height: 50px } #center > div { height: 20px; width: 20px }
                #text { display: flex; width: 300px; gap: 10px }
            </style>
            <div class="row" id="grow"><div class="a" id="g1"></div><div class="b" id="g2"></div></div>
            <div class="row" id="shrink"><div id="s1"></div><div class="c" id="s2"></div></div>
            <div class="row" id="wrap"><div id="w1"></div><div id="w2"></div><div id="w3"></div></div>
            <div class="row" id="just"><div id="j1"></div><div id="j2"></div><div id="j3"></div></div>
            <div class="row" id="evenly"><div id="e1"></div><div id="e2"></div></div>
            <div class="row" id="auto"><div id="a1" class="push"></div></div>
            <div id="col"><div id="c1" style="height: 20px"></div><div class="g" id="c2"></div></div>
            <div class="row" id="rev"><div id="r1"></div><div id="r2"></div></div>
            <div class="row" id="order"><div id="o1"></div><div class="first" id="o2"></div></div>
            <div class="row" id="center"><div id="ce"></div></div>
            <div id="text">hello<span id="after">x</span></div>
            <p id="status">idle</p>
            <script>
                const box = (id) => document.getElementById(id).getBoundingClientRect();
                const x = (id, parent) => box(id).x - box(parent).x;
                const y = (id, parent) => box(id).y - box(parent).y;
                document.getElementById("status").textContent = [
                    box("g1").width, box("g2").width, x("g2", "grow"),
                    box("s1").width, x("s2", "shrink"),
                    x("w3", "wrap"), y("w3", "wrap"), box("wrap").height,
                    x("j2", "just"), x("j3", "just"),
                    x("e1", "evenly"), x("e2", "evenly"),
                    x("a1", "auto"),
                    y("c2", "col"), box("c2").height, box("c1").width,
                    x("r1", "rev"), x("r2", "rev"),
                    x("o2", "order"), x("o1", "order"),
                    y("ce", "center"),
                    x("after", "text") > 10, box("text").height,
                ].join(",");
            </script>"##,
        ));
        browser.set_viewport(
            Size {
                width: 400.0,
                height: 600.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("flex page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some(
                "100,200,100,100,100,0,15,25,125,250,60,180,250,20,80,100,250,200,0,30,15,true,20"
            )
        );
    }

    #[test]
    fn grid_layout_places_items_by_line_span_and_area_and_sizes_tracks() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                body { margin: 0 }
                .g { display: grid }
                .g > div { height: 10px }
                #fr { grid-template-columns: 100px 1fr 2fr; width: 420px; column-gap: 10px }
                #place { grid-template-columns: repeat(3, 50px); grid-auto-rows: 20px; width: 150px }
                #p1 { grid-column: 2 / span 2; grid-row: 2 } #p3 { grid-column: -2 }
                #areas { grid-template-areas: "head head" "side main"; grid-template-columns: 80px 1fr; width: 200px }
                #areas > #head { grid-area: head; height: 30px } #areas > #side { grid-area: side; height: 40px }
                #areas > #main { grid-area: main; height: auto }
                #fill { grid-template-columns: repeat(auto-fill, minmax(60px, 1fr)); width: 215px; gap: 10px }
                #fit { grid-template-columns: repeat(auto-fit, 50px); width: 300px; justify-content: center }
                #flow { grid-template-columns: 50px; grid-template-rows: 10px 10px; grid-auto-flow: column; grid-auto-columns: 30px; width: 200px }
                #text { grid-template-columns: 100px 100px; width: 200px }
                #align { grid-template-columns: 100px; grid-template-rows: 50px; justify-items: center; align-items: end }
                #align > div { width: 20px }
                #content { grid-template-columns: auto 1fr; width: 300px }
            </style>
            <div class="g" id="fr"><div id="f1"></div><div id="f2"></div><div id="f3"></div></div>
            <div class="g" id="place"><div id="p1"></div><div id="p2"></div><div id="p3"></div></div>
            <div class="g" id="areas"><div id="main"></div><div id="side"></div><div id="head"></div></div>
            <div class="g" id="fill"><div id="l1"></div><div id="l2"></div><div id="l3"></div><div id="l4"></div></div>
            <div class="g" id="fit"><div id="t1"></div><div id="t2"></div></div>
            <div class="g" id="flow"><div id="i1"></div><div id="i2"></div><div id="i3"></div></div>
            <div class="g" id="text">hello<span id="tg">x</span></div>
            <div class="g" id="align"><div id="al"></div></div>
            <div class="g" id="content"><div><div style="width: 50px"></div></div><div id="c2"></div></div>
            <p id="status">idle</p>
            <script>
                const box = (id) => document.getElementById(id).getBoundingClientRect();
                const x = (id, parent) => box(id).x - box(parent).x;
                const y = (id, parent) => box(id).y - box(parent).y;
                document.getElementById("status").textContent = [
                    x("f3", "fr"), box("f2").width,
                    x("p1", "place"), y("p1", "place"), box("p1").width,
                    x("p2", "place"), y("p2", "place"), x("p3", "place"),
                    box("head").width, y("main", "areas"), x("main", "areas"),
                    box("main").height, box("main").width,
                    box("l1").width, x("l3", "fill"), x("l4", "fill"), y("l4", "fill"),
                    x("t1", "fit"),
                    x("i3", "flow"), box("i3").width,
                    x("tg", "text"),
                    x("al", "align"), y("al", "align"),
                    x("c2", "content"),
                ].join(",");
            </script>"##,
        ));
        browser.set_viewport(
            Size {
                width: 400.0,
                height: 600.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("grid page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("220,100,50,20,100,0,0,100,200,30,80,40,120,65,150,0,20,100,50,30,100,40,40,50")
        );
    }

    #[test]
    fn selection_keeps_its_anchor_through_set_base_and_extent_and_extend() {
        let mut browser = Browser::new(bundle(
            r#"<p id="a">hello</p><p id="b">world</p><p id="status">idle</p><script>
                const selection = window.getSelection();
                const a = document.getElementById("a").firstChild;
                const b = document.getElementById("b").firstChild;
                selection.setBaseAndExtent(b, 3, a, 1);
                let report = selection.direction + "|" + (selection.anchorNode === b) + "|" + selection.anchorOffset + "|" + (selection.focusNode === a) + "|" + selection.focusOffset + "|" + selection.toString();
                selection.extend(b, 5);
                report = report + "|" + selection.direction + "|" + selection.anchorOffset + "|" + selection.toString();
                selection.collapse(a, 2);
                report = report + "|" + selection.direction;
                document.getElementById("status").textContent = report;
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("selection page should load");
        let document = browser.document().expect("selection document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .unwrap_or_else(|| panic!("{:?}", browser.last_navigation_failure()));
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("backward|true|3|true|1|ello\n\nwor|forward|3|ld|none")
        );
    }

    #[test]
    fn clipboard_without_a_host_provider_rejects_without_a_listener() {
        let mut browser = Browser::new(bundle(
            r#"<p id="status">idle</p><script>
                navigator.clipboard.readText().catch(error => {
                    document.getElementById("status").textContent = error;
                });
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("clipboard page should load");
        let document = browser.document().expect("clipboard document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("clipboard status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("NotAllowedError: clipboard access is unavailable")
        );
    }

    #[test]
    fn clipboard_provider_permission_errors_reach_the_script_promise() {
        let mut browser = Browser::new(bundle(
            r#"<p id="status">idle</p><script>
                navigator.clipboard.readText().catch(error => {
                    document.getElementById("status").textContent = error;
                });
            </script>"#,
        ))
        .with_clipboard_provider(Rc::new(DeniedClipboard));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("clipboard page should load");
        let document = browser.document().expect("clipboard document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("clipboard status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("NotAllowedError: clipboard failed: permission denied")
        );
    }

    #[test]
    fn packaged_post_submission_uses_an_explicit_recovery_page_without_a_provider() {
        let mut browser = Browser::new(bundle(
            r#"<form action="/submit" method="post"><button id="submit" type="submit">send</button></form>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("form page should load");
        assert!(
            browser
                .click_id("submit")
                .expect("submit click should dispatch")
        );
        assert_eq!(
            browser
                .last_navigation_failure()
                .expect("provider boundary failure should be recorded")
                .status,
            503
        );
        let document = browser.document().expect("recovery document should exist");
        let recovery = document
            .borrow()
            .find_element_by_id("recovery")
            .expect("recovery element should exist");
        assert_eq!(
            document
                .borrow()
                .attribute(recovery, "data-status")
                .map(str::to_string)
                .as_deref(),
            Some("503")
        );
    }

    #[test]
    fn location_redirects_are_bounded() {
        let mut browser = Browser::new(bundle(r#"<script>location.href = "/";</script>"#));
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect_err("redirect loop should be rejected"),
            NavigationError::NavigationLoop
        );
    }

    #[test]
    fn extensionless_navigation_uses_the_packaged_app_shell() {
        let mut browser = Browser::new(bundle("<p id='status'>shell</p>"));
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/projects/ceri")
                .expect("SPA route should load"),
            NavigationStatus::Loaded
        );
        assert_eq!(browser.current_url().unwrap().path(), "/projects/ceri");
        let document = browser.document().unwrap();
        assert_eq!(
            document
                .borrow()
                .element_text_content(document.borrow().node_at(&[0, 1]))
                .as_deref(),
            Some("shell")
        );
    }

    #[test]
    fn missing_resources_install_an_app_owned_recovery_document() {
        let mut browser = Browser::new(bundle("<p>home</p>"));
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/missing.js")
                .expect("missing resource should become recovery page"),
            NavigationStatus::ErrorPage { status: 404 }
        );
        let document = browser.document().unwrap();
        let recovery = document
            .borrow()
            .find_element_by_id("recovery")
            .expect("recovery element should exist");
        assert_eq!(
            document
                .borrow()
                .attribute(recovery, "data-status")
                .map(str::to_string),
            Some("404".to_string())
        );
        let failure = browser
            .last_navigation_failure()
            .expect("missing resource should expose a diagnostic");
        assert_eq!(failure.url.path(), "/missing.js");
        assert_eq!(failure.status, 404);
        assert_eq!(failure.detail, "resource not found: /missing.js");
    }

    #[test]
    fn provider_failures_install_recovery_and_expose_a_typed_diagnostic() {
        let provider = Rc::new(FailingProvider);
        let mut browser = Browser::with_resource_provider(ResourceBundle::default(), provider);
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("provider failure should become recovery"),
            NavigationStatus::ErrorPage { status: 503 }
        );
        let failure = browser
            .last_navigation_failure()
            .expect("provider failure should expose a diagnostic");
        assert_eq!(failure.url.path(), "/");
        assert_eq!(failure.status, 503);
        assert_eq!(
            failure.detail,
            "resource provider failed: transport unavailable"
        );
    }

    #[test]
    fn a_web_page_served_with_an_error_status_is_shown_as_the_site_made_it() {
        let provider = Rc::new(StatusProvider {
            status: 404,
            paths: Rc::default(),
        });
        let mut browser = Browser::with_resource_provider(ResourceBundle::default(), provider)
            .with_web_mode(true);
        assert_eq!(
            browser.navigate("https://example.test/missing").unwrap(),
            NavigationStatus::ErrorPage { status: 404 }
        );
        assert_eq!(
            browser
                .evaluate_script(
                    "document.body.textContent + '|' + document.getElementById('recovery')"
                )
                .unwrap(),
            "upstream status|null"
        );
        assert_eq!(browser.last_navigation_failure().unwrap().status, 404);
    }

    #[test]
    fn provider_http_status_reaches_recovery_without_shell_fallback() {
        let paths = Rc::new(RefCell::new(Vec::new()));
        let provider = Rc::new(StatusProvider {
            status: 404,
            paths: paths.clone(),
        });
        let mut browser = Browser::with_resource_provider(ResourceBundle::default(), provider);
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/dashboard")
                .expect("provider status should become recovery"),
            NavigationStatus::ErrorPage { status: 404 }
        );
        assert_eq!(&*paths.borrow(), &["/dashboard".to_string()]);
        let failure = browser
            .last_navigation_failure()
            .expect("provider status should expose a diagnostic");
        assert_eq!(failure.status, 404);
        assert_eq!(
            failure.detail,
            "resource request returned HTTP 404: /dashboard"
        );
    }

    #[test]
    fn provider_relative_redirects_follow_with_one_history_entry() {
        let paths = Rc::new(RefCell::new(Vec::new()));
        let provider = Rc::new(RedirectProvider {
            location: "/login".to_string(),
            paths: paths.clone(),
        });
        let mut browser = Browser::with_resource_provider(ResourceBundle::default(), provider);
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("provider redirect should resolve"),
            NavigationStatus::Loaded
        );
        assert_eq!(browser.current_url().unwrap().path(), "/login");
        assert_eq!(browser.history().len(), 1);
        assert_eq!(&*paths.borrow(), &["/".to_string(), "/login".to_string()]);
        let document = browser
            .document()
            .expect("redirected document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status element should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("login")
        );
    }

    #[test]
    fn provider_cross_origin_redirects_are_rejected() {
        let provider = Rc::new(RedirectProvider {
            location: "https://other.invalid/login".to_string(),
            paths: Rc::new(RefCell::new(Vec::new())),
        });
        let mut browser = Browser::with_resource_provider(ResourceBundle::default(), provider);
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect_err("cross-origin provider redirect should be rejected"),
            NavigationError::WrongOrigin
        );
    }

    #[test]
    fn provider_redirect_loops_stop_at_the_navigation_limit() {
        let paths = Rc::new(RefCell::new(Vec::new()));
        let provider = Rc::new(RedirectProvider {
            location: "/".to_string(),
            paths: paths.clone(),
        });
        let mut browser = Browser::with_resource_provider(ResourceBundle::default(), provider);
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect_err("provider redirect loop should be bounded"),
            NavigationError::NavigationLoop
        );
        assert_eq!(paths.borrow().len(), MAX_NAVIGATION_REDIRECTS + 1);
    }

    #[test]
    fn provider_module_redirect_updates_relative_import_base() {
        let mut browser = Browser::with_resource_provider(
            ResourceBundle::default(),
            Rc::new(ModuleRedirectProvider),
        );
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("redirected module should load"),
            NavigationStatus::Loaded
        );
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status element should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("redirected")
        );
    }

    #[test]
    fn provider_shell_fallback_preserves_the_requested_app_url() {
        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(ShellProvider));
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/dashboard")
                .expect("provider shell should load"),
            NavigationStatus::Loaded
        );
        assert_eq!(browser.current_url().unwrap().path(), "/dashboard");
    }

    #[test]
    fn scripts_stylesheets_and_images_load_from_the_base_element_s_address() {
        let mut resources = bundle(
            r#"<base href="/lib/index.html"><link rel="stylesheet" href="look.css">
            <p id="status">idle</p><img id="pic" src="dot.svg"><script src="run.js"></script>
            <script type="module" src="mod.js"></script>"#,
        );
        for (path, kind, body) in [
            ("/lib/look.css", "text/css", "p { width: 123px }"),
            (
                "/lib/dot.svg",
                "image/svg+xml",
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="7" height="5"></svg>"#,
            ),
            (
                "/lib/run.js",
                "text/javascript",
                "document.getElementById('status').textContent = document.baseURI;",
            ),
            (
                "/lib/mod.js",
                "text/javascript",
                "document.getElementById('status').textContent += ' module';",
            ),
        ] {
            resources
                .insert(path, kind, body.as_bytes().to_vec())
                .expect("resource should be accepted");
        }
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("the page should load");
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("https://app.ceri.invalid/lib/index.html module"),
            "{}",
            browser.console_logs().join("\n")
        );
        let pic = document
            .borrow()
            .find_element_by_id("pic")
            .expect("pic should exist");
        let layout = browser
            .layout(Size {
                width: 400.0,
                height: 300.0,
            })
            .expect("layout");
        let width = |node| find_node_box(&layout.root, node).map(|found| found.rect.width);
        assert_eq!([width(status), width(pic)], [Some(123.0), Some(7.0)]);
    }

    #[test]
    fn failing_scripts_are_reported_and_the_page_goes_on() {
        let mut browser = Browser::new(bundle(
            r#"<p id="status">idle</p><script>missing?</script>
            <script>throw new RangeError("late");</script>
            <script src="/gone.js"></script>
            <script>document.getElementById("status").textContent = "ran";</script>"#,
        ));
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("the page should load"),
            NavigationStatus::Loaded
        );
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("ran")
        );
        let logs = browser.console_logs().join("\n");
        assert!(logs.contains("Uncaught SyntaxError"), "{logs}");
        assert!(logs.contains("Uncaught RangeError: late"), "{logs}");
        assert!(logs.contains("script failed to load"), "{logs}");
    }

    #[test]
    fn browser_dispatches_events_after_navigation() {
        let mut browser = Browser::new(bundle(
            r##"<button id="go">run</button><p id="status">idle</p><script>
                const button = document.getElementById("go");
                const status = document.getElementById("status");
                button.addEventListener("click", () => {
                    status.textContent = "clicked";
                    status.style.color = "#42d3b4";
                });
            </script>"##,
        ));
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load"),
            NavigationStatus::Loaded
        );
        assert!(browser.click_id("go").expect("click should dispatch"));
        let document = browser.document().unwrap();
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status element should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("clicked")
        );
        assert_eq!(
            document.borrow().style_property(status, "color").as_deref(),
            Some("#42d3b4")
        );
    }

    #[test]
    fn browser_dispatches_coordinate_clicks_through_layout_paths() {
        let mut browser = Browser::new(bundle(
            r##"<main><button id="go" style="display: block; width: 120px; height: 40px">run</button><p id="status">idle</p></main><script>
                const button = document.getElementById("go");
                const status = document.getElementById("status");
                button.addEventListener("click", () => { status.textContent = "clicked"; });
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert!(
            browser
                .click_at(
                    Size {
                        width: 320.0,
                        height: 180.0,
                    },
                    10.0,
                    10.0,
                )
                .expect("coordinate click should dispatch")
        );
        let document = browser.document().unwrap();
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status element should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("clicked")
        );
    }

    #[test]
    fn layouts_are_reused_until_the_document_or_its_state_changes() {
        let mut browser = Browser::new(bundle(
            r##"<style>#box { width: 50px; height: 20px } #box:hover { width: 90px }</style>
            <div id="box"></div><p id="text">one</p>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 320.0,
            height: 180.0,
        };
        fn width_of(layout: &crate::layout::LayoutBox, node: NodeId) -> Option<f32> {
            if layout.node == node {
                return Some(layout.rect.width);
            }
            layout
                .children
                .iter()
                .find_map(|child| width_of(child, node))
        }
        let target = browser
            .document()
            .unwrap()
            .borrow()
            .find_element_by_id("box")
            .unwrap();
        let width = |layout: &LayoutDocument| width_of(&layout.root, target).unwrap();
        let first = browser.layout(viewport).expect("layout should build");
        assert!(Rc::ptr_eq(&first, &browser.layout(viewport).unwrap()));
        assert_eq!(width(&first), 50.0);
        browser
            .dispatch_at(viewport, 10.0, 10.0, "pointermove")
            .expect("pointer move should dispatch");
        let hovered = browser.layout(viewport).unwrap();
        assert_eq!(width(&hovered), 90.0);
        let document = browser.document().unwrap();
        let text = document.borrow().find_element_by_id("text").unwrap();
        document
            .borrow_mut()
            .set_attribute(text, "hidden", String::new());
        assert!(!Rc::ptr_eq(&hovered, &browser.layout(viewport).unwrap()));
    }

    #[test]
    fn a_frame_changed_in_two_places_is_one_revision_of_two_boxes() {
        let mut browser = Browser::new(bundle(
            r##"<style>body { margin: 0 }
            div { position: absolute; width: 10px; height: 10px; background: red }</style>
            <div id="near" style="left: 0; top: 0"></div>
            <div id="far" style="left: 200px; top: 150px"></div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 320.0,
            height: 180.0,
        };
        let shown = browser.paint(viewport).unwrap().revision().id;
        let document = browser.document().unwrap();
        for id in ["near", "far"] {
            let node = document.borrow().find_element_by_id(id).unwrap();
            document
                .borrow_mut()
                .set_style_property(node, "background", "blue".to_string());
        }
        let (base, boxes) = browser
            .paint(viewport)
            .unwrap()
            .revision()
            .changed
            .expect("the frame should repaint over the last");
        assert_eq!(base, shown);
        assert_eq!(
            boxes.iter().collect::<Vec<_>>(),
            [[0, 0, 10, 10], [200, 150, 210, 160]]
        );
    }

    #[test]
    fn a_see_through_frame_is_clear_where_the_page_paints_nothing() {
        let mut browser = Browser::new(bundle(
            r##"<style>html, body { margin: 0; background: transparent; }
            div { position: absolute; left: 20px; top: 20px; width: 40px; height: 40px; background: red; }</style>
            <div id="box"></div>"##,
        ));
        browser.set_see_through(true);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 120.0,
            height: 90.0,
        };
        let first = browser.paint(viewport).unwrap();
        assert_eq!(pixel_at(&first, 5, 5), [0, 0, 0, 0]);
        assert_eq!(pixel_at(&first, 30, 30), [255, 0, 0, 255]);
        // the box moves, and what it leaves behind is clear again
        let document = browser.document().unwrap();
        let node = document.borrow().find_element_by_id("box").unwrap();
        document
            .borrow_mut()
            .set_style_property(node, "left", "70px".to_string());
        let second = browser.paint(viewport).unwrap();
        assert!(second.revision().changed.is_some(), "painted over the last");
        assert_eq!(pixel_at(&second, 30, 30), [0, 0, 0, 0]);
        assert_eq!(pixel_at(&second, 80, 30), [255, 0, 0, 255]);
    }

    // a few hundred seeded writes, pointer moves and scrolls, each followed by a frame painted
    // over an earlier one while the last is still held; it must not differ from the same
    // layout painted whole
    #[test]
    fn a_frame_painted_over_an_earlier_one_matches_a_whole_paint_after_any_change() {
        let mut browser = Browser::new(bundle(
            r##"<style>
            body { margin: 0; font-size: 14px }
            #root { position: relative; width: 360px }
            .card { margin: 6px; padding: 6px; border: 1px solid #456; border-radius: 6px;
                box-shadow: 0 3px 8px #0006; background: linear-gradient(#eef, #cdf) }
            .ring { outline: 3px solid #c33; outline-offset: 2px }
            .glow { box-shadow: 0 0 12px 4px #39f, inset 0 0 6px #000 }
            .dark { background: #223; color: #fff; text-shadow: 1px 2px 3px #f00 }
            .abs { position: absolute; left: 200px; top: 20px; width: 40px; height: 40px;
                background: #f80 }
            .tilt { transform: rotate(8deg) }
            .fade { opacity: 0.5 }
            #scroller { height: 60px; overflow: auto }
            span:hover, .card:hover { background: #ffc }
            li { margin-left: 20px }
            </style>
            <div id="root"><div class="card"><span>one</span> two <b>three</b></div><div class="card glow"><input type="checkbox" checked><input type="range" value="30"><input value="text"></div><ul><li>first</li><li class="ring">second</li></ul><div id="scroller"><p>a</p><p>b</p><p>c</p><p>d</p><p>e</p><p>f</p></div><div class="abs"></div><p>tail text that wraps across the width of the root box more than once to make lines</p></div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 400.0,
            height: 320.0,
        };
        let document = browser.document().unwrap();
        let root = document.borrow().find_element_by_id("root").unwrap();
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut pick = |below: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % below
        };
        const PROPERTIES: [(&str, [&str; 4]); 12] = [
            ("left", ["3px", "120px", "auto", "40%"]),
            ("top", ["0", "33px", "auto", "70px"]),
            ("width", ["30px", "55%", "auto", "140px"]),
            ("height", ["18px", "44px", "auto", "9px"]),
            ("margin-left", ["0", "9px", "30px", "-4px"]),
            (
                "background",
                ["#e33", "#3a6", "none", "linear-gradient(90deg, #fff, #339)"],
            ),
            ("color", ["#000", "#c0c", "#fff", "#06c"]),
            (
                "box-shadow",
                [
                    "none",
                    "0 0 9px #000",
                    "4px 4px 0 #f00",
                    "inset 0 2px 5px #00f",
                ],
            ),
            (
                "outline",
                [
                    "none",
                    "2px solid #0a0",
                    "5px solid #00f",
                    "1px dotted #000",
                ],
            ),
            ("opacity", ["1", "0.4", "0.8", "1"]),
            (
                "transform",
                ["none", "translate(7px, 3px)", "rotate(5deg)", "none"],
            ),
            ("border-radius", ["0", "4px", "50%", "12px 2px"]),
        ];
        const CLASSES: [&str; 8] = [
            "card",
            "card glow",
            "ring",
            "dark",
            "abs",
            "tilt",
            "fade",
            "",
        ];
        const TEXTS: [&str; 4] = [
            "a",
            "longer words here to wrap around the line",
            "",
            "x y z",
        ];
        let mut held = browser.paint(viewport).unwrap();
        for step in 0..200 {
            let (elements, texts) = {
                let document = document.borrow();
                let nodes = document.subtree(root);
                let texts = nodes
                    .iter()
                    .copied()
                    .filter(|&node| {
                        matches!(document.kind(node), Some(crate::dom::NodeKind::Text(_)))
                    })
                    .collect::<Vec<_>>();
                let elements = nodes
                    .into_iter()
                    .filter(|&node| document.is_element(node))
                    .collect::<Vec<_>>();
                (elements, texts)
            };
            let element = elements[pick(elements.len())];
            let change = pick(9);
            let mut scrolled = false;
            match change {
                0..=2 => {
                    let (property, values) = PROPERTIES[pick(PROPERTIES.len())];
                    document.borrow_mut().set_style_property(
                        element,
                        property,
                        values[pick(4)].to_string(),
                    );
                }
                3 => {
                    document.borrow_mut().set_attribute(
                        element,
                        "class",
                        CLASSES[pick(8)].to_string(),
                    );
                }
                4 if !texts.is_empty() => {
                    document
                        .borrow_mut()
                        .set_character_data(texts[pick(texts.len())], TEXTS[pick(4)].to_string());
                }
                5 => {
                    let mut document = document.borrow_mut();
                    let added = document.create_element(["div", "span", "p"][pick(3)]);
                    let words = document.create_text(TEXTS[pick(4)]);
                    document
                        .append_child(added, words)
                        .expect("text should append");
                    document
                        .insert_before(element, added, None)
                        .expect("element should insert");
                }
                6 if element != root && elements.len() > 8 => {
                    document.borrow_mut().remove(element);
                }
                7 => {
                    browser
                        .dispatch_at(viewport, pick(380) as f32, pick(300) as f32, "pointermove")
                        .expect("pointer move should dispatch");
                }
                _ => {
                    scrolled = true;
                    browser
                        .scroll_at(
                            viewport,
                            50.0,
                            pick(300) as f32,
                            0.0,
                            pick(60) as f32 - 30.0,
                        )
                        .expect("scroll should dispatch");
                }
            }
            let frame = browser.paint(viewport).unwrap();
            let layout = browser.layout(viewport).unwrap();
            let whole = crate::paint::paint_with_canvases(&layout, &[], 1.0, false);
            // pixels a scroll moves were drawn at another place, where a gradient or a blur
            // can round a step differently, so a scrolled frame may be off by one and the
            // next frame starts from a whole paint
            let furthest = frame
                .rgba_pixels()
                .iter()
                .zip(whole.rgba_pixels())
                .map(|(painted, wanted)| painted.abs_diff(*wanted))
                .max();
            assert!(
                furthest <= Some(u8::from(scrolled)),
                "after change {change} of step {step}: off by {furthest:?}"
            );
            if scrolled {
                *browser.painted.borrow_mut() = None;
            }
            // the frame before stays held through the next paint, as a window holds it
            held = frame;
        }
        drop(held);
    }

    #[test]
    fn a_frame_still_held_is_left_alone_and_the_one_before_it_is_painted_over() {
        let viewport = Size {
            width: 320.0,
            height: 180.0,
        };
        let page = |left: &str| {
            let mut browser = Browser::new(bundle(&format!(
                r##"<style>body {{ margin: 0 }}
                div {{ position: absolute; top: 0; width: 10px; height: 10px; background: red }}
                </style><div id="box" style="left: {left}"></div>"##
            )));
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load");
            browser
        };
        let browser = page("0");
        let document = browser.document().unwrap();
        let node = document.borrow().find_element_by_id("box").unwrap();
        let move_to = |left: &str| {
            document
                .borrow_mut()
                .set_style_property(node, "left", left.to_string());
        };
        let first = browser.paint(viewport).unwrap();
        move_to("40px");
        let second = browser.paint(viewport).unwrap();
        let buffer = first.rgba_pixels().as_ptr();
        drop(first);
        move_to("80px");
        let third = browser.paint(viewport).unwrap();
        assert_eq!(third.rgba_pixels().as_ptr(), buffer);
        assert_eq!(
            third.revision().changed.map(|(base, _)| base),
            Some(second.revision().id)
        );
        for (frame, left) in [(&second, "40px"), (&third, "80px")] {
            let whole = page(left).paint(viewport).unwrap();
            assert!(frame.rgba_pixels() == whole.rgba_pixels(), "at {left}");
        }
    }

    #[test]
    fn setting_an_attribute_or_a_class_to_what_it_is_is_observed_and_restyles_nothing() {
        let mut document = crate::dom::Document::parse_markup(
            r#"<main><button id="go" class="gel" disabled style="left: 4px">go</button></main>"#,
        )
        .expect("document should parse");
        let button = document.find_element_by_id("go").unwrap();
        document.observe_mutations(true);
        let before = (
            document.version(),
            document.selector_version(),
            document.change_stamp(),
        );
        document.set_attribute(button, "disabled", String::new());
        document.set_attribute(button, "class", "gel".to_string());
        document.set_style_property(button, "left", "4px".to_string());
        document.remove_attribute(button, "hidden");
        assert_eq!(document.take_mutations().len(), 3);
        assert_eq!(
            (document.version(), document.selector_version()),
            (before.0, before.1)
        );
        assert!(document.unwritten_since(button, before.2));
        document.set_attribute(button, "class", "gel wide".to_string());
        assert_ne!(
            (document.version(), document.selector_version()),
            (before.0, before.1)
        );
        assert!(!document.unwritten_since(button, before.2));
    }

    #[test]
    fn the_body_is_active_with_nothing_focused_and_image_data_can_be_made_blank() {
        let mut browser = Browser::new(bundle(
            r##"<input id="field"><canvas id="pad" width="4" height="4"></canvas><p id="status"></p>
            <script>
                const log = [document.activeElement === document.body];
                const field = document.getElementById("field");
                field.focus();
                log.push(document.activeElement === field);
                field.blur();
                log.push(document.activeElement === document.body);
                log.push(CSS.supports("touch-action", "none"), CSS.supports("forced-color-adjust", "none"));
                const pen = document.getElementById("pad").getContext("2d");
                const blank = pen.createImageData(3, -2);
                const same = pen.createImageData(blank);
                log.push(blank.width, blank.height, blank.data.length, same.data.length);
                log.push(blank.data.every((byte) => byte === 0));
                const made = new ImageData(2, 3);
                const wrapped = new ImageData(new Uint8ClampedArray(16), 2);
                log.push(made.data.length, wrapped.width + "x" + wrapped.height);
                try {
                    new ImageData(new Uint8ClampedArray(10), 2);
                } catch (error) {
                    log.push(error.name);
                }
                try {
                    pen.createImageData(0, 2);
                } catch (error) {
                    log.push(error.name);
                }
                document.getElementById("status").textContent = log.join(" ");
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().unwrap();
        let document = document.borrow();
        let status = document.find_element_by_id("status").unwrap();
        assert_eq!(
            document.text_content(status),
            "true true true true true 3 2 24 24 true 24 2x2 IndexSizeError IndexSizeError"
        );
    }

    #[test]
    fn a_hidden_page_hears_of_it_and_runs_no_animation_frames_until_shown() {
        let mut browser = Browser::new(bundle(
            r##"<p id="count">0</p><p id="seen"></p><script>
                let count = 0;
                const frame = () => {
                    document.getElementById("count").textContent = ++count;
                    requestAnimationFrame(frame);
                };
                requestAnimationFrame(frame);
                let ticks = 0;
                setInterval(() => ticks++, 10);
                document.addEventListener("visibilitychange", () => {
                    document.getElementById("seen").textContent +=
                        document.visibilityState + ":" + document.hidden + ":" + ticks + " ";
                });
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let text = |browser: &Browser, id: &str| {
            let document = browser.document().unwrap();
            let document = document.borrow();
            document.text_content(document.find_element_by_id(id).unwrap())
        };
        let run = |browser: &mut Browser, milliseconds: u32| {
            for _ in 0..milliseconds {
                browser.advance_time(1).expect("time should advance");
            }
        };
        run(&mut browser, 100);
        assert_eq!(text(&browser, "count"), "6");
        browser.set_visible(false).expect("the page should hide");
        assert_eq!(browser.next_wake(), Some(10));
        run(&mut browser, 500);
        // timers went on while no frame ran
        assert_eq!(text(&browser, "count"), "6");
        browser.set_visible(true).expect("the page should show");
        run(&mut browser, 100);
        assert_eq!(text(&browser, "count"), "13");
        assert_eq!(text(&browser, "seen"), "hidden:true:10 visible:false:60 ");
    }

    #[test]
    fn positioned_boxes_and_level_zero_contexts_stack_in_tree_order_over_content_in_flow() {
        let pixel_and_hit = |body: &str| {
            let mut browser = Browser::new(bundle(&format!(
                "<style>body {{ margin: 0 }} div, span {{ display: block }}</style>{body}"
            )));
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load");
            let viewport = Size {
                width: 120.0,
                height: 120.0,
            };
            let canvas = browser.paint(viewport).unwrap();
            let at = (90 * canvas.width() as usize + 50) * 4;
            let pixel = canvas.rgba_pixels()[at..at + 3].to_vec();
            let hit = browser.layout(viewport).unwrap().hit_test(50.0, 90.0);
            let document = browser.document().unwrap();
            let id =
                hit.and_then(|node| document.borrow().attribute(node, "id").map(str::to_string));
            (pixel, id)
        };
        let blue = (vec![0, 0, 255], Some("over".to_string()));
        let over = "<span id='over' style='position:absolute;inset:auto 0 0;height:40px;background:blue'></span>";
        // a filtered box, alone or inside a positioned one, lies under a later positioned box
        for under in [
            "<div style='position:absolute;inset:0;background:red;filter:brightness(0.5)'></div>",
            "<div style='position:absolute;inset:0;overflow:hidden'><div style='position:absolute;inset:0;background:red;filter:brightness(0.5)'></div></div>",
            "<div style='width:100px;height:100px;background:red;transform:translateX(1px)'></div>",
        ] {
            let page = format!(
                "<div style='position:relative;width:100px;height:100px'>{under}{over}</div>"
            );
            assert_eq!(pixel_and_hit(&page), blue, "{under}");
        }
        // a positioned box lies over content in flow that comes after it
        let page = format!(
            "<div style='position:relative;width:100px;height:100px'>{over}<div style='height:100px;background:red'></div></div>"
        );
        assert_eq!(pixel_and_hit(&page), blue);
        // and under a positioned one that comes after it, whatever lays the two out
        let under = "<span style='position:absolute;inset:0;background:red'></span>";
        let later = "<div id='over' style='position:relative;height:100px;background:blue'></div>";
        for (display, body) in [
            ("block", format!("{under}{later}")),
            ("flex; flex-direction:column", format!("{under}{later}")),
            ("grid", format!("{under}{later}")),
            ("block", format!("<b>{under}</b>{later}")),
            (
                "block",
                format!("<div style='float:left;position:relative'>{under}</div>{later}"),
            ),
            (
                "block",
                format!("<div style='position:relative'></div>{under}<div>{later}</div>"),
            ),
            ("block", format!("<i></i>{later}")),
        ] {
            let page = format!(
                "<style>i::before {{ content: ''; position: absolute; inset: 0; background: red }}</style>
                 <div style='position:relative;width:100px;height:100px;display:{display}'>{body}</div>"
            );
            assert_eq!(pixel_and_hit(&page), blue, "{body}");
        }
    }

    #[test]
    fn an_inline_svg_clips_to_its_viewport_unless_its_overflow_is_visible() {
        let painted = |overflow: &str| {
            let mut browser = Browser::new(bundle(&format!(
                r##"<style>body {{ margin: 0 }} svg {{ display: block; margin: 20px; width: 20px; height: 20px; {overflow} }}</style>
                <svg viewBox="0 0 20 20"><rect x="-10" y="0" width="40" height="20" fill="#f00" /></svg>"##
            )));
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load");
            let computed = browser
                .evaluate_script("getComputedStyle(document.querySelector('svg')).overflow")
                .expect("style should read");
            let canvas = browser
                .paint(Size {
                    width: 80.0,
                    height: 60.0,
                })
                .unwrap();
            let red = |x: usize| {
                let at = (30 * canvas.width() as usize + x) * 4;
                canvas.rgba_pixels()[at + 1] < 64
            };
            (computed, red(15), red(30), red(45))
        };
        assert_eq!(painted(""), ("hidden".to_string(), false, true, false));
        assert_eq!(
            painted("overflow: visible"),
            ("visible".to_string(), true, true, true)
        );
    }

    #[test]
    fn a_visible_svg_spills_its_stroke_and_keeps_it_under_its_own_opacity() {
        let mut browser = Browser::new(bundle(
            r##"<style>body { margin: 0 } svg { position: absolute; width: 20px; height: 20px; overflow: visible }</style>
            <svg style="left: 40px; top: 20px" viewBox="0 0 20 20"><circle cx="-10" cy="10" r="3" fill="none" stroke="#f00" stroke-width="6" /></svg>
            <svg style="left: 40px; top: 60px; opacity: 0.5" viewBox="0 0 20 20"><rect x="-20" width="20" height="20" fill="#f00" /></svg>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let canvas = browser
            .paint(Size {
                width: 80.0,
                height: 90.0,
            })
            .unwrap();
        let green =
            |x: usize, y: usize| canvas.rgba_pixels()[(y * canvas.width() as usize + x) * 4 + 1];
        // the stroke's outer edge, three pixels past the circle's left side
        assert_eq!(green(25, 30), 0);
        assert!((120..=135).contains(&green(25, 70)));
    }

    #[test]
    fn a_flex_item_svg_of_full_height_takes_its_width_from_the_ratio() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } span { display: inline-flex; align-items: center; height: 46px }
            svg { display: block; height: 100%; width: auto }</style>
            <span><svg viewBox="0 0 583 245"><rect width="583" height="245" /></svg></span>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    "document.querySelector('svg').getBoundingClientRect().width.toFixed(1)"
                )
                .expect("width should read"),
            "109.5"
        );
    }

    #[test]
    fn srcset_and_picture_sources_choose_by_density_media_and_type() {
        let mut resources = bundle(
            r#"<style>img { display: block }</style>
            <img id="x" src="a100.png" srcset="a200.png 2x">
            <img id="w" srcset="a100.png 100w, a200.png 200w, a400.png 400w" sizes="(max-width: 10px) 400px, 150px">
            <picture><source media="(max-width: 10px)" srcset="a400.png"><source type="image/jxl" srcset="a400.png"><source id="s" srcset="a200.png"><img id="p" src="a100.png"></picture>
            <picture><img id="q" src="a100.png"><source srcset="a400.png"></picture>
            <img id="o" src="a100.png" srcset="a400.png 4x, a200.png 1.5x">"#,
        );
        for width in [100, 200, 400] {
            let pixels = vec![0; width * width / 2 * 4];
            resources
                .insert(
                    &format!("/a{width}.png"),
                    "image/png",
                    crate::png::encode_png(width as u32, width as u32 / 2, 4, &pixels),
                )
                .expect("image should be accepted");
        }
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let chosen = |browser: &mut Browser| {
            browser.advance_time(50).expect("loads should settle");
            browser
                .paint(Size {
                    width: 400.0,
                    height: 400.0,
                })
                .expect("page should paint");
            browser
                .evaluate_script(
                    "[...document.images].map(i => `${i.id}=${i.currentSrc.split('/').pop()}:${i.naturalWidth}:${i.getBoundingClientRect().width}`).join(' ')",
                )
                .expect("images should read")
        };
        assert_eq!(
            chosen(&mut browser),
            "x=a100.png:100:100 w=a200.png:150:150 p=a200.png:200:200 q=a100.png:100:100 o=a100.png:100:100"
        );
        browser.set_zoom(2.0);
        assert_eq!(
            chosen(&mut browser),
            "x=a200.png:100:100 w=a400.png:150:150 p=a200.png:200:200 q=a100.png:100:100 o=a400.png:100:100"
        );
        browser
            .evaluate_script("document.getElementById('s').srcset = 'a400.png 2x'")
            .expect("srcset should set");
        assert!(chosen(&mut browser).contains("p=a400.png:200:200"));
    }

    #[test]
    fn html_presentation_attributes_style_their_elements_below_author_rules() {
        let mut browser = Browser::new(bundle(
            r##"<style>body { width: 600px } .w { width: 40px }</style>
            <img id="i" width="50" height="30"><img id="c" class="w" width="50" height="30">
            <table id="t" width="85%" bgcolor="#f6f6ef" cellpadding="0" cellspacing="0"><tr><td id="d" bgcolor="#ff6600">x</td><td id="e" bgcolor="chucknorris" valign="bottom">y</td></tr></table>
            <table id="b" width="300" border="1"><tr><td id="g">z</td></tr></table>
            <font id="f" color="red" size="+2">f</font><ol id="o" type="A"><li>a</li></ol>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let read = r#"
            const cs = (id) => getComputedStyle(document.getElementById(id));
            const w = (id) => document.getElementById(id).getBoundingClientRect().width;
            const a = [w('i'), document.getElementById('i').getBoundingClientRect().height, w('c'), w('t'), cs('t').backgroundColor, cs('t').borderSpacing, cs('d').backgroundColor, cs('d').paddingLeft, cs('e').backgroundColor, cs('e').verticalAlign, w('b'), cs('g').borderLeftWidth + ' ' + cs('g').borderLeftStyle, cs('b').borderTopStyle, cs('f').fontSize, cs('f').color, cs('o').listStyleType];
            document.getElementById('d').setAttribute('bgcolor', 'blue');
            a.push(cs('d').backgroundColor);
            a.join('|')"#;
        assert_eq!(
            browser.evaluate_script(read).expect("styles should read"),
            "50|30|40|510|rgb(246, 246, 239)|0px|rgb(255, 102, 0)|0px|rgb(192, 0, 0)|bottom|300|1px inset|outset|24px|rgb(255, 0, 0)|upper-alpha|rgb(0, 0, 255)"
        );
    }

    #[test]
    fn legacy_centering_moves_block_children_and_stops_at_tables() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { width: 600px }</style>
            <center id="c"><table id="t2" width="300"><tr><td id="d1">w</td></tr></table><div id="b1" style="width: 100px">b</div><div style="width: 200px"><div id="b3" style="width: 100px">n</div></div><div id="b4" style="width: 100px; margin-left: 10px">m</div></center>
            <table width="400"><tr><td id="d2" align="right"><div id="b5" style="width: 50px">n</div>text</td></tr></table>
            <div align="center"><div id="b6" style="width: 100px">x</div></div>
            <div style="text-align: center"><div id="b7" style="width: 100px">plain</div></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    "['c', 't2', 'd1', 'b1', 'b3', 'b4', 'd2', 'b5', 'b6', 'b7'].map(id => { const e = document.getElementById(id); return id + '=' + e.getBoundingClientRect().left + ':' + getComputedStyle(e).textAlign; }).join(' ')"
                )
                .expect("layout should read"),
            "c=0:-webkit-center t2=150:start d1=152:start b1=250:-webkit-center b3=250:-webkit-center b4=255:-webkit-center d2=2:-webkit-right b5=347:-webkit-right b6=250:-webkit-center b7=0:center"
        );
    }

    #[test]
    fn computed_style_of_a_pseudo_element_comes_from_its_own_rules() {
        let mut browser = Browser::new(bundle(
            r##"<style>
            body { margin: 0; font: 16px/20px sans-serif; color: rgb(1, 2, 3) }
            #a::before { content: "x"; color: red; width: 7px; display: inline-block; --v: 3px }
            #a::after { content: "y"; margin-left: 2em }
            #b { color: blue }
            li::marker { color: green }
            .n { display: none }
            </style>
            <div id="a">a</div><div id="b">b</div><ul><li id="l">l</li></ul>
            <div class="n" id="n1" style="width: 50%"></div><div class="n" id="n2" style="width: 3em; height: 10px"></div><div class="n" id="n3"></div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const a = document.getElementById('a'), b = document.getElementById('b');
                    const g = (e, p, prop) => { const s = getComputedStyle(e, p); return s.getPropertyValue(prop) + '/' + s[prop.replace(/-(.)/g, (_, c) => c.toUpperCase())]; };
                    const w = (id) => { const s = getComputedStyle(document.getElementById(id)); return s.width + ',' + s.height; };
                    [g(a, '::before', 'content'), g(a, ':before', 'color'), g(a, '::before', 'width'), g(a, '::before', 'display'),
                     g(a, '::after', 'content'), g(a, 'after', 'margin-left'), g(a, '::AFTER', 'display'),
                     g(b, '::before', 'content'), g(b, '::before', 'color'), g(a, null, 'color'), g(a, '', 'color'), g(a, '::foo', 'color'),
                     g(document.getElementById('l'), '::marker', 'color'), w('n1'), w('n2'), w('n3')].join(' | ')"#
                )
                .expect("computed styles should read"),
            "\"x\"/\"x\" | rgb(255, 0, 0)/rgb(255, 0, 0) | 7px/7px | inline-block/inline-block \
             | \"y\"/\"y\" | 32px/32px | inline/inline | none/none | rgb(0, 0, 255)/rgb(0, 0, 255) \
             | rgb(1, 2, 3)/rgb(1, 2, 3) | rgb(1, 2, 3)/rgb(1, 2, 3) | / | rgb(0, 128, 0)/rgb(0, 128, 0) \
             | 50%,auto | 48px,10px | auto,auto"
        );
    }

    #[test]
    fn a_pseudo_element_resolves_custom_properties_it_declares_itself() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                body { margin: 0 }
                div { display: flex }
                div::before { content: ""; display: inline-block; height: 10px; width: var(--w) }
                #own::before { --w: 10px }
                #chain::before { --x: 5px; --w: calc(var(--x) * 2) }
                #outer { --w: 10px }
                #reset::before { --w: initial }
            </style>
            <div id="own"><span>a</span></div>
            <div id="chain"><span>b</span></div>
            <div id="outer"><span>c</span></div>
            <section style="--w: 10px"><div id="reset"><span>d</span></div></section>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    "['own', 'chain', 'outer', 'reset'].map((id) => document.querySelector('#' + id + ' span').getBoundingClientRect().x).join(' ')"
                )
                .expect("offsets should read"),
            "10 10 10 0"
        );
    }

    #[test]
    fn location_part_setters_navigate_to_the_changed_url() {
        let mut resources = bundle("<p>one</p>");
        resources
            .insert(
                "/two.html",
                "text/html; charset=utf-8",
                b"<p>two</p>".to_vec(),
            )
            .expect("page should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let mut step = |script: &str| {
            browser
                .page
                .as_mut()
                .expect("page")
                .runtime
                .execute(script)
                .expect("script should run");
            browser
                .process_pending_navigation()
                .expect("navigation should not fail");
            browser
                .current_url
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default()
        };
        assert_eq!(
            [
                step("location.pathname = 'two.html'"),
                step("location.search = 'q=1'"),
                step("location.search = '?q=%20&r'"),
                step("location.protocol = 'ftp'"),
            ],
            [
                "https://app.ceri.invalid/two.html",
                "https://app.ceri.invalid/two.html?q=1",
                "https://app.ceri.invalid/two.html?q=%20&r",
                "https://app.ceri.invalid/two.html?q=%20&r",
            ]
        );
    }

    #[test]
    fn empty_inline_boxes_and_blank_lines_hold_their_line_heights() {
        let resources = bundle(
            r#"<div style="font: 16px sans-serif; line-height: 20px">
            <div id="empty">a<span style="line-height: 100px"></span>b</div>
            <div id="space">a<span style="line-height: 100px"> </span>b</div>
            <div id="alone"><span style="line-height: 100px"></span></div>
            <div id="closing">a<span style="line-height: 50px"><br></span>b</div>
            <pre id="pre" style="margin: 0; line-height: 30px"><code style="line-height: 10px">a

b</code></pre>
            </div>
            <pre id="out"></pre>
            <script>
            document.getElementById('out').textContent = ['empty', 'space', 'alone', 'closing', 'pre'].map((id) => document.getElementById(id).getBoundingClientRect().height).join(' ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "100 100 0 70 90"
        );
    }

    #[test]
    fn an_outside_text_marker_ends_at_the_content_edge() {
        for (list, label) in [
            ("<ol><li>a</li></ol>", "1. "),
            ("<ul style=\"list-style-type: '-'\"><li>a</li></ul>", "-"),
        ] {
            let resources = bundle(&format!(
                "<style>body {{ margin: 0 }} ol, ul {{ margin: 0; padding-left: 100px }}</style>{list}"
            ));
            let mut browser = Browser::new(resources);
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load");
            let layout = browser
                .layout(Size {
                    width: 400.0,
                    height: 300.0,
                })
                .expect("layout should build");
            let marker = find_marker(&layout.root).expect("the list item has a marker");
            assert_eq!(
                (
                    marker.text[0].text.as_str(),
                    (marker.rect.x + marker.rect.width).round()
                ),
                (label, 100.0)
            );
        }
    }

    #[test]
    fn out_of_flow_boxes_in_an_inline_element_inherit_from_it_and_use_its_box_when_positioned() {
        let resources = bundle(
            r#"<style>
            body { margin: 0; font-size: 16px }
            .big { font-size: 30px }
            .big::after { content: "zz"; position: absolute; left: 100px; top: 0 }
            .anchor, a { position: relative }
            .anchor > i { position: absolute; top: 100%; left: 0; width: 50px; height: 10px }
            a::after { content: ""; position: absolute; left: 0; right: 0; bottom: -2px; height: 2px }
            </style>
            <div style="position: relative; height: 60px"><span class="big" id="big">span <b id="inner" style="position: absolute; left: 200px; top: 0">abs</b></span><b id="alone" style="position: absolute; left: 300px; top: 0; font-size: 30px">abs</b></div>
            <p style="margin: 0">text <span class="anchor" id="anchor">anchor<i id="held"></i></span> <a id="link" href="/x">link</a></p>
            <pre id="out"></pre>
            <script>
            const rect = (id) => document.getElementById(id).getBoundingClientRect();
            const pseudo = (id) => getComputedStyle(document.getElementById(id), '::after');
            document.getElementById('out').textContent = [
              rect('held').left - rect('anchor').left,
              rect('held').top - rect('anchor').bottom,
              rect('inner').width === rect('alone').width && rect('inner').height === rect('alone').height,
              parseFloat(pseudo('link').width) === rect('link').width,
              pseudo('link').height,
              pseudo('big').width !== 'auto' && pseudo('big').fontSize,
            ].join(' ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "0 0 true true 2px 30px"
        );
    }

    #[test]
    fn a_relatively_positioned_inline_element_moves_with_what_it_holds_and_leaves_the_line_alone() {
        let resources = bundle(
            r#"<style>
            body { margin: 0; font-size: 16px }
            p { margin: 0; width: 500px }
            .down { position: relative; top: 10px; left: 4px }
            .block { display: inline-block }
            #held { position: absolute; left: 0; top: 100%; width: 5px; height: 5px }
            </style>
            <p id="first">base <span class="down" id="moved">moved <b id="inner">inner</b><i id="held"></i></span> <span class="block" id="holder"><span class="down">in</span></span> <span class="block" id="beside">ib</span> <span id="share" style="position: relative; left: 10%; bottom: 3px">far</span></p>
            <p id="second">base <span id="twin">moved <b id="twin-inner">inner</b></span></p>
            <table><tr><td><span id="placed" style="position: relative">a</span><span id="flowing">b</span></td></tr></table>
            <pre id="out"></pre>
            <script>
            const rect = (id) => document.getElementById(id).getBoundingClientRect();
            const near = (value) => Math.round(value * 100) / 100;
            const down = (id, twin) => near(rect(id).top - rect('first').top - rect(twin).top + rect('second').top);
            document.getElementById('out').textContent = [
              down('moved', 'twin'),
              near(rect('moved').left - rect('twin').left),
              down('inner', 'twin-inner'),
              near(rect('inner').left - rect('twin-inner').left),
              near(rect('held').top - rect('moved').bottom),
              near(rect('held').left - rect('moved').left),
              document.getElementById('held').offsetParent.id,
              near(rect('holder').top - rect('beside').top),
              rect('first').height === rect('second').height,
              getComputedStyle(document.getElementById('share')).left,
              getComputedStyle(document.getElementById('share')).top,
              document.getElementById('placed').offsetParent.tagName,
              document.getElementById('flowing').offsetParent.tagName,
            ].join(' ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "10 4 10 4 0 0 moved 0 true 50px -3px BODY TD"
        );
    }

    #[test]
    fn baseline_aligned_table_cells_share_their_row_baseline() {
        let resources = bundle(
            r#"<style>
            body { margin: 0; font: 16px Arial }
            td { padding: 1px; border: 0 }
            tr { vertical-align: baseline }
            i { display: inline-block; width: 0; height: 0 }
            </style>
            <table><tr>
            <td>small<i id="small"></i></td>
            <td style="font-size: 32px">Big<i id="big"></i></td>
            <td style="padding-top: 10px">pad<i id="padded"></i></td>
            <td><img id="image" style="width: 10px; height: 30px"></td>
            <td style="vertical-align: top">top<i id="top"></i></td>
            </tr></table>
            <table><tr><td rowspan="2">spans<i id="spans"></i></td>
            <td style="font-size: 24px">first<i id="first"></i></td></tr>
            <tr><td>second</td></tr></table>
            <pre id="out"></pre>
            <script>
            const at = (id) => document.getElementById(id).getBoundingClientRect().bottom;
            const near = (value) => Math.round(value * 100) / 100;
            document.getElementById('out').textContent = [
              near(at('small') - at('big')),
              near(at('padded') - at('big')),
              near(at('image') - at('big')),
              at('top') < at('big'),
              near(at('spans') - at('first')),
            ].join(' ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "0 0 0 true 0"
        );
    }

    #[test]
    fn legacy_and_hidden_elements_take_the_html_rendering_defaults() {
        let resources = bundle(
            r#"<body style="font-size: 20px">
            <big id="big">big</big><label id="label">label</label>
            <xmp id="xmp">a</xmp><listing id="listing">b</listing>
            <pre id="out"></pre>
            <script>
            const style = (id) => getComputedStyle(document.getElementById(id));
            const hidden = ['area', 'base', 'basefont', 'noembed', 'noframes', 'param'].map((name) => {
              const element = document.body.appendChild(document.createElement(name));
              return getComputedStyle(element).display;
            });
            const framed = ['plaintext', 'frame', 'frameset'].map((name) => {
              const element = document.body.appendChild(document.createElement(name));
              return getComputedStyle(element).display;
            });
            document.getElementById('out').textContent = [
              style('big').fontSize,
              style('label').cursor,
              style('xmp').display,
              style('listing').display,
              ...framed,
              ...hidden,
            ].join(' ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "24px default block block block block block none none none none none none"
        );
    }

    #[test]
    fn the_width_and_height_written_on_an_image_give_its_ratio_until_one_loads() {
        let resources = bundle(
            r#"<style>img { display: block; width: 200px; height: auto }</style>
            <img id="unloaded" width="400" height="200">
            <img id="square" width="400" height="200" style="aspect-ratio: 1/1">
            <img id="named" width="400" height="200" style="aspect-ratio: auto">
            <img id="percent" width="40%" height="200">
            <pre id="out"></pre>
            <script>
            const height = (id) => document.getElementById(id).getBoundingClientRect().height;
            const ratio = (id) => getComputedStyle(document.getElementById(id)).aspectRatio;
            document.getElementById('out').textContent = [
              height('unloaded'), ratio('unloaded'),
              height('square'), ratio('square'),
              height('named'),
              height('percent'),
            ].join(' ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "100 auto 400 / 200 200 1 / 1 0 0"
        );
    }

    #[test]
    fn overflow_scroll_keeps_its_scrollbars_with_nothing_to_scroll() {
        let resources = bundle(
            r#"<style>div { width: 200px; height: 100px; border: 1px solid }</style>
            <div id="both" style="overflow: scroll">short</div>
            <div id="down" style="overflow-y: scroll">short</div>
            <div id="across" style="overflow-x: scroll">short</div>
            <div id="auto" style="overflow: auto">short</div>
            <pre id="out"></pre>
            <script>
            const sizes = (id) => {
              const box = document.getElementById(id);
              const style = getComputedStyle(box);
              return [box.clientWidth, box.clientHeight, style.overflowX, style.overflowY].join(',');
            };
            document.getElementById('out').textContent =
              ['both', 'down', 'across', 'auto'].map(sizes).join(' ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "185,85,scroll,scroll 185,100,auto,scroll 200,85,scroll,auto 200,100,auto,auto"
        );
    }

    #[test]
    fn every_animated_property_reads_back_from_computed_style_one_at_a_time() {
        let resources = bundle(
            r#"<style>
            @keyframes move {
              from { scale: 2; opacity: 0; transform: translateX(100px); rotate: 90deg; translate: 10px }
              to { scale: 1; opacity: 1; transform: none; rotate: 0deg; translate: 0px }
            }
            #moving { animation: move 1000s linear -500s }
            </style>
            <div id="moving">moving</div>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    "const style = getComputedStyle(document.getElementById('moving'));
                    [style.scale, style.opacity, style.transform, style.rotate, style.translate].join(' | ')"
                )
                .expect("styles should read"),
            "1.5 | 0.5 | matrix(1, 0, 0, 1, 50, 0) | 45deg | 5px"
        );
    }

    #[test]
    fn colors_inside_gradients_filters_and_text_shadows_compute_to_rgb() {
        let resources = bundle(
            r#"<style>
            #painted {
              color: #123;
              background-image: linear-gradient(to right, Red,#00f8 40%), url("a, b.png");
              text-shadow: red 1px 2px, 0 0 3px;
              filter: blur(2px) drop-shadow(hsl(0 100% 50% / .5) 1px 1px);
              mask-image: radial-gradient(circle, currentcolor, transparent);
            }
            </style>
            <div id="painted">painted</div>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    "const style = getComputedStyle(document.getElementById('painted'));
                    [style.backgroundImage.replace(/url\\([^)]*\\)/, 'url'), style.textShadow, style.filter, style.maskImage].join(' | ')"
                )
                .expect("styles should read"),
            "linear-gradient(to right, rgb(255, 0, 0), rgba(0, 0, 255, 0.533) 40%), url | rgb(255, 0, 0) 1px 2px 0px, rgb(17, 34, 51) 0px 0px 3px | blur(2px) drop-shadow(rgba(255, 0, 0, 0.5) 1px 1px 0px) | radial-gradient(circle, rgb(17, 34, 51), rgba(0, 0, 0, 0))"
        );
    }

    #[test]
    fn ruby_annotations_outside_ruby_are_plain_inline_text() {
        let resources = bundle(
            r#"<div>a<rt id="rt">note</rt><rtc id="rtc">notes</rtc><rb id="rb">base</rb>b</div>
            <ruby id="ruby">base<rt id="inside">note</rt></ruby>
            <pre id="out"></pre>
            <script>
            document.getElementById('out').textContent = ['rt', 'rtc', 'rb', 'inside']
              .map((id) => {
                const style = getComputedStyle(document.getElementById(id));
                return style.display + ' ' + style.fontSize;
              })
              .join(', ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "inline 16px, inline 16px, inline 16px, ruby-text 8px"
        );
    }

    #[test]
    fn block_list_and_table_elements_isolate_their_bidi_text() {
        let resources = bundle(
            r#"<div id="div"><span id="span">x</span><output id="output">1</output></div>
            <ul><li id="li">x</li></ul>
            <table><tr><td id="td">x</td></tr></table>
            <p id="p">x</p>
            <pre id="out"></pre>
            <script>
            document.getElementById('out').textContent = ['div', 'span', 'output', 'li', 'td', 'p']
              .map((id) => getComputedStyle(document.getElementById(id)).unicodeBidi)
              .join(' ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "isolate normal isolate isolate isolate isolate"
        );
    }

    #[test]
    fn font_relative_widths_and_lengths_resolve_against_the_elements_own_font() {
        let resources = bundle(
            r#"<div id="box" style="font-size: 20px; border: .1em solid; outline: .1em solid;
              -webkit-text-stroke: .1em red; vertical-align: -.5em; flex-basis: calc(1em + 10%);
              outline-offset: .2em; perspective: 10em; font-size: 30px">x</div>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    "const box = document.getElementById('box');
                    const style = getComputedStyle(box);
                    [box.offsetHeight].concat(['border-top-width', 'outline-width', '-webkit-text-stroke-width',
                      'vertical-align', 'flex-basis', 'outline-offset', 'perspective']
                      .map((property) => style.getPropertyValue(property))).join(' ')"
                )
                .expect("styles should read"),
            "44 3px 3px 3px -15px calc(10% + 30px) 6px 300px"
        );
    }

    #[test]
    fn lines_break_after_an_inline_block_unless_white_space_keeps_them_whole() {
        let resources = bundle(
            r#"<style>
            body { margin: 0; width: 300px }
            .box { display: inline-block; width: 300px }
            </style>
            <div>a<span class="box">x</span><span id="wrapped">.</span></div>
            <div style="white-space: nowrap">a<span class="box" id="kept">x</span><span id="after">b</span></div>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    "const at = (id) => document.getElementById(id).getBoundingClientRect();
                    const box = document.querySelector('.box').getBoundingClientRect();
                    [at('wrapped').x, at('wrapped').top > box.top, at('kept').x > 0,
                      at('after').x > 300].join(' ')"
                )
                .expect("geometry should read"),
            "0 true true true"
        );
    }

    #[test]
    fn a_narrow_table_cell_width_never_takes_its_column_below_the_content() {
        let resources = bundle(
            r#"<table style="width: 400px" cellspacing="0" cellpadding="0">
              <tr><td>wide</td><td id="narrow" style="width: 1px; white-space: nowrap">kept whole</td></tr>
            </table>
            <span id="text" style="white-space: nowrap">kept whole</span>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    "document.getElementById('narrow').getBoundingClientRect().width
                      === document.getElementById('text').getBoundingClientRect().width"
                )
                .expect("geometry should read"),
            "true"
        );
    }

    #[test]
    fn floats_at_their_widest_sit_beside_each_other_and_their_line() {
        let resources = bundle(
            r#"<style>body { margin: 0; font: 16px sans-serif } .f { float: left; height: 10px }</style>
            <div id="pair" style="float: left"><div class="f" style="width: 100px"></div><div class="f" style="width: 50px"></div></div>
            <div id="media" style="float: left; clear: both"><div class="f" style="width: 60px"></div><div style="overflow: hidden; width: 40px; height: 10px"></div></div>
            <div id="cleared" style="float: left; clear: both"><div class="f" style="width: 40px"></div><div class="f" style="clear: left; width: 70px"></div></div>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    "['pair', 'media', 'cleared'].map((id) => document.getElementById(id).getBoundingClientRect().width).join(' ')"
                )
                .expect("geometry should read"),
            "150 100 70"
        );
    }

    #[test]
    fn an_svg_root_makes_the_rects_points_and_matrices_feature_tests_look_for() {
        let resources = bundle(r#"<svg id="root"></svg>"#);
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    "const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
                    const rect = svg.createSVGRect();
                    rect.width = 5;
                    [!!svg.createSVGRect, rect.width, svg.createSVGPoint().x, svg.createSVGMatrix().a,
                      'createSVGRect' in document.createElementNS('http://www.w3.org/2000/svg', 'g')].join(' ')"
                )
                .expect("svg factories should answer"),
            "true 5 0 1 false"
        );
    }

    #[test]
    fn audio_controls_take_chromiums_size_and_keep_their_height_when_stretched() {
        let resources = bundle(
            r#"<span id="before"></span><audio id="plain" controls><p>fallback</p></audio>
            <audio id="wide" controls style="width: 500px"></audio>
            <audio id="hidden"></audio>
            <audio id="shown" style="display: block; width: 100px"></audio>
            <pre id="out"></pre>
            <script>
            const size = (id) => {
              const rect = document.getElementById(id).getBoundingClientRect();
              return rect.width + 'x' + rect.height;
            };
            document.getElementById('out').textContent = ['plain', 'wide', 'hidden', 'shown'].map(size).join(' ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "300x54 500x54 0x0 0x0"
        );
    }

    #[test]
    fn list_and_heading_defaults_follow_the_direction_and_writing_mode() {
        let resources = bundle(
            r#"<style>.a { padding-left: 0 } .b { padding-right: 5px }</style>
            <ul id="u1"><li>x</li></ul><ul id="u2" dir="rtl"><li>x</li></ul>
            <ul id="u3" class="a"><li>x</li></ul><ul id="u4" class="a" dir="rtl"><li>x</li></ul>
            <ul id="u5" class="b" dir="rtl"><li>x</li></ul><ul id="u6" style="padding: 0"><li>x</li></ul>
            <dl dir="rtl"><dd id="d1">x</dd></dl><ol id="u7" style="writing-mode: vertical-rl"><li>x</li></ol>
            <p id="p1" style="writing-mode: vertical-rl">x</p><h1 id="h1" style="margin-top: 3px">x</h1>
            <blockquote id="b1" dir="rtl" style="margin-left: 1px">x</blockquote>
            <pre id="out"></pre>
            <script>
            const sides = [...document.querySelectorAll('[id^=u],[id^=d]')].map((element) => {
              const style = getComputedStyle(element);
              return element.id + ':' + [style.paddingLeft, style.paddingRight, style.paddingTop, style.marginLeft, style.marginRight].join(',');
            });
            const margins = ['p1', 'h1', 'b1'].map((id) => {
              const style = getComputedStyle(document.getElementById(id));
              return id + ':' + [style.marginTop, style.marginRight, style.marginBottom, style.marginLeft].join(',');
            });
            document.getElementById('out').textContent = sides.concat(margins).join(' ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "u1:40px,0px,0px,0px,0px u2:0px,40px,0px,0px,0px u3:0px,0px,0px,0px,0px \
             u4:0px,40px,0px,0px,0px u5:0px,5px,0px,0px,0px u6:0px,0px,0px,0px,0px \
             d1:0px,0px,0px,0px,40px u7:0px,0px,40px,16px,16px p1:0px,16px,0px,16px \
             h1:3px,0px,21.44px,0px b1:16px,40px,16px,1px"
        );
    }

    #[test]
    fn bullets_take_their_size_and_place_from_the_font_ascent() {
        for (kind, stroke) in [("disc", 0.0), ("circle", 1.0)] {
            let resources = bundle(&format!(
                "<style>body {{ margin: 0 }} ul {{ margin: 0; font-size: 100px; line-height: 1; \
                 list-style: {kind} }}</style><ul><li>a</li></ul>"
            ));
            let mut browser = Browser::new(resources);
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load");
            let layout = browser
                .layout(Size {
                    width: 600.0,
                    height: 300.0,
                })
                .expect("layout should build");
            let marker = find_marker(&layout.root).expect("the list item has a marker");
            let rect = marker.rect;
            assert_eq!(
                (
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                    marker.border.widths.top
                ),
                (
                    -33.0 - stroke,
                    51.0 - stroke,
                    33.0 + stroke * 2.0,
                    33.0 + stroke * 2.0,
                    stroke
                ),
                "{kind}"
            );
        }
    }

    #[test]
    fn disclosure_markers_are_triangles_hung_from_the_inline_start_of_the_content() {
        for (dir, x, solid) in [("ltr", -34.3, 3), ("rtl", 417.54, 1)] {
            let resources = bundle(&format!(
                "<style>body {{ margin: 0 }} ul {{ margin: 0; width: 400px; font-size: 100px; \
                 line-height: 1; list-style: disclosure-closed }}</style>\
                 <ul dir=\"{dir}\"><li>a</li></ul>"
            ));
            let mut browser = Browser::new(resources);
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load");
            let layout = browser
                .layout(Size {
                    width: 600.0,
                    height: 300.0,
                })
                .expect("layout should build");
            let marker = find_marker(&layout.root).expect("the list item has a marker");
            let widths = marker.border.widths;
            let sides = [widths.top, widths.right, widths.bottom, widths.left];
            let colored = (0..4)
                .filter(|&side| marker.border.colors[side].alpha == 255)
                .collect::<Vec<_>>();
            assert_eq!(
                (
                    (marker.rect.x * 100.0).round() / 100.0,
                    marker.rect.width.round(),
                    marker.rect.height.round(),
                    colored,
                    sides[solid].round(),
                ),
                (x, 57.0, 66.0, vec![solid], 57.0),
                "{dir}"
            );
        }
    }

    #[test]
    fn scope_and_root_answer_for_the_element_or_document_a_query_runs_on() {
        let resources = bundle(
            r#"<div id="m"><b>x</b><i><b>z</b></i></div>
            <pre id="out"></pre>
            <script>
            const m = document.getElementById('m');
            const feed = new DOMParser().parseFromString('<feed><entry><title>A</title></entry></feed>', 'application/xml');
            const fragment = document.createDocumentFragment();
            fragment.append(document.createElement('div'));
            document.getElementById('out').textContent = [
              m.querySelectorAll(':scope > b').length,
              m.querySelectorAll(':scope b').length,
              m.querySelector(':scope'),
              m.querySelector('i b').closest(':scope').localName,
              m.querySelector('b').closest(':scope > b'),
              document.body.matches(':scope'),
              document.querySelectorAll(':scope > body').length,
              feed.querySelectorAll(':root > entry').length,
              feed.querySelector('entry').querySelector(':scope > title').textContent,
              feed.documentElement.matches(':root'),
              fragment.querySelectorAll(':scope > div').length,
              m.matches(':root'),
            ].join(' ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "1 2  b  true 1 1 A true 0 false"
        );
    }

    #[test]
    fn a_generic_monospace_family_scales_sizes_that_are_not_absolute() {
        let resources = bundle(
            r#"<pre id="pre">a</pre><p><code id="code">b</code></p><pre id="em" style="font-size: 120%">c</pre><pre id="px" style="font-size: 14px">d</pre><pre id="pair" style="font-family: monospace, monospace">e</pre><pre id="small" style="font-size: small">f</pre><pre id="large" style="font-size: xx-large">g</pre><pre><span id="back" style="font-family: serif">h</span></pre><div style="font-size: 20px"><code id="absolute">i</code></div><div style="font-size: 1.5em"><code id="relative">j</code></div><pre id="rem" style="font-size: 2rem">k</pre><pre id="calc" style="font-size: calc(1em)">l</pre><pre id="percent" style="font-size: calc(120%)">m</pre>
            <pre id="out"></pre>
            <script>
            const ids = ['pre', 'code', 'em', 'px', 'pair', 'small', 'large', 'back', 'absolute', 'relative', 'rem', 'calc', 'percent'];
            document.getElementById('out').textContent = ids.map((id) => getComputedStyle(document.getElementById(id)).fontSize).join(' ') + ' ' + getComputedStyle(document.getElementById('pre')).marginTop;
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "13px 13px 15.6px 14px 16px 12px 26px 16px 20px 19.5px 32px 16px 15.6px 13px"
        );
    }

    #[test]
    fn table_cells_take_their_vertical_alignment_from_their_row_group() {
        let resources = bundle(
            r#"<table id="t" style="vertical-align: bottom"><tbody style="vertical-align: top"><tr><td id="top">top</td><td><div style="height: 40px"></div></td></tr></tbody><tbody><tr><td id="middle">mid</td><td id="cell">x</td></tr></tbody></table><div style="vertical-align: sub"><span id="loose"></span></div>
            <pre id="out"></pre>
            <script>
            const loose = document.createElement('td');
            document.getElementById('loose').replaceWith(loose);
            const row = document.createElement('tr');
            row.append(document.createElement('td'));
            document.getElementById('t').append(row);
            const text = (id) => { const range = document.createRange(); range.selectNodeContents(document.getElementById(id)); return range.getBoundingClientRect().y - document.getElementById(id).getBoundingClientRect().y; };
            document.getElementById('out').textContent = [text('top') < 5, getComputedStyle(document.getElementById('top')).verticalAlign, getComputedStyle(document.getElementById('middle')).verticalAlign, getComputedStyle(row).verticalAlign, getComputedStyle(row.firstChild).verticalAlign, getComputedStyle(loose).verticalAlign, getComputedStyle(document.getElementById('t')).verticalAlign].join(' ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "true top middle middle middle sub bottom"
        );
    }

    #[test]
    fn an_inline_flex_or_grid_item_resolves_its_origins_against_its_box() {
        let resources = bundle(
            r#"<div style="display: flex"><span id="flex" style="width: 8px; height: 18px">y</span></div><div style="display: grid; width: 300px"><i id="grid" style="height: 18px">z</i></div><p><span id="inline">plain</span></p>
            <pre id="out"></pre>
            <script>
            document.getElementById('out').textContent = ['flex', 'grid', 'inline'].map((id) => {
              const style = getComputedStyle(document.getElementById(id));
              return style.transformOrigin + ' / ' + style.perspectiveOrigin;
            }).join(' | ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "4px 9px / 4px 9px | 150px 9px / 150px 9px | 0px 0px / 0px 0px"
        );
    }

    #[test]
    fn an_element_whose_display_is_contents_measures_as_having_no_box() {
        let resources = bundle(
            r#"<style>body { margin: 8px }</style><div id="d" style="display: contents"><p id="p" style="width: 200px; margin: 30px 0 0 50px">x</p></div><span id="s" style="display: contents">y</span>
            <pre id="out"></pre>
            <script>
            document.getElementById('out').textContent = ['d', 's', 'p'].map((id) => {
              const element = document.getElementById(id), rect = element.getBoundingClientRect();
              return [id, rect.x, rect.y, rect.width, element.getClientRects().length, element.offsetWidth, element.offsetTop, element.offsetParent && element.offsetParent.localName].join(' ');
            }).join(' | ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "d 0 0 0 0 0 0  | s 0 0 0 0 0 0  | p 58 30 200 1 200 30 body"
        );
    }

    #[test]
    fn a_first_child_inside_display_contents_collapses_its_margin_through_the_parent() {
        let resources = bundle(
            r#"<style>body { margin: 0 } p { margin: 20px 0; height: 10px } .top { height: 10px; margin-bottom: 10px }</style>
            <div class="top"></div>
            <div id="outer" style="margin-top: 5px"><div style="display: contents"><div style="display: contents"><p id="inner"></p></div></div></div>
            <div id="out"></div>
            <script>
            document.getElementById('out').textContent = ['outer', 'inner']
              .map((id) => document.getElementById(id).getBoundingClientRect().top)
              .join(' ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "30 30"
        );
    }

    #[test]
    fn an_absolute_grid_or_flex_container_s_auto_placed_absolute_child_starts_at_its_edge() {
        let resources = bundle(
            r#"<style>body { margin: 0 } .c { position: relative; width: 300px; height: 40px } .s { position: absolute; width: 1px; height: 1px } i { display: block; width: 30px; height: 20px }</style>
            <div class="c"><div style="position: absolute; left: 100px; top: 0; display: grid; padding: 0 5px"><span class="s" id="grid"></span><i></i></div></div>
            <div class="c"><div style="position: absolute; left: 100px; top: 0; display: flex; padding: 0 5px"><span class="s" id="flex"></span><i></i></div></div>
            <p id="out"></p>
            <script>
            document.getElementById('out').textContent = ['grid', 'flex'].map((id) => {
              const rect = document.getElementById(id).getBoundingClientRect();
              return rect.left + ',' + rect.top;
            }).join(' ');
            </script>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "100,0 105,40"
        );
    }

    #[test]
    fn preload_links_fire_load_or_error_and_a_preloaded_sheet_applies_once_made_a_stylesheet() {
        let mut resources = bundle(
            r#"<link rel="preload" href="red.css" as="style" onload="this.onload = null; this.rel = 'stylesheet'">
            <link rel="preload" href="gone.css" as="style" onerror="log.push('gone error')">
            <link rel="preload" href="red.css?bare">
            <p id="out"></p>
            <script>
            const log = [];
            const link = document.createElement('link');
            link.rel = 'modulepreload';
            link.href = 'm.js';
            link.onload = () => log.push('modulepreload load');
            document.head.appendChild(link);
            const script = document.createElement('link');
            script.rel = 'preload';
            script.as = 'SCRIPT';
            script.href = 'm.js?preload';
            script.onload = () => log.push('preload load as ' + script.as);
            document.head.appendChild(script);
            setTimeout(() => {
              log.push(getComputedStyle(document.getElementById('out')).color);
              document.getElementById('out').textContent = log.join(' | ');
            }, 50);
            </script>"#,
        );
        resources
            .insert(
                "/red.css",
                "text/css",
                b"p { color: rgb(255, 0, 0) }".to_vec(),
            )
            .expect("stylesheet should be accepted");
        resources
            .insert("/m.js", "text/javascript", b"export {}".to_vec())
            .expect("module should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser.advance_time(100).expect("timers should run");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "gone error | modulepreload load | preload load as script | rgb(255, 0, 0)"
        );
    }

    #[test]
    fn an_inserted_stylesheet_link_loads_from_the_base_element_s_address() {
        let mut resources = bundle(
            r#"<base href="/lib/index.html"><p id="out"></p>
            <script>
            const link = document.createElement('link');
            link.rel = 'stylesheet';
            link.href = 'a.css';
            link.onload = () => { document.getElementById('out').textContent = 'load'; };
            link.onerror = () => { document.getElementById('out').textContent = 'error'; };
            document.head.appendChild(link);
            </script>"#,
        );
        resources
            .insert("/lib/a.css", "text/css", b"p { color: red }".to_vec())
            .expect("stylesheet should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser.advance_time(50).expect("timers should run");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "load"
        );
    }

    #[test]
    fn stylesheet_links_appended_from_hot_code_still_fire_load() {
        let mut resources = bundle(
            r#"<p id="out"></p>
            <script>
            let loads = 0;
            const add = (i, wrap) => {
              const link = document.createElement('link');
              link.rel = 'stylesheet';
              link.href = 'a.css?' + i;
              link.addEventListener('load', () => loads++);
              if (wrap) {
                const span = document.createElement('span');
                span.appendChild(link);
                document.head.appendChild(span);
              } else {
                document.head.appendChild(link);
              }
            };
            for (let i = 0; i < 40; i++) add(i, i % 2 === 1);
            setTimeout(() => { document.getElementById('out').textContent = loads; }, 50);
            </script>"#,
        );
        resources
            .insert("/a.css", "text/css", b"p { color: red }".to_vec())
            .expect("stylesheet should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser.advance_time(100).expect("timers should run");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "40"
        );
    }

    #[test]
    fn a_lazy_image_loads_once_it_comes_near_the_viewport() {
        let mut resources = bundle(
            r#"<style>body { margin: 0 } .sp { height: 3000px }</style>
            <img id="a" loading="lazy" src="px.png?a"><div class="sp"></div><img id="b" loading="lazy" src="px.png?b" width="10" height="10"><div class="sp"></div>
            <div style="display:none"><img id="c" loading="lazy" src="px.png?c"></div><img id="d" loading="LAZY" src="px.png?d" style="position:absolute;top:2000px">
            <p id="out"></p>
            <script>
            const r = [], seen = [];
            const e = new Image(); e.src = 'px.png?e'; e.loading = 'lazy'; e.id = 'e'; e.style.cssText = 'position:absolute;top:9000px'; document.body.append(e);
            const f = new Image(); f.loading = 'lazy'; f.id = 'f'; f.style.cssText = 'position:absolute;top:9000px'; document.body.append(f);
            document.getElementById('a').onload = () => { f.src = 'px.png?a'; };
            for (const id of 'abcdef') document.getElementById(id).addEventListener('load', () => seen.push(id));
            addEventListener('load', () => {
              r.push('load:' + seen.join(''), 'complete:' + 'abcdef'.split('').map(id => document.getElementById(id).complete ? 1 : 0).join(''), document.getElementById('a').naturalWidth, document.getElementById('b').naturalWidth);
              scrollTo(0, 2500);
              setTimeout(() => {
                r.push('scrolled:' + seen.join(''));
                document.getElementById('c').loading = 'eager';
                setTimeout(() => { r.push('eager:' + seen.join('')); document.getElementById('out').textContent = r.join(' | '); }, 200);
              }, 300);
            });
            </script>"#,
        );
        resources
            .insert(
                "/px.png",
                "image/png",
                crate::png::encode_png(4, 3, 4, &[255; 4 * 3 * 4]),
            )
            .expect("image should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        // frames of 16 ms, each ending in the step that starts lazy images
        for _ in 0..64 {
            browser.advance_time(16).expect("timers should run");
        }
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "load:af | complete:100001 | 4 | 0 | scrolled:afbd | eager:afbdc"
        );
    }

    #[test]
    fn sizes_take_exponents_refuse_negative_lengths_and_read_keywords_without_a_box() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 }</style>
            <div id="shown"></div><div style="display:none"><div id="hidden"></div></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const r = [];
                    for (const id of ['shown', 'hidden']) {
                      const el = document.getElementById(id), g = (s) => { el.setAttribute('style', s); return getComputedStyle(el).height; };
                      r.push(g('height: -5px'), g('height: 1e1px'), g('height: 1em'), g('height: 2ex; height: 1e+1px'), g('height: max-content'), g('height: fit-content'), g('height: 20px; height: -1px'), g('padding-top: -2px; height: 0'), g('height: calc(-5px)'));
                      el.setAttribute('style', 'margin-top: -3px; line-height: -2px; width: -1px'); const s = getComputedStyle(el); r.push(s.marginTop, s.lineHeight, s.width);
                    }
                    r.push(getComputedStyle(document.getElementById('hidden')).height);
                    document.getElementById('hidden').setAttribute('style', 'height: 2E-1em'); r.push(getComputedStyle(document.getElementById('hidden')).height);
                    r.join(' | ')"#
                )
                .expect("sizes should read"),
            "0px | 10px | 16px | 10px | 0px | 0px | 20px | 0px | 0px | -3px | normal | 800px \
             | auto | 10px | 16px | 10px | max-content | fit-content | 20px | 0px | 0px | -3px | normal | auto \
             | auto | 3.2px"
        );
    }

    #[test]
    fn transform_and_perspective_origins_resolve_against_the_border_box() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } div { width: 100px; height: 40px; padding: 5px; border: 5px solid }</style>
            <div id="a"></div><div id="b" style="transform-origin: left top"></div><div id="c" style="transform-origin: 10px 25% 7px"></div><div id="d" style="transform-origin: bottom; perspective-origin: right 10%"></div><div id="e" style="display: none; transform-origin: 20% 30%"></div><div id="f" style="transform-origin: 2em calc(50% + 1px); transform: rotate(45deg)"></div><span id="g">x</span>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const s = id => getComputedStyle(document.getElementById(id));
                    [...'abcdefg'].map(id => s(id).transformOrigin + '/' + s(id).perspectiveOrigin).join(' | ')"#
                )
                .expect("styles should read"),
            "60px 30px/60px 30px | 0px 0px/60px 30px | 10px 15px 7px/60px 30px | 60px 60px/120px 6px \
             | 20% 30%/50% 50% | 32px 31px/60px 30px | 0px 0px/0px 0px"
        );
    }

    #[test]
    fn current_colors_resolve_against_each_element_and_outline_widths_name_lengths() {
        let mut browser = Browser::new(bundle(
            r#"<style>#p { color: red; text-decoration: underline blue; caret-color: currentcolor; text-emphasis-color: green }</style>
            <div id="p"><span id="a" style="color: lime"></span><span id="b" style="text-decoration-color: currentColor; column-rule-color: navy; caret-color: #fff; fill: red; stop-color: currentcolor; -webkit-text-fill-color: blue"></span></div>
            <div id="c" style="outline-style: solid"></div><div id="d" style="outline: 2px dotted"></div><div id="e" style="outline-width: thin"></div><div id="f" style="outline-width: thick; outline-style: none"></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const props = ['caret-color','text-decoration-color','text-emphasis-color','column-rule-color','fill','stop-color','flood-color','lighting-color','-webkit-text-fill-color','-webkit-text-stroke-color','accent-color'];
                    const s = id => getComputedStyle(document.getElementById(id));
                    [...'pab'].map(id => props.map(p => s(id).getPropertyValue(p)).join(',')).join(' | ') + ' || ' + [...'cdef'].map(id => s(id).outlineWidth + ' ' + s(id).outlineStyle).join(',')"#
                )
                .expect("styles should read"),
            "rgb(255, 0, 0),rgb(0, 0, 255),rgb(0, 128, 0),rgb(255, 0, 0),rgb(0, 0, 0),rgb(0, 0, 0),rgb(0, 0, 0),rgb(255, 255, 255),rgb(255, 0, 0),rgb(255, 0, 0),auto \
             | rgb(0, 255, 0),rgb(0, 255, 0),rgb(0, 128, 0),rgb(0, 255, 0),rgb(0, 0, 0),rgb(0, 0, 0),rgb(0, 0, 0),rgb(255, 255, 255),rgb(0, 255, 0),rgb(0, 255, 0),auto \
             | rgb(255, 255, 255),rgb(255, 0, 0),rgb(0, 128, 0),rgb(0, 0, 128),rgb(255, 0, 0),rgb(255, 0, 0),rgb(0, 0, 0),rgb(255, 255, 255),rgb(0, 0, 255),rgb(255, 0, 0),auto \
             || 3px solid,2px dotted,1px none,5px none"
        );
    }

    #[test]
    fn relative_offsets_and_auto_min_sizes_resolve_as_used() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 }</style>
            <div id="a" style="position: relative; left: 2px"></div><div id="b" style="position: relative"></div><div id="c" style="position: relative; top: 4px; bottom: 3px; left: 1em; right: 9px"></div><div id="d" style="position: sticky; left: 2px"></div><div id="k" style="position: relative; bottom: 3px; right: 5px" dir="rtl"></div>
            <div style="display: flex"><div id="f"></div><div id="g" style="display: none"></div></div><div style="display: grid"><div id="h"></div></div><div id="i" style="display: none"></div><span id="j"></span>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const s = id => getComputedStyle(document.getElementById(id));
                    [...'abcdk'].map(id => ['top','right','bottom','left'].map(p => s(id)[p]).join(',')).join(' | ') + ' || ' + [...'fghij'].map(id => s(id).minWidth + ',' + s(id).getPropertyValue('min-height')).join(' | ') + ' || ' + getComputedStyle(document.documentElement).minWidth"#
                )
                .expect("styles should read"),
            "0px,-2px,0px,2px | 0px,0px,0px,0px | 4px,9px,3px,16px | auto,auto,auto,2px | -3px,5px,3px,-5px \
             || auto,auto | 0px,0px | auto,auto | 0px,0px | 0px,0px || 0px"
        );
    }

    #[test]
    fn scroll_margins_and_paddings_report_each_side() {
        let mut browser = Browser::new(bundle(
            r#"<style>html { scroll-padding: 64px 0 10% } #a { scroll-margin: 1px 2px 3px 4px; scroll-margin-top: 9px } #b { scroll-padding-inline: 5px 6px; writing-mode: vertical-rl }</style>
            <div id="a"></div><div id="b"></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const props = ['scroll-padding-top','scroll-padding-right','scroll-padding-bottom','scroll-padding-left','scroll-margin-top','scroll-margin-right','scroll-margin-bottom','scroll-margin-left','scroll-padding-block-start','scroll-padding-inline-end','scroll-margin-inline-start'];
                    [document.documentElement, ...['a','b'].map(id => document.getElementById(id))].map(e => { const s = getComputedStyle(e); return props.map(p => s.getPropertyValue(p)).join(','); }).join(' | ') + ' || ' + getComputedStyle(document.documentElement).scrollPaddingTop"#
                )
                .expect("styles should read"),
            "64px,0px,10%,0px,0px,0px,0px,0px,64px,0px,0px \
             | auto,auto,auto,auto,9px,2px,3px,4px,auto,auto,4px \
             | 5px,auto,6px,auto,0px,0px,0px,0px,auto,6px,0px || 64px"
        );
    }

    #[test]
    fn logical_longhands_read_the_side_the_writing_mode_names() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } .t { margin: 1px 2px 3px 4px; padding: 5px 6px 7px 8px; border-style: solid dashed dotted double; border-width: 1px 2px 3px 4px; border-color: red green blue black; border-radius: 1px 2px 3px 4px; width: 50px; height: 20px; min-width: 10px; max-height: 90px; overflow-x: hidden; position: relative; top: 1px; left: 2px }</style>
            <div class="t" id="a"></div><div class="t" id="b" dir="rtl"></div><div class="t" id="c" style="writing-mode: vertical-rl"></div><div class="t" id="d" style="margin-inline-start: 9px; padding-block-end: 11px"></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const props = ['margin-block-start','margin-block-end','margin-inline-start','margin-inline-end','padding-inline-start','padding-block-end','border-inline-start-width','border-inline-end-style','border-block-start-color','border-start-start-radius','border-start-end-radius','border-end-start-radius','border-end-end-radius','block-size','inline-size','min-inline-size','max-block-size','overflow-inline','overflow-block','inset-block-start','inset-inline-start'];
                    [...'abcd'].map(id => { const s = getComputedStyle(document.getElementById(id)); return props.map(p => s.getPropertyValue(p)).join(','); }).join(' | ')"#
                )
                .expect("styles should read"),
            "1px,3px,4px,2px,8px,7px,4px,dashed,rgb(255, 0, 0),1px,2px,4px,3px,20px,50px,10px,90px,hidden,auto,1px,2px \
             | 1px,3px,2px,4px,6px,7px,2px,double,rgb(255, 0, 0),2px,1px,3px,4px,20px,50px,10px,90px,hidden,auto,1px,-2px \
             | 2px,4px,1px,3px,5px,8px,1px,dotted,rgb(0, 128, 0),2px,3px,1px,4px,50px,20px,0px,none,auto,hidden,-2px,1px \
             | 1px,3px,9px,2px,8px,11px,4px,dashed,rgb(255, 0, 0),1px,2px,4px,3px,20px,50px,10px,90px,hidden,auto,1px,2px"
        );
    }

    #[test]
    fn range_default_and_autofill_follow_the_controls() {
        let mut browser = Browser::new(bundle(
            r#"<style>* { color: rgb(0, 0, 0) } :in-range { color: rgb(1, 0, 0) } :out-of-range { color: rgb(2, 0, 0) } :default { outline-color: rgb(0, 5, 0) } :autofill { color: rgb(3, 0, 0) }</style>
            <input id="a" type="number" min="1" max="5" value="3"><input id="b" type="number" min="1" max="5" value="9"><input id="c" type="number" value="9"><input id="d" type="range" value="500"><input id="e" type="number" min="1" value=""><input id="f" type="number" min="1" value="0" disabled><input id="g" type="number" max="1" value="2" readonly><input id="h" type="text" min="1" value="0"><input id="i" type="number" min="5" max="1" value="3">
            <form><input id="j" type="text"><button id="k">x</button><input id="l" type="submit"><button id="m" type="button">y</button></form><input id="n" type="checkbox" checked><input id="o" type="radio"><select><option id="p">1</option><option id="q" selected>2</option></select><button id="r">z</button>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const s = id => getComputedStyle(document.getElementById(id));
                    const r = [...'abcdefghi'].map(id => id + s(id).color.slice(4, 5));
                    r.push([...'jklmnopqr'].map(id => id + (s(id).outlineColor.includes(' 5,') ? 1 : 0)).join(''));
                    document.getElementById('b').value = '4'; r.push('b' + s('b').color.slice(4, 5));
                    document.getElementById('n').checked = false; r.push('n' + (s('n').outlineColor.includes(' 5,') ? 1 : 0));
                    r.join(' ')"#
                )
                .expect("styles should read"),
            "a1 b2 c0 d1 e1 f0 g0 h0 i2 j0k1l0m0n1o0p0q1r0 b1 n1"
        );
    }

    #[test]
    fn color_mix_without_a_method_mixes_in_oklab() {
        let mut browser = Browser::new(bundle(r#"<div id="t"></div>"#));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const t = document.getElementById('t'), r = [];
                    for (const v of ['color-mix(#e0f0ff 24%,transparent)', 'color-mix(red, blue)', 'color-mix(red 25%, blue)', 'color-mix(in oklab, red, blue)']) { r.push(CSS.supports('color', v)); t.style.color = v; r.push(getComputedStyle(t).color); t.style.color = ''; }
                    r.join(' | ')"#
                )
                .expect("colors should read"),
            "true | rgba(224, 240, 255, 0.24) | true | rgb(140, 83, 162) | true | rgb(81, 71, 210) | true | rgb(140, 83, 162)"
        );
    }

    #[test]
    fn ex_cap_and_ic_measure_the_font() {
        let mut browser = Browser::new(bundle(r#"<div id="t" style="font-size:20px"></div>"#));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const t = document.getElementById('t'), r = [];
                    for (const v of ['calc(50px + .5cap)', '2cap', '1ic', '1ric', '1ex', 'calc(2ex - 1px)', 'max(1px, 1ex)']) { r.push(CSS.supports('height', v)); t.style.height = v; r.push(getComputedStyle(t).height); t.style.height = ''; }
                    r.join(' ')"#
                )
                .expect("sizes should read"),
            // with no font face the x-height is half an em and the cap height the ascent
            "true 60px true 40px true 20px true 16px true 10px true 19px true 10px"
        );
    }

    #[test]
    fn quotes_take_strings_with_no_space_between_them() {
        let mut browser = Browser::new(bundle(
            r#"<style>#a { quotes: "«""»"'<''>' } #b { quotes: "x" "y"  "z"} #c { quotes: "\"""\"" } #d { quotes: "a""b""c" }</style>
            <p id="a"></p><p id="b"></p><p id="c"></p><p id="d"></p>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    "[...'abcd'].map(id => getComputedStyle(document.getElementById(id)).quotes).join(' | ')"
                )
                .expect("quotes should read"),
            r#""«" "»" "<" ">" | auto | "\"" "\"" | auto"#
        );
    }

    #[test]
    fn lang_and_dir_match_the_nearest_attribute() {
        let mut browser = Browser::new(bundle(
            r#"<html lang="en-US"><style>
            p { color: rgb(0, 0, 0) } :lang(de) { color: rgb(1, 0, 0) } :lang("*-CH") { color: rgb(2, 0, 0) } :lang(zh, "*-hant") { color: rgb(3, 0, 0) } :lang(de-DE) { color: rgb(4, 0, 0) }
            :dir(rtl) { outline-color: rgb(0, 9, 0) } :dir(ltr) { outline-color: rgb(0, 8, 0) }
            </style>
            <p id="a">en</p><div lang="de"><p id="b">de</p><p id="c" lang="de-CH">ch</p><p id="d" lang="de-Latn-DE">x</p><p id="e" lang="de-x-DE">x</p></div><p id="f" lang="zh-Hant-TW">zh</p><p id="g" lang="fr-CH">fr</p><p id="h" lang="">none</p><p id="i" lang="DE">DE</p>
            <div dir="rtl"><p id="j">r</p><p id="k" dir="ltr">l</p></div><p id="l" dir="auto">שלום</p><p id="m" dir="auto">hi שלום</p><p id="n" dir="bogus">b</p>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const s = id => getComputedStyle(document.getElementById(id));
                    const r = [...'abcdefghi'].map(id => id + s(id).color.slice(4, 5));
                    r.push(...[...'jklmn'].map(id => id + s(id).outlineColor.split(',')[1].trim()));
                    document.getElementById('h').setAttribute('lang', 'de'); r.push('h' + s('h').color.slice(4, 5));
                    r.push(...[':lang(de, fr)', ':lang("*-CH")', ':lang(*-CH)', ':lang("de")', ':lang(de-DE)', ':lang("")', ':dir(foo)', ':dir(rtl, ltr)'].map(q => CSS.supports('selector(' + q + ')') ? 1 : 0).join(''));
                    r.join(' ')"#
                )
                .expect("styles should read"),
            "a0 b1 c1 d1 e1 f0 g0 h0 i1 j9 k8 l9 m8 n8 h1 0 0 0 0 1 0 1 0"
        );
    }

    #[test]
    fn escaped_quotes_and_brackets_stay_inside_a_class_name() {
        let mut browser = Browser::new(bundle(
            r#"<style>.after\:content-\[\'\'\]:after { content: "A"; } .before\:content-\[\"x\"\], .b\[1\] { color: rgb(0, 128, 0) } .\[\&_ul_li\]\:x ul li { color: rgb(0, 0, 255) }</style>
            <p id="a" class="after:content-['']"></p><p id="b" class="before:content-[&quot;x&quot;]"></p><p id="c" class="b[1]"></p><div class="[&amp;_ul_li]:x"><ul><li id="d">x</li></ul></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const g = (id, p, k) => getComputedStyle(document.getElementById(id), p)[k];
                    [g('a', '::after', 'content'), g('b', null, 'color'), g('c', null, 'color'), g('d', null, 'color'), document.querySelector(".after\\:content-\\[\\'\\'\\]").id].join(' | ')"#
                )
                .expect("styles should read"),
            r#""A" | rgb(0, 128, 0) | rgb(0, 128, 0) | rgb(0, 0, 255) | a"#
        );
    }

    #[test]
    fn small_large_and_dynamic_viewport_units_measure_the_viewport() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 }</style><div id="t"></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const el = document.getElementById('t'), r = [innerWidth + 'x' + innerHeight];
                    for (const v of ['50dvh', '50svh', '25lvw', '10vi', '10vb', '10dvmin', '10svmax', 'calc(100dvh - 2rem)', 'min(42rem, 100dvh - 2rem)', 'max(1px, 10DVH)']) {
                      el.style.height = ''; el.style.height = v; r.push(CSS.supports('height', v) + ':' + getComputedStyle(el).height);
                    }
                    r.join(' ')"#
                )
                .expect("sizes should read"),
            "800x600 true:300px true:300px true:200px true:80px true:60px true:60px true:80px true:568px true:568px true:60px"
        );
    }

    #[test]
    fn prefixed_content_size_keywords_size_like_the_plain_ones() {
        let mut browser = Browser::new(bundle(
            r#"<div style="display: none"><div id="a" style="width: -webkit-fit-content; height: -webkit-max-content; min-width: -webkit-min-content"></div></div>
            <div style="width: 300px"><div id="b" style="width: -webkit-fit-content">wide words</div></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const s = id => getComputedStyle(document.getElementById(id));
                    [s('a').width, s('a').height, s('a').minWidth, parseFloat(s('b').width) < 150].join(',')"#
                )
                .expect("styles should read"),
            "fit-content,max-content,min-content,true"
        );
    }

    #[test]
    fn a_pseudo_element_style_object_reads_the_current_values() {
        let mut browser = Browser::new(bundle(
            r#"<style>#box::before { content: ""; display: block; width: 50% } #box { --tone: red }</style>
            <div id="box" style="width: 200px">box</div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const box = document.getElementById('box');
                    const own = getComputedStyle(box);
                    const pseudo = getComputedStyle(box, '::before');
                    const first = pseudo.width;
                    box.style.width = '100px';
                    const after = [own.width, pseudo.width, pseudo.getPropertyValue('width'), pseudo.content];
                    let passes = 0;
                    while (parseFloat(pseudo.width) > 30 && passes < 20) {
                        box.style.width = (parseFloat(box.style.width) - 10) + 'px';
                        passes++;
                    }
                    box.style.setProperty('--tone', 'blue');
                    const listed = own.length > 100 && 'width' in own && [...own].includes('width');
                    box.style.width = '60px';
                    [first, ...after, passes, pseudo.getPropertyValue('--tone'), pseudo.length > 100, listed, own.width, own.getPropertyValue('width'), pseudo.width].join(' ')"#
                )
                .expect("styles should read"),
            "100px 100px 50px 50px \"\" 4 blue true true 60px 60px 30px"
        );
    }

    #[test]
    fn a_pseudo_element_with_a_box_reports_its_used_size() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } #a { width: 200px; padding: 0 } #a::before { content: "x"; display: block; width: 50%; height: auto; padding: 0 2px; line-height: 18px } #b::after { content: ""; position: absolute; left: 0; right: 30px; top: 0; height: 2em } #b { position: relative; width: 300px; font-size: 10px } #c::before { content: "abc"; } #d::before { content: none; width: 40px }</style>
            <div id="a"></div><div id="b"></div><div id="c"></div><div id="d"></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const g = (id, p, k) => getComputedStyle(document.getElementById(id), p)[k];
                    [g('a','::before','width'), g('a','::before','height'), g('b','::after','width'), g('b','::after','height'), g('b','::after','right'), g('c','::before','width'), g('c','::before','height'), g('d','::before','width'), g('a','::after','width')].join(' ')"#
                )
                .expect("sizes should read"),
            "100px 18px 270px 20px 30px auto auto 40px auto"
        );
    }

    #[test]
    fn a_document_has_a_navigation_timing_entry_filled_in_as_it_loads() {
        let mut browser = Browser::new(bundle(
            r#"<p id="out"></p><script>
            const r = [];
            const [n] = performance.getEntriesByType('navigation');
            r.push(String(n), n instanceof PerformanceNavigationTiming, n.entryType, n.name === location.href, n.type, n.startTime, n.domContentLoadedEventEnd, n.loadEventEnd, performance.getEntriesByName(location.href).length, PerformanceObserver.supportedEntryTypes.includes('navigation'), typeof n.toJSON, n.toJSON().entryType, JSON.parse(JSON.stringify(n)).type, Object.keys(n).includes('toJSON'));
            new PerformanceObserver((l) => { const e = l.getEntries()[0]; r.push('obs:' + e.entryType + ':' + (e.loadEventEnd > 0) + ':' + (e.duration === e.loadEventEnd)); }).observe({ type: 'navigation', buffered: true });
            addEventListener('load', () => setTimeout(() => { const [m] = performance.getEntriesByType('navigation'); r.push(m.domContentLoadedEventEnd > 0, m.loadEventEnd > 0, m.loadEventEnd >= m.domContentLoadedEventEnd); document.getElementById('out').textContent = r.join(' | '); }, 50));
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser.advance_time(100).expect("timers should run");
        assert_eq!(
            browser
                .evaluate_script("document.getElementById('out').textContent")
                .expect("output should read"),
            "[object PerformanceNavigationTiming] | true | navigation | true | navigate | 0 | 0 | 0 | 1 | true \
             | function | navigation | navigate | false \
             | obs:navigation:true:true | true | true | true"
        );
    }

    #[test]
    fn scrolling_into_view_keeps_scroll_margin_and_scroll_padding_clear() {
        let mut browser = Browser::new(bundle(
            r##"<style>
            html { scroll-padding-top: 50px } body { margin: 0; font: 16px/20px sans-serif }
            .sp { height: 1000px } #t { height: 20px; scroll-margin-top: 10px; scroll-margin-bottom: 1em }
            #box { height: 200px; overflow: auto; scroll-padding: 20% 0 } #box div { height: 100px } #in { scroll-margin: 5px }
            </style>
            <div class="sp"></div><div id="t"></div><div class="sp"></div>
            <div id="box"><div></div><div></div><div></div><div id="in"></div><div></div><div></div><div></div><div></div></div><div class="sp"></div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const t = document.getElementById('t'), r = [];
                    t.scrollIntoView(); r.push(scrollY);
                    t.scrollIntoView({ block: 'end' }); r.push(scrollY - (1036 - innerHeight));
                    scrollTo(0, 0); location.hash = 't'; r.push(scrollY);
                    const b = document.getElementById('box'); document.getElementById('in').scrollIntoView(); r.push(b.scrollTop);
                    document.getElementById('in').scrollIntoView({ block: 'end' }); r.push(b.scrollTop);
                    r.join(' | ')"#
                )
                .expect("scroll positions should read"),
            "940 | 0 | 940 | 255 | 245"
        );
    }

    #[test]
    fn target_matches_the_element_the_fragment_names() {
        let mut browser = Browser::new(bundle(
            r##"<style>body { margin: 0 } div { height: 10px } :target { height: 30px } #c:target ~ #d { height: 40px }</style>
            <a id="l" href="#b">b</a><a id="m" href="#c">c</a><div id="b"></div><div id="c"></div><div id="d"></div><a name="n"></a>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const h = (id) => document.getElementById(id).getBoundingClientRect().height;
                    const r = [h('b') + ',' + h('c') + ',' + h('d') + ':' + document.querySelectorAll(':target').length];
                    document.getElementById('l').click(); r.push(h('b') + ',' + h('c') + ',' + h('d') + ':' + document.querySelector(':target')?.id + ':' + document.getElementById('b').matches(':target'));
                    document.getElementById('m').click(); r.push(h('b') + ',' + h('c') + ',' + h('d'));
                    location.hash = 'n'; r.push(h('b') + ',' + h('c') + ':' + (document.querySelector(':target') && document.querySelector(':target').name));
                    location.hash = 'zz'; r.push(document.querySelectorAll(':target').length);
                    r.join(' | ')"#
                )
                .expect("targets should read"),
            "10,10,10:0 | 30,10,10:b:true | 10,30,40 | 10,10:n | 0"
        );
    }

    #[test]
    fn fragment_links_scroll_in_place_and_fire_popstate_then_hashchange() {
        let page = r##"<style>* { margin: 0; padding: 0 } a, h2 { display: block; height: 20px }</style>
            <a id="l" href="#b">to b</a><a id="t" href="#">top</a><a id="tp" href="#top">top2</a>
            <a id="enc" href="#%C3%A9">enc</a><div style="height: 2000px"></div><h2 id="b">B</h2>
            <a name="n">named</a><div id="é" style="height: 20px">e</div><div style="height: 2000px"></div>
            <script>
                window.log = ['init:' + history.length];
                addEventListener('load', () => log.push('load:' + scrollY));
                addEventListener('popstate', (e) => log.push('pop:' + location.hash + ':' + e.state));
                addEventListener('hashchange', (e) => log.push('hash:' + e.oldURL.split('/').pop() + '>' + e.newURL.split('/').pop() + ':' + (e instanceof HashChangeEvent)));
            </script>"##;
        let steps = [
            "scrollTo(0, 0); document.getElementById('l').click(); log.push('sync:' + location.hash + ':' + scrollY + ':' + history.length)",
            "scrollTo(0, 0); document.getElementById('l').click(); log.push('same:' + scrollY + ':' + history.length)",
            "location.hash = 'n'; log.push('named:' + scrollY + ':' + history.length)",
            "location.replace('#b'); log.push('repl:' + scrollY + ':' + history.length)",
            "document.getElementById('enc').click(); log.push('enc:' + scrollY)",
            "history.back()",
            "log.push('back:' + location.hash + ':' + scrollY); document.getElementById('tp').click(); log.push('top2:' + scrollY)",
            "scrollTo(0, 500); document.getElementById('t').click(); log.push('top:' + scrollY)",
        ];
        let run = |url: &str| {
            let mut browser = Browser::new(bundle(page));
            browser.set_viewport(
                Size {
                    width: 800.0,
                    height: 600.0,
                },
                1.0,
            );
            browser.navigate(url).expect("page should load");
            browser.advance_time(10).expect("load should finish");
            for step in steps {
                browser.evaluate_script(step).expect("step should run");
                browser.advance_time(10).expect("events should fire");
            }
            browser
                .evaluate_script("log.join(' | ')")
                .expect("log should read")
        };
        assert_eq!(
            run("https://app.ceri.invalid/"),
            "init:1 | load:0 | pop:#b:null | sync:#b:2080:2 | hash:>#b:true | pop:#b:null \
             | same:2080:2 | pop:#n:null | named:2100:3 | hash:#b>#n:true | pop:#b:null \
             | repl:2080:3 | hash:#n>#b:true | pop:#%C3%A9:null | enc:2120 \
             | hash:#b>#%C3%A9:true | pop:#b:null | hash:#%C3%A9>#b:true | back:#b:2080 \
             | pop:#top:null | top2:0 | hash:#b>#top:true | pop::null | top:0 | hash:#top>:true"
        );
        assert!(
            run("https://app.ceri.invalid/#b")
                .starts_with("init:1 | load:2080 | pop:#b:null | sync:#b:2080:1 | pop:#b:null")
        );
    }

    #[test]
    fn a_closed_details_shows_its_summary_alone_until_the_summary_is_clicked() {
        let mut browser = Browser::new(bundle(
            r##"<style>body { font: 16px/20px sans-serif }</style>
            <details id="a"><summary id="sa">Sum <a id="l" href="javascript:void 0">link</a></summary>hidden text<div id="da">inner</div></details>
            <details id="b" open><summary id="sb">Open</summary><div id="db">shown</div></details>
            <details id="c"><summary><button id="k">b</button><span id="s">s</span></summary></details>
            <script>window.log = []; document.getElementById('b').addEventListener('toggle', (e) => log.push('b:' + e.oldState + '>' + e.newState))</script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser
            .evaluate_script(
                r#"document.getElementById('a').addEventListener('toggle', (e) => log.push('a:' + e.oldState + '>' + e.newState));
                const h = (id) => document.getElementById(id).getBoundingClientRect().height;
                window.r = [h('a'), h('b'), h('db'), getComputedStyle(document.getElementById('sa')).display, getComputedStyle(document.getElementById('sa')).listStyleType, getComputedStyle(document.getElementById('sb')).listStyleType];
                document.getElementById('sa').click();
                r.push(document.getElementById('a').open, h('a'), h('da'));
                document.getElementById('b').open = false;
                r.push(h('b'));
                document.getElementById('k').click();
                r.push(document.getElementById('c').open);
                document.getElementById('s').click();
                r.push(document.getElementById('c').open);
                document.getElementById('l').click();
                r.push(document.getElementById('a').open);"#,
            )
            .expect("details should toggle");
        browser.advance_time(50).expect("toggle events should fire");
        assert_eq!(
            browser
                .evaluate_script("r.concat(log.join(',')).join('|')")
                .expect("results should read"),
            "20|40|20|list-item|disclosure-closed|disclosure-open|true|60|20|20|false|true|true|a:closed>open,b:closed>closed"
        );
    }

    #[test]
    fn a_non_scaling_stroke_keeps_its_width_in_a_stretched_svg() {
        let stroke_height = |effect: &str| {
            let mut browser = Browser::new(bundle(&format!(
                r##"<style>body {{ margin: 0 }} svg {{ display: block; width: 100px; height: 40px }}
                path {{ stroke: #f00; stroke-width: 1; fill: none; vector-effect: {effect} }}</style>
                <svg viewBox="0 0 100 2" preserveAspectRatio="none"><path d="M0 1H100" /></svg>"##
            )));
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load");
            let canvas = browser
                .paint(Size {
                    width: 120.0,
                    height: 60.0,
                })
                .unwrap();
            // red over white leaves the green channel short by the row's coverage
            let covered = (0..40)
                .map(|row| {
                    let at = (row * canvas.width() as usize + 50) * 4;
                    f32::from(255 - canvas.rgba_pixels()[at + 1]) / 255.0
                })
                .sum::<f32>();
            (covered * 10.0).round() / 10.0
        };
        // the viewBox stretches twenty times down: a scaling stroke grows with it
        assert_eq!(stroke_height("none"), 20.0);
        assert_eq!(stroke_height("non-scaling-stroke"), 1.0);
    }

    #[test]
    fn computed_width_and_height_are_of_the_box_that_box_sizing_names() {
        let mut browser = Browser::new(bundle(
            r##"<style>div { width: 100px; height: 40px; padding: 10px; border: 2px solid }
            #border { box-sizing: border-box }</style>
            <div id="content"></div><div id="border"></div><p id="status"></p><script>
                const read = (id) => {
                    const style = getComputedStyle(document.getElementById(id));
                    return style.width + " " + style.height;
                };
                document.getElementById("status").textContent = read("content") + ", " + read("border");
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().unwrap();
        let document = document.borrow();
        let status = document.find_element_by_id("status").unwrap();
        assert_eq!(document.text_content(status), "100px 40px, 100px 40px");
    }

    #[test]
    fn computed_border_widths_snap_to_device_pixels_with_or_without_a_box() {
        let mut browser = Browser::new(bundle(
            r##"<style>div { border: 1px solid; border-left-width: 2.5px }</style>
            <div id="shown"></div><div id="hidden" style="display: none"></div>
            <p id="status"></p><script>
                const read = (id) => {
                    const style = getComputedStyle(document.getElementById(id));
                    return style.borderTopWidth + " " + style.borderLeftWidth;
                };
                document.getElementById("status").textContent = read("shown") + ", " + read("hidden");
            </script>"##,
        ));
        browser.set_viewport(
            Size {
                width: 300.0,
                height: 200.0,
            },
            1.5,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().unwrap();
        let document = document.borrow();
        let status = document.find_element_by_id("status").unwrap();
        // one and a half device pixels round down to one, three and three quarters to three
        assert_eq!(
            document.text_content(status),
            "0.666667px 2px, 0.666667px 2px"
        );
    }

    #[test]
    fn computed_display_is_block_level_for_items_floats_and_out_of_flow_boxes() {
        let mut browser = Browser::new(bundle(
            r##"<span id="plain">a</span>
            <div style="display: flex"><span id="item">b</span></div>
            <div style="display: grid"><span id="cell" style="display: inline-flex">c</span></div>
            <span id="float" style="float: left">d</span>
            <span id="absolute" style="position: absolute; display: inline-block">e</span>
            <p id="status"></p><script>
                document.getElementById("status").textContent =
                    ["plain", "item", "cell", "float", "absolute"]
                        .map((id) => getComputedStyle(document.getElementById(id)).display)
                        .join(" ") + " " + getComputedStyle(document.documentElement).display;
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().unwrap();
        let document = document.borrow();
        let status = document.find_element_by_id("status").unwrap();
        assert_eq!(
            document.text_content(status),
            "inline block flex block block block"
        );
    }

    #[test]
    fn animation_frames_come_as_often_as_the_display_refreshes() {
        assert_eq!(
            [30_000, 60_000, 120_000, 144_000, 240_000, 500_000].map(frame_interval),
            [16, 16, 8, 6, 4, 4]
        );
        let frames_in_a_second = |rate: Option<u32>| {
            let mut browser = Browser::new(bundle(
                r##"<p id="count">0</p><script>
                    let count = 0;
                    const frame = () => {
                        document.getElementById("count").textContent = ++count;
                        requestAnimationFrame(frame);
                    };
                    requestAnimationFrame(frame);
                </script>"##,
            ));
            if let Some(rate) = rate {
                browser.set_refresh_rate(rate);
            }
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load");
            for _ in 0..1000 {
                browser.advance_time(1).expect("time should advance");
            }
            let document = browser.document().unwrap();
            let document = document.borrow();
            let count = document.find_element_by_id("count").unwrap();
            document.text_content(count).parse::<u32>().unwrap()
        };
        assert_eq!(frames_in_a_second(None), 62);
        assert_eq!(frames_in_a_second(Some(120_000)), 125);
        assert_eq!(frames_in_a_second(Some(144_000)), 166);
    }

    #[test]
    fn kept_cascades_follow_text_and_style_attributes_where_they_were_written() {
        let filler = "<section><b></b></section>".repeat(40);
        let mut browser = Browser::new(bundle(&format!(
            r##"<style>
                p, i, b {{ display: block; height: 4px; width: 50px; margin: 0 }}
                p:empty {{ width: 10px }}
                p:empty + i {{ width: 44px }}
                #a[style] {{ height: 7px }}
                #a[style] + b {{ width: 33px }}
                div:has(> p:empty) {{ height: 9px }}
            </style>
            <div id="d"><p id="p">z</p><i id="i"></i></div>
            <div><b id="a"></b><b id="b"></b></div>{filler}"##
        )));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let mut seen = |script: &str| {
            browser
                .evaluate_script(&format!(
                    r#"{script};
                    ["p", "i", "b"].map((id) => document.getElementById(id).offsetWidth)
                        .concat(["a", "d"].map((id) => document.getElementById(id).offsetHeight))
                        .join()"#
                ))
                .expect("the script should run")
        };
        let (full, empty) = ("50,50,50,4,8", "10,44,50,4,9");
        assert_eq!(seen("0"), full);
        crate::profile::enable(true);
        let p = r#"document.getElementById("p")"#;
        assert_eq!(seen(&format!("{p}.firstChild.remove()")), empty);
        assert_eq!(seen(&format!(r#"{p}.append("x")"#)), full);
        assert_eq!(seen(&format!(r#"{p}.firstChild.data = """#)), empty);
        assert_eq!(seen(&format!(r#"{p}.firstChild.data = "y""#)), full);
        let a = r#"document.getElementById("a")"#;
        assert_eq!(seen(&format!(r#"{a}.style.color = "red""#)), "50,50,33,7,8");
        assert_eq!(seen(&format!(r#"{a}.removeAttribute("style")"#)), full);
        let phases = crate::profile::phases();
        crate::profile::enable(false);
        let calls = |name: &str| {
            phases
                .iter()
                .find(|phase| phase.0 == name)
                .map_or(0, |phase| phase.3)
        };
        assert_eq!(calls("kept: all cascades dropped"), 0);
        // a recheck build works every kept cascade out again to compare
        assert!(
            cfg!(feature = "recheck") || calls("style: cascade") < 60,
            "{} cascades for six writes that reach a handful of elements among 80 others",
            calls("style: cascade")
        );
    }

    #[test]
    fn a_write_under_a_has_anchor_restyles_through_it_only_when_its_answer_moves() {
        let filler = "<section><b></b></section>".repeat(40);
        let mut browser = Browser::new(bundle(&format!(
            r##"<style>
                b {{ display: block; height: 4px; width: 50px }}
                :not(:has(.flag)) > #b {{ width: 21px }}
                body:has(.flag) section {{ height: 6px }}
            </style>
            <div><b id="b"></b></div><p id="p"></p>{filler}"##
        )));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let mut seen = |script: &str| {
            browser
                .evaluate_script(&format!(
                    r#"{script};
                    [document.getElementById("b").offsetWidth,
                        document.querySelector("section").offsetHeight].join()"#
                ))
                .expect("the script should run")
        };
        let add = |class: &str| {
            format!(
                r#"document.getElementById("p").append(Object.assign(document.createElement("u"), {{ className: "{class}" }}))"#
            )
        };
        assert_eq!(seen("0"), "21,4");
        // the first write finds no answers kept, so it is the second that shows what is spared
        assert_eq!(seen(&add("plain")), "21,4");
        crate::profile::enable(true);
        assert_eq!(seen(&add("plain")), "21,4");
        let spared = crate::profile::phases();
        assert_eq!(seen(&add("flag")), "21,6");
        assert_eq!(seen(r#"document.querySelector(".flag").remove()"#), "21,4");
        // a class written on an element already there moves the answer through the noted change
        assert_eq!(
            seen(r#"document.querySelector("u").className = "flag""#),
            "21,6"
        );
        assert_eq!(
            seen(r#"document.querySelector("u").className = """#),
            "21,4"
        );
        crate::profile::enable(false);
        let cascades = spared
            .iter()
            .find(|phase| phase.0 == "style: cascade")
            .map_or(0, |phase| phase.3);
        // a recheck build works every kept cascade out again to compare
        assert!(
            cfg!(feature = "recheck") || cascades < 20,
            "{cascades} cascades for one element added where no :has() answer moved"
        );
    }

    #[test]
    fn an_element_holding_only_text_of_no_length_is_empty() {
        let mut browser = Browser::new(bundle(
            r##"<style>p { display: block; margin: 0; height: 4px; width: 50px } p:empty { width: 10px }</style>
            <p id="none"></p><p id="comment"><!-- c --></p><p id="space"> </p><p id="text"></p>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let widths = browser
            .evaluate_script(
                r#"document.getElementById("text").append("");
                ["none", "comment", "space", "text"].map((id) => document.getElementById(id).offsetWidth).join()"#,
            )
            .expect("the script should run");
        assert_eq!(widths, "10,10,50,10");
    }

    #[test]
    fn a_checked_box_moves_a_has_answer_kept_from_a_write() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                b { display: block; height: 4px; width: 50px }
                div:has(input:checked) > b { width: 21px }
            </style>
            <div><b id="b"></b><input type="checkbox" id="box"></div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let mut width = |script: &str| {
            browser
                .evaluate_script(&format!(
                    r#"{script}; document.getElementById("b").offsetWidth"#
                ))
                .expect("the script should run")
        };
        let append = r#"document.querySelector("div").append(document.createElement("i"))"#;
        assert_eq!(width(append), "50");
        assert_eq!(width(append), "50");
        assert_eq!(
            width(r#"document.getElementById("box").checked = true"#),
            "21"
        );
        assert_eq!(width(append), "21");
        assert_eq!(width(r#"document.getElementById("box").remove()"#), "50");
    }

    #[test]
    fn custom_properties_are_kept_beside_a_shadow_root_and_a_registered_property() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                @property --gap { syntax: "<length>"; inherits: true; initial-value: 3px }
                .wide { --gap: 9px }
                b { display: block; height: 4px; width: var(--gap) }
            </style>
            <div id="plain"></div><section id="at"><b id="b"></b></section><div id="host"></div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let mut seen = |script: &str| {
            browser
                .evaluate_script(&format!(
                    r#"{script}; document.getElementById("b").offsetWidth + "," + inner.offsetWidth"#
                ))
                .expect("the script should run")
        };
        let shadow = r#"globalThis.root = document.getElementById("host").attachShadow({ mode: "open" });
            root.innerHTML = "<style>:host { --gap: 5px } u { display: block; width: var(--gap); height: 2px }</style><u></u>";
            globalThis.inner = root.querySelector("u")"#;
        assert_eq!(seen(shadow), "3,5");
        crate::profile::enable(true);
        assert_eq!(
            seen(r#"document.getElementById("plain").textContent = "a""#),
            "3,5"
        );
        assert_eq!(
            seen(r#"document.getElementById("plain").className = "other""#),
            "3,5"
        );
        let spared = crate::profile::phases();
        assert_eq!(
            seen(r#"document.getElementById("at").className = "wide""#),
            "9,5"
        );
        assert_eq!(
            seen(r#"root.querySelector("style").textContent += ":host { --gap: 7px }""#),
            "9,7"
        );
        // the document's rule wins over the shadow tree's :host
        assert_eq!(
            seen(r#"document.getElementById("host").className = "wide""#),
            "9,9"
        );
        crate::profile::enable(false);
        let again = spared
            .iter()
            .find(|phase| phase.0 == "style: custom properties worked out again")
            .map_or(0, |phase| phase.3);
        assert_eq!(
            again, 0,
            "writes that declare nothing worked the properties out again"
        );
    }

    #[test]
    fn custom_properties_are_kept_when_has_moves_only_rules_that_declare_none() {
        let page = |rule: &str| {
            let mut browser = Browser::new(bundle(&format!(
                r##"<style>
                    :root {{ --w: 10px }}
                    {rule}
                    b {{ display: block; height: 4px; width: var(--w) }}
                </style>
                <div id="plain"></div><section><b id="b"></b></section>"##
            )));
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load");
            browser
        };
        let seen = |browser: &mut Browser, script: &str| {
            browser
                .evaluate_script(&format!(
                    r#"{script}; document.getElementById("b").offsetWidth + "," + document.getElementById("b").offsetHeight"#
                ))
                .expect("the script should run")
        };
        let again = || {
            crate::profile::phases()
                .iter()
                .find(|phase| phase.0 == "style: custom properties worked out again")
                .map_or(0, |phase| phase.3)
        };
        let toggle = r#"document.getElementById("plain").classList.toggle("on")"#;

        let mut browser = page("html:has(.on) b { height: 6px }");
        assert_eq!(seen(&mut browser, "0"), "10,4");
        crate::profile::enable(true);
        assert_eq!(seen(&mut browser, toggle), "10,6");
        assert_eq!(seen(&mut browser, toggle), "10,4");
        assert_eq!(again(), 0, "a :has() rule declaring nothing cost a pass");
        crate::profile::enable(false);

        // a rule that declares one through :has() is still followed
        let mut browser = page("html:has(.on) section { --w: 30px }");
        assert_eq!(seen(&mut browser, "0"), "10,4");
        assert_eq!(seen(&mut browser, toggle), "30,4");
        assert_eq!(seen(&mut browser, toggle), "10,4");

        // once the :has() answer is known, elements added that leave it alone cost no pass
        let append = r#"document.getElementById("plain").append(document.createElement("i"))"#;
        assert_eq!(seen(&mut browser, append), "10,4");
        crate::profile::enable(true);
        assert_eq!(seen(&mut browser, append), "10,4");
        assert_eq!(seen(&mut browser, append), "10,4");
        assert_eq!(
            again(),
            0,
            "an added element that moved no :has() answer cost a pass"
        );
        crate::profile::enable(false);
        assert_eq!(
            seen(
                &mut browser,
                r#"document.querySelector("i").className = "on""#
            ),
            "30,4"
        );
    }

    #[test]
    fn kept_custom_properties_follow_style_attribute_and_empty_rules() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                :root { --w: 10px }
                #t[style*="wide"] { --w: 30px }
                #e:empty + #t { --w: 20px }
                #f:empty { --v: 40px }
                b, #f { display: block; height: 4px; width: var(--w) }
                #f { width: var(--v, 5px) }
            </style>
            <div id="plain"></div><p id="e">x</p><section id="t"><b id="b"></b></section>
            <div id="f">y</div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let mut seen = |script: &str| {
            browser
                .evaluate_script(&format!(
                    r#"{script}; document.getElementById("b").offsetWidth + "," + document.getElementById("f").offsetWidth"#
                ))
                .expect("the script should run")
        };
        assert_eq!(seen("0"), "10,5");
        crate::profile::enable(true);
        let quiet = [
            r#"document.getElementById("plain").textContent = "a""#,
            r#"document.getElementById("plain").style.color = "red""#,
        ];
        for script in quiet {
            assert_eq!(seen(script), "10,5");
        }
        let spared = crate::profile::phases();
        let steps = [
            (
                r#"document.getElementById("t").style.color = "red""#,
                "10,5",
            ),
            (
                r#"document.getElementById("t").style.cssText = "--k: wide""#,
                "30,5",
            ),
            (
                r#"document.getElementById("t").removeAttribute("style")"#,
                "10,5",
            ),
            (
                r#"document.getElementById("e").firstChild.data = """#,
                "20,5",
            ),
            (
                r#"document.getElementById("e").firstChild.data = "y""#,
                "10,5",
            ),
            (
                r#"document.getElementById("e").firstChild.remove()"#,
                "20,5",
            ),
            (
                r#"document.getElementById("e").append(document.createElement("i"))"#,
                "10,5",
            ),
            (r#"document.getElementById("e").textContent = """#, "20,5"),
            (
                r#"document.getElementById("f").firstChild.remove()"#,
                "20,40",
            ),
            (r#"document.getElementById("f").append("z")"#, "20,5"),
            (
                r#"document.getElementById("f").firstChild.data = """#,
                "20,40",
            ),
        ];
        for (script, expected) in steps {
            assert_eq!(seen(script), expected, "after {script}");
        }
        crate::profile::enable(false);
        let again = spared
            .iter()
            .find(|phase| phase.0 == "style: custom properties worked out again")
            .map_or(0, |phase| phase.3);
        assert_eq!(
            again, 0,
            "writes no declaring rule reads worked the properties out again"
        );
    }

    #[test]
    fn registered_lengths_read_a_font_size_set_through_the_elements_own_property() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                @property --len { syntax: "<length>"; inherits: true; initial-value: 0px }
                #p { --fs: 20px; font-size: var(--fs) }
                #q { font-size: var(--fs) }
                b { display: block; height: 4px; --len: 2em; width: var(--len) }
            </style>
            <div id="p"><b id="a"></b><div id="q"><b id="c"></b></div></div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"[document.getElementById("a").offsetWidth, document.getElementById("c").offsetWidth].join()"#
                )
                .expect("the script should run"),
            "40,40"
        );
    }

    #[test]
    fn elements_name_the_window_by_id_and_by_the_name_of_embeds_forms_images_and_objects() {
        let mut browser = Browser::new(bundle(
            r##"<div id="one"></div><div id="dup"></div><span id="dup"></span><img name="pic">
            <div name="plain"></div><form name="f"></form><div id="alert"></div>
            <div id="shadowed"></div><div id="gone"></div><div id="assigned"></div><div id="later"></div>
            <script>var shadowed;</script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const r = [];
                    r.push(one === document.getElementById("one"), window.one === one, "one" in window);
                    r.push(dup.length, dup[1].tagName, Object.prototype.toString.call(dup));
                    r.push(window.pic && pic.tagName, typeof plain, f.tagName);
                    r.push(typeof alert, typeof shadowed);
                    document.getElementById("gone").remove();
                    r.push(typeof gone, "gone" in window);
                    assigned = 5;
                    r.push(assigned);
                    document.getElementById("later").id = "renamed";
                    r.push(typeof later, typeof renamed, typeof nothingHere, Object.keys(window).includes("one"));
                    typeof fresh;
                    const i = document.createElement("i");
                    i.id = "fresh";
                    document.documentElement.append(i);
                    r.push(typeof fresh);
                    pic.name = "pic2";
                    r.push(typeof pic, window.pic2 && pic2.tagName);
                    r.join("|")"#
                )
                .expect("the script should run"),
            "true|true|true|2|SPAN|[object HTMLCollection]|IMG|undefined|FORM|function|undefined|undefined|false|5|undefined|object|undefined|false|object|undefined|IMG"
        );
    }

    #[test]
    fn named_elements_follow_bulk_tree_writes_and_leave_window_members_alone() {
        let mut browser = Browser::new(bundle(
            r##"<div id="box"><span id="a1"></span></div><div id="dst"></div><div id="host"></div>
            <template><i id="intpl"></i></template><svg><rect id="svgr"></rect></svg>
            <div id="status"></div><div id="event"></div><div id="close"></div><div id="stop"></div>
            <nav id="navigation"></nav><div id="toolbar"></div>
            <script>function stop() { return "mine"; }</script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const r = [];
                    const box = document.getElementById("box");
                    typeof a1;
                    box.innerHTML = "";
                    r.push(typeof a1);
                    box.innerHTML = '<b id="b1"></b>';
                    r.push(typeof b1);
                    box.textContent = "";
                    r.push(typeof b1);
                    box.insertAdjacentHTML("beforeend", '<b id="b2"></b>');
                    r.push(typeof b2);
                    box.replaceChildren();
                    r.push(typeof b2);
                    box.innerHTML = '<b id="b3"></b>';
                    typeof b3;
                    box.firstChild.outerHTML = '<b id="b4"></b>';
                    r.push(typeof b3, typeof b4);
                    const b = document.getElementById("b4");
                    b.setAttribute("id", "b5");
                    r.push(typeof b4, typeof b5);
                    b.toggleAttribute("id");
                    r.push(typeof b5);
                    b.id = "b6";
                    document.getElementById("dst").append(b);
                    r.push(typeof b6);
                    document.getElementById("host").attachShadow({ mode: "open" }).innerHTML = '<i id="inshadow"></i>';
                    r.push(typeof inshadow, typeof intpl, typeof svgr);
                    r.push(typeof status, typeof event, typeof close, stop(), "focus" in window);
                    r.push(window.navigation === document.getElementById("navigation"), window.toolbar === document.getElementById("toolbar"), "onhashchange" in window, window.onpopstate);
                    onpopstate = 5;
                    r.push(window.onpopstate, "oncopy" in window, "ondragstart" in document.body, "onanimationcancel" in document, "onscrollend" in window);
                    r.join("|")"#
                )
                .expect("the script should run"),
            "undefined|object|undefined|object|undefined|undefined|object|undefined|object|undefined|object|undefined|undefined|object|string|undefined|function|mine|true|false|false|true|||false|true|true|false"
        );
    }

    #[test]
    fn a_font_size_reads_the_elements_own_properties_and_falls_back_from_a_cycle() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                @property --len { syntax: "<length>"; inherits: false; initial-value: 0px }
                @property --size { syntax: "<length>"; inherits: true; initial-value: 16px }
                div { height: 2px; --len: 2em; width: var(--len) }
                #p { --fs: 20px; font-size: var(--fs) }
                #q { --size: 25px; font-size: var(--size) }
                #r { --size: 2em; font-size: var(--size); --len: 1em }
            </style>
            <div id="p"></div><div id="q"></div><div id="r"></div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(
                    r#"const r = document.getElementById("r");
                    [...document.querySelectorAll("div")].map(div => div.offsetWidth)
                        .concat(getComputedStyle(r).fontSize, getComputedStyle(r).getPropertyValue("--size")).join()"#
                )
                .expect("the script should run"),
            "40,50,16,16px,16px"
        );
    }

    #[test]
    fn kept_registered_lengths_follow_the_viewport() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                @property --len { syntax: "<length>"; inherits: false; initial-value: 0px }
                b { display: block; height: 4px; --len: 10vw; width: var(--len) }
            </style>
            <b></b><b></b><b></b>"##,
        ));
        let mut widths = Vec::new();
        for width in [400.0, 600.0, 400.0] {
            browser.set_viewport(
                Size {
                    width,
                    height: 300.0,
                },
                1.0,
            );
            if widths.is_empty() {
                browser
                    .navigate("https://app.ceri.invalid/")
                    .expect("page should load");
            }
            widths.push(
                browser
                    .evaluate_script(
                        r#"[...document.querySelectorAll("b")].map(b => b.offsetWidth).join()"#,
                    )
                    .expect("the script should run"),
            );
        }
        assert_eq!(widths, ["40,40,40", "60,60,60", "40,40,40"]);
    }

    #[test]
    fn kept_registered_values_follow_a_rewritten_registration() {
        let mut browser = Browser::new(bundle(
            r##"<style id="reg">@property --len { syntax: "<length>"; inherits: false; initial-value: 5px }</style>
            <style>b { display: block; height: 4px; --len: red; width: var(--len) }</style>
            <b></b><b></b>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let mut seen = |script: &str| {
            browser
                .evaluate_script(&format!(
                    r#"{script}; [...document.querySelectorAll("b")].map(b => b.offsetWidth).join()"#
                ))
                .expect("the script should run")
        };
        assert_eq!(seen("0"), "5,5");
        let rewrite = r#"const reg = document.getElementById("reg"); reg.textContent = reg.textContent.replace("5px", "7px")"#;
        assert_eq!(seen(rewrite), "7,7");
    }

    #[test]
    fn kept_custom_properties_follow_what_a_registration_reads() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                @property --own { syntax: "<length>"; inherits: false; initial-value: 3px }
                @property --em { syntax: "<length>"; inherits: true; initial-value: 0px }
                #parent { --own: 9px }
                #sized { --em: 2em; font-size: 10px }
                b { display: block; height: 4px }
                #parent b { width: var(--own) }
                #sized b { width: var(--em) }
            </style>
            <div id="parent"></div><div id="sized"><b id="em"></b></div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let mut read = |script: &str| {
            browser
                .evaluate_script(script)
                .expect("the script should run")
        };
        assert_eq!(read(r#"document.getElementById("em").offsetWidth"#), "20");
        // a child added under a parent that declares a property which does not inherit
        assert_eq!(
            read(
                r#"const child = document.createElement("b");
                document.getElementById("parent").append(child);
                child.offsetWidth"#
            ),
            "3"
        );
        assert_eq!(
            read(
                r#"document.getElementById("sized").style.fontSize = "20px";
                document.getElementById("em").offsetWidth"#
            ),
            "40"
        );
    }

    #[test]
    fn kept_cascades_follow_classes_siblings_hover_and_inline_style() {
        let mut browser = Browser::new(bundle(
            r##"<style>#box { width: 50px; height: 20px } .wide #box { width: 70px }
            #box:hover { width: 90px } p + #box { width: 30px }</style>
            <main id="main"><div id="box"></div></main>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 320.0,
            height: 180.0,
        };
        fn width_of(layout: &crate::layout::LayoutBox, node: NodeId) -> Option<f32> {
            if layout.node == node {
                return Some(layout.rect.width);
            }
            layout
                .children
                .iter()
                .find_map(|child| width_of(child, node))
        }
        let document = browser.document().unwrap();
        let find = |id: &str| document.borrow().find_element_by_id(id).unwrap();
        let (main, target) = (find("main"), find("box"));
        let width =
            |browser: &Browser| width_of(&browser.layout(viewport).unwrap().root, target).unwrap();
        assert_eq!(width(&browser), 50.0);
        document
            .borrow_mut()
            .set_attribute(main, "class", "wide".to_string());
        assert_eq!(width(&browser), 70.0);
        browser
            .dispatch_at(viewport, 10.0, 10.0, "pointermove")
            .expect("pointer move should dispatch");
        assert_eq!(width(&browser), 90.0);
        document
            .borrow_mut()
            .set_style_property(target, "width", "110px".to_string());
        assert_eq!(width(&browser), 110.0);
        document
            .borrow_mut()
            .set_style_property(target, "width", "120px".to_string());
        assert_eq!(width(&browser), 120.0);
        document.borrow_mut().remove_attribute(target, "style");
        assert_eq!(width(&browser), 90.0);
        browser
            .dispatch_at(viewport, 300.0, 170.0, "pointermove")
            .expect("pointer move should dispatch");
        assert_eq!(width(&browser), 70.0);
        document.borrow_mut().remove_attribute(main, "class");
        assert_eq!(width(&browser), 50.0);
        let paragraph = document.borrow_mut().create_element("p");
        document
            .borrow_mut()
            .insert_before(main, paragraph, Some(target))
            .expect("the paragraph should insert");
        assert_eq!(width(&browser), 30.0);
    }

    #[test]
    fn persistent_storage_rewrites_its_file_only_when_the_store_changed() {
        let storage_root = std::env::temp_dir().join(format!(
            "ceri-engine-storage-unchanged-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock should be after the epoch")
                .as_nanos()
        ));
        let file = storage_root.join("storage.bin");
        let mut browser = Browser::new(bundle(
            r##"<button id="go" style="display: block; width: 120px; height: 40px">save</button><script>
                document.getElementById("go").addEventListener("click", () => {
                    localStorage.setItem("token", "saved");
                });
            </script>"##,
        ))
        .with_storage_directory(&storage_root)
        .expect("persistent storage should initialize");
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert!(file.is_file());
        std::fs::remove_file(&file).expect("snapshot should be removable");
        browser.pump().expect("idle pump should succeed");
        assert!(!file.exists(), "an unchanged store should not be rewritten");
        let viewport = Size {
            width: 320.0,
            height: 180.0,
        };
        assert!(
            browser
                .click_at(viewport, 10.0, 10.0)
                .expect("click should dispatch")
        );
        assert!(file.is_file(), "a changed store should be written");
        let saved = std::fs::read(&file).expect("snapshot should be readable");
        assert!(saved.windows(5).any(|bytes| bytes == b"saved"));
        drop(browser);
        std::fs::remove_dir_all(&storage_root).expect("test storage should be cleaned up");
    }

    #[test]
    fn browser_dispatches_coordinate_clicks_to_positioned_overlays() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                #stage { position: relative; width: 200px; height: 100px; margin: 0; }
                #overlay { position: absolute; left: 30px; top: 20px; width: 40px; height: 20px; margin: 0; }
                #status { margin: 0; }
            </style>
            <div id="stage"><button id="overlay">run</button><p id="status">idle</p></div>
            <script>
                document.getElementById("overlay").addEventListener("click", () => {
                    document.getElementById("status").textContent = "overlay clicked";
                });
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert!(
            browser
                .click_at(
                    Size {
                        width: 320.0,
                        height: 180.0,
                    },
                    35.0,
                    25.0,
                )
                .expect("overlay click should dispatch")
        );
        let document = browser.document().unwrap();
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status element should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("overlay clicked")
        );
    }

    #[test]
    fn browser_hits_relative_offsets_and_z_order_at_visual_coordinates() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                #relative { position: relative; left: 30px; top: 10px; display: block; width: 40px; height: 20px; margin: 0; z-index: 1; }
                #low { position: absolute; left: 100px; top: 20px; width: 40px; height: 20px; margin: 0; z-index: 1; background: #ff0000; }
                #high { position: absolute; left: 100px; top: 20px; width: 40px; height: 20px; margin: 0; z-index: 2; background: #0000ff; }
            </style>
            <button id="relative">relative</button>
            <div id="low"></div>
            <button id="high">high</button>
            <p id="status">idle</p>
            <script>
                document.getElementById("relative").addEventListener("click", () => {
                    document.getElementById("status").textContent = "relative";
                });
                document.getElementById("low").addEventListener("click", () => {
                    document.getElementById("status").textContent = "low";
                });
                document.getElementById("high").addEventListener("click", () => {
                    document.getElementById("status").textContent = "high";
                });
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert!(
            browser
                .click_at(
                    Size {
                        width: 240.0,
                        height: 120.0,
                    },
                    35.0,
                    15.0,
                )
                .expect("relative visual click should dispatch")
        );
        let document = browser.document().unwrap();
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("relative")
        );
        assert!(
            browser
                .click_at(
                    Size {
                        width: 240.0,
                        height: 120.0,
                    },
                    110.0,
                    25.0,
                )
                .expect("top z-index click should dispatch")
        );
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("high")
        );
    }

    #[test]
    fn browser_keeps_nested_stacking_contexts_atomic_for_paint_and_input() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                #low { position: relative; z-index: 1; width: 30px; height: 30px; margin: 0; background: #ff0000; }
                #low-child { position: absolute; left: 0; top: 0; width: 30px; height: 30px; margin: 0; z-index: 100; background: #0000ff; }
                #high { position: relative; z-index: 2; top: -30px; width: 30px; height: 30px; margin: 0; background: #00ff00; }
            </style>
            <div id="low"><div id="low-child"></div></div>
            <button id="high">high</button>
            <p id="status">idle</p>
            <script>
                document.getElementById("low-child").addEventListener("click", () => {
                    document.getElementById("status").textContent = "low";
                });
                document.getElementById("high").addEventListener("click", () => {
                    document.getElementById("status").textContent = "high";
                });
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("stacking page should load");
        let viewport = Size {
            width: 80.0,
            height: 80.0,
        };
        let canvas = browser.paint(viewport).expect("stacking page should paint");
        // below the button's label, where only its background shows
        let pixel = &canvas.rgba_pixels()[(27 * canvas.width() as usize + 4) * 4..];
        assert_eq!(&pixel[..4], &[0, 255, 0, 255]);
        assert!(
            browser
                .click_at(viewport, 10.0, 10.0)
                .expect("stacking click should dispatch")
        );
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("high")
        );
    }

    #[test]
    fn font_face_rules_load_woff2_faces_relative_to_their_stylesheet() {
        let mut resources = bundle(
            r##"<link rel="stylesheet" href="/styles/fonts.css">
            <style>body { margin: 0 } .test { font-family: "Ceri Web"; font-size: 20px; display: inline-block }</style>
            <div><span class="test" id="web">A A</span><span class="test" id="missing" style="font-family: Nowhere">A A</span></div>
            <p id="status">idle</p>
            <script>
                document.getElementById("status").textContent = [
                    document.getElementById("web").getBoundingClientRect().width,
                    document.getElementById("missing").getBoundingClientRect().width,
                ].join(",");
            </script>"##,
        );
        resources
            .insert(
                "/styles/fonts.css",
                "text/css",
                b"@font-face { font-family: 'Ceri Web'; src: url(missing.woff2) format('woff2'), url(../fonts/ceri-test.woff2) format('woff2'); }"
                    .to_vec(),
            )
            .expect("stylesheet should be accepted");
        let font = std::fs::read(format!(
            "{}/tests/fixtures/fonts/ceri-test.woff2",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("fixture font should exist");
        resources
            .insert("/fonts/ceri-test.woff2", "font/woff2", font)
            .expect("font should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        // two 600 unit letters and a 300 unit space at 20px from the web font; a family with
        // no face borrows the web font's letters and keeps the builtin space
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("30,36")
        );
    }

    #[test]
    fn font_faces_added_from_script_style_text() {
        let mut resources = bundle(
            r##"<html><body style="margin: 0; font: 20px/30px monospace"><span id="before" style="font-family: 'Script Face', monospace">ABAB</span><br><span id="after" style="font-family: 'Script Face', monospace">ABAB</span><p id="status">idle</p><script>
                const width = (id) => Math.round(document.getElementById(id).getBoundingClientRect().width);
                const fallback = width("before");
                const face = new FontFace("Script Face", "url(/fonts/ceri-test.woff2) format('woff2')");
                const seen = [face.status, document.fonts.has(face), document.fonts.check("20px 'Script Face'")];
                face.load().then((loaded) => {
                    document.fonts.add(loaded);
                    seen.push(loaded === face, face.status, document.fonts.size, document.fonts.has(face), document.fonts.check("20px 'Script Face'"));
                    seen.push(width("after") !== fallback);
                    const broken = new FontFace("Broken", new Uint8Array([1, 2, 3]));
                    seen.push(broken.status);
                    return document.fonts.ready;
                }).then((set) => {
                    seen.push(set === document.fonts, document.fonts.status);
                    document.getElementById("status").textContent = seen.join(",");
                });
            </script></body></html>"##,
        );
        let font = std::fs::read(format!(
            "{}/tests/fixtures/fonts/ceri-test.woff2",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("fixture font should exist");
        resources
            .insert("/fonts/ceri-test.woff2", "font/woff2", font)
            .expect("font should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser.advance_time(1).expect("tasks should run");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("unloaded,false,true,true,loaded,1,true,true,true,error,true,loaded")
        );
    }

    #[test]
    fn text_gate_page_paints_web_fonts_shaping_colour_decoration_and_wrapping() {
        let mut resources = bundle(
            r##"<html><head><style>
                @font-face { font-family: "Ceri Web"; src: url(/fonts/ceri-test.woff2) format("woff2") }
                @font-face { font-family: "Ceri Color"; src: url(/fonts/ceri-color.ttf) }
                body { margin: 0; background: #ffffff; color: #000000; font: 20px/30px "Ceri Web" }
                .row { position: absolute; left: 0; height: 30px; white-space: nowrap }
                .box { display: inline-block }
            </style></head><body>
            <div class="row" style="top: 0"><span class="box" id="liga">fi</span></div>
            <div class="row" style="top: 30px"><span class="box" id="spaced" style="letter-spacing: 0.01px">fi</span></div>
            <div class="row" style="top: 60px"><span class="box" id="kern">AB</span></div>
            <div class="row" style="top: 90px; font-family: 'Ceri Color'; color: #0000ff">&#x263A;&#xFE0F;</div>
            <div class="row" style="top: 120px"><span style="text-decoration: underline #ff0000; text-shadow: 3px 3px 0 #00ff00">AB</span></div>
            <div class="row" id="cut" style="top: 160px; width: 60px; overflow: hidden; text-overflow: ellipsis">ABABABABAB</div>
            <div style="position: absolute; top: 200px; left: 0; width: 300px">
                <span class="box" id="collapsed">A   A</span>
                <span class="box" id="pre" style="white-space: pre">A   A</span>
                <div id="prewrap" style="white-space: pre-wrap; width: 40px">AA AA</div>
                <div id="preline" style="white-space: pre-line">A
A</div>
                <div id="url" style="width: 50px; overflow-wrap: anywhere">AAAAAAAAAAAAAAAA</div>
                <div id="nowrapurl" style="width: 50px">AAAAAAAAAAAAAAAA</div>
            </div>
            <p id="status" style="position: absolute; top: 600px">idle</p>
            <script>
                const rect = (id) => document.getElementById(id).getBoundingClientRect();
                document.getElementById("status").textContent = [
                    rect("liga").width, rect("spaced").width, rect("kern").width,
                    rect("collapsed").width, rect("pre").width,
                    rect("prewrap").height, rect("preline").height,
                    rect("url").height, rect("nowrapurl").height,
                ].map((value) => Math.round(value)).join(",");
            </script></body></html>"##,
        );
        for name in ["ceri-test.woff2", "ceri-color.ttf"] {
            let font = std::fs::read(format!(
                "{}/tests/fixtures/fonts/{name}",
                env!("CARGO_MANIFEST_DIR")
            ))
            .expect("fixture font should exist");
            resources
                .insert(&format!("/fonts/{name}"), "font/ttf", font)
                .expect("font should be accepted");
        }
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        {
            let document = browser.document().expect("document should exist");
            let document = document.borrow();
            let status = document.find_element_by_id("status").expect("status");
            // the fi ligature is 700 units against 600 + 600 spaced apart, AB kerns by 100, pre
            // keeps the three spaces that collapse elsewhere, pre-wrap and pre-line and
            // overflow-wrap give two, two and four lines, and an unbreakable word stays on one
            assert_eq!(
                document.element_text_content(status).as_deref(),
                Some("14,24,22,30,42,60,60,120,30")
            );
        }
        let canvas = browser
            .paint(Size {
                width: 320.0,
                height: 640.0,
            })
            .expect("page should paint");
        let width = canvas.width() as usize;
        let pixel = |x: usize, y: usize| {
            let index = (y * width + x) * 4;
            let rgba = &canvas.rgba_pixels()[index..index + 3];
            [rgba[0], rgba[1], rgba[2]]
        };
        let dark_columns = |top: usize| {
            (0..40)
                .filter(|&x| {
                    (top..top + 30)
                        .any(|y| pixel(x, y).iter().map(|&c| u32::from(c)).sum::<u32>() < 384)
                })
                .collect::<Vec<_>>()
        };
        // the ligature's bar runs unbroken over both letters; spaced apart the i stands alone
        let ligature = dark_columns(0);
        let spaced = dark_columns(30);
        assert_ne!(ligature, spaced, "ligatures change the painted glyphs");
        assert!(ligature.iter().all(|&x| x < 14) && spaced.iter().any(|&x| x >= 14));
        assert!(
            dark_columns(60).iter().all(|&x| x < 22),
            "kerned glyphs paint inside their advance"
        );
        let has = |top: usize, bottom: usize, color: [u8; 3]| {
            (top..bottom).any(|y| (0..60).any(|x| pixel(x, y) == color))
        };
        assert!(
            has(90, 120, [255, 0, 0]),
            "the colour glyph paints its palette red"
        );
        assert!(
            has(90, 120, [0, 0, 255]),
            "and its foreground layer in the text colour"
        );
        assert!(has(120, 160, [255, 0, 0]), "the underline paints");
        assert!(has(120, 160, [0, 255, 0]), "the shadow paints");
        let layout = browser
            .layout(Size {
                width: 320.0,
                height: 640.0,
            })
            .expect("page should lay out");
        let mut stack = vec![&layout.root];
        let mut ellipsis = false;
        while let Some(layout_box) = stack.pop() {
            ellipsis |= layout_box
                .text
                .iter()
                .any(|run| run.text.ends_with('\u{2026}'));
            stack.extend(layout_box.children.iter().map(|child| &**child));
        }
        assert!(ellipsis, "the clipped nowrap row ends in an ellipsis");
        assert!(
            (160..190).all(|y| (60..120).all(|x| pixel(x, y) == [255, 255, 255])),
            "nothing paints past the clipped row"
        );
    }

    #[test]
    fn ceri_invokes_allowed_commands_rejects_denied_ones_and_hears_host_events() {
        use crate::bridge::{
            Capabilities, CommandCall, CommandError, CommandReply, CommandRouter, Grant,
        };

        #[derive(Default)]
        struct Router {
            calls: RefCell<Vec<CommandCall>>,
            later: RefCell<Option<CommandReply>>,
            events: RefCell<Vec<String>>,
        }

        impl CommandRouter for Router {
            fn invoke(&self, call: CommandCall, reply: CommandReply) {
                match call.command.as_str() {
                    "greet" => reply.send(Ok(format!("{{\"echo\":{}}}", call.payload))),
                    "upload" => reply.send(Ok(format!(
                        "\"{:?} {} {}\"",
                        call.body,
                        call.header("clip").unwrap_or_default(),
                        call.header("at").unwrap_or_default()
                    ))),
                    "slow" => *self.later.borrow_mut() = Some(reply),
                    other => reply.send(Err(CommandError::unknown(other))),
                }
                self.calls.borrow_mut().push(call);
            }

            fn event(&self, window: &str, name: &str, payload: &str) {
                self.events
                    .borrow_mut()
                    .push(format!("{window}:{name}:{payload}"));
            }
        }

        let router = Rc::new(Router::default());
        let capabilities = Capabilities::new(vec![Grant {
            windows: vec!["main".to_string()],
            origins: vec![APP_ORIGIN.to_string()],
            commands: vec![
                "greet".to_string(),
                "slow".to_string(),
                "missing".to_string(),
                "upload".to_string(),
            ],
        }]);
        let mut browser = Browser::new(bundle(
            r##"<p id="status"></p><button id="stop">stop</button>
            <script>
                const log = (line) => { document.getElementById("status").textContent += line + "|"; };
                log(window.ceri.windowLabel + ":" + (window.ceri === window.ceri));
                window.ceri.invoke("greet", { name: "ceri" }).then((reply) => log("greet:" + reply.echo.name));
                window.ceri.invoke("slow").then((reply) => log("slow:" + reply));
                window.ceri.invoke("delete").catch((error) => log(error.name + ":" + error.code));
                window.ceri.invoke("missing").catch((error) => log("missing:" + error.code));
                window.ceri.invoke("upload", new Uint8Array([1, 2, 255]).subarray(1), { headers: { Clip: "a%20b", at: 5 } }).then((reply) => log("upload:" + reply));
                window.ceri.invoke("upload", new Uint8Array([9]).buffer).then((reply) => log("buffer:" + reply));
                window.ceri.listen("tick", (event) => log("tick:" + event.payload.n)).then((unlisten) => document.getElementById("stop").addEventListener("click", unlisten));
                window.ceri.emit("ready", [1]);
            </script>"##,
        ))
        .with_host_bridge(crate::script::HostBridge::new(
            router.clone(),
            capabilities,
            "main",
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let status = |browser: &Browser| {
            let document = browser.document().expect("document");
            let document = document.borrow();
            let status = document.find_element_by_id("status").expect("status");
            document.element_text_content(status).unwrap_or_default()
        };
        assert_eq!(
            status(&browser),
            "main:true|greet:ceri|CeriBridgeError:denied|missing:unknown-command|upload:Some([2, 255]) a%20b 5|buffer:Some([9])  |"
        );
        let calls = router.calls.borrow().clone();
        assert_eq!(calls.len(), 5, "a denied command never reaches the router");
        assert_eq!(calls[0].origin, APP_ORIGIN);
        assert_eq!(calls[0].payload, "{\"name\":\"ceri\"}");
        assert_eq!((&calls[0].body, calls[0].headers.len()), (&None, 0));
        assert_eq!(calls[1].payload, "{}");
        assert_eq!(calls[3].payload, "null");
        assert_eq!(
            calls[3].headers,
            [
                ("clip".to_string(), "a%20b".to_string()),
                ("at".to_string(), "5".to_string())
            ]
        );
        assert_eq!(*router.events.borrow(), ["main:ready:[1]"]);
        router
            .later
            .borrow_mut()
            .take()
            .expect("the slow reply is held")
            .send(Ok("42".to_string()));
        assert_eq!(browser.pump().expect("pump"), 1);
        assert_eq!(browser.emit_event("tick", "{\"n\":7}").expect("emit"), 1);
        assert!(status(&browser).ends_with("slow:42|tick:7|"));
        browser.click_id("stop").expect("unlisten runs");
        assert_eq!(browser.emit_event("tick", "{\"n\":8}").expect("emit"), 0);
    }

    #[test]
    fn notifications_go_to_the_host_when_granted_and_fire_show_error_and_close() {
        use crate::bridge::{Capabilities, CommandCall, CommandReply, CommandRouter, Grant};

        #[derive(Default)]
        struct Notifier {
            calls: RefCell<Vec<CommandCall>>,
        }

        impl CommandRouter for Notifier {
            fn invoke(&self, call: CommandCall, reply: CommandReply) {
                self.calls.borrow_mut().push(call);
                reply.send(Ok("null".to_string()));
            }
        }

        let page = r##"<p id="status"></p>
            <script>
                const log = (line) => { document.getElementById("status").textContent += line + "|"; };
                const name = (run) => { try { run(); return "none"; } catch (error) { return error.name; } };
                log([Notification.permission, Notification.maxActions, Notification.length].join(","));
                Notification.requestPermission((permission) => log("asked:" + permission)).then((permission) => log("granted:" + permission));
                log([
                    name(() => new Notification("a", { actions: [{ action: "a", title: "b" }] })),
                    name(() => new Notification("a", { renotify: true })),
                    name(() => new Notification("a", { dir: "up" })),
                    name(() => Notification("a")),
                    name(() => Notification.prototype.close.call({})),
                ].join(","));
                const first = new Notification("Hi", { body: "b1", tag: "t", data: { n: 1 }, icon: "/i.png", dir: "rtl", timestamp: 5.9 });
                log([first.title, first.body, first.tag, first.dir, first.icon, first.silent, first.data.n, first.data === first.data, first.actions.length, first.timestamp, first instanceof EventTarget].join(","));
                first.onerror = () => log("error1");
                first.onclose = () => log("close1");
                first.onshow = () => {
                    log("show1");
                    const second = new Notification("Again", { tag: "t", silent: false });
                    second.addEventListener("show", () => { log("show2:" + second.silent); second.close(); second.close(); });
                    second.onclose = () => log("close2");
                };
            </script>"##;
        let notices = |granted: &[&str]| {
            let router = Rc::new(Notifier::default());
            let mut browser =
                Browser::new(bundle(page)).with_host_bridge(crate::script::HostBridge::new(
                    router.clone(),
                    Capabilities::new(vec![Grant {
                        windows: vec!["main".to_string()],
                        origins: vec![APP_ORIGIN.to_string()],
                        commands: granted.iter().map(|command| command.to_string()).collect(),
                    }]),
                    "main",
                ));
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load");
            for _ in 0..4 {
                browser.pump().expect("pump");
            }
            let document = browser.document().expect("document");
            let document = document.borrow();
            let status = document.find_element_by_id("status").expect("status");
            let status = document.element_text_content(status).unwrap_or_default();
            let payloads: Vec<String> = router
                .calls
                .borrow()
                .iter()
                .map(|call| format!("{}:{}", call.command, call.payload))
                .collect();
            (status, payloads)
        };
        let checks = "TypeError,TypeError,TypeError,TypeError,TypeError|Hi,b1,t,rtl,https://app.ceri.invalid/i.png,,1,false,0,5,true|";
        let (status, payloads) = notices(&["notification:*"]);
        assert_eq!(
            status,
            format!(
                "granted,0,1|asked:granted|{checks}granted:granted|show1|show2:false|close1|close2|"
            )
        );
        assert_eq!(
            payloads,
            [
                "notification:show:{\"title\":\"Hi\",\"body\":\"b1\"}",
                "notification:show:{\"title\":\"Again\",\"body\":\"\"}"
            ]
        );
        let (status, payloads) = notices(&["greet"]);
        assert_eq!(
            status,
            format!("denied,0,1|asked:denied|{checks}granted:denied|error1|")
        );
        assert!(
            payloads.is_empty(),
            "a denied notice never reaches the host"
        );
    }

    #[test]
    fn the_sdk_wraps_invoke_results_and_host_errors() {
        use crate::bridge::{Capabilities, CommandCall, CommandReply, CommandRouter, Grant};

        struct Echo;

        impl CommandRouter for Echo {
            fn invoke(&self, call: CommandCall, reply: CommandReply) {
                reply.send(Ok(call.payload));
            }
        }

        let mut resources = bundle(
            r##"<p id="status"></p>
            <script type="module">
                import { invoke, windowLabel, CeriBridgeError } from "/sdk/index.js";
                const status = document.getElementById("status");
                const echoed = await invoke("echo", { n: 3 });
                let denied = "none";
                try {
                    await invoke("secret");
                } catch (error) {
                    denied = (error instanceof CeriBridgeError) + ":" + error.code;
                }
                status.textContent = windowLabel() + "," + echoed.n + "," + denied;
            </script>"##,
        );
        let sdk = std::fs::read(format!("{}/../sdk/index.js", env!("CARGO_MANIFEST_DIR")))
            .expect("the sdk should exist");
        resources
            .insert("/sdk/index.js", "text/javascript", sdk)
            .expect("sdk should be accepted");
        let mut browser = Browser::new(resources).with_host_bridge(crate::script::HostBridge::new(
            Rc::new(Echo),
            Capabilities::new(vec![Grant {
                windows: vec!["*".to_string()],
                origins: vec![APP_ORIGIN.to_string()],
                commands: vec!["echo".to_string()],
            }]),
            "settings",
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser.pump().expect("pump");
        let document = browser.document().expect("document");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("settings,3,true:denied")
        );
    }

    #[test]
    fn interfaces_pages_test_for_are_globals_their_objects_are_instances_of() {
        let mut browser = Browser::new(bundle(
            r##"<pre id="pre" data-a="1"></pre><table><tr id="tr"><td id="td"></td><th id="th"></th></tr></table>
            <picture id="picture"><source id="source"></picture>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let missing = browser
            .evaluate_script(
                r#"["NodeList", "HTMLCollection", "HTMLPreElement", "HTMLTableRowElement",
                "HTMLTableCellElement", "HTMLPictureElement", "HTMLSourceElement", "DOMRectList",
                "DOMStringMap", "CSSStyleDeclaration", "StyleSheetList"]
                    .filter((name) => typeof globalThis[name] !== "function").join()"#,
            )
            .expect("the script should run");
        assert_eq!(missing, "");
        let wrong = browser
            .evaluate_script(
                r#"const pre = document.getElementById("pre");
                Object.entries({
                    pre: pre instanceof HTMLPreElement,
                    tr: document.getElementById("tr") instanceof HTMLTableRowElement,
                    td: document.getElementById("td") instanceof HTMLTableCellElement,
                    th: document.getElementById("th") instanceof HTMLTableCellElement,
                    picture: document.getElementById("picture") instanceof HTMLPictureElement,
                    source: document.getElementById("source") instanceof HTMLSourceElement,
                    element: pre instanceof HTMLElement && !(pre instanceof HTMLTableRowElement),
                    list: document.querySelectorAll("td") instanceof NodeList,
                    each: (() => { let seen = 0; document.querySelectorAll("td, th").forEach(() => seen++); return seen === 2; })(),
                    dataset: pre.dataset instanceof DOMStringMap && pre.dataset.a === "1",
                    style: pre.style instanceof CSSStyleDeclaration,
                    tag: Object.prototype.toString.call(document.querySelectorAll("td")) === "[object NodeList]",
                    illegal: (() => { try { new NodeList(); return false; } catch (error) { return error instanceof TypeError; } })(),
                    polyfilled: (() => {
                        NodeList.prototype.forEach = Array.prototype.forEach;
                        NodeList.prototype[Symbol.iterator] = Array.prototype.values;
                        HTMLCollection.prototype[Symbol.iterator] = Array.prototype.values;
                        let seen = 0;
                        document.querySelectorAll("td, th").forEach(() => seen++);
                        for (const _ of document.body.childNodes) seen++;
                        seen += [...document.querySelectorAll("td, th")].length;
                        seen += [...document.getElementById("tr").children].length;
                        pre.style.width = "12px";
                        return seen > 6 && pre.style.width === "12px"
                            && pre.style.getPropertyValue("width") === "12px";
                    })(),
                }).filter(([, ok]) => !ok).map(([name]) => name).join()"#,
            )
            .expect("the script should run");
        assert_eq!(wrong, "");
    }

    #[test]
    fn each_html_and_svg_element_is_an_instance_of_its_own_interface() {
        let mut browser = Browser::new(bundle(r#"<title>t</title>"#));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let wrong = browser
            .evaluate_script(
                r#"const html = {
                    area: "Area", br: "BR", base: "Base", dl: "DList", data: "Data", datalist: "DataList",
                    embed: "Embed", hr: "HR", legend: "Legend", map: "Map", menu: "Menu", meter: "Meter",
                    ins: "Mod", del: "Mod", object: "Object", output: "Output", progress: "Progress",
                    blockquote: "Quote", q: "Quote", caption: "TableCaption", col: "TableCol",
                    colgroup: "TableCol", thead: "TableSection", tbody: "TableSection",
                    tfoot: "TableSection", time: "Time", title: "Title",
                };
                const svg = {
                    path: "Path", circle: "Circle", rect: "Rect", ellipse: "Ellipse", line: "Line",
                    polyline: "Polyline", polygon: "Polygon", g: "G", use: "Use", image: "Image",
                    foreignObject: "ForeignObject", a: "A", switch: "Switch", defs: "Defs",
                    symbol: "Symbol", text: "Text", tspan: "TSpan", linearGradient: "LinearGradient",
                    radialGradient: "RadialGradient", stop: "Stop", clipPath: "ClipPath", mask: "Mask",
                    pattern: "Pattern", filter: "Filter", style: "Style", title: "Title",
                    animate: "Animate",
                };
                const made = (tag) => document.createElementNS("http://www.w3.org/2000/svg", tag);
                const wrong = [];
                for (const [tag, name] of Object.entries(html)) {
                    const own = globalThis["HTML" + name + "Element"];
                    const element = document.createElement(tag);
                    if (typeof own !== "function" || !(element instanceof own)
                        || !(element instanceof HTMLElement) || element instanceof HTMLUnknownElement) {
                        wrong.push(tag);
                    }
                }
                for (const [tag, name] of Object.entries(svg)) {
                    const own = globalThis["SVG" + name + "Element"];
                    const element = made(tag);
                    if (typeof own !== "function" || !(element instanceof own)
                        || !(element instanceof SVGElement) || element instanceof HTMLElement) {
                        wrong.push("svg " + tag);
                    }
                }
                const chains = {
                    geometry: made("path") instanceof SVGGeometryElement
                        && made("path") instanceof SVGGraphicsElement
                        && !(made("g") instanceof SVGGeometryElement),
                    text: made("tspan") instanceof SVGTextPositioningElement
                        && made("text") instanceof SVGTextContentElement,
                    gradient: made("radialGradient") instanceof SVGGradientElement
                        && !(made("stop") instanceof SVGGraphicsElement),
                    animation: made("animate") instanceof SVGAnimationElement,
                    box: typeof made("rect").getBBox === "function",
                    title: document.title === "t",
                    named: Object.prototype.toString.call(document.createElement("br"))
                        === "[object HTMLBRElement]",
                    reflected: (() => {
                        const base = document.createElement("base");
                        base.href = "/under/";
                        base.target = "_top";
                        const mod = document.createElement("del");
                        mod.dateTime = "2026-12-12";
                        const rule = document.createElement("hr");
                        rule.noShade = true;
                        const href = Object.getOwnPropertyDescriptor(HTMLBaseElement.prototype, "href");
                        return base.getAttribute("href") === "/under/"
                            && base.href === "https://app.ceri.invalid/under/"
                            && base.getAttribute("target") === "_top"
                            && mod.getAttribute("datetime") === "2026-12-12"
                            && rule.hasAttribute("noshade") && rule.noShade === true
                            && typeof href.get === "function" && typeof href.set === "function";
                    })(),
                };
                wrong.concat(Object.entries(chains).filter(([, ok]) => !ok).map(([name]) => name))
                    .join()"#,
            )
            .expect("the script should run");
        assert_eq!(wrong, "");
    }

    #[test]
    fn a_stylesheet_link_has_a_sheet_scripts_can_read_write_and_turn_off() {
        let mut resources = bundle(
            r##"<style>div { width: 40px; height: 1px }</style>
            <link id="link" rel="stylesheet" href="/linked.css"><link rel="icon" href="/icon.png">
            <div id="linked"></div><div id="added"></div>"##,
        );
        resources
            .insert(
                "/linked.css",
                "text/css",
                b"#linked { width: 60px }".to_vec(),
            )
            .expect("stylesheet should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let widths = |browser: &Browser| -> Vec<f32> {
            browser
                .layout(Size {
                    width: 600.0,
                    height: 400.0,
                })
                .expect("layout should build")
                .body()
                .children
                .iter()
                .map(|child| child.rect.width)
                .collect()
        };
        assert_eq!(widths(&browser), [60.0, 40.0]);
        let wrong = browser
            .evaluate_script(
                r##"const link = document.getElementById("link");
                const sheets = [...document.styleSheets];
                Object.entries({
                    sheet: link.sheet instanceof CSSStyleSheet && link.sheet === link.sheet,
                    owner: link.sheet.ownerNode === link,
                    href: link.sheet.href === "https://app.ceri.invalid/linked.css",
                    rules: link.sheet.cssRules.length === 1
                        && link.sheet.cssRules[0].selectorText === "#linked",
                    listed: sheets.length === 3 && sheets[2] === link.sheet,
                    media: link.media === "" && link.sheet.media.mediaText === "",
                    disabled: link.disabled === false && link.sheet.disabled === false,
                    icon: document.querySelector("[rel=icon]").sheet === null,
                    foreign: (() => {
                        const other = document.createElement("link");
                        other.rel = "stylesheet";
                        other.href = "https://other.invalid/a.css";
                        document.head.append(other);
                        try {
                            other.sheet.cssRules;
                            return false;
                        } catch (error) {
                            other.remove();
                            return error.name === "SecurityError" && link.sheet.cssRules.length === 1
                                && document.styleSheets.length === 3;
                        }
                    })(),
                }).filter(([, ok]) => !ok).map(([name]) => name).join()"##,
            )
            .expect("the script should run");
        assert_eq!(wrong, "");
        let step = |browser: &mut Browser, script: &str| {
            browser
                .evaluate_script(script)
                .expect("the script should run");
            widths(browser)
        };
        let link = r#"document.getElementById("link")"#;
        assert_eq!(
            step(&mut browser, &format!("{link}.disabled = true")),
            [40.0, 40.0]
        );
        assert_eq!(
            step(&mut browser, &format!("{link}.sheet.disabled = false")),
            [60.0, 40.0]
        );
        assert_eq!(
            step(&mut browser, &format!(r#"{link}.media = "print""#)),
            [40.0, 40.0]
        );
        assert_eq!(
            step(&mut browser, &format!(r#"{link}.media = "screen""#)),
            [60.0, 40.0]
        );
        assert_eq!(
            step(
                &mut browser,
                &format!(r##"{link}.sheet.insertRule("#added {{ width: 70px }}", 1)"##)
            ),
            [60.0, 70.0]
        );
    }

    #[test]
    fn a_space_before_an_inline_that_keeps_its_spaces_is_drawn() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                span { font: 16px monospace }
                i { font-style: normal }
                .wrap i { white-space: pre-wrap }
                .pre i { white-space: pre }
                div { width: 120px; font: 16px monospace }
            </style>
            <p><span id="normal">Installing <i>rustup</i></span></p>
            <p><span id="wrap" class="wrap">Installing <i>rustup</i></span></p>
            <p><span id="pre" class="pre">Installing <i>rustup</i></span></p>
            <p><span id="two">Installing&nbsp; <i>rustup</i></span></p>
            <p><span id="kept" class="wrap">Installing <i> rustup</i></span></p>
            <p><span id="line" class="pre">Installing <i>
rustup</i></span></p>
            <div id="narrow-normal">Installing <i>rustup</i></div>
            <div id="narrow-wrap" class="wrap">Installing <i>rustup</i></div>
            <div id="narrow-pre" class="pre">Installing <i>rustup</i></div>
            <div id="narrow-nowrap">Installing <i style="white-space: nowrap">rustup</i></div>
            <div id="one-line" style="white-space: nowrap">Installing <i style="white-space: pre">rustup</i></div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let same = browser
            .evaluate_script(
                r#"const box = (id) => document.getElementById(id).getBoundingClientRect();
                const normal = box("normal").width, narrow = box("narrow-normal").height;
                [box("wrap").width === normal, box("pre").width === normal,
                    box("kept").width === box("two").width, box("two").width > normal,
                    box("line").width < normal,
                    narrow > 30, box("narrow-wrap").height === narrow,
                    box("narrow-pre").height === narrow,
                    box("narrow-nowrap").height === narrow, box("one-line").height < narrow].join()"#,
            )
            .expect("the script should run");
        assert_eq!(same, ["true"; 10].join(","));
    }

    #[test]
    fn a_scrollbar_part_rule_can_name_the_bar_along_one_axis() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                .box { width: 200px; height: 100px; overflow: scroll }
                .box > div { width: 600px; height: 400px }
                #both::-webkit-scrollbar { width: 10px; height: 10px }
                #both::-webkit-scrollbar:horizontal { height: 30px }
                #both::-webkit-scrollbar-thumb { background: rgb(1, 2, 3) }
                #both::-webkit-scrollbar-thumb:vertical { background: rgb(4, 5, 6) }
                #one::-webkit-scrollbar:vertical { width: 20px }
                #gone::-webkit-scrollbar { width: 12px; height: 12px }
                #gone::-webkit-scrollbar:horizontal { display: none }
            </style>
            <div class="box" id="both"><div></div></div><div class="box" id="one"><div></div></div>
            <div class="box" id="gone"><div></div></div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let bars = browser
            .evaluate_script(
                r#"["both", "one", "gone"].map((id) => {
                    const box = document.getElementById(id);
                    return [box.offsetWidth - box.clientWidth, box.offsetHeight - box.clientHeight];
                }).join(" ")"#,
            )
            .expect("the script should run");
        assert_eq!(bars, "10,30 20,15 12,0");
        let layout = browser
            .layout(Size {
                width: 800.0,
                height: 600.0,
            })
            .expect("layout should build");
        let crate::layout::Scrollbar::Styled(parts) = &layout.body().children[0].scrollbar else {
            panic!("the first box should have styled bars");
        };
        let thumbs = (
            parts.thumb.0.as_ref().map(|style| style.background),
            parts.thumb.1.as_ref().map(|style| style.background),
        );
        assert_eq!(
            thumbs,
            (
                Some(crate::css::Color::opaque(4, 5, 6)),
                Some(crate::css::Color::opaque(1, 2, 3))
            )
        );
    }

    #[test]
    fn a_stylesheet_under_a_media_attribute_loads_and_imports_like_any_other() {
        let mut resources = bundle(
            r##"<style>div { width: 40px; height: 1px }</style>
            <link rel="stylesheet" href="/late.css" media="print" onload="this.media='all'">
            <link rel="stylesheet" href="/outer.css" media="screen">
            <link id="missing" rel="stylesheet" href="/missing.css">
            <div id="late"></div><div id="imported"></div><div id="outer"></div>
            <script>
                window.seen = [];
                for (const link of document.querySelectorAll("link")) {
                    for (const type of ["load", "error"]) {
                        link.addEventListener(type, () => seen.push(type + link.getAttribute("href")));
                    }
                }
            </script>"##,
        );
        for (path, text) in [
            ("/late.css", "#late { width: 50px }"),
            (
                "/outer.css",
                "@import url(/inner.css);\n#outer { width: 70px }",
            ),
            ("/inner.css", "#imported { width: 60px }"),
        ] {
            resources
                .insert(path, "text/css", text.as_bytes().to_vec())
                .expect("stylesheet should be accepted");
        }
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let _ = browser.advance_time(50);
        assert_eq!(
            browser.evaluate_script("seen.join()").as_deref(),
            Ok("load/late.css,load/outer.css,error/missing.css")
        );
        let layout = browser
            .layout(Size {
                width: 600.0,
                height: 400.0,
            })
            .expect("layout should build");
        let widths: Vec<_> = layout
            .body()
            .children
            .iter()
            .map(|child| child.rect.width)
            .collect();
        assert_eq!(widths, [50.0, 60.0, 70.0]);
    }

    // a provider that answers http pages and counts what it is asked
    struct SiteProvider {
        page: String,
        asked: RefCell<Vec<String>>,
    }

    impl ResourceProvider for SiteProvider {
        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            self.asked.borrow_mut().push(url.to_string());
            Ok(match url.path() {
                "/" => Some(Resource::new("text/html", self.page.clone().into_bytes())),
                "/site.css" => Some(Resource::new("text/css", b"#site { width: 30px }".to_vec())),
                _ => None,
            })
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            if request.url().path() == "/moved" {
                self.asked.borrow_mut().push(request.url().to_string());
                let location = BTreeMap::from([("location".to_string(), self.page.clone())]);
                return ResourceResponse::new(302, "text/plain", location, Vec::new()).map(Some);
            }
            self.provide_request(request)
                .map(|resource| resource.map(ResourceResponse::from_resource))
        }

        fn connect_socket(&self, url: &str) -> Option<SocketConnector> {
            self.asked.borrow_mut().push(url.to_string());
            None
        }
    }

    fn file_url(path: &Path) -> String {
        let path = path
            .to_string_lossy()
            .replace('\\', "/")
            .replace(' ', "%20");
        match path.starts_with('/') {
            true => format!("file://{path}"),
            false => format!("file:///{path}"),
        }
    }

    // a folder of pages with a space in its name, as a user's own folders have
    fn local_site(name: &str) -> PathBuf {
        let site = std::env::temp_dir().join(format!("ceri local {name} {}", std::process::id()));
        let _ = fs::remove_dir_all(&site);
        let write = |name: &str, body: &[u8]| {
            let path = site.join(name);
            fs::create_dir_all(path.parent().expect("file has a folder")).expect("folder");
            fs::write(path, body).expect("file should be written");
        };
        write(
            "index.html",
            br##"<!doctype html><link rel="stylesheet" href="look/page.css">
            <body style="margin: 0"><div id="box"></div><img id="pic" src="pic.png">
            <a id="next" href="sub/second.html?x=1#top">next</a>
            <script src="./js/app.js"></script>
            <script>
                window.read = "pending";
                fetch("secret.txt").then((r) => r.text()).then((t) => read = t, () => read = "refused");
                const request = new XMLHttpRequest();
                window.xhr = "pending";
                request.onload = () => xhr = request.status + ":" + request.responseText;
                request.onerror = () => xhr = "refused";
                try { request.open("GET", "secret.txt"); request.send(); } catch (error) { xhr = "refused"; }
            </script>
            <iframe id="frame" src="secret.txt"></iframe>
            <script type="module">
                const leaks = window.leaks = {};
                const tried = (name, value) => leaks[name] = value;
                import("./data.json", { with: { type: "json" } })
                    .then((module) => tried("json", module.default.secret), () => tried("json", "refused"));
                import("./look/more.css", { with: { type: "css" } })
                    .then((module) => tried("css", module.default.cssRules.length), () => tried("css", "refused"));
                caches.open("c").then((cache) => cache.add("secret.txt").then(() => cache.match("secret.txt")))
                    .then((response) => response.text()).then((text) => tried("cache", text), () => tried("cache", "refused"));
                const picture = new Image();
                picture.onload = () => {
                    const canvas = document.createElement("canvas");
                    const context = canvas.getContext("2d");
                    context.drawImage(picture, 0, 0);
                    try { tried("canvas", context.getImageData(0, 0, 1, 1).data[0]); } catch (error) { tried("canvas", "refused"); }
                };
                picture.src = "pic.png";
                const worker = (() => { try { return new Worker("js/worker.js"); } catch (error) { return null; } })();
                if (worker) worker.onmessage = (event) => tried("worker", event.data); else tried("worker", "refused");
                setTimeout(() => {
                    try {
                        const frame = document.getElementById("frame");
                        tried("frame", frame.contentDocument ? frame.contentDocument.documentElement.textContent : "refused");
                    } catch (error) { tried("frame", "refused"); }
                }, 10);
            </script>"##,
        );
        write(
            "look/page.css",
            b"@import url(more.css); #box { width: 70px; height: 5px }",
        );
        write(
            "look/more.css",
            b"#pic { width: 20px; height: 10px; display: block }",
        );
        write("js/app.js", b"window.ran = 'app';");
        write("secret.txt", b"canary");
        write("data.json", br#"{"secret": "canary"}"#);
        write(
            "js/worker.js",
            b"fetch('../secret.txt').then((r) => r.text()).then((t) => postMessage(t), () => postMessage('refused'));",
        );
        write("sub/second.html", b"<!doctype html><p id=second>second</p>");
        write("pic.png", &crate::png_from_rgba(2, 1, &[255; 8]));
        site
    }

    #[test]
    fn a_browser_opens_local_files_only_when_its_embedder_says_so() {
        let site = local_site("opens");
        let index = file_url(&site.join("index.html"));
        let mut locked = Browser::with_resource_provider(
            ResourceBundle::default(),
            Rc::new(SiteProvider {
                page: String::new(),
                asked: RefCell::default(),
            }),
        )
        .with_web_mode(true);
        assert_eq!(
            locked.navigate(&index),
            Err(NavigationError::InsecureScheme)
        );
        // an app's own pages stay on the app origin whatever the switch says
        let mut app = Browser::new(bundle("<p>app</p>")).with_local_files(true);
        assert_eq!(app.navigate(&index), Err(NavigationError::InsecureScheme));

        let storage = site.join("storage");
        fs::create_dir_all(&storage).expect("storage folder");
        let provider = Rc::new(SiteProvider {
            page: String::new(),
            asked: RefCell::default(),
        });
        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), provider.clone())
                .with_web_mode(true)
                .with_local_files(true)
                .with_storage_directory(&storage)
                .expect("storage should open");
        let viewport = Size {
            width: 300.0,
            height: 200.0,
        };
        assert_eq!(browser.navigate(&index), Ok(NavigationStatus::Loaded));
        let _ = browser.advance_time(50);
        let seen = |browser: &mut Browser| {
            browser
                .evaluate_script(
                    r#"localStorage.setItem("k", "v");
                    const box = document.getElementById("box"), pic = document.getElementById("pic");
                    [location.href === document.URL && location.protocol, ran, read, xhr,
                        box.offsetWidth, pic.offsetWidth, pic.naturalWidth,
                        localStorage.getItem("k")].join()"#,
                )
                .expect("the script should run")
        };
        let expected = "file:,app,refused,refused,70,20,2,v";
        assert_eq!(seen(&mut browser), expected);
        for _ in 0..5000 {
            let _ = browser.pump();
            if browser.evaluate_script("'worker' in leaks").as_deref() == Ok("true") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            browser.evaluate_script("JSON.stringify(leaks)").as_deref(),
            Ok(
                r#"{"cache":"refused","json":"refused","css":"refused","canvas":"refused","frame":"refused","worker":"refused"}"#
            )
        );
        // a url is kept decoded, so it prints the spaces it was given escaped
        let shown = |url: String| url.replace("%20", " ");
        assert_eq!(
            browser.current_url().map(|url| url.to_string()),
            Some(shown(index.clone()))
        );

        browser.reload().expect("reload should work");
        let _ = browser.advance_time(50);
        assert_eq!(seen(&mut browser), expected);
        let _ = browser.layout(viewport).expect("layout should build");
        browser
            .evaluate_script(r#"document.getElementById("next").click()"#)
            .expect("the click should run");
        let _ = browser.advance_time(50);
        assert_eq!(
            browser.current_url().map(|url| url.to_string()),
            Some(format!(
                "{}?x=1#top",
                shown(file_url(&site.join("sub").join("second.html")))
            ))
        );
        browser.back().expect("back should work");
        let _ = browser.advance_time(50);
        assert_eq!(seen(&mut browser), expected);
        // a folder, a missing file and another machine's share open nothing
        for target in [
            file_url(&site),
            file_url(&site.join("missing.html")),
            "file://server/share/page.html".to_string(),
            "file:////server/share/page.html".to_string(),
        ] {
            assert!(
                !matches!(browser.navigate(&target), Ok(NavigationStatus::Loaded)),
                "{target} should not load"
            );
        }
        assert_eq!(*provider.asked.borrow(), Vec::<String>::new());
        drop(browser);
        let _ = fs::remove_dir_all(&site);
    }

    #[test]
    fn a_page_from_the_network_cannot_name_a_local_file() {
        let site = local_site("network");
        let secret = file_url(&site.join("secret.txt"));
        let script = file_url(&site.join("js").join("app.js"));
        let sheet = file_url(&site.join("look").join("page.css"));
        let picture = file_url(&site.join("pic.png"));
        let page = format!(
            r##"<!doctype html><link rel="stylesheet" href="{sheet}"><link rel="stylesheet" href="/site.css">
            <body style="margin: 0"><div id="box"></div><div id="site" style="height: 1px"></div>
            <img id="pic" src="{picture}"><video src="{secret}"></video><iframe src="{secret}"></iframe>
            <script src="{script}"></script>
            <script>
                window.read = "pending";
                fetch("{secret}").then((r) => r.text()).then((t) => read = t, () => read = "refused");
                window.moved = "pending";
                fetch("/moved").then((r) => r.text()).then((t) => moved = t, () => moved = "refused");
                const late = new Image();
                late.src = "{picture}";
                window.late = late;
                try {{ new WebSocket("{secret}"); }} catch (error) {{}}
            </script>"##
        );
        let provider = Rc::new(SiteProvider {
            page: secret.clone(),
            asked: RefCell::default(),
        });
        let served = Rc::new(SiteProvider {
            page,
            asked: RefCell::default(),
        });
        for redirecting in [false, true] {
            let provider = if redirecting {
                provider.clone()
            } else {
                served.clone()
            };
            let mut browser =
                Browser::with_resource_provider(ResourceBundle::default(), provider.clone())
                    .with_web_mode(true)
                    .with_local_files(true);
            if redirecting {
                // a redirect to a file is no way in either
                assert!(!matches!(
                    browser.navigate("https://site.test/moved"),
                    Ok(NavigationStatus::Loaded)
                ));
                continue;
            }
            assert_eq!(
                browser.navigate("https://site.test/"),
                Ok(NavigationStatus::Loaded)
            );
            let _ = browser.advance_time(50);
            assert_eq!(
                browser
                    .evaluate_script(
                        r#"[typeof ran, read, moved, document.getElementById("box").offsetWidth,
                            document.getElementById("site").offsetWidth,
                            document.getElementById("pic").naturalWidth, late.naturalWidth].join()"#
                    )
                    .as_deref(),
                Ok("undefined,refused,refused,800,30,0,0")
            );
            browser
                .evaluate_script(&format!(r#"location.href = "{secret}""#))
                .ok();
            let _ = browser.advance_time(50);
            assert_eq!(
                browser.current_url().map(|url| url.to_string()).as_deref(),
                Some("https://site.test/")
            );
            assert!(
                provider
                    .asked
                    .borrow()
                    .iter()
                    .all(|url| !url.contains("file:")),
                "{:?}",
                provider.asked.borrow()
            );
        }
        let _ = fs::remove_dir_all(&site);
    }

    #[test]
    fn a_body_has_no_background_of_its_own_over_the_white_canvas() {
        let size = Size {
            width: 200.0,
            height: 200.0,
        };
        let painted = |head: &str| {
            let mut browser = Browser::new(bundle(&format!("{head}<p>x</p>")));
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load");
            let body = browser
                .evaluate_script("getComputedStyle(document.body).backgroundColor")
                .expect("the script should run");
            assert_eq!(body, "rgba(0, 0, 0, 0)");
            let canvas = browser.paint(size).expect("the page should paint");
            pixel_at(&canvas, 150, 150)
        };
        assert_eq!(painted(""), [255, 255, 255, 255]);
        assert_eq!(
            painted("<style>html { background: rgb(24, 25, 27) }</style>"),
            [24, 25, 27, 255]
        );
    }

    #[test]
    fn a_stylesheet_that_leaves_something_open_ends_with_itself() {
        let mut resources = bundle(
            r##"<style>:root { --unclosed: 1px; </style>
            <style>#inline { width: 50px; }</style>
            <style>#string::after { content: "open</style>
            <style>#comment { width: 1px } /* open</style>
            <style>#bare</style>
            <style>@import url(/missing.css)</style>
            <link rel="stylesheet" href="/open.css">
            <link rel="stylesheet" href="/later.css">
            <div id="inline" style="height: 1px"></div><div id="linked" style="height: 1px"></div>
            <div id="var" style="height: 1px; width: var(--unclosed)"></div>"##,
        );
        resources
            .insert(
                "/open.css",
                "text/css",
                b"@media screen { #linked:not(.x { width: 5px".to_vec(),
            )
            .expect("stylesheet should be accepted");
        resources
            .insert(
                "/later.css",
                "text/css",
                b"#linked { width: 60px; }".to_vec(),
            )
            .expect("stylesheet should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let layout = browser
            .layout(Size {
                width: 600.0,
                height: 400.0,
            })
            .expect("layout should build");
        let widths: Vec<_> = layout
            .body()
            .children
            .iter()
            .map(|child| child.rect.width)
            .collect();
        assert_eq!(widths, [50.0, 60.0, 1.0]);
    }

    #[test]
    fn a_stylesheet_applies_only_where_its_media_attribute_matches() {
        let mut resources = bundle(
            r##"<style>div { width: 40px; height: 1px }</style>
            <link rel="stylesheet" href="/wide.css" media="print">
            <link rel="stylesheet" href="/screen.css" media="screen and (min-width: 100px)">
            <style media="print">#third { width: 60px }</style>
            <style media="all">#fourth { width: 70px }</style>
            <style media="screen { } #fifth { width: 80px } @media screen">#fifth { width: 80px }</style>
            <div id="first"></div><div id="second"></div><div id="third"></div><div id="fourth"></div><div id="fifth"></div>"##,
        );
        resources
            .insert("/wide.css", "text/css", b"#first { width: 60px }".to_vec())
            .expect("stylesheet should be accepted");
        resources
            .insert(
                "/screen.css",
                "text/css",
                b"#second { width: 50px }".to_vec(),
            )
            .expect("stylesheet should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let widths = |browser: &Browser| -> Vec<f32> {
            browser
                .layout(Size {
                    width: 600.0,
                    height: 400.0,
                })
                .expect("layout should build")
                .body()
                .children
                .iter()
                .map(|child| child.rect.width)
                .collect()
        };
        assert_eq!(widths(&browser), [40.0, 50.0, 40.0, 70.0, 40.0]);
        browser
            .evaluate_script(r#"document.querySelector("link").setAttribute("media", "screen")"#)
            .expect("the write should run");
        assert_eq!(widths(&browser), [60.0, 50.0, 40.0, 70.0, 40.0]);
    }

    #[test]
    fn stylesheets_import_layer_nest_and_query_media_supports_and_containers() {
        let mut resources = bundle(
            r##"<link rel="stylesheet" href="/main.css">
            <style>
                @layer base, theme;
                @layer theme { #layered { color: rgb(0, 0, 255) } }
                @layer base { #layered { color: rgb(255, 0, 0) } #important { color: rgb(255, 0, 0) !important } }
                #important { color: rgb(0, 128, 0) !important }
                #unlayered { color: rgb(0, 128, 0) }
                @layer theme { #unlayered { color: rgb(255, 0, 0) } }
                @media screen and (min-width: 100px) { @media (orientation: landscape) { #media { color: rgb(0, 128, 0) } } }
                @media print, (max-width: 50px) { #media2 { color: rgb(255, 0, 0) } }
                @media not print and (width >= 300px) { #media2 { width: 10px } }
                @supports (display: grid) and (display: contents) and (not (display: run-in)) { #supports { color: rgb(0, 128, 0) } }
                @supports selector(:has(a)) or (display: nonsense) { #supports { width: 20px } }
                .card { color: rgb(255, 0, 0); & .title { color: rgb(0, 128, 0) } &.wide { width: 30px } @media (min-width: 1px) { background-color: rgb(0, 0, 255) } }
                #calc { width: calc((100px - 2 * 10px) / 4 + 1px) }
                #strings::after { content: "a;b{}" }
                #strings { background-image: url(data:image/png;base64,AAAA); color: rgb(0, 128, 0) }
                #comment::before { content: "/* kept */" }
                #comment { color: rgb(0, 128, 0) }
                .box { container-type: inline-size; width: 300px }
                @container (min-width: 200px) { .inner { color: rgb(0, 128, 0) } }
                @container (min-width: 400px) { .inner { color: rgb(255, 0, 0) } }
            </style>
            <div id="layered">a</div><div id="important">a</div><div id="unlayered">a</div>
            <div id="media">a</div><div id="media2">a</div><div id="supports">a</div>
            <div class="card wide" id="card"><span class="title" id="title">t</span></div>
            <div id="calc">a</div><div id="strings">a</div><div id="comment">a</div>
            <div class="box"><div class="inner" id="inner">a</div></div>
            <div id="imported">a</div><div id="main">a</div>
            <p id="status">idle</p>
            <script>
                const style = (id) => getComputedStyle(document.getElementById(id));
                document.getElementById("status").textContent = [
                    style("layered").color, style("important").color, style("unlayered").color,
                    style("media").color, style("media2").color, style("media2").width,
                    style("supports").color, style("supports").width,
                    style("title").color, style("card").width, style("card").backgroundColor,
                    style("calc").width, style("strings").color, style("comment").color,
                    style("inner").color, style("imported").color, style("main").color,
                ].join("|");
            </script>"##,
        );
        resources
            .insert(
                "/main.css",
                "text/css",
                b"@charset \"utf-8\";\n@import url(\"/imported.css\") screen;\n#main { color: rgb(0, 128, 0) }"
                    .to_vec(),
            )
            .expect("main stylesheet should be accepted");
        resources
            .insert(
                "/imported.css",
                "text/css",
                b"#imported { color: rgb(0, 128, 0) }".to_vec(),
            )
            .expect("imported stylesheet should be accepted");
        let mut browser = Browser::new(resources);
        browser.set_viewport(
            Size {
                width: 600.0,
                height: 400.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let layout = browser
            .layout(Size {
                width: 600.0,
                height: 400.0,
            })
            .expect("layout should build");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let inner = document.find_element_by_id("inner").expect("inner");
        // the page's own layout answers the container query too
        assert_eq!(
            find_node_box(&layout.root, inner).map(|inner| inner.text[0].color),
            Some(Color::opaque(0, 128, 0))
        );
        let status = document.find_element_by_id("status").expect("status");
        let green = "rgb(0, 128, 0)";
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some(
                [
                    "rgb(0, 0, 255)",
                    "rgb(255, 0, 0)",
                    green,
                    green,
                    "rgb(0, 0, 0)",
                    "10px",
                    green,
                    "20px",
                    green,
                    "30px",
                    "rgb(0, 0, 255)",
                    "21px",
                    green,
                    green,
                    green,
                    green,
                    green,
                ]
                .join("|")
                .as_str()
            )
        );
    }

    #[test]
    fn tables_size_columns_span_cells_align_content_and_number_list_items() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                table { border-spacing: 4px; font-size: 16px; line-height: 20px }
                td { padding: 0; height: 20px }
                .wide { width: 100px }
                #tall { height: 60px; vertical-align: bottom }
                #fixed { table-layout: fixed; width: 210px; border-spacing: 0 }
                ol { margin: 0; padding-left: 40px; font-size: 16px; line-height: 20px }
            </style>
            <table id="table">
              <tr id="first"><td id="a" class="wide"></td><td id="b" style="width: 50px"></td></tr>
              <tr><td id="span" colspan="2"></td></tr>
              <tr><td id="down" rowspan="2"></td><td id="tall"><span id="bottom" style="display: inline-block; height: 20px; width: 10px; vertical-align: top"></span></td></tr>
              <tr><td id="under"></td></tr>
            </table>
            <table id="fixed"><tr><td id="f1" style="width: 10px"></td><td id="f2"></td><td id="f3"></td></tr></table>
            <ol start="4" id="list"><li id="i4">four</li><li>five</li></ol>
            <p id="status">idle</p>
            <script>
                const box = (id) => document.getElementById(id).getBoundingClientRect();
                const x = (id) => box(id).x - box("table").x;
                const y = (id) => box(id).y - box("table").y;
                document.getElementById("status").textContent = [
                    box("table").width, x("a"), x("b"), box("b").width,
                    box("span").width, y("span"), box("down").height, y("bottom"),
                    y("under"), box("first").width,
                    box("f2").width, box("f3").x - box("fixed").x,
                    getComputedStyle(document.getElementById("i4")).display,
                ].join(",");
            </script>"##,
        ));
        browser.set_viewport(
            Size {
                width: 400.0,
                height: 600.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("table page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("162,4,108,50,154,28,84,92,116,154,100,110,list-item")
        );
        let layout = browser
            .layout(Size {
                width: 400.0,
                height: 600.0,
            })
            .expect("layout should build");
        let marker = find_marker(&layout.root).expect("the list item has a marker");
        assert_eq!(marker.text[0].text, "4. ");
    }

    fn find_node_box(
        layout: &crate::layout::LayoutBox,
        node: NodeId,
    ) -> Option<&crate::layout::LayoutBox> {
        if layout.node == node {
            return Some(layout);
        }
        layout
            .children
            .iter()
            .find_map(|child| find_node_box(child, node))
    }

    fn find_marker(layout: &crate::layout::LayoutBox) -> Option<&crate::layout::LayoutBox> {
        if layout.tag == "::marker" {
            return Some(layout);
        }
        layout.children.iter().find_map(|child| find_marker(child))
    }

    #[test]
    fn inline_elements_get_a_box_per_line_that_paints_and_takes_hits() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                body { margin: 0; width: 200px; font-size: 16px; line-height: 20px }
                #span { padding: 0 4px; border-left: 2px solid #000000; background: #ffcc00 }
            </style>
            <p style="margin: 0">x <span id="span">one two three four five six seven</span> <a id="link" href="#next">go</a></p>
            <p id="status">idle</p>
            <script>
                const span = document.getElementById("span");
                const rects = span.getClientRects();
                const first = rects[0];
                document.getElementById("status").textContent = [
                    rects.length > 1, first.height, rects[rects.length - 1].y > first.y,
                ].join(",");
            </script>"##,
        ));
        let viewport = Size {
            width: 400.0,
            height: 300.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("true,16,true")
        );
        let layout = browser.layout(viewport).expect("layout should build");
        let link = document.find_element_by_id("link").expect("link");
        let span = document.find_element_by_id("span").expect("span");
        let link_box = find_node_box(&layout.root, link).expect("the link has a box");
        assert_eq!(
            layout.hit_test(link_box.rect.x + 2.0, link_box.rect.y + 5.0),
            Some(link)
        );
        let span_box = find_node_box(&layout.root, span).expect("the span has a box");
        assert_eq!(span_box.background, Color::opaque(255, 204, 0));
        assert_eq!(span_box.border.widths.left, 2.0);
    }

    #[test]
    fn floats_stack_to_their_sides_push_lines_aside_and_clear() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                #wrap { width: 300px; font-size: 16px; line-height: 20px }
                .left { float: left; width: 100px; height: 50px }
                .right { float: right; width: 80px; height: 30px }
                #second { width: 150px }
                #clear { clear: left; height: 10px }
                #context { overflow: hidden }
                #inner { float: left; width: 40px; height: 70px }
            </style>
            <div id="wrap">
            <div class="left" id="first"></div><div class="right" id="right"></div>
            <div class="left" id="second"></div>
            <p id="text" style="margin: 0"><span id="word" style="display: inline-block">word</span> <span id="plain">more</span></p>
            <div id="clear"></div>
            <div id="context"><div id="inner"></div><span id="beside" style="display: inline-block">x</span></div>
            </div>
            <p id="status">idle</p>
            <script>
                const box = (id) => document.getElementById(id).getBoundingClientRect();
                document.getElementById("status").textContent = [
                    box("first").x, box("right").x, box("second").x, box("second").y,
                    box("word").x, box("word").y,
                    box("clear").y,
                    box("beside").x, box("context").height,
                    box("plain").x >= box("word").x + box("word").width,
                    box("plain").height > 10, box("plain").y,
                    document.getElementById("plain").getClientRects().length,
                ].join(",");
            </script>"##,
        ));
        browser.set_viewport(
            Size {
                width: 400.0,
                height: 600.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("float page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some("0,220,100,30,100,0,80,40,70,true,true,2,1")
        );
    }

    #[test]
    fn overflow_axes_visibility_rounded_hits_and_cursors_follow_style() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                body { margin: 0 }
                #axes { width: 50px; height: 20px; overflow-x: hidden }
                #clip { width: 50px; height: 20px; overflow: clip visible }
                #hidden { visibility: hidden; width: 50px; height: 50px }
                #shown { visibility: visible; width: 20px; height: 20px }
                #link { display: block; width: 50px; height: 20px }
                #round { width: 40px; height: 40px; border-radius: 20px }
                #move { cursor: url(grab.png) 2 2, move; width: 50px; height: 20px }
                #text { height: 20px; font-size: 14px }
            </style>
            <div id="axes"></div><div id="clip"></div>
            <div id="hidden"><div id="shown"></div></div>
            <a id="link" href="#next">go</a><div id="round"></div><div id="move"></div>
            <div id="text">hi</div>
            <p id="status">idle</p>
            <script>
                const style = (id) => getComputedStyle(document.getElementById(id));
                document.getElementById("status").textContent = [
                    style("axes").overflowX, style("axes").overflowY,
                    style("clip").overflowX, style("clip").overflowY,
                ].join(",");
            </script>"##,
        ));
        let viewport = Size {
            width: 400.0,
            height: 600.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().expect("document should exist");
        let document = document.borrow();
        let id = |name: &str| document.find_element_by_id(name).expect("element exists");
        assert_eq!(
            document.element_text_content(id("status")).as_deref(),
            Some("hidden,auto,clip,visible")
        );
        let layout = browser.layout(viewport).expect("layout should build");
        assert_eq!(layout.hit_test(10.0, 50.0), Some(id("shown")));
        assert_ne!(
            layout.hit_test(40.0, 80.0),
            Some(id("hidden")),
            "a hidden box is not a hit target"
        );
        assert_eq!(layout.hit_test(20.0, 130.0), Some(id("round")));
        assert_ne!(
            layout.hit_test(1.0, 111.0),
            Some(id("round")),
            "points outside a rounded corner miss the box"
        );
        assert_eq!(layout.cursor_at(10.0, 100.0), Cursor::Pointer);
        assert_eq!(layout.cursor_at(10.0, 160.0), Cursor::Move);
        assert_eq!(layout.cursor_at(3.0, 178.0), Cursor::Text);
        assert_eq!(layout.cursor_at(300.0, 178.0), Cursor::Default);
    }

    #[test]
    fn browser_scrolls_auto_overflow_and_dispatches_scroll_events() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                #viewport { width: 40px; height: 20px; overflow: auto; margin: 0; }
                #content { width: 80px; height: 60px; margin: 0; background: #ff0000; }
            </style>
            <div id="viewport"><div id="content"></div></div>
            <p id="status">idle</p>
            <script>
                const viewport = document.getElementById("viewport");
                const status = document.getElementById("status");
                viewport.addEventListener("scroll", () => {
                    status.textContent = "scroll:" + viewport.scrollTop + ":" + viewport.scrollLeft;
                });
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert!(
            browser
                .scroll_at(
                    Size {
                        width: 120.0,
                        height: 100.0,
                    },
                    10.0,
                    10.0,
                    0.0,
                    30.0,
                )
                .expect("wheel scroll should dispatch")
        );
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("scroll:30:0")
        );
        let layout = browser
            .layout(Size {
                width: 120.0,
                height: 100.0,
            })
            .expect("scrolled page should layout");
        assert_eq!(layout.body().children[0].children[0].rect.y, -30.0);
        assert!(
            browser
                .scroll_at(
                    Size {
                        width: 120.0,
                        height: 100.0,
                    },
                    10.0,
                    10.0,
                    0.0,
                    100.0,
                )
                .expect("scroll should clamp to the content boundary")
        );
        assert!(
            !browser
                .scroll_at(
                    Size {
                        width: 120.0,
                        height: 100.0,
                    },
                    10.0,
                    10.0,
                    0.0,
                    100.0,
                )
                .expect("scroll at the boundary should be ignored")
        );
    }

    #[test]
    fn browser_keeps_sticky_content_at_the_scrollport_edge() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                #viewport { width: 80px; height: 40px; overflow: auto; margin: 0; }
                #sticky { position: sticky; top: 0; width: 80px; height: 10px; margin: 0; background: #00ff00; }
                #spacer { width: 80px; height: 80px; margin: 0; background: #ff0000; }
            </style>
            <div id="viewport"><div id="sticky">sticky</div><div id="spacer"></div></div>
            <p id="status">idle</p>
            <script>
                document.getElementById("sticky").addEventListener("click", () => {
                    document.getElementById("status").textContent = "sticky";
                });
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("sticky page should load");
        let viewport = Size {
            width: 120.0,
            height: 80.0,
        };
        assert!(
            browser
                .scroll_at(viewport, 10.0, 10.0, 0.0, 20.0)
                .expect("sticky wheel input should scroll")
        );
        let layout = browser.layout(viewport).expect("sticky page should layout");
        let sticky = &layout.body().children[0].children[0];
        assert_eq!(sticky.rect.y, -20.0);
        assert_eq!(sticky.visual_offset, (0.0, 20.0));
        let canvas = browser.paint(viewport).expect("sticky page should paint");
        let pixel = &canvas.rgba_pixels()[(4 * canvas.width() as usize + 10) * 4..];
        assert_eq!(&pixel[..4], &[0, 255, 0, 255]);
        assert!(
            browser
                .click_at(viewport, 10.0, 4.0)
                .expect("sticky click should dispatch")
        );
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("sticky")
        );
    }

    #[test]
    fn browser_keeps_sticky_document_content_at_the_viewport_edge() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                #sticky { position: sticky; top: 0; width: 120px; height: 10px; margin: 0; background: #00ff00; }
                #spacer { width: 120px; height: 160px; margin: 0; background: #ff0000; }
            </style>
            <div id="sticky">sticky</div><div id="spacer"></div>
            <p id="status">idle</p>
            <script>
                document.getElementById("sticky").addEventListener("click", () => {
                    document.getElementById("status").textContent = "sticky";
                });
            </script>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("sticky page should load");
        let viewport = Size {
            width: 120.0,
            height: 80.0,
        };
        assert!(
            browser
                .scroll_at(viewport, 10.0, 70.0, 0.0, 20.0)
                .expect("sticky wheel input should scroll")
        );
        let layout = browser.layout(viewport).expect("sticky page should layout");
        let sticky = &layout.body().children[0];
        assert_eq!(sticky.rect.y, -20.0);
        assert_eq!(sticky.visual_offset, (0.0, 20.0));
        let canvas = browser.paint(viewport).expect("sticky page should paint");
        let pixel = &canvas.rgba_pixels()[(4 * canvas.width() as usize + 10) * 4..];
        assert_eq!(&pixel[..4], &[0, 255, 0, 255]);
        assert!(
            browser
                .click_at(viewport, 10.0, 4.0)
                .expect("sticky click should dispatch")
        );
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("sticky")
        );
    }

    #[test]
    fn browser_applies_inherited_custom_properties_to_layout() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                :root { --accent: #00ff00; --card-width: calc(50% - 10px); margin: 0; }
                #card { width: var(--card-width); height: calc(10px + 10px); margin: 0; background: var(--accent); }
            </style>
            <html><div id="card">card</div></html>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("custom-property page should load");
        let viewport = Size {
            width: 100.0,
            height: 60.0,
        };
        let layout = browser
            .layout(viewport)
            .expect("custom-property page should layout");
        let card = &layout.body().children[0];
        assert_eq!(card.rect.width, 40.0);
        assert_eq!(card.rect.height, 20.0);
        let canvas = browser
            .paint(viewport)
            .expect("custom-property page should paint");
        let pixel = &canvas.rgba_pixels()[(4 * canvas.width() as usize + 4) * 4..];
        assert_eq!(&pixel[..4], &[0, 255, 0, 255]);
    }

    #[test]
    fn browser_paints_scrollbars_and_scrolls_from_the_reserved_gutter() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                #viewport { width: 80px; height: 80px; overflow: auto; margin: 0; }
                #content { width: 160px; height: 120px; margin: 0; background: #ff0000; }
            </style>
            <div id="viewport"><div id="content"></div></div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("scrollbar page should load");
        let viewport = Size {
            width: 120.0,
            height: 120.0,
        };
        let canvas = browser
            .paint(viewport)
            .expect("scrollbar page should paint");
        let content = ((4 * canvas.width() + 10) * 4) as usize;
        let vertical_thumb = ((25 * canvas.width() + 72) * 4) as usize;
        let horizontal_thumb = ((72 * canvas.width() + 24) * 4) as usize;
        let vertical_track = ((40 * canvas.width() + 66) * 4) as usize;
        let horizontal_track = ((66 * canvas.width() + 40) * 4) as usize;
        assert_eq!(
            &canvas.rgba_pixels()[content..content + 4],
            [255, 0, 0, 255]
        );
        assert_eq!(
            &canvas.rgba_pixels()[vertical_thumb..vertical_thumb + 4],
            [139, 139, 139, 255]
        );
        assert_eq!(
            &canvas.rgba_pixels()[horizontal_thumb..horizontal_thumb + 4],
            [139, 139, 139, 255]
        );
        assert_eq!(
            &canvas.rgba_pixels()[vertical_track..vertical_track + 4],
            [252, 252, 252, 255]
        );
        assert_eq!(
            &canvas.rgba_pixels()[horizontal_track..horizontal_track + 4],
            [252, 252, 252, 255]
        );
        assert!(
            browser
                .scroll_at(viewport, 72.0, 40.0, 0.0, 10.0)
                .expect("wheel input over the scrollbar should scroll")
        );
        let layout = browser
            .layout(viewport)
            .expect("scrolled scrollbar page should layout");
        assert_eq!(layout.body().children[0].scroll_offset, (0.0, 10.0));
        assert_eq!(layout.body().children[0].children[0].rect.y, -10.0);
    }

    #[test]
    fn browser_moves_scrolled_pixels_instead_of_painting_them_again() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                body { margin: 0; background: #121315; color: #e8e8e8 }
                #list { height: 50px; overflow: auto; margin: 6px; border-radius: 5px }
                #list p { height: 15px; margin: 0; background: linear-gradient(#202124, #34353a) }
                #bar { position: fixed; bottom: 2px; left: 4px; width: 50px; height: 10px; background: #345 }
                #tall { height: 300px }
            </style>
            <div id="list"><p>one</p><p>two</p><p>three</p><p>four</p><p>five</p><p>six</p></div>
            <div id="tall">rest of the page</div><div id="bar"></div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 120.0,
            height: 100.0,
        };
        browser.paint(viewport).expect("the page should paint");
        for (x, y, delta) in [
            (20.0, 20.0, 12.0),
            (20.0, 20.0, -5.0),
            (90.0, 80.0, 40.0),
            (90.0, 80.0, -27.0),
        ] {
            let (generation, layout, shown) = browser
                .painted
                .borrow()
                .as_ref()
                .map(|last| (last.generation, last.layout.clone(), last.canvas.clone()))
                .expect("a frame was painted");
            assert!(
                browser
                    .scroll_at(viewport, x, y, 0.0, delta)
                    .expect("the wheel should dispatch")
            );
            let canvas = browser
                .paint(viewport)
                .expect("the scrolled page should paint");
            let scrolled = browser.painted.take().expect("the frame was kept");
            let whole = browser
                .paint(viewport)
                .expect("the page should paint whole");
            assert_eq!(
                scrolled.generation, generation,
                "scrolling {delta} at {x},{y} laid the page out again"
            );
            assert!(
                crate::paint::scroll_repaint(&shown, &layout, &scrolled.layout).is_some(),
                "scrolling {delta} at {x},{y} painted again instead of moving pixels"
            );
            browser.painted.replace(Some(scrolled));
            assert!(
                canvas
                    .rgba_pixels()
                    .iter()
                    .zip(whole.rgba_pixels())
                    .all(|(a, b)| a.abs_diff(*b) <= 1),
                "scrolling {delta} at {x},{y} differs from a whole frame"
            );
        }
    }

    fn scrolling_page(body: &str) -> Browser {
        let mut browser = Browser::new(bundle(&format!(
            "<style>body {{ margin: 8px; font: 16px/20px Arial }} .s {{ width: 120px; height: 60px; border: 2px solid; overflow: hidden }}</style>{body}<script>const $ = (id) => document.getElementById(id), sizes = (...ids) => ids.map((id) => $(id).scrollWidth + 'x' + $(id).scrollHeight).join();</script>"
        )));
        browser.set_viewport(
            Size {
                width: 400.0,
                height: 300.0,
            },
            1.0,
        );
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser
    }

    // every expectation here is what chromium answers
    #[test]
    fn computed_shorthands_are_built_from_their_longhands() {
        let mut browser = scrolling_page(
            "<style>div { margin: 1px 2px 3px 4px; padding: 1em 2em; border: 2px solid red; border-radius: 10px 5px; flex-flow: column wrap; columns: 3 100px; column-rule: 2px solid red } p { margin: 0; border-top: 1px solid red; border-radius: 10px / 20px; list-style: square inside; font: italic bold 20px/1.5 Arial; text-decoration: underline wavy red 2px; grid-area: 2 / span 2; background: #123456 }</style><div id=a></div><p id=b></p><input id=c><button id=d></button>",
        );
        let mut read = |id: &str, names: &str| {
            browser
                .evaluate_script(&format!(
                    "{{ const s = getComputedStyle($('{id}')); '{names}'.split(' ').map((name) => s[name]).join(' | ') }}"
                ))
                .expect("styles read")
        };
        assert_eq!(
            read(
                "a",
                "margin padding border borderTop borderRadius marginBlock borderInline outline inset flexFlow columns columnRule"
            ),
            "1px 2px 3px 4px | 16px 32px | 2px solid rgb(255, 0, 0) | 2px solid rgb(255, 0, 0) | 10px 5px | 1px 3px | 2px solid rgb(255, 0, 0) | 3px none rgb(0, 0, 0) | auto | column wrap | 100px 3 | 2px solid rgb(255, 0, 0)"
        );
        assert_eq!(
            read(
                "b",
                "margin border borderWidth borderRadius listStyle font textDecoration gridArea gridRow background"
            ),
            "0px |  | 1px 0px 0px | 10px / 20px | inside none square | italic 700 20px / 30px Arial | underline 2px wavy rgb(255, 0, 0) | 2 / span 2 | 2 | rgb(18, 52, 86) none repeat scroll 0% 0% / auto padding-box border-box"
        );
        assert_eq!(
            read("c", "border padding"),
            "2px inset rgb(118, 118, 118) | 1px 2px"
        );
        assert_eq!(
            read("d", "border padding"),
            "2px outset rgb(0, 0, 0) | 1px 6px"
        );
    }

    #[test]
    fn a_control_keeps_its_own_look_until_a_page_restyles_it() {
        let browser = scrolling_page(
            "<input id=field><button id=button>b</button><select id=select><option>a</select><input id=off disabled>
             <input id=red style='border-color: red'><button id=blue style='background: blue'>b</button><input id=bare style='appearance: none'>",
        );
        let viewport = Size {
            width: 400.0,
            height: 300.0,
        };
        let layout = browser.layout(viewport).expect("layout");
        let document = browser.document().expect("document");
        let look = |id: &str| {
            let node = document.borrow().find_element_by_id(id).expect("control");
            let found = find_node_box(layout.body(), node).expect("box");
            (
                found.radii[0].0,
                found.border.colors[0],
                found.border.widths.top,
            )
        };
        let gray = Color::opaque(118, 118, 118);
        assert_eq!(look("field"), (2.0, gray, 2.0));
        assert_eq!(look("button"), (3.0, gray, 2.0));
        assert_eq!(look("select"), (2.0, gray, 1.0));
        assert_eq!(look("off"), (2.0, Color::rgba(118, 118, 118, 77), 2.0));
        assert_eq!(look("red"), (0.0, Color::opaque(255, 0, 0), 2.0));
        assert_eq!(look("blue"), (0.0, Color::BLACK, 2.0));
        assert_eq!(look("bare"), (0.0, gray, 2.0));
    }

    // the engine's test font is 12px a character at 16px
    #[test]
    fn controls_are_sized_by_their_text_and_stand_on_its_baseline() {
        let mut browser = scrolling_page(
            "<style>input, select, textarea { font: 16px Arial }</style>
             <select id=closed><option>a<option>abc</select><select id=one multiple size=1><option>abc</select>
             <select id=list multiple><option>a<option>abc</select><select id=three size=3><option>abc</select>
             <input id=wide style='padding: 10px 20px'><input id=narrow size=5 style='padding: 10px 20px'>
             <div style='height: 60px'><textarea id=area></textarea><i id=base style='display: inline-block'></i></div>",
        );
        let mut read = |script: &str| browser.evaluate_script(script).expect("sizes read");
        assert_eq!(
            read(
                "[$('closed').offsetWidth - $('closed').clientWidth, $('closed').offsetWidth, $('one').offsetWidth].join()"
            ),
            "2,58,58"
        );
        assert_eq!(
            read("(($('list').offsetHeight - 2) / ($('three').offsetHeight - 2)).toFixed(3)"),
            "1.333"
        );
        assert_eq!(
            read("$('wide').offsetWidth - $('narrow').offsetWidth"),
            "180"
        );
        assert_eq!(
            read("[$('wide').offsetWidth - $('wide').clientWidth, $('wide').clientLeft].join()"),
            "44,22"
        );
        assert_eq!(
            read(
                "$('area').getBoundingClientRect().bottom - $('base').getBoundingClientRect().bottom"
            ),
            "0"
        );
    }

    // every expectation in these is what chromium answers
    #[test]
    fn a_scroller_counts_its_text_and_what_overflows_inside_it() {
        let mut browser = scrolling_page(
            "<div class=s id=text>1<br>2<br>3<br>4<br>5</div>
             <div class=s id=padded style='padding: 7px 9px'>1<br>2<br>3<br>4<br>5</div>
             <div class=s id=short>1</div>
             <div class=s id=inner><div style='height: 30px'><div style='height: 200px; width: 300px'></div></div></div>
             <div class=s id=clipped><div style='height: 30px; overflow: hidden'><div style='height: 200px; width: 300px'></div></div></div>
             <div class=s id=flex style='display: flex'>1<br>2<br>3<br>4<br>5</div>
             <div class=s id=scaled><div style='width: 100px; height: 20px; transform: scale(3)'></div></div>
             <div class=s id=placed style='position: relative'><div style='height: 10px'><i style='position: absolute; top: 200px; left: 200px; width: 10px; height: 10px'></i></div></div>
             <div class=s id=outside><div style='height: 10px'><i style='position: absolute; margin-top: 200px; width: 10px; height: 10px'></i></div></div>
             <div class=s id=visible style='overflow: visible; padding: 9px'><div style='height: 80px; width: 150px; margin: 5px'></div></div>",
        );
        assert_eq!(
            browser.evaluate_script("sizes('text', 'padded', 'short', 'inner', 'clipped', 'flex', 'scaled', 'placed', 'outside', 'visible')"),
            Ok("120x100,138x114,120x60,300x200,120x60,120x100,200x60,210x210,120x60,164x94".to_string())
        );
        assert_eq!(
            browser.evaluate_script(
                "$('text').scrollTop = 30; const range = document.createRange(); range.selectNodeContents($('text').firstChild); range.getBoundingClientRect().y - $('text').getBoundingClientRect().y < -20"
            ),
            Ok("true".to_string())
        );
    }

    #[test]
    fn scrolling_stops_where_the_content_does_and_holds_there_once_it_shrinks() {
        let mut browser = scrolling_page(
            "<div class=s id=a><div id=in style='width: 400px; height: 500px'></div></div>
             <div class=s id=b style='overflow: visible'><div style='height: 500px'></div></div>
             <div style='height: 2000px'></div>",
        );
        assert_eq!(
            browser.evaluate_script(
                "const said = []; for (const id of ['a', 'b']) { const el = $(id); el.scrollTop = 1e5; el.scrollLeft = 1e5; said.push(el.scrollTop, el.scrollLeft); el.scrollTop = 10.6; said.push(el.scrollTop); el.scrollTop = -5; said.push(el.scrollTop); } said.join()"
            ),
            Ok("440,280,11,0,0,0,0,0".to_string())
        );
        assert_eq!(
            browser.evaluate_script(
                "const html = document.documentElement; const page = [html.clientWidth === innerWidth - 15 || html.clientWidth, html.clientHeight]; html.scrollTop = 100; page.push(scrollY, html.scrollTop); scrollTo(0, 1e6); page.push(scrollY === html.scrollHeight - html.clientHeight); page.slice(1).join()"
            ),
            Ok("300,100,100,true".to_string())
        );
        let viewport = Size {
            width: 400.0,
            height: 300.0,
        };
        browser
            .evaluate_script("$('a').scrollTop = 300; $('in').style.height = '90px'")
            .expect("the content should shrink");
        browser.settle_scroll(viewport).expect("a frame");
        assert_eq!(
            browser.evaluate_script("$('in').style.height = '500px'; $('a').scrollTop"),
            Ok("30".to_string())
        );
    }

    #[test]
    fn a_scroll_is_told_of_once_before_the_frames_callbacks() {
        let mut browser = scrolling_page(
            "<div class=s id=a><div style='height: 500px'></div></div><div style='height: 2000px'></div>",
        );
        browser
            .evaluate_script(
                "var seen = []; $('a').addEventListener('scroll', (event) => seen.push('a' + event.bubbles + $('a').scrollTop)); document.addEventListener('scroll', (event) => seen.push('document' + event.bubbles + (event.target === document))); addEventListener('scroll', () => seen.push('window')); requestAnimationFrame(() => seen.push('frame')); $('a').scrollTop = 20; $('a').scrollTop = 30; scrollTo(0, 10); clearTimeout(0); cancelAnimationFrame(0); seen.push('script')",
            )
            .expect("the page should scroll");
        browser.advance_time(17).expect("a frame should pass");
        assert_eq!(
            browser.evaluate_script("seen.join()"),
            Ok("script,afalse30,documenttruetrue,window,frame".to_string())
        );
    }

    #[test]
    fn offsets_are_measured_before_scrolling_and_transforms() {
        let mut browser = scrolling_page(
            "<div id=moved style='width: 50px; height: 20px; transform: translate(30px, 10px) scale(2)'></div>
             <div class=s id=a style='position: relative'><div id=in style='height: 500px; padding-top: 40px'><b id=deep style='display: block; width: 30px; height: 10px'></b><i id=abs style='position: absolute; top: 5px; left: 6px; width: 7px; height: 8px'></i></div></div>
             <div id=holder style='transform: scale(1)'><p id=held style='margin: 3px'>held</p></div>",
        );
        browser
            .evaluate_script("$('a').scrollTop = 25")
            .expect("the box should scroll");
        assert_eq!(
            browser.evaluate_script(
                "const at = (id) => [$(id).offsetLeft, $(id).offsetTop, $(id).offsetWidth, $(id).offsetHeight, $(id).offsetParent.id || $(id).offsetParent.tagName].join(' '); [at('moved'), at('deep'), at('abs'), at('held')].join()"
            ),
            Ok("8 8 50 20 BODY,0 40 30 10 a,6 5 7 8 a,3 0 378 20 holder".to_string())
        );
        assert_eq!(
            browser.evaluate_script(
                "const outer = $('a').getBoundingClientRect(), inner = $('abs').getBoundingClientRect(); [inner.x - outer.x, inner.y - outer.y].join()"
            ),
            Ok("8,-18".to_string())
        );
    }

    #[test]
    fn the_root_or_the_body_says_which_bars_the_page_has() {
        let mut browser = scrolling_page("<div style='width: 600px; height: 900px'></div>");
        let mut sizes = |html: &str, body: &str| {
            browser
                .evaluate_script(&format!(
                    "{{ const root = document.documentElement; root.style.cssText = '{html}'; document.body.style.cssText = '{body}'; scrollTo(50, 60); [400 - root.clientWidth, 300 - root.clientHeight, scrollX, scrollY].join(' ') }}"
                ))
                .expect("the page should measure")
        };
        assert_eq!(sizes("", ""), "15 15 50 60");
        assert_eq!(sizes("", "overflow: hidden"), "0 0 50 60");
        assert_eq!(sizes("", "overflow-x: hidden"), "15 0 50 60");
        assert_eq!(sizes("", "overflow-x: clip"), "15 0 50 60");
        assert_eq!(sizes("overflow-x: hidden", ""), "15 0 50 60");
        assert_eq!(sizes("", "overflow-y: hidden"), "0 15 50 60");
        browser
            .evaluate_script("document.body.style.cssText = 'overflow: hidden'; scrollTo(0, 0)")
            .expect("the page should lock");
        let viewport = Size {
            width: 400.0,
            height: 300.0,
        };
        assert!(
            browser
                .layout(viewport)
                .expect("the page should lay out")
                .scroll_target(50.0, 50.0, (0.0, 40.0))
                .is_none(),
            "a wheel moves nothing on a locked page"
        );
    }

    #[test]
    fn contain_and_will_change_make_the_box_they_promise() {
        let mut browser = scrolling_page(
            "<div style='position: relative; margin: 30px'><div id=box style='width: 100px; height: 40px; padding: 5px; border: 1px solid'><i id=held style='position: absolute; top: 3px; left: 4px; width: 5px; height: 6px'></i><b id=raised style='display: block; position: relative; z-index: 5; height: 80px; width: 20px'></b></div><u style='position: absolute; z-index: 1; left: 0; top: 0; width: 60px; height: 60px'></u></div>",
        );
        let mut made = |style: &str| {
            browser
                .evaluate_script(&format!(
                    "{{ const box = $('box'), style = getComputedStyle(box), name = (x, y) => document.elementFromPoint(x, y).tagName; box.setAttribute('style', 'width: 100px; height: 40px; padding: 5px; border: 1px solid; {style}'); const at = box.getBoundingClientRect(); [style.contain, style.willChange, $('held').getBoundingClientRect().x - at.x, name(at.x + 10, at.y + 20), name(at.x + 10, at.y + 70)].join('|') }}"
                ))
                .expect("the page should measure")
        };
        assert_eq!(made(""), "none|auto|4|B|B");
        assert_eq!(made("will-change: top"), "none|top|4|B|B");
        assert_eq!(made("will-change: opacity"), "none|opacity|4|U|B");
        assert_eq!(
            made("will-change: top, transform"),
            "none|top, transform|5|U|B"
        );
        assert_eq!(made("contain: style layout"), "layout style|auto|5|U|B");
        assert_eq!(made("contain: content"), "content|auto|5|U|HTML");
        assert_eq!(made("contain: size"), "size|auto|4|B|B");
        assert_eq!(made("contain: paint paint"), "none|auto|4|B|B");
    }

    #[test]
    fn a_grid_area_stretches_the_controls_and_tables_in_it() {
        let mut browser = scrolling_page(
            "<div style='display: grid; grid-template-columns: 90px 117px'>
             <i>a</i><input style='min-width: 0'>
             <i>b</i><input style='min-width: 0; margin: 0 5px; padding: 10px; border: 3px solid'>
             <i>c</i><select><option>one</select>
             <i>d</i><textarea style='min-width: 0'></textarea>
             <i>e</i><table></table>
             <i>f</i><select style='width: 40px; box-sizing: border-box'></select>
             <i>g</i><progress></progress></div>
             <div style='display: flex; flex-direction: column; width: 207px'><i></i><table><tr><td>t</table></div>",
        );
        assert_eq!(
            browser.evaluate_script(
                "Array.from(document.querySelectorAll('i + *'), (item) => item.offsetWidth).join()"
            ),
            Ok("117,107,117,117,117,40,160,207".to_string())
        );
    }

    #[test]
    fn an_absolute_box_without_insets_stands_where_it_would_in_flow() {
        let mut browser = scrolling_page(
            "<style>
                section { position: relative; width: 200px; font-size: 16px; line-height: 20px }
                i { display: inline-block; width: 30px; height: 20px; vertical-align: top }
                b { position: absolute; width: 10px; height: 10px }
            </style>
            <section><i></i><b style='display: block'></b></section>
            <section><i></i><b></b></section>
            <section><u><i></i><b style='display: block'></b><i></i></u></section>
            <section style='text-align: center'><i></i><b></b><i></i></section>
            <section style='text-align: center'><b></b></section>
            <section style='direction: rtl'><i></i><b></b></section>
            <section style='direction: rtl'><i></i><b style='display: block'></b></section>
            <section><i></i><b style='display: block; position: fixed'></b></section>
            <section><i></i><b style='display: block; left: 3px'></b></section>
            <section style='display: flex; justify-content: center'><b style='position: fixed'></b></section>
            <section style='text-align: right'><b></b><div>a</div>b</section>
            <section><b></b><i style='float: left'></i>a</section>
            <section><div style='position: relative; left: 5px; top: 6px'><p style='margin: 0'><i></i><b style='position: fixed'></b></p></div></section>
            <section><div style='position: absolute; left: 7px; top: 8px'><i></i><b style='position: fixed'></b></div></section>",
        );
        assert_eq!(
            browser.evaluate_script(
                "Array.from(document.querySelectorAll('section'), (section) => {
                    const [outer, box] = [section, section.querySelector('b')]
                        .map((item) => item.getBoundingClientRect());
                    return `${box.left - outer.left} ${box.top - outer.top}`;
                }).join()"
            ),
            Ok(
                "0 20,30 0,0 20,100 0,100 0,160 0,190 20,0 20,3 20,95 0,200 0,30 0,35 6,37 8"
                    .to_string()
            )
        );
    }

    #[test]
    fn a_style_object_edits_its_declarations_one_property_at_a_time() {
        let mut browser = scrolling_page(
            "<style>#t { font-size: 30px; margin-left: 9px }</style><b id=t></b>
            <script>
                const box = document.getElementById('t');
                function edit(attribute, change) {
                    box.setAttribute('style', attribute);
                    const seen = change(box.style, getComputedStyle(box));
                    return `${seen} / ${box.getAttribute('style')}`;
                }
            </script>",
        );
        for (attribute, change, expected) in [
            (
                "color:red",
                "style.color = 'red'; return style.length",
                "1 / color:red",
            ),
            (
                "color:red",
                "style.color = 'bogus'; style.width = '5px'",
                "undefined / color: red; width: 5px;",
            ),
            ("color:red", "style.color = null", "undefined / "),
            (
                "color:red",
                "style.color = undefined",
                "undefined / color:red",
            ),
            (
                "color:red;color:blue;color:bogus",
                "return style.color + style.length",
                "blue1 / color:red;color:blue;color:bogus",
            ),
            (
                "",
                "style.backgroundImage = 'url(\"data:a;b,c\")'; style.width = '5px'; return style.backgroundImage",
                "url(\"data:a;b,c\") / background-image: url(\"data:a;b,c\"); width: 5px;",
            ),
            (
                "color: red /* ; */; width: 5px",
                "return [...style] + computed.width",
                "color,width5px / color: red /* ; */; width: 5px",
            ),
            (
                "margin: 0px",
                "style.marginLeft = '7px'; return style.margin + '|' + style.marginLeft",
                "0px 0px 0px 7px|7px / margin: 0px; margin-left: 7px;",
            ),
            (
                "margin-left: 7px",
                "style.margin = '0px'",
                "undefined / margin: 0px;",
            ),
            (
                "margin: 1px",
                "return style.removeProperty('margin-left')",
                "1px / margin-top: 1px; margin-right: 1px; margin-bottom: 1px;",
            ),
            (
                "margin: var(--m)",
                "style.marginLeft = ''",
                "undefined / margin: var(--m)",
            ),
            (
                "",
                "style.webkitMaskComposite = 'source-over'; style.pageBreakBefore = 'always'; style.setProperty('page-break-after', 'page')",
                "undefined / mask-composite: add; break-before: page;",
            ),
            (
                "overflow: hidden",
                "style.overflowX = 'auto'; return [style.overflow, style.overflowY, computed.getPropertyPriority('overflow'), computed.item(0) === computed[0], computed.item(-1)]",
                "auto hidden,hidden,,true, / overflow: hidden; overflow-x: auto;",
            ),
            (
                "margin-inline-start: 2px; margin-left: 1px",
                "style.marginInlineStart = '3px'; return computed.marginLeft",
                "3px / margin-left: 1px; margin-inline-start: 3px;",
            ),
            (
                "margin-top: 1px !important; margin: 2px",
                "return [style.marginTop, style.marginLeft, style.margin, style.getPropertyPriority('margin-top')]",
                "1px,2px,,important / margin-top: 1px !important; margin: 2px",
            ),
            (
                "margin: 1px !important",
                "style.marginTop = '2px'; return style.getPropertyPriority('margin-left')",
                "important / margin-right: 1px !important; margin-bottom: 1px !important; margin-left: 1px !important; margin-top: 2px;",
            ),
            (
                "",
                "style.setProperty('color', 'red', 'IMPORTANT'); style.setProperty('width', '1px', 'bogus'); style.height = '1px !important'",
                "undefined / color: red !important;",
            ),
            (
                "",
                "style.setProperty('--Aa', ' '); style.setProperty('--b', ''); style.WebkitTransform = 'none'; style.cssFloat = 'left'",
                "undefined / --Aa: ; transform: none; float: left;",
            ),
            (
                "color: red",
                "return [style.item(0), style.item(3), style[0], style[3], 'fontSize' in style, 'nothing' in style, style.nothing]",
                "color,,color,,true,false, / color: red",
            ),
            (
                "color: red",
                "let keys = []; for (const key in style) keys.push(key); return keys.slice(0, 2)",
                "0,accentColor / color: red",
            ),
            (
                "color: red; width: 1px",
                "style.cssText = 'WIDTH:2px; nothing: 3px; height: zz'",
                "undefined / width: 2px;",
            ),
        ] {
            assert_eq!(
                browser.evaluate_script(&format!(
                    "edit({attribute:?}, (style, computed) => {{ {change} }})"
                )),
                Ok(expected.to_string()),
                "{attribute}: {change}"
            );
        }
    }

    #[test]
    fn an_old_property_name_stands_for_the_property_it_became() {
        let mut browser = scrolling_page(
            "<style>
                b { display: block; width: 10px; -webkit-transform: translate(5px); -webkit-box-shadow: 0 0 1px red;
                    -webkit-transition: -webkit-transform 1s; page-break-before: always; page-break-after: page;
                    -webkit-mask-composite: source-out; mask-composite: source-in; -webkit-hyphens: none }
            </style><b></b>",
        );
        assert_eq!(
            browser.evaluate_script(
                "{ const style = getComputedStyle(document.querySelector('b'));
                [style.transform, style.webkitTransform, style.WebkitTransform, style['-webkit-transform'],
                    style.getPropertyValue('-WEBKIT-transform'), style.boxShadow !== 'none', style.breakBefore,
                    style.breakAfter, style.maskComposite, style.hyphens, style.webkitTransitionDuration,
                    CSS.supports('-webkit-transform', 'none'), CSS.supports('-webkit-transform', '3px'),
                    CSS.supports('page-break-after', 'column'), CSS.supports('-webkit-hyphens', 'none')].join('|') }"
            ),
            Ok(
                "matrix(1, 0, 0, 1, 5, 0)|matrix(1, 0, 0, 1, 5, 0)|matrix(1, 0, 0, 1, 5, 0)|matrix(1, 0, 0, 1, 5, 0)|matrix(1, 0, 0, 1, 5, 0)|true|page|auto|subtract|manual|1s|true|false|false|false"
                    .to_string()
            )
        );
    }

    #[test]
    fn an_absolute_box_aligns_between_its_insets_and_in_its_grid_area() {
        let mut browser = scrolling_page(
            "<style>
                section { position: relative; width: 200px; height: 60px }
                b { position: absolute; width: 10px; height: 10px }
                i { display: block; width: 20px; height: 20px }
                .grid { display: grid; grid-template: 20px 30px / 50px 70px; gap: 4px; padding: 3px; box-sizing: border-box }
            </style>
            <section><b style='inset: 0; place-self: center'></b></section>
            <section><b style='inset: 0; margin: 3px; place-self: end'></b></section>
            <section><b style='inset: 0; margin: auto; place-self: end'></b></section>
            <section><b style='place-self: center'></b></section>
            <section><b style='inset: 0; width: auto; height: auto; place-self: center'><i></i></b></section>
            <section class=grid style='place-items: center'><b></b></section>
            <section class=grid style='place-items: end; position: static'><b></b></section>
            <section class=grid><b style='grid-area: 2 / 2'></b></section>
            <section class=grid><b style='grid-column: 1 / 2; inset: 0; width: auto'></b></section>
            <section class=grid style='direction: rtl'><b style='grid-column: 2'></b></section>",
        );
        assert_eq!(
            browser.evaluate_script(
                "Array.from(document.querySelectorAll('section'), (section) => {
                    const [outer, box] = [section, section.querySelector('b')]
                        .map((item) => item.getBoundingClientRect());
                    return `${box.left - outer.left} ${box.top - outer.top} ${box.width}`;
                }).join()"
            ),
            Ok("95 25 10,187 47 10,95 25 10,0 0 10,90 20 20,95 25 10,187 47 10,57 27 10,3 0 50,133 0 10".to_string())
        );
    }

    #[test]
    fn a_table_cell_aligns_its_content_by_the_height_of_its_lines() {
        let mut browser = scrolling_page(
            "<style>
                table { border-spacing: 0; line-height: 30px }
                td { padding: 0 }
                i { display: block; height: 60px; width: 20px }
                b { position: absolute; display: block; width: 8px; height: 50px }
                u { display: inline-block; height: 1px; width: 1px; vertical-align: top }
            </style>
            <table><tr><td><u></u></td><td><i></i></td></tr></table>
            <table><tr><td style='line-height: 10px; font-size: 10px'><u></u></td><td><i></i></td></tr></table>
            <table><tr><td style='vertical-align: bottom'><u></u></td><td><i></i></td></tr></table>
            <table><tr><td><u></u><b></b></td><td><i></i></td></tr></table>
            <table><tr><td style='height: 40px; padding: 4px 0 6px'><u></u></td></tr></table>
            <table><tr><td rowspan=2><u></u></td><td><i></i></td></tr></table>",
        );
        assert_eq!(
            browser.evaluate_script(
                "Array.from(document.querySelectorAll('table'), (table) =>
                    table.querySelector('u').getBoundingClientRect().top - table.getBoundingClientRect().top
                ).join()"
            ),
            Ok("15,25,30,15,9,15".to_string())
        );
    }

    #[test]
    fn browser_scrolls_the_document_and_preserves_fixed_viewport_chrome() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                #content { width: 60px; height: 160px; margin: 0; background: #ff0000; }
                #status { position: fixed; left: 0; top: 0; width: 60px; height: 12px; margin: 0; }
            </style>
            <div id="content"></div>
            <div id="status">idle</div>
            <script>
                const status = document.getElementById("status");
                window.addEventListener("scroll", () => {
                    status.textContent = "window:" + window.scrollY + ":" + window.pageYOffset;
                });
            </script>"##,
        ));
        let viewport = Size {
            width: 120.0,
            height: 100.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let canvas = browser
            .paint(viewport)
            .expect("document scrollbar page should paint");
        let vertical_track = ((80 * canvas.width() + 115) * 4) as usize;
        let vertical_thumb = ((20 * canvas.width() + 115) * 4) as usize;
        assert_eq!(
            &canvas.rgba_pixels()[vertical_track..vertical_track + 4],
            [252, 252, 252, 255]
        );
        assert_eq!(
            &canvas.rgba_pixels()[vertical_thumb..vertical_thumb + 4],
            [139, 139, 139, 255]
        );
        assert!(
            browser
                .scroll_at(viewport, 10.0, 10.0, 0.0, 30.0)
                .expect("document wheel scroll should dispatch")
        );
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("window:30:30")
        );
        let layout = browser
            .layout(viewport)
            .expect("scrolled document should layout");
        assert_eq!(layout.body().children[0].rect.y, -30.0);
        assert_eq!(layout.body().children[1].rect.y, 0.0);
        assert!(
            browser
                .scroll_at(viewport, 10.0, 10.0, 0.0, 100.0)
                .expect("document scroll should clamp to the page boundary")
        );
        assert!(
            !browser
                .scroll_at(viewport, 10.0, 10.0, 0.0, 100.0)
                .expect("document scroll at the boundary should be ignored")
        );
    }

    #[test]
    fn browser_advances_page_tasks_deterministically() {
        let mut browser = Browser::new(bundle(
            r#"<p id="status">waiting</p><script>setTimeout(() => { document.getElementById("status").textContent = "ready"; }, 40);</script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(browser.advance_time(39).expect("clock should advance"), 0);
        assert_eq!(browser.advance_time(1).expect("timer should run"), 1);
        let document = browser.document().unwrap();
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status element should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("ready")
        );
    }

    #[test]
    fn browser_runs_external_dom_construction_before_layout() {
        let mut resources = bundle(
            r#"<main id="mount"><p>before</p></main><script src="/assets/build.js"></script>"#,
        );
        resources
            .insert(
                "/assets/build.js",
                "text/javascript",
                br#"const item = document.createElement("p"); item.className = "created"; item.textContent = "after"; document.getElementById("mount").appendChild(item);"#.to_vec(),
            )
            .expect("script should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = browser.document().unwrap();
        let created = document
            .borrow()
            .find_element_by_selector(".created")
            .expect("created element should exist");
        assert_eq!(
            document.borrow().element_text_content(created).as_deref(),
            Some("after")
        );
    }

    #[test]
    fn loads_external_styles_and_scripts_in_document_order() {
        let mut resources = bundle(
            r#"<link rel="stylesheet" href="/assets/theme.css"><p id="status">idle</p><script src="/assets/boot.js"></script><script>document.getElementById("status").textContent = message;</script>"#,
        );
        resources
            .insert(
                "/assets/theme.css",
                "text/css",
                b"p { color: #42d3b4; }".to_vec(),
            )
            .expect("stylesheet should be accepted");
        resources
            .insert(
                "/assets/boot.js",
                "text/javascript; charset=utf-8",
                b"const message = \"external script ready\";".to_vec(),
            )
            .expect("script should be accepted");
        let mut browser = Browser::new(resources);
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load"),
            NavigationStatus::Loaded
        );
        let document = browser.document().unwrap();
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status element should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("external script ready")
        );
        let layout = browser
            .layout(Size {
                width: 320.0,
                height: 120.0,
            })
            .expect("page should layout");
        assert_eq!(
            layout.body().children[0].text[0].color,
            crate::Color::opaque(66, 211, 180)
        );
    }

    #[test]
    fn loads_the_document_and_all_subresources_from_a_host_provider() {
        let mut provided = BTreeMap::new();
        provided.insert(
            "/index.html".to_string(),
            Resource::new(
                "text/html; charset=utf-8",
                br#"<link rel="stylesheet" href="/theme.css"><p id="status">idle</p><script type="module" src="/entry.js"></script>"#.to_vec(),
            ),
        );
        provided.insert(
            "/theme.css".to_string(),
            Resource::new("text/css", b"p { color: #42d3b4; }".to_vec()),
        );
        provided.insert(
            "/entry.js".to_string(),
            Resource::new(
                "text/javascript",
                br#"import { label } from "./message.js"; fetch("/data.json").then((response) => response.json()).then((data) => { document.getElementById("status").textContent = label + "|" + data.message; });"#.to_vec(),
            ),
        );
        provided.insert(
            "/message.js".to_string(),
            Resource::new(
                "text/javascript",
                br#"export const label = "provider";"#.to_vec(),
            ),
        );
        provided.insert(
            "/data.json".to_string(),
            Resource::new("application/json", br#"{"message":"ready"}"#.to_vec()),
        );

        let provider = Rc::new(MemoryProvider {
            resources: provided,
        });
        let mut browser = Browser::with_resource_provider(ResourceBundle::default(), provider);
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("provider-backed page should load"),
            NavigationStatus::Loaded
        );
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status element should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("provider|ready")
        );
        let layout = browser
            .layout(Size {
                width: 320.0,
                height: 120.0,
            })
            .expect("provider-backed page should layout");
        assert_eq!(
            layout.body().children[0].text[0].color,
            Color::opaque(66, 211, 180)
        );
    }

    #[test]
    fn forwards_fetch_request_metadata_to_the_host_provider() {
        let requests = Rc::new(RefCell::new(Vec::new()));
        let mut provided = BTreeMap::new();
        provided.insert(
            "/index.html".to_string(),
            Resource::new(
                "text/html",
                br#"<p id="status">idle</p><script>fetch("/api", { method: "post", headers: { "X-Trace": "lab", "Content-Type": "application/json" }, body: "{\"name\":\"ceri\"}", cache: "no-store" }).then((response) => response.text().then((body) => { document.getElementById("status").textContent = response.status + "|" + response.headers.get("x-provider") + "|" + body; }));</script>"#.to_vec(),
            ),
        );
        provided.insert(
            "/api".to_string(),
            Resource::new("application/json", br#"{"ok":true}"#.to_vec()),
        );
        let provider = Rc::new(RequestProvider {
            resources: provided,
            requests: requests.clone(),
        });
        let mut browser = Browser::with_resource_provider(ResourceBundle::default(), provider);
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("request-backed page should load"),
            NavigationStatus::Loaded
        );
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status element should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("201|yes|{\"ok\":true}")
        );
        let request = requests
            .borrow()
            .iter()
            .find(|request| request.method() == "POST")
            .cloned()
            .expect("provider should receive the fetch request");
        assert_eq!(request.method(), "POST");
        assert_eq!(request.headers().get("x-trace"), Some(&"lab".to_string()));
        assert_eq!(
            request.headers().get("content-type"),
            Some(&"application/json".to_string())
        );
        assert_eq!(request.cache_mode(), &ResourceCacheMode::NoStore);
        assert_eq!(request.body(), br#"{"name":"ceri"}"#);
    }

    #[test]
    fn packaged_static_modules_execute_with_same_origin_imports() {
        let mut resources =
            bundle(r#"<p id="status">idle</p><script type="module" src="/entry.js"></script>"#);
        resources
            .insert(
                "/entry.js",
                "text/javascript",
                br#"import { message, suffix as addSuffix } from "./message.js"; import * as messages from "./message.js"; document.getElementById("status").textContent = addSuffix(messages.message) + "|" + message;"#.to_vec(),
            )
            .expect("entry module should be accepted");
        resources
            .insert(
                "/message.js",
                "text/javascript",
                br#"export const message = "from module"; export function suffix(value) { return value + " ready"; }"#.to_vec(),
            )
            .expect("dependency module should be accepted");
        let mut browser = Browser::new(resources);
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("module page should load"),
            NavigationStatus::Loaded
        );
        let document = browser.document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("from module ready|from module")
        );
    }

    #[test]
    fn cross_origin_module_imports_are_refused_and_reported() {
        let mut resources =
            bundle(r#"<p id="before">before</p><script type="module" src="/entry.js"></script>"#);
        resources
            .insert(
                "/entry.js",
                "text/javascript",
                br#"import "https://outside.invalid/module.js";"#.to_vec(),
            )
            .expect("entry module should be accepted");
        let mut browser = Browser::new(resources);
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("the page should load"),
            NavigationStatus::Loaded
        );
        let document = browser.document().expect("document should exist");
        assert!(document.borrow().find_element_by_id("before").is_some());
        let logs = browser.console_logs().join("\n");
        assert!(logs.contains("Uncaught"), "{logs}");
    }

    #[test]
    fn page_scripts_fetch_same_origin_packaged_text() {
        let mut resources = bundle(
            r#"<p id="status">idle</p><script>const status = document.getElementById("status"); fetch("/data.json").then((response) => { response.text().then((body) => { status.textContent = response.status + " " + body; }); });</script>"#,
        );
        resources
            .insert(
                "/data.json",
                "application/json",
                br#"{"message":"from bundle"}"#.to_vec(),
            )
            .expect("data resource should be accepted");
        let mut browser = Browser::new(resources);
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load"),
            NavigationStatus::Loaded
        );
        let document = browser.document().unwrap();
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status element should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("200 {\"message\":\"from bundle\"}")
        );
    }

    #[test]
    fn urls_print_back_to_what_they_parse_from() {
        let clip =
            AppUrl::parse("https://files.ceri.invalid/home/ana/Clip%2019%3A42%20%2325%25.mp4")
                .expect("a files path may hold an escaped colon");
        assert_eq!(clip.path(), "/home/ana/Clip 19:42 #25%.mp4");
        assert_eq!(
            clip.to_string(),
            "https://files.ceri.invalid/home/ana/Clip 19%3A42 %2325%25.mp4"
        );
        assert_eq!(AppUrl::parse(&clip.to_string()).expect("reparses"), clip);
        let sibling = clip
            .resolve("cover%231.png?v=2")
            .expect("relative reference");
        assert_eq!(sibling.path(), "/home/ana/cover#1.png");
        assert_eq!(sibling.query(), "v=2");
        assert!(matches!(
            AppUrl::parse("https://files.ceri.invalid/home/a:b"),
            Err(NavigationError::Colon)
        ));
        let module = AppUrl::parse("https://app.ceri.invalid/@fs/D%3A/web/deps.js?v=1")
            .expect("an app path may hold a colon");
        assert_eq!(module.path(), "/@fs/D:/web/deps.js");
        assert_eq!(
            module.to_string(),
            "https://app.ceri.invalid/@fs/D:/web/deps.js?v=1"
        );
        assert_eq!(
            AppUrl::parse(&module.to_string()).expect("reparses"),
            module
        );
        assert_eq!(
            module.resolve("./chunk.js").expect("sibling").path(),
            "/@fs/D:/web/chunk.js"
        );
        let page = AppUrl::parse("https://app.ceri.invalid/notes/100%25%23.html").expect("url");
        assert_eq!(page.path(), "/notes/100%#.html");
        assert_eq!(AppUrl::parse(&page.to_string()).expect("reparses"), page);
        assert_eq!(page.resolve("").expect("same document"), page);
    }

    #[test]
    fn granted_files_load_as_subresources_and_never_as_documents() {
        struct Granted;
        impl ResourceProvider for Granted {
            fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok((url.is_files() && url.path() == "/shots/note.txt")
                    .then(|| Resource::new("text/plain", b"from the grant".to_vec())))
            }
        }

        let url = AppUrl::parse("https://FILES.ceri.invalid/shots/a%20b.png?v=2")
            .expect("files URL should parse");
        assert!(url.is_files());
        assert_eq!(url.path(), "/shots/a b.png");
        assert_eq!(url.origin(), FILES_ORIGIN);
        assert_eq!(
            url.to_string(),
            "https://files.ceri.invalid/shots/a b.png?v=2"
        );
        let sibling = url
            .resolve("../art/c.png")
            .expect("relative URL should resolve");
        assert!(sibling.is_files());
        assert_eq!(sibling.path(), "/art/c.png");
        assert!(matches!(
            external_url("https://files.ceri.invalid/shots/a.png"),
            Err(NavigationError::WrongOrigin)
        ));

        // the bundle's file at the same path must not answer for the files origin
        let mut resources = bundle(
            r#"<p id="status">idle</p><script>fetch("https://files.ceri.invalid/shots/note.txt").then((response) => response.text()).then((body) => { document.getElementById("status").textContent = body + "|" + new URL("https://files.ceri.invalid/x").origin + "|" + location.origin; });</script>"#,
        );
        resources
            .insert("/shots/note.txt", "text/plain", b"from the bundle".to_vec())
            .expect("decoy resource should be accepted");
        assert!(
            resources
                .resource_at(&url.with_path("/shots/note.txt").unwrap())
                .is_none()
        );
        let mut browser = Browser::with_resource_provider(resources, Rc::new(Granted));
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load"),
            NavigationStatus::Loaded
        );
        let document = browser.document().unwrap();
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status element should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("from the grant|https://files.ceri.invalid|https://app.ceri.invalid")
        );
        assert_eq!(
            browser.navigate("https://files.ceri.invalid/shots/note.txt"),
            Err(NavigationError::WrongOrigin)
        );
    }

    #[test]
    fn missing_stylesheets_are_left_out() {
        let mut browser = Browser::new(bundle(
            r#"<link rel="stylesheet" href="/assets/missing.css"><p id="home">home</p>"#,
        ));
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("the page should load"),
            NavigationStatus::Loaded
        );
        let document = browser.document().expect("document should exist");
        assert!(document.borrow().find_element_by_id("home").is_some());
        let logs = browser.console_logs().join("\n");
        assert!(logs.contains("stylesheet failed to load"), "{logs}");
    }

    #[test]
    fn navigation_renders_through_the_custom_paint_path() {
        let mut browser = Browser::new(bundle(
            "<style>body { background: #123456; }</style><p>painted</p>",
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let canvas = browser
            .paint(Size {
                width: 240.0,
                height: 120.0,
            })
            .expect("page should paint");
        assert!(canvas.non_background_pixels() > 0);
    }

    #[test]
    fn a_frame_taking_a_measured_layout_keeps_its_container_queries() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } .box { container-type: inline-size; width: 300px } .inner { width: 50px } @container (min-width: 200px) { .inner { width: 120px } }</style>
            <div class="box"><div class="inner" id="inner">a</div></div>
            <script>setTimeout(() => { const inner = document.getElementById("inner"); inner.textContent = "b"; inner.getBoundingClientRect(); }, 10)</script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 600.0,
            height: 400.0,
        };
        browser.set_viewport(viewport, 1.0);
        let inner_width =
            |layout: &LayoutDocument| layout.body().children[0].children[0].rect.width;
        let first = browser.layout(viewport).expect("first layout should build");
        assert_eq!(inner_width(&first), 120.0);
        browser.advance_time(50).expect("the timer should run");
        let second = browser
            .layout(viewport)
            .expect("second layout should build");
        assert_eq!(inner_width(&second), 120.0);
    }

    #[test]
    fn a_frame_takes_the_layout_a_script_read_just_made() {
        let mut browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } .inner { width: 50px }</style>
            <div class="box"><div class="inner" id="inner">a</div></div>
            <script>setTimeout(() => { const inner = document.getElementById("inner"); inner.style.width = "60px"; inner.getBoundingClientRect(); }, 10)</script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 600.0,
            height: 400.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser.layout(viewport).expect("first layout should build");
        crate::profile::enable(true);
        browser.advance_time(50).expect("the timer should run");
        let layout = browser
            .layout(viewport)
            .expect("second layout should build");
        let taken = crate::profile::phases()
            .iter()
            .any(|(name, ..)| *name == "frame: layout taken from a script read");
        crate::profile::enable(false);
        assert!(taken, "the frame takes the layout the timer's read made");
        assert_eq!(layout.body().children[0].children[0].rect.width, 60.0);
    }

    #[test]
    fn a_pass_over_custom_properties_copies_no_map_it_made_before() {
        let items = r#"<p class="item">a</p>"#.repeat(200);
        let mut browser = Browser::new(bundle(&format!(
            r#"<style>
            @property --angle {{ syntax: "<angle>"; inherits: false; initial-value: 0deg; }}
            :root {{ --tone: rgb(255, 0, 0); --a: 1; --b: 2; --c: 3; }}
            .item {{ --own: 1; color: var(--tone); }}
            </style><div id="list">{items}</div><p id="note">n</p>"#
        )));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 600.0,
            height: 400.0,
        };
        let tone = |browser: &Browser| {
            let layout = browser.layout(viewport).expect("layout should build");
            layout.body().children[0].children[0].text[0].color
        };
        assert_eq!(tone(&browser), Color::opaque(255, 0, 0));
        let made = || {
            crate::profile::phases()
                .iter()
                .find(|(name, ..)| *name == "style: custom property map made")
                .map_or(0, |phase| phase.3)
        };
        crate::profile::enable(true);
        // a write that declares nothing still sends the pass over every element again
        browser
            .evaluate_script(r#"document.getElementById("note").textContent = "m""#)
            .expect("the write should run");
        assert_eq!(tone(&browser), Color::opaque(255, 0, 0));
        assert_eq!(made(), 0, "every element takes the map the last pass made");
        browser
            .evaluate_script(
                r#"document.documentElement.style.setProperty("--tone", "rgb(0, 0, 255)")"#,
            )
            .expect("the write should run");
        assert_eq!(tone(&browser), Color::opaque(0, 0, 255));
        // the root's map, and one for the items under it, which all declare alike
        assert!(made() <= 3, "made {} maps for 201 elements", made());
        crate::profile::enable(false);
    }

    #[test]
    fn computed_style_reports_longhands_set_by_shorthands_and_unset_properties() {
        let resources = bundle(
            r#"<!doctype html>
            <style>
              #a { background: url(x.png) no-repeat; grid-column: 2/4; list-style: square inside;
                   overflow: hidden auto; inset: 5px; gap: 3px 4px; mask: url(m.svg) no-repeat;
                   text-decoration: underline dotted; overscroll-behavior: contain;
                   place-items: center; background-repeat: repeat-x; }
              #b { list-style: none; grid-area: main; }
            </style>
            <div id="a">x</div><div id="b">y</div><div id="c">z</div>"#,
        );
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let read = |browser: &mut Browser, id: &str, names: &str| {
            browser
                .evaluate_script(&format!(
                    "(() => {{ const cs = getComputedStyle(document.getElementById('{id}')); \
                     return '{names}'.split(' ').map(n => cs.getPropertyValue(n)).join('|'); }})()"
                ))
                .expect("styles should read")
        };
        assert_eq!(
            read(
                &mut browser,
                "a",
                "background-repeat grid-column-start grid-column-end list-style-type \
                 list-style-position overflow inset gap row-gap column-gap mask-repeat \
                 text-decoration-line text-decoration-style overscroll-behavior-y justify-items"
            ),
            "repeat-x|2|4|square|inside|hidden auto|5px|3px 4px|3px|4px|no-repeat|underline|\
             dotted|contain|center"
        );
        assert_eq!(
            read(
                &mut browser,
                "b",
                "list-style-type list-style-image grid-row-start grid-column-end"
            ),
            "none|none|main|main"
        );
        assert_eq!(
            read(
                &mut browser,
                "c",
                "overflow clip-path mask-image grid-column-start translate aspect-ratio \
                 container-type border-collapse tab-size gap inset"
            ),
            "visible|none|none|auto|none|auto|normal|separate|8|normal|auto"
        );
        assert_eq!(
            browser
                .evaluate_script(
                    "(() => { const cs = getComputedStyle(document.getElementById('c')); \
                     return [cs.overflow, cs.clipPath, cs.gridColumnStart, 'overflow' in cs].join('|'); })()"
                )
                .expect("properties should read"),
            "visible|none|auto|true"
        );
    }

    #[test]
    fn classic_scripts_marked_nomodule_do_not_run() {
        let mut resources = bundle(
            r#"<!doctype html>
            <script>window.seen = [];</script>
            <script nomodule>seen.push("inline nomodule");</script>
            <script nomodule src="/legacy.js"></script>
            <script type="module" nomodule>seen.push("module");</script>
            <script>
              const inserted = document.createElement("script");
              inserted.noModule = true;
              inserted.textContent = 'seen.push("inserted nomodule")';
              document.head.append(inserted);
              const plain = document.createElement("script");
              plain.textContent = 'seen.push("inserted")';
              document.head.append(plain);
            </script>"#,
        );
        resources
            .insert(
                "/legacy.js",
                "text/javascript",
                br#"seen.push("legacy");"#.to_vec(),
            )
            .expect("script should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser.advance_time(10).expect("time should advance");
        assert_eq!(
            browser
                .evaluate_script(r#"seen.join(", ")"#)
                .expect("seen should read"),
            "inserted, module"
        );
    }

    #[test]
    fn module_and_deferred_scripts_run_after_the_parser_blocking_ones() {
        let mut resources = bundle(
            r#"<!doctype html><html><head>
            <script type="module" src="/app.js"></script>
            <script type="module">seen.push("inline module " + window.DATA + " " + document.readyState);</script>
            <script defer src="/deferred.js"></script>
            <script defer>window.seen = []; seen.push("inline defer");</script>
            <script>seen.push("classic " + document.readyState);
              document.addEventListener("readystatechange", () => seen.push(document.readyState));
              document.addEventListener("DOMContentLoaded", () => seen.push("loaded"));</script>
            </head><body>
            <script>window.DATA = "set"; seen.push("body");</script></body></html>"#,
        );
        for (path, body) in [
            (
                "/app.js",
                r#"import { data } from "./client.js"; seen.push("module " + data);"#,
            ),
            ("/client.js", "export const data = window.DATA;"),
            ("/deferred.js", r#"seen.push("defer " + window.DATA);"#),
        ] {
            resources
                .insert(path, "text/javascript", body.as_bytes().to_vec())
                .expect("script should be accepted");
        }
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(
            browser
                .evaluate_script(r#"seen.join(", ")"#)
                .expect("seen should read"),
            "inline defer, classic loading, body, interactive, module set, \
             inline module set interactive, defer set, loaded, complete"
        );
    }

    #[test]
    fn a_module_whose_top_level_await_fails_later_reports_the_error() {
        let mut browser = Browser::new(bundle(
            r#"<!doctype html>
            <script>window.seen = []; addEventListener("error", (event) => seen.push("error " + event.error.name));</script>
            <script type="module">seen.push("started"); await import("data:text/plain,nothing"); seen.push("resumed");</script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser.advance_time(10).expect("time should advance");
        assert_eq!(
            browser
                .evaluate_script(r#"seen.join(", ")"#)
                .expect("seen should read"),
            "started, error TypeError"
        );
    }

    #[test]
    fn module_scripts_without_an_address_each_run_and_data_urls_import() {
        let mut browser = Browser::new(bundle(
            r#"<!doctype html><p id="result"></p>
            <script>window.seen = [];</script>
            <script type="module">seen.push("inline one");</script>
            <script type="module">seen.push("inline two");</script>
            <script type="module" src="data:text/javascript,seen.push('data one')"></script>
            <script type="module" src="data:text/javascript,seen.push('data two')"></script>
            <script>
              const five = "data:text/javascript,seen.push('evaluated'); export default 5";
              import(five)
                .then((first) => import(five).then((again) => seen.push("import " + first.default + " " + (first === again))))
                .then(() => import("data:text/plain,nothing"))
                .catch((error) => seen.push(error.message));
              setTimeout(() => { document.getElementById("result").textContent = seen.join(", "); }, 50);
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser.advance_time(100).expect("time should advance");
        let page = browser.page.as_ref().expect("page");
        let document = page.document.borrow();
        let result = document.find_element_by_id("result").expect("result");
        assert_eq!(
            document.element_text_content(result).as_deref(),
            Some(
                "inline one, inline two, data one, data two, evaluated, import 5 true, \
                 a data: module has unsupported MIME type text/plain"
            )
        );
    }

    #[test]
    fn load_waits_for_scripts_and_sheets_added_while_the_page_loads() {
        let mut resources = bundle(
            r#"<!doctype html><p id="result"></p>
            <script>
              window.seen = [];
              window.add = (tag, attributes) => {
                const element = Object.assign(document.createElement(tag), attributes);
                element.addEventListener("load", () => seen.push(attributes.src || attributes.href));
                document.head.append(element);
              };
              addEventListener("load", () => seen.push("load"));
              add("script", { src: "/first.js" });
              setTimeout(() => add("script", { src: "/timer.js" }), 0);
              setTimeout(() => { document.getElementById("result").textContent = seen.join(", "); }, 50);
            </script>"#,
        );
        for (path, kind, body) in [
            (
                "/first.js",
                "text/javascript",
                &br#"add("script", { src: "/second.js" }); add("link", { rel: "stylesheet", href: "/late.css" });"#[..],
            ),
            ("/second.js", "text/javascript", &br#"add("script", { src: "/third.js" });"#[..]),
            ("/third.js", "text/javascript", &b"seen.push('third ran');"[..]),
            ("/timer.js", "text/javascript", &b""[..]),
            ("/late.css", "text/css", &b"p { color: red }"[..]),
        ] {
            resources.insert(path, kind, body).expect("resource");
        }
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser.advance_time(100).expect("time should advance");
        let page = browser.page.as_ref().expect("page");
        let document = page.document.borrow();
        let result = document.find_element_by_id("result").expect("result");
        let seen = document.element_text_content(result).unwrap_or_default();
        assert!(seen.ends_with(", load"), "load came early: {seen}");
        assert_eq!(seen.matches(", ").count(), 6, "{seen}");
    }

    #[test]
    fn a_host_rule_styles_only_the_host_of_its_own_shadow_tree() {
        let mut browser = Browser::new(bundle(
            r#"<!doctype html><body>
            <div id="adopted-block"></div><div id="adopted-inline"></div>
            <div id="style-block"></div><div id="style-inline"></div>
            <p id="out"></p>
            <script>
              const attach = (id, display, adopted) => {
                const root = document.getElementById(id).attachShadow({ mode: "open" });
                const css = ":host { display: " + display + "; }";
                if (adopted) {
                  const sheet = new CSSStyleSheet();
                  sheet.replaceSync(css);
                  root.adoptedStyleSheets = [sheet];
                  root.innerHTML = "<span>" + id + "</span>";
                } else {
                  root.innerHTML = "<style>" + css + " p { display: flex }</style><span>" + id + "</span>";
                }
              };
              attach("adopted-block", "block", true);
              attach("adopted-inline", "inline-flex", true);
              attach("style-block", "block", false);
              attach("style-inline", "inline-flex", false);
              document.getElementById("out").textContent =
                ["adopted-block", "adopted-inline", "style-block", "style-inline", "out"]
                  .map((id) => getComputedStyle(document.getElementById(id)).display)
                  .join(" ");
            </script>"#,
        ));
        browser.navigate("https://app.ceri.invalid/").unwrap();
        let document = browser.page.as_ref().unwrap().document.borrow();
        let out = document.find_element_by_id("out").unwrap();
        assert_eq!(
            document.element_text_content(out).as_deref(),
            Some("block inline-flex block inline-flex block")
        );
    }

    #[test]
    fn a_shadow_tree_animates_its_elements_its_host_and_what_it_slots() {
        let mut browser = Browser::new(bundle(
            r#"<!doctype html><body><div id="host"><b style="display: block">slotted</b></div>
            <script>
              const host = document.getElementById("host");
              const root = host.attachShadow({ mode: "open" });
              root.innerHTML = "<style>@keyframes grow { from { width: 10px } to { width: 110px } }"
                + " u { display: block; height: 4px; width: 10px; animation: grow 1s linear forwards }"
                + " i { display: block; height: 4px; width: 10px; transition: width 1s linear }"
                + " i.wide { width: 110px } :host { animation: grow 2s linear }"
                + " ::slotted(b) { animation: grow 4s linear }</style><u></u><i></i><slot></slot>";
              globalThis.inner = root.querySelector("u");
              globalThis.slow = root.querySelector("i");
              globalThis.seen = [];
              for (const name of ["animationstart", "animationend", "transitionend"])
                for (const target of [inner, slow]) target.addEventListener(name, () => seen.push(name));
              globalThis.widths = () => [inner, slow, host, host.firstElementChild]
                .map((node) => Math.round(parseFloat(getComputedStyle(node).width))).join();
            </script>"#,
        ));
        browser.navigate("https://app.ceri.invalid/").unwrap();
        let viewport = Size {
            width: 800.0,
            height: 600.0,
        };
        browser.advance_time(3000).unwrap();
        browser.sample_transitions(viewport).unwrap();
        assert_eq!(browser.evaluate_script("widths()").unwrap(), "10,10,10,10");
        browser
            .evaluate_script("slow.className = \"wide\"")
            .unwrap();
        browser.sample_transitions(viewport).unwrap();
        browser.advance_time(500).unwrap();
        browser.sample_transitions(viewport).unwrap();
        assert_eq!(browser.evaluate_script("widths()").unwrap(), "60,60,35,23");
        browser.advance_time(501).unwrap();
        browser.sample_transitions(viewport).unwrap();
        assert_eq!(
            browser
                .evaluate_script("widths() + \" \" + seen.sort()")
                .unwrap(),
            "110,110,60,35 animationend,animationstart,transitionend"
        );
    }

    #[test]
    fn a_link_inside_a_shadow_tree_styles_that_tree_and_not_the_page() {
        let mut resources = bundle(
            r#"<!doctype html><body><div id="host"></div><div id="bare"></div><u id="outer"></u>
            <script>
              const root = document.getElementById("host").attachShadow({ mode: "open" });
              root.innerHTML = '<link rel="stylesheet" href="/s.css"><style>u { height: 4px }</style><u></u>';
              globalThis.inner = root.querySelector("u");
              const bare = document.getElementById("bare").attachShadow({ mode: "open" });
              bare.innerHTML = '<link rel="stylesheet" href="/s.css">' +
                '<link rel="stylesheet" media="print" href="/print.css"><u></u>';
              globalThis.alone = bare.querySelector("u");
            </script>"#,
        );
        resources
            .insert(
                "/s.css",
                "text/css",
                b":host { display: block; width: 70px } u { display: block; width: 50px; height: 9px }"
                    .to_vec(),
            )
            .unwrap();
        resources
            .insert("/print.css", "text/css", b"u { width: 20px }".to_vec())
            .unwrap();
        let mut browser = Browser::new(resources);
        browser.navigate("https://app.ceri.invalid/").unwrap();
        browser.advance_time(100).unwrap();
        let mut seen = |script: &str| browser.evaluate_script(script).unwrap();
        assert_eq!(
            seen(
                "[inner.offsetWidth, inner.offsetHeight, document.getElementById('host').offsetWidth, \
                 document.getElementById('outer').offsetWidth, alone.offsetWidth, alone.offsetHeight].join()"
            ),
            "50,4,70,0,50,9"
        );
        assert_eq!(
            seen("root.querySelector('link').remove(); inner.offsetWidth"),
            "0"
        );
    }

    #[test]
    fn inner_text_is_the_text_as_the_page_renders_it() {
        let mut browser = Browser::new(bundle(
            r#"<div id="a">one<script type="application/json">{"x":1}</script><style>p{}</style><noscript>ns</noscript><span hidden>hid</span><span style="display:none">dn</span><span style="visibility:hidden">vh<b style="visibility:visible">shown</b></span><p>two</p>three  <br>  four <i> five </i>six</div>
            <div id="b">  <div>x</div>
              <div> y <div>z</div></div></div>
            <pre id="c">  a   b
c</pre>
            <table id="d"><tr><td>1</td><td>2</td></tr><tr><td>3</td></tr></table>
            <div id="e" style="display:none">  kept   as is </div>
            <div id="f" style="display:flex"><span>a</span><span>b</span></div>
            <div id="g">c<span style="float:left">d</span><span style="position:absolute">e</span>f</div>
            <div id="h"><b>lost</b><i slot="s">slotted</i></div>
            <script>
              document.getElementById("h").attachShadow({ mode: "open" }).innerHTML =
                '<span>shadow</span><slot name="s"></slot>';
            </script>"#,
        ));
        browser.navigate("https://app.ceri.invalid/").unwrap();
        let read = |browser: &mut Browser, id: &str| {
            browser
                .evaluate_script(&format!("document.getElementById('{id}').innerText"))
                .unwrap()
        };
        assert_eq!(
            read(&mut browser, "a"),
            "oneshown\n\ntwo\n\nthree\nfour five six"
        );
        assert_eq!(read(&mut browser, "b"), "x\ny\nz");
        assert_eq!(read(&mut browser, "c"), "  a   b\nc");
        assert_eq!(read(&mut browser, "d"), "1\t2\n3");
        assert_eq!(read(&mut browser, "e"), "  kept   as is ");
        assert_eq!(read(&mut browser, "f"), "a\nb");
        assert_eq!(read(&mut browser, "g"), "c\nd\ne\nf");
        assert_eq!(read(&mut browser, "h"), "slotted");
    }

    #[test]
    fn a_property_registered_from_script_takes_its_initial_value_and_inheritance() {
        let mut browser = Browser::new(bundle(
            r#"<div id="outer" style="--gap: 7px"><p id="inner"></p></div>
            <script>
              const seen = [];
              const attempt = (definition) => {
                try { CSS.registerProperty(definition); seen.push("ok"); } catch (error) { seen.push(error.name); }
              };
              attempt({ name: "--gap", syntax: "<length>", inherits: false, initialValue: "3px" });
              attempt({ name: "--gap", syntax: "<length>", inherits: false, initialValue: "3px" });
              attempt({ name: "gap", inherits: false });
              attempt({ name: "--size", syntax: "<length>", inherits: false });
              attempt({ name: "--size", syntax: "<length>", inherits: false, initialValue: "red" });
              attempt({ name: "--any", inherits: true });
              attempt({ name: "--missing" });
              globalThis.noted = seen.join("|");
            </script>"#,
        ));
        browser.navigate("https://app.ceri.invalid/").unwrap();
        assert_eq!(
            browser
                .evaluate_script(
                    "noted + '|' + getComputedStyle(document.getElementById('inner')).getPropertyValue('--gap')"
                )
                .unwrap(),
            "ok|InvalidModificationError|SyntaxError|SyntaxError|SyntaxError|ok|TypeError|3px"
        );
    }

    #[test]
    fn a_crossorigin_image_a_server_lets_in_leaves_a_canvas_clean() {
        let origins = Rc::new(RefCell::new(Vec::new()));
        let provider = Rc::new(CorsImageProvider {
            origins: origins.clone(),
        });
        let mut browser = Browser::with_resource_provider(ResourceBundle::default(), provider)
            .with_web_mode(true);
        browser.navigate("https://site.test/").unwrap();
        for _ in 0..4 {
            browser.advance_time(0).unwrap();
        }
        assert_eq!(
            browser.evaluate_script("globalThis.noted").unwrap(),
            "clean|SecurityError|SecurityError|SecurityError"
        );
        let mut origins = origins.borrow().clone();
        origins.sort();
        assert_eq!(
            origins,
            [
                "/echo.png:-",
                "/echo.png:https://site.test",
                "/none.png:https://site.test",
                "/other.png:https://site.test"
            ]
        );
    }

    #[test]
    fn a_page_goes_through_its_loading_states_and_events_in_order() {
        let mut browser = Browser::new(bundle(
            r#"<!doctype html><title>load events</title>
            <script>
              const seen = ["script " + document.readyState];
              document.addEventListener("readystatechange", () => seen.push("change " + document.readyState));
              document.onreadystatechange = () => seen.push("handler " + document.readyState);
              document.addEventListener("DOMContentLoaded", (event) => seen.push("content " + event.bubbles));
              addEventListener("DOMContentLoaded", () => seen.push("content at window"));
              document.addEventListener("load", () => seen.push("load at document"));
              addEventListener("load", () => seen.push("load " + document.readyState));
              setTimeout(() => seen.push("timer"), 0);
            </script>
            <body onload="seen.push('body onload ' + (this === window))">
            <img id="pixel" src="data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7">
            <p id="result"></p>
            <script>
              document.getElementById("pixel").addEventListener("load", () => seen.push("image"));
              document.body.addEventListener("load", () => seen.push("load at body"));
              seen.push("last script " + document.readyState);
              setTimeout(() => { document.getElementById("result").textContent = seen.join(", "); }, 50);
            </script>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        browser.advance_time(100).expect("time should advance");
        let page = browser.page.as_ref().expect("page");
        let document = page.document.borrow();
        let result = document.find_element_by_id("result").expect("result");
        assert_eq!(
            document.element_text_content(result).as_deref(),
            Some(
                "script loading, last script loading, change interactive, handler interactive, \
                 content true, content at window, image, timer, change complete, \
                 handler complete, body onload true, load complete"
            )
        );
    }

    #[test]
    fn a_registered_property_declared_as_it_already_stands_copies_no_map() {
        let items = r#"<p class="item"><b>a</b></p>"#.repeat(100);
        let mut browser = Browser::new(bundle(&format!(
            r#"<style>
            @property --shift {{ syntax: "<length>"; inherits: false; initial-value: 0px; }}
            @property --turn {{ syntax: "<angle>"; inherits: false; initial-value: 0deg; }}
            body {{ margin: 0; }}
            * {{ --shift: 0px; --turn: initial; }}
            p, b {{ display: block; height: 1px; width: calc(10px + var(--shift)); }}
            #moved {{ --shift: 2em; --turn: var(--shift); font-size: 10px; }}
            </style>{items}<p id="moved"><b>b</b></p>"#
        )));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        crate::profile::enable(true);
        let layout = browser
            .layout(Size {
                width: 600.0,
                height: 400.0,
            })
            .expect("layout should build");
        let made = crate::profile::phases()
            .iter()
            .find(|(name, ..)| *name == "style: custom property map made")
            .map_or(0, |phase| phase.3);
        crate::profile::enable(false);
        let rows = &layout.body().children;
        assert_eq!(rows[0].rect.width, 10.0);
        assert_eq!(rows[100].rect.width, 30.0, "2em of the 10px it sets");
        assert_eq!(rows[100].children[0].rect.width, 10.0, "not inherited");
        // the top map, the one that moves, and its child's that moves back
        assert!(made <= 3, "made {made} maps for 203 elements");
    }

    #[test]
    fn a_registered_length_follows_a_font_size_that_reads_the_map() {
        let mut browser = Browser::new(bundle(
            r#"<style>
            @property --wide { syntax: "<length>"; inherits: true; initial-value: 0px; }
            body { margin: 0; --scale: 2; }
            #text { font-size: calc(var(--scale) * 10px); --wide: 2em; width: var(--wide); height: 10px; }
            </style><div id="text"></div>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let width = |browser: &Browser| {
            let layout = browser
                .layout(Size {
                    width: 600.0,
                    height: 400.0,
                })
                .expect("layout should build");
            layout.body().children[0].rect.width
        };
        assert_eq!(width(&browser), 40.0);
        browser
            .evaluate_script(r#"document.body.style.setProperty("--scale", "3")"#)
            .expect("the write should run");
        assert_eq!(width(&browser), 60.0);
    }

    #[test]
    fn an_element_asks_each_ancestor_about_motion_once_a_layout() {
        let depth = 24;
        let mut browser = Browser::new(bundle(&format!(
            r#"<style>
            @property --turn {{ syntax: "<number>"; inherits: true; initial-value: 0; }}
            @keyframes turn {{ from {{ --turn: 0; }} to {{ --turn: 1; }} }}
            div {{ animation-name: none; }}
            #spinner {{ animation: turn 1s infinite; }}
            </style><p id="spinner">s</p>{}leaf{}"#,
            "<div>".repeat(depth),
            "</div>".repeat(depth)
        )));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        crate::profile::enable(true);
        browser
            .layout(Size {
                width: 600.0,
                height: 400.0,
            })
            .expect("layout should build");
        let matched = crate::profile::phases()
            .iter()
            .find(|(name, ..)| *name == "style: motion rules matched against an element")
            .map_or(0, |phase| phase.3);
        crate::profile::enable(false);
        assert!(matched > 0, "the page has rules that declare motion");
        // without the kept answers this is the square of the depth
        assert!(
            matched <= 4 * depth as u64,
            "matched motion rules {matched} times for {depth} nested elements"
        );
    }

    #[test]
    fn a_resize_that_flips_no_media_query_keeps_the_cascades() {
        let mut browser = Browser::new(bundle(
            "<style>p { color: red; } @media (min-width: 500px) { p { color: blue; } }</style><p>a</p><p>b</p>",
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let at = |browser: &Browser, width: f32| {
            browser
                .layout(Size {
                    width,
                    height: 200.0,
                })
                .expect("layout should build")
                .body()
                .children[0]
                .text[0]
                .color
        };
        assert_eq!(at(&browser, 300.0), Color::opaque(255, 0, 0));
        crate::profile::enable(true);
        assert_eq!(at(&browser, 350.0), Color::opaque(255, 0, 0));
        let dropped = |name: &str| {
            crate::profile::phases()
                .iter()
                .any(|(phase, ..)| *phase == name)
        };
        assert!(!dropped("kept: all cascades dropped"));
        assert_eq!(at(&browser, 600.0), Color::opaque(0, 0, 255));
        assert!(dropped("kept: cascades dropped by a media query"));
        crate::profile::enable(false);
    }

    #[test]
    fn media_queries_follow_the_requested_viewport() {
        let mut browser = Browser::new(bundle(
            "<style>p { color: red; } @media screen and (min-width: 500px) { p { color: blue; } } @media (max-height: 100px) { p { color: #42d3b4; } }</style><p>responsive</p>",
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("responsive page should load");
        let narrow = browser
            .layout(Size {
                width: 400.0,
                height: 200.0,
            })
            .expect("narrow layout should build");
        assert_eq!(
            narrow.body().children[0].text[0].color,
            Color::opaque(255, 0, 0)
        );
        let wide = browser
            .layout(Size {
                width: 600.0,
                height: 200.0,
            })
            .expect("wide layout should build");
        assert_eq!(
            wide.body().children[0].text[0].color,
            Color::opaque(0, 0, 255)
        );
        let short = browser
            .layout(Size {
                width: 400.0,
                height: 80.0,
            })
            .expect("short layout should build");
        assert_eq!(
            short.body().children[0].text[0].color,
            Color::opaque(66, 211, 180)
        );
    }

    #[test]
    fn canvas_bitmaps_paint_at_their_natural_size() {
        let mut browser = Browser::new(bundle(
            r##"<body style="margin: 0"><canvas id="art" width="40" height="30">fallback text</canvas><script>
                const ctx = document.getElementById("art").getContext("2d");
                ctx.fillStyle = "#ff0000";
                ctx.fillRect(0, 0, 40, 30);
            </script></body>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("canvas page should load");
        let canvas = browser
            .paint(Size {
                width: 160.0,
                height: 120.0,
            })
            .expect("canvas page should paint");
        let pixel = |x: usize, y: usize| canvas.rgba_pixels()[(y * 160 + x) * 4..][..4].to_vec();
        assert_eq!(pixel(0, 0), [255, 0, 0, 255]);
        assert_eq!(pixel(39, 29), [255, 0, 0, 255]);
        assert_ne!(pixel(40, 10), [255, 0, 0, 255]);
        assert_ne!(pixel(10, 30), [255, 0, 0, 255]);
    }

    #[test]
    fn packaged_svg_images_reach_the_custom_paint_path() {
        let mut resources = bundle(
            r#"<img id="icon" src="/icon.svg" style="display: block; width: 80px; height: 48px">"#,
        );
        resources
            .insert(
                "/icon.svg",
                "image/svg+xml",
                br##"<svg width="16" height="10" viewbox="0 0 16 10"><rect width="16" height="10" fill="#07131f"/><circle cx="5" cy="5" r="3" fill="#6ee7c5"/><rect x="10" y="2" width="4" height="6" fill="#e06c75"/></svg>"##.to_vec(),
            )
            .expect("svg resource should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("image page should load");
        let layout = browser
            .layout(Size {
                width: 120.0,
                height: 80.0,
            })
            .expect("image layout should build");
        assert_eq!(layout.images.len(), 1);
        let canvas = browser
            .paint(Size {
                width: 120.0,
                height: 80.0,
            })
            .expect("image page should paint");
        assert!(
            canvas
                .rgba_pixels()
                .as_chunks::<4>()
                .0
                .contains(&[110, 231, 197, 255])
        );
        assert!(
            canvas
                .rgba_pixels()
                .as_chunks::<4>()
                .0
                .contains(&[224, 108, 117, 255])
        );
    }

    #[test]
    fn inline_svgs_size_from_attributes_and_view_boxes_and_take_css_paint() {
        let mut browser = Browser::new(bundle(
            r##"<style>.styled path { fill: #0000ff }</style><div style="width: 200px"><svg width="24" height="24" viewBox="0 0 12 12" style="display: block; color: #ff0000"><path d="M0 0H12V12H0Z" fill="currentColor"/></svg><svg class="styled" width="24" height="24" style="display: block"><path d="M0 0h24v24h-24z" fill="#00ff00"/></svg><svg viewBox="0 0 4 2" style="display: block"></svg><svg style="display: block"></svg></div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("svg page should load");
        let viewport = Size {
            width: 320.0,
            height: 360.0,
        };
        let layout = browser.layout(viewport).expect("svg layout should build");
        let block = find_box(&layout.root, "div").expect("div");
        let sizes: Vec<_> = block
            .children
            .iter()
            .map(|child| (child.rect.width, child.rect.height))
            .collect();
        assert_eq!(
            sizes,
            [(24.0, 24.0), (24.0, 24.0), (200.0, 100.0), (300.0, 150.0)]
        );
        let canvas = browser.paint(viewport).expect("svg page should paint");
        assert_eq!(pixel_at(&canvas, 12, 12), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&canvas, 12, 36), [0, 0, 255, 255]);
    }

    #[test]
    fn a_half_pixel_translate_draws_svg_vectors_at_the_moved_spot_without_resampling() {
        let mut browser = Browser::new(bundle(
            r##"<body style="margin: 0; background: #000"><svg width="4" height="4" style="display: block; translate: 0 0.5px"><rect y="0.5" width="4" height="1" fill="#fff"/></svg></body>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("svg page should load");
        let canvas = browser
            .paint(Size {
                width: 8.0,
                height: 8.0,
            })
            .expect("svg page should paint");
        assert_eq!(pixel_at(&canvas, 1, 0), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&canvas, 1, 1), [255, 255, 255, 255]);
        assert_eq!(pixel_at(&canvas, 1, 2), [0, 0, 0, 255]);
    }

    #[test]
    fn text_in_a_rounded_modal_is_grayscale_and_in_a_rounded_fixed_box_from_a_dense_display() {
        let mut resources = bundle(
            r##"<html><head><style>
                @font-face { font-family: "Ceri Web"; src: url(/fonts/ceri-test.woff2) format("woff2") }
                body { margin: 0; background: #000; color: #fff; font: 17px/40px "Ceri Web" }
                .card { left: 0; width: 200px; height: 40px; margin: 0; padding: 0; border: 0; background: #222; color: #fff; border-radius: 6px }
            </style></head><body>
            <p style="margin: 0; height: 40px">ABAB fi AB</p><p style="margin: 0; font-size: 0">ABAB fi AB</p>
            <div class="card" style="position: fixed; top: 40px">ABAB fi AB</div>
            <dialog id="box" class="card" style="top: 80px">ABAB fi AB</dialog>
            <script>document.getElementById("box").showModal();</script></body></html>"##,
        );
        let font = std::fs::read(format!(
            "{}/tests/fixtures/fonts/ceri-test.woff2",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("fixture font should exist");
        resources
            .insert("/fonts/ceri-test.woff2", "font/ttf", font)
            .expect("font should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 240.0,
            height: 130.0,
        };
        // pixels in a band of the page, by device scale, whose channels differ: the fringes
        // of text blended per subpixel
        let fringes = |scale: f32, band: u32| {
            let canvas = browser.paint_scaled(viewport, scale).expect("page paints");
            let rows =
                (band as f32 * 40.0 * scale) as u32..((band + 1) as f32 * 40.0 * scale) as u32;
            rows.flat_map(|y| (0..canvas.width()).map(move |x| (x, y)))
                .filter(|&(x, y)| {
                    let [red, green, blue, _] = pixel_at(&canvas, x, y);
                    red.abs_diff(green).max(green.abs_diff(blue)) > 24
                })
                .count()
        };
        // only directwrite rasterizes per subpixel, so elsewhere all text is grayscale
        if cfg!(windows) {
            assert!(fringes(1.0, 0) > 0, "page text blends per subpixel");
            assert!(fringes(1.0, 1) > 0, "a fixed box is no layer at 1x");
            assert!(fringes(1.5, 0) > 0);
        }
        assert_eq!(fringes(1.0, 2), 0, "a modal is a layer at any scale");
        assert_eq!(fringes(1.5, 1), 0, "a fixed box is a layer from 1.5x");
        assert_eq!(fringes(1.5, 2), 0);
    }

    fn image_bundle(source: &str) -> ResourceBundle {
        let mut resources = bundle(source);
        for name in [
            "rgb8.png",
            "rgba8.png",
            "baseline-420.jpg",
            "frame.gif",
            "animated.gif",
        ] {
            let bytes = std::fs::read(format!(
                "{}/tests/fixtures/{name}",
                env!("CARGO_MANIFEST_DIR")
            ))
            .expect("image fixture should exist");
            resources
                .insert(&format!("/{name}"), mime_type_for(Path::new(name)), bytes)
                .expect("image fixture should be accepted");
        }
        resources
    }

    fn image_page(
        source: &str,
        width: f32,
        height: f32,
    ) -> (Browser, Rc<LayoutDocument>, Arc<Canvas>) {
        let mut browser = Browser::new(image_bundle(source));
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load"),
            NavigationStatus::Loaded
        );
        let viewport = Size { width, height };
        let layout = browser.layout(viewport).expect("layout should build");
        let canvas = browser.paint(viewport).expect("page should paint");
        (browser, layout, canvas)
    }

    fn find_box<'a>(
        layout: &'a crate::layout::LayoutBox,
        tag: &str,
    ) -> Option<&'a crate::layout::LayoutBox> {
        if layout.tag == tag {
            return Some(layout);
        }
        layout
            .children
            .iter()
            .find_map(|child| find_box(child, tag))
    }

    fn pixel_at(canvas: &Canvas, x: u32, y: u32) -> [u8; 4] {
        let index = ((y * canvas.width() + x) * 4) as usize;
        canvas.rgba_pixels()[index..index + 4]
            .try_into()
            .expect("four channels")
    }

    // the generated fixtures color pixel (x, y) from its coordinates
    fn fixture_color(x: u32, y: u32) -> [u8; 4] {
        [
            ((x * 19 + y * 7) % 256) as u8,
            ((x * 5 + y * 31) % 256) as u8,
            ((x * 11 + y * 13 + 40) % 256) as u8,
            255,
        ]
    }

    #[test]
    fn an_inline_image_takes_its_natural_size_and_sits_on_the_line() {
        let (_, layout, canvas) = image_page(
            "<style>body { margin: 0; } p { margin: 0; font-size: 16px; }</style><p>logo <img src=\"/rgb8.png\"> text</p>",
            200.0,
            60.0,
        );
        let image = find_box(&layout.root, "img").expect("the image should lay out");
        assert_eq!((image.rect.width, image.rect.height), (13.0, 7.0));
        assert!(image.rect.x > 0.0, "the image follows the text before it");
        let paragraph = find_box(&layout.root, "p").expect("paragraph");
        let after = paragraph
            .text
            .iter()
            .find(|run| run.text.trim() == "text")
            .expect("text after the image");
        assert!(after.x >= image.rect.x + image.rect.width);
        let (x, y) = (image.rect.x as u32, image.rect.y as u32);
        assert_eq!(pixel_at(&canvas, x + 2, y + 3), fixture_color(2, 3));
    }

    #[test]
    fn an_svg_image_with_only_a_ratio_fills_its_room_and_draws_sharp_at_any_size() {
        let svg = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 4 2'%3E%3Crect width='2' height='2' fill='%23f00'/%3E%3C/svg%3E";
        let (_, layout, canvas) = image_page(
            &format!(
                "<style>body {{ margin: 0 }} div {{ width: 200px }} img {{ display: block }}</style><div><img id=a src=\"{svg}\"></div><div style=\"display: grid; height: 300px\"><img src=\"{svg}\" style=\"max-height: 40px\"></div>"
            ),
            300.0,
            400.0,
        );
        let mut images = Vec::new();
        let mut stack = vec![&layout.root];
        while let Some(layout_box) = stack.pop() {
            if layout_box.tag == "img" {
                images.push(layout_box.rect);
            }
            stack.extend(layout_box.children.iter().rev().map(|child| &**child));
        }
        let sizes: Vec<_> = images
            .iter()
            .map(|rect| (rect.width, rect.height))
            .collect();
        // the first takes its block's width, the grid's keeps its ratio under its limit
        assert_eq!(sizes, [(200.0, 100.0), (80.0, 40.0)]);
        // the red half ends at the middle with no blur from a small picture scaled up
        assert_eq!(pixel_at(&canvas, 98, 50), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&canvas, 101, 50)[1], 255);
    }

    #[test]
    fn one_declared_side_scales_the_other_by_the_natural_ratio() {
        let (_, layout, _) = image_page(
            "<style>body { margin: 0; }</style><img src=\"/rgb8.png\" style=\"display: block; width: 26px\"><div style=\"width: 30px; aspect-ratio: 3 / 1\"></div>",
            200.0,
            60.0,
        );
        let image = find_box(&layout.root, "img").expect("image");
        assert_eq!((image.rect.width, image.rect.height), (26.0, 14.0));
        let block = find_box(&layout.root, "div").expect("div");
        assert_eq!(block.rect.height, 10.0);
    }

    #[test]
    fn object_fit_contain_letterboxes_and_cover_crops() {
        let (_, _, canvas) = image_page(
            "<style>body { margin: 0; } img { display: block; width: 26px; height: 26px; }</style><img src=\"/rgb8.png\" style=\"object-fit: contain\"><img src=\"/rgb8.png\" style=\"object-fit: cover\">",
            100.0,
            60.0,
        );
        let blank = pixel_at(&canvas, 99, 59);
        // contain scales by two and centers vertically, leaving white bands above and below
        assert_eq!(pixel_at(&canvas, 13, 1), blank);
        assert_ne!(pixel_at(&canvas, 13, 13), blank);
        // cover fills the whole square
        assert_ne!(pixel_at(&canvas, 1, 27), blank);
        assert_ne!(pixel_at(&canvas, 24, 51), blank);
    }

    #[test]
    fn animated_images_show_the_frame_the_clock_reaches() {
        let bytes = std::fs::read(format!(
            "{}/tests/fixtures/animated.gif",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("fixture");
        let first = Arc::new(crate::image::decode_image(&bytes, "image/gif").expect("first frame"));
        let mut animation =
            crate::animated::Animation::new(&bytes, first.clone(), 0).expect("an animation");
        let delay = animation.next_change(0).expect("a second frame comes");
        let second = animation.frame_at(delay);
        // a pixel the second frame changes to an opaque colour
        let (x, y) = (0..first.height)
            .flat_map(|y| (0..first.width).map(move |x| (x, y)))
            .find(|&(x, y)| {
                second.pixel(x, y) != first.pixel(x, y) && second.pixel(x, y).alpha == 255
            })
            .expect("the frames differ");
        let (mut browser, _, before) = image_page(
            "<style>body { margin: 0 } img { display: block }</style><img src=\"/animated.gif\">",
            100.0,
            100.0,
        );
        let viewport = Size {
            width: 100.0,
            height: 100.0,
        };
        assert!(browser.next_wake().is_some_and(|wake| wake <= delay));
        browser.advance_time(delay).expect("time should advance");
        let after = browser.paint(viewport).expect("page should paint");
        let want = second.pixel(x, y);
        assert_ne!(pixel_at(&before, x, y), pixel_at(&after, x, y));
        assert_eq!(
            pixel_at(&after, x, y),
            [want.red, want.green, want.blue, 255]
        );
    }

    #[test]
    fn object_position_moves_the_fitted_picture() {
        let (_, _, canvas) = image_page(
            "<style>body { margin: 0; } img { display: block; width: 26px; height: 26px; }</style><img src=\"/rgb8.png\" style=\"object-fit: contain; object-position: top\"><img src=\"/rgb8.png\" style=\"object-fit: contain; object-position: 0 100%\"><img src=\"/rgb8.png\" style=\"object-fit: none; object-position: 2px 3px\">",
            100.0,
            80.0,
        );
        let blank = pixel_at(&canvas, 99, 79);
        // contain makes the picture 26 by 14, at the top of the first box and the bottom of
        // the second
        assert_ne!(pixel_at(&canvas, 13, 1), blank);
        assert_eq!(pixel_at(&canvas, 13, 20), blank);
        assert_eq!(pixel_at(&canvas, 13, 26 + 5), blank);
        assert_ne!(pixel_at(&canvas, 13, 26 + 20), blank);
        // none keeps the natural size, shifted by the lengths
        assert_eq!(pixel_at(&canvas, 2 + 4, 52 + 3 + 5), fixture_color(4, 5));
        assert_eq!(pixel_at(&canvas, 1, 52 + 1), blank);
    }

    #[test]
    fn data_urls_decode_without_reaching_the_resource_bundle() {
        let (_, layout, canvas) = image_page(
            "<style>body { margin: 0; }</style><img style=\"display: block\" src=\"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAA0AAAAHCAIAAABcElBNAAAAJHRFWHRDb21tZW50AGFuY2lsbGFyeSBjaHVua3MgYXJlIHNraXBwZWQXJBj8AAAAQElEQVR42mNgYNAQZjVW47Kz5Pf0EQmJl4wvkstqVS6dodGwWrd7n9G0i+YLn9isYWSXNxVm5SaImNjleYlBzHx2erxCwNKhtwAAAEFJREFUPAQRC0g5KzdBxKA8O9NsQYnn0vqYVV3566c2bVkwdefqFfu27T588NyJMw/PXv9y6RH79beMWrvKiPEHAPIZMLzOFGjtAAAAAElFTkSuQmCC\">",
            100.0,
            40.0,
        );
        assert_eq!(layout.images.len(), 1);
        assert_eq!(pixel_at(&canvas, 4, 5), fixture_color(4, 5));
    }

    #[test]
    fn background_images_position_tile_and_respect_no_repeat() {
        let (_, _, canvas) = image_page(
            "<style>body { margin: 0; } div { width: 60px; height: 20px; }</style><div style=\"background: url('/rgb8.png') no-repeat 10px 5px\"></div><div style=\"background-image: url(/rgb8.png)\"></div><div style=\"background: url(/rgb8.png) center / 26px auto no-repeat\"></div>",
            100.0,
            80.0,
        );
        let blank = pixel_at(&canvas, 99, 79);
        assert_eq!(pixel_at(&canvas, 12, 8), fixture_color(2, 3));
        assert_eq!(pixel_at(&canvas, 1, 1), blank);
        assert_eq!(pixel_at(&canvas, 30, 15), blank);
        // the repeating background tiles every 13 by 7 pixels from the box origin
        assert_eq!(pixel_at(&canvas, 15, 20 + 10), fixture_color(2, 3));
        // a sized and centered background leaves the box corners empty
        assert_eq!(pixel_at(&canvas, 1, 41), blank);
        assert_ne!(pixel_at(&canvas, 30, 50), blank);
    }

    #[test]
    fn inline_blocks_shrink_to_their_content_and_flow_with_text() {
        let (_, layout, _) = image_page(
            "<style>body { margin: 0; } p { margin: 0; font-size: 16px; } span.badge { display: inline-block; padding: 2px; background: #ff0000; }</style><p>before <span class=\"badge\">new</span> after</p>",
            300.0,
            60.0,
        );
        let paragraph = find_box(&layout.root, "p").expect("paragraph");
        let badge = paragraph
            .children
            .iter()
            .find(|child| child.tag == "span")
            .expect("the inline-block lays out as a box");
        assert!(
            badge.rect.width < 100.0,
            "an auto width shrinks to the content"
        );
        let before = paragraph
            .text
            .iter()
            .find(|run| run.text.trim() == "before")
            .expect("before");
        let after = paragraph
            .text
            .iter()
            .find(|run| run.text.trim() == "after")
            .expect("after");
        assert!(badge.rect.x >= before.x + before.width);
        assert!(after.x >= badge.rect.x + badge.rect.width);
    }

    #[test]
    fn jpeg_and_gif_images_reach_the_frame() {
        let (_, layout, canvas) = image_page(
            "<style>body { margin: 0; } img { display: block; }</style><img src=\"/baseline-420.jpg\"><img src=\"/frame.gif\">",
            100.0,
            80.0,
        );
        let blank = pixel_at(&canvas, 99, 79);
        assert_eq!(layout.images.len(), 2);
        let jpeg = find_box(&layout.root, "img").expect("jpeg");
        assert_eq!((jpeg.rect.width, jpeg.rect.height), (61.0, 37.0));
        assert_ne!(pixel_at(&canvas, 30, 18), blank);
    }

    fn close(actual: [u8; 4], expected: [u8; 3]) -> bool {
        actual[..3]
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual.abs_diff(expected) <= 3)
    }

    #[test]
    fn opacity_fades_a_subtree_as_one_group() {
        let (_, _, canvas) = image_page(
            "<style>body { margin: 0; } #paper { background: #ffffff; width: 100px; height: 100px; }</style><div id=\"paper\"><div style=\"opacity: 0.5; width: 40px; height: 40px; background: #ff0000\"><div style=\"width: 20px; height: 20px; background: #0000ff\"></div></div><div style=\"opacity: 0.5\"><div style=\"opacity: 0.5; width: 10px; height: 10px; background: #ff0000\"></div></div><div style=\"opacity: 0.5; width: 13px; height: 7px\"><img style=\"display: block\" src=\"/rgb8.png\"></div></div>",
            100.0,
            100.0,
        );
        // the child covers the parent inside the group, so no red shows through the blue
        assert!(
            close(pixel_at(&canvas, 10, 10), [128, 128, 255]),
            "{:?}",
            pixel_at(&canvas, 10, 10)
        );
        assert!(
            close(pixel_at(&canvas, 30, 30), [255, 128, 128]),
            "{:?}",
            pixel_at(&canvas, 30, 30)
        );
        // nested groups multiply
        assert!(
            close(pixel_at(&canvas, 5, 45), [255, 191, 191]),
            "{:?}",
            pixel_at(&canvas, 5, 45)
        );
        // images inside a faded group fade with it
        let [red, green, blue, _] = fixture_color(4, 3);
        let mix = |value: u8| ((u16::from(value) + 255) / 2) as u8;
        assert!(
            close(pixel_at(&canvas, 4, 53), [mix(red), mix(green), mix(blue)]),
            "{:?}",
            pixel_at(&canvas, 4, 53)
        );
    }

    #[test]
    fn text_inside_a_faded_box_fades_and_still_takes_clicks() {
        let mut browser = Browser::new(bundle(
            "<style>body { margin: 0; } #paper { background: #ffffff; padding: 4px; } button { display: block; width: 80px; height: 30px; color: #000000; background: #ffffff; font-size: 16px; }</style><div id=\"paper\"><div style=\"opacity: 0.4\"><button id=\"go\">GO</button></div><p id=\"status\">idle</p></div><script>document.getElementById('go').addEventListener('click', () => { document.getElementById('status').textContent = 'clicked'; });</script>",
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 120.0,
            height: 80.0,
        };
        let canvas = browser.paint(viewport).expect("page should paint");
        let darkest = (4..34)
            .flat_map(|y| (4..84).map(move |x| (x, y)))
            .map(|(x, y)| pixel_at(&canvas, x, y)[0])
            .min()
            .expect("button pixels");
        assert!(
            darkest >= 140,
            "black text at 40% opacity stays light, got {darkest}"
        );
        assert!(
            browser
                .click_at(viewport, 20.0, 15.0)
                .expect("click should route")
        );
        let document = browser.document().expect("document");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("clicked")
        );
    }

    #[test]
    fn rotation_moves_pixels_around_the_transform_origin() {
        let (_, _, canvas) = image_page(
            "<style>body { margin: 0; }</style><div style=\"margin: 20px; width: 40px; height: 20px; background: #ff0000; transform: rotate(90deg)\"></div><div style=\"margin-left: 20px; width: 40px; height: 20px; background: #0000ff; rotate: 90deg; transform-origin: left top\"></div>",
            120.0,
            120.0,
        );
        let blank = pixel_at(&canvas, 119, 119);
        // the 40 by 20 box turns about its center (40, 30) into a 20 by 40 box
        assert!(
            close(pixel_at(&canvas, 40, 15), [255, 0, 0]),
            "{:?}",
            pixel_at(&canvas, 40, 15)
        );
        assert_eq!(pixel_at(&canvas, 25, 30), blank);
        // the individual rotate property turns the second box about its top-left corner
        assert!(
            close(pixel_at(&canvas, 10, 75), [0, 0, 255]),
            "{:?}",
            pixel_at(&canvas, 10, 75)
        );
        assert_eq!(pixel_at(&canvas, 45, 65), blank);
    }

    #[test]
    fn clicks_land_on_scaled_and_rotated_controls() {
        let mut browser = Browser::new(bundle(
            "<style>body { margin: 0; } button { display: block; width: 40px; height: 20px; border: 0; padding: 0; }</style><button id=\"scaled\" style=\"transform: scale(2); transform-origin: 0 0\">a</button><button id=\"turned\" style=\"position: absolute; left: 100px; top: 0; transform: rotate(90deg)\">b</button><p id=\"status\">idle</p><script>for (const id of ['scaled', 'turned']) { document.getElementById(id).addEventListener('click', () => { document.getElementById('status').textContent = id; }); }</script>",
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 200.0,
            height: 120.0,
        };
        let status = |browser: &Browser| {
            let document = browser.document().expect("document");
            let status = document
                .borrow()
                .find_element_by_id("status")
                .expect("status");
            document.borrow().element_text_content(status)
        };
        assert!(browser.click_at(viewport, 70.0, 35.0).expect("click"));
        assert_eq!(status(&browser).as_deref(), Some("scaled"));
        // the rotated button stands upright around its center (120, 10)
        assert!(browser.click_at(viewport, 120.0, 25.0).expect("click"));
        assert_eq!(status(&browser).as_deref(), Some("turned"));
        // where the unrotated button would have been, nothing is hit
        let layout = browser.layout(viewport).expect("layout");
        let turned = layout.hit_test(120.0, 25.0);
        assert_ne!(layout.hit_test(137.0, 5.0), turned);
    }

    #[test]
    fn positioned_boxes_apply_their_transforms() {
        let (_, _, canvas) = image_page(
            "<style>body { margin: 0; }</style><div style=\"position: absolute; left: 10px; top: 10px; width: 20px; height: 20px; background: #0000ff; transform: translateX(30px)\"></div><div style=\"position: fixed; left: 10px; top: 60px; width: 40px; height: 10px; background: #00ff00; transform: rotate(90deg)\"></div>",
            120.0,
            120.0,
        );
        let blank = pixel_at(&canvas, 119, 119);
        assert!(close(pixel_at(&canvas, 45, 20), [0, 0, 255]));
        assert_eq!(pixel_at(&canvas, 15, 20), blank);
        assert!(
            close(pixel_at(&canvas, 30, 50), [0, 255, 0]),
            "{:?}",
            pixel_at(&canvas, 30, 50)
        );
        assert_eq!(pixel_at(&canvas, 12, 65), blank);
    }

    #[test]
    fn perspective_foreshortens_and_hidden_back_faces_disappear() {
        let mut browser = Browser::new(bundle(
            "<style>body { margin: 0; } .stage { perspective: 200px; width: 100px; height: 40px; } .card { width: 100px; height: 40px; background: #ff0000; }</style><div class=\"stage\"><div class=\"card\" style=\"transform: rotateY(60deg)\"></div></div><div class=\"stage\"><div id=\"flipped\" class=\"card\" style=\"transform: rotateY(180deg); backface-visibility: hidden\"></div></div><script>document.getElementById('flipped').addEventListener('click', () => { document.title = 'hit'; });</script>",
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 120.0,
            height: 100.0,
        };
        let canvas = browser.paint(viewport).expect("paint");
        let blank = pixel_at(&canvas, 119, 99);
        // turned 60 degrees, the card is much narrower than its 100px layout width
        assert!(close(pixel_at(&canvas, 50, 20), [255, 0, 0]));
        assert_eq!(pixel_at(&canvas, 3, 20), blank);
        assert_eq!(pixel_at(&canvas, 97, 20), blank);
        // the flipped card shows its hidden back face, so nothing paints or takes input
        assert_eq!(pixel_at(&canvas, 50, 60), blank);
        let layout = browser.layout(viewport).expect("layout");
        let hit = layout.hit_test(50.0, 60.0);
        let flipped = browser
            .document()
            .expect("document")
            .borrow()
            .find_element_by_id("flipped")
            .expect("flipped card");
        assert_ne!(hit, Some(flipped));
    }

    #[test]
    fn unsupported_or_cross_origin_images_stay_out_of_the_frame() {
        let mut resources = bundle(
            r#"<img src="/fake.png" style="display: block; width: 24px; height: 24px"><img src="https://outside.invalid/icon.svg" style="display: block; width: 24px; height: 24px">"#,
        );
        resources
            .insert("/fake.png", "image/png", vec![0, 1, 2, 3])
            .expect("fake image resource should be accepted");
        let mut browser = Browser::new(resources);
        assert_eq!(
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("page should load"),
            NavigationStatus::Loaded
        );
        let layout = browser
            .layout(Size {
                width: 120.0,
                height: 80.0,
            })
            .expect("layout should build");
        assert!(layout.images.is_empty());
    }

    #[test]
    fn dynamic_pseudo_classes_follow_pointer_focus_and_checked_state() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                button { display: block; width: 120px; height: 40px; background: #111111; border: 0; }
                button:hover { background: #ff0000; }
                button:focus { border: 3px solid #00ff00; }
                input { display: block; width: 24px; height: 24px; background: #111111; }
                input:checked { appearance: none; background: #0000ff; }
            </style>
            <button id="go">go</button><input id="check" type="checkbox">"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("pseudo-class page should load");
        let initial = browser
            .layout(Size {
                width: 240.0,
                height: 180.0,
            })
            .expect("initial layout should build");
        assert_eq!(
            initial.body().children[0].background,
            Color::opaque(17, 17, 17)
        );
        assert_eq!(initial.body().children[0].border.widths.top, 0.0);

        assert!(
            browser
                .dispatch_at(
                    Size {
                        width: 240.0,
                        height: 180.0,
                    },
                    20.0,
                    20.0,
                    "pointermove",
                )
                .expect("pointer move should update hover")
        );
        let hovered = browser
            .layout(Size {
                width: 240.0,
                height: 180.0,
            })
            .expect("hovered layout should build");
        assert_eq!(
            hovered.body().children[0].background,
            Color::opaque(255, 0, 0)
        );

        assert!(
            browser
                .click_at(
                    Size {
                        width: 240.0,
                        height: 180.0,
                    },
                    20.0,
                    20.0,
                )
                .expect("button click should focus")
        );
        let focused = browser
            .layout(Size {
                width: 240.0,
                height: 180.0,
            })
            .expect("focused layout should build");
        assert_eq!(focused.body().children[0].border.widths.top, 3.0);

        assert!(browser.click_id("check").expect("checkbox should click"));
        let checked = browser
            .layout(Size {
                width: 240.0,
                height: 180.0,
            })
            .expect("checked layout should build");
        assert_eq!(
            checked.body().children[1].background,
            Color::opaque(0, 0, 255)
        );
    }

    #[test]
    fn layout_idle_rest_expires_caches_during_opacity_pulse() {
        let mut browser = Browser::new(bundle(
            r##"<style>
                @keyframes pulse { 0% { opacity: 1; } 50% { opacity: 0.4; } 100% { opacity: 1; } }
                #badge { width: 40px; height: 20px; background: #cc4422; animation: pulse 1000ms linear infinite; }
            </style><div id="badge">off</div>"##,
        ));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let viewport = Size {
            width: 240.0,
            height: 180.0,
        };
        browser.sample_transitions(viewport).expect("sample");
        let initial = browser.layout(viewport).expect("initial layout");
        assert!(browser.last_full_layout.get().is_some());

        // backdate the recorded wall instant so the five-second layout idle rest triggers
        browser.last_full_layout.set(Some((
            std::time::Instant::now() - std::time::Duration::from_secs(6),
            0,
        )));
        browser.advance_time(5_500).expect("advance time");
        browser.sample_transitions(viewport).expect("sample");
        let pulsed = browser.layout(viewport).expect("pulsed layout");
        assert!(
            browser.last_full_layout.get().is_none(),
            "paint-only motion should expire layout caches once five idle seconds pass"
        );
        assert_ne!(
            initial.body().children[0].opacity,
            pulsed.body().children[0].opacity
        );
    }

    #[test]
    fn app_url_parse_web_and_resolve_across_origins() {
        let url = AppUrl::parse_web("HTTPS://Example.COM:443/docs/hello%20world?q=rust#top")
            .expect("web url should parse");
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.origin(), "https://example.com");
        assert_eq!(url.host(), "example.com");
        assert_eq!(url.path(), "/docs/hello%20world");
        assert_eq!(url.query(), "q=rust");
        assert_eq!(url.fragment(), "top");
        assert_eq!(
            url.to_string(),
            "https://example.com/docs/hello%20world?q=rust#top"
        );
        let escaped = url.resolve("/a%2Bb%3D/x.js").expect("escaped path");
        assert_eq!(escaped.path(), "/a%2Bb%3D/x.js");
        assert_eq!(escaped.to_string(), "https://example.com/a%2Bb%3D/x.js");
        assert_eq!(
            escaped.resolve("y z.js").expect("sibling").to_string(),
            "https://example.com/a%2Bb%3D/y%20z.js"
        );

        let local = AppUrl::parse_web("http://LOCALHOST:8080/api").expect("http port url");
        assert_eq!(local.scheme(), "http");
        assert_eq!(local.origin(), "http://localhost:8080");
        assert_eq!(local.host(), "localhost:8080");
        assert_eq!(local.path(), "/api");

        let default_http = AppUrl::parse_web("http://example.com:80").expect("default port 80");
        assert_eq!(default_http.origin(), "http://example.com");
        assert_eq!(default_http.path(), "/");

        assert!(AppUrl::parse_web("ftp://example.com/file").is_err());
        assert!(AppUrl::parse_web("javascript:void(0)").is_err());

        let proto_rel = local
            .resolve("//cdn.other.test/app.js")
            .expect("protocol-relative");
        assert_eq!(proto_rel.origin(), "http://cdn.other.test");
        assert_eq!(proto_rel.path(), "/app.js");

        let cross = url
            .resolve("https://other.test:8443/v2/items?a=1#h")
            .expect("absolute");
        assert_eq!(cross.origin(), "https://other.test:8443");
        assert_eq!(cross.path(), "/v2/items");
        assert_eq!(cross.query(), "a=1");
        assert_eq!(cross.fragment(), "h");

        let rel = url.resolve("../sub/page.html?x=2").expect("relative");
        assert_eq!(rel.origin(), "https://example.com");
        assert_eq!(rel.path(), "/sub/page.html");
        assert_eq!(rel.query(), "x=2");
        assert_eq!(rel.fragment(), "");

        let frag = url.resolve("#bottom").expect("fragment");
        assert_eq!(frag.path(), "/docs/hello%20world");
        assert_eq!(frag.query(), "q=rust");
        assert_eq!(frag.fragment(), "bottom");
    }

    #[test]
    fn web_mode_navigates_redirects_and_loads_cross_origin_resources() {
        struct WebTestProvider;
        impl ResourceProvider for WebTestProvider {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }

            fn provide_response(
                &self,
                request: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let url = request.url();
                let key = format!("{} {}{}", request.method(), url.origin(), url.path());
                match key.as_str() {
                    "GET https://alpha.example/" => {
                        let html = r#"<!doctype html><html><head><title>Alpha</title>
                        <link rel="stylesheet" href="https://beta.example:8443/theme.css"></head>
                        <body><p id="out">init</p>
                        <a id="go" href="https://beta.example:8443/next">next</a>
                        <form id="f" method="post" action="https://alpha.example/submit">
                            <input name="k" value="v">
                        </form>
                        <script src="//beta.example:8443/app.js"></script>
                        </body></html>"#;
                        Ok(Some(
                            ResourceResponse::new(200, "text/html", BTreeMap::new(), html.as_bytes())
                                .unwrap(),
                        ))
                    }
                    "GET https://beta.example:8443/theme.css" => Ok(Some(
                        ResourceResponse::new(
                            200,
                            "text/css",
                            BTreeMap::new(),
                            b"body { background: #102030; }".to_vec(),
                        )
                        .unwrap(),
                    )),
                    "GET https://beta.example:8443/app.js" => Ok(Some(
                        ResourceResponse::new(
                            200,
                            "application/javascript",
                            BTreeMap::new(),
                            b"document.getElementById('out').textContent = location.origin + '|' + location.protocol;".to_vec(),
                        )
                        .unwrap(),
                    )),
                    "GET https://beta.example:8443/next" => Ok(Some(
                        ResourceResponse::new(
                            200,
                            "text/html",
                            BTreeMap::new(),
                            b"<title>Beta</title><p id='p'>beta</p>".to_vec(),
                        )
                        .unwrap(),
                    )),
                    "GET https://alpha.example/redir" => {
                        let mut headers = BTreeMap::new();
                        headers.insert(
                            "location".to_string(),
                            "http://gamma.example/landed".to_string(),
                        );
                        Ok(Some(
                            ResourceResponse::new(302, "text/plain", headers, Vec::new()).unwrap(),
                        ))
                    }
                    "GET http://gamma.example/landed" => Ok(Some(
                        ResourceResponse::new(
                            200,
                            "text/html",
                            BTreeMap::new(),
                            b"<title>Gamma</title><p id='g'>gamma</p>".to_vec(),
                        )
                        .unwrap(),
                    )),
                    "POST https://alpha.example/submit" => {
                        let mut headers = BTreeMap::new();
                        headers.insert(
                            "location".to_string(),
                            "https://beta.example:8443/next".to_string(),
                        );
                        Ok(Some(
                            ResourceResponse::new(303, "text/plain", headers, Vec::new()).unwrap(),
                        ))
                    }
                    _ => Ok(None),
                }
            }
        }

        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(WebTestProvider))
                .with_web_mode(true);

        assert_eq!(
            browser
                .navigate("https://alpha.example/")
                .expect("alpha should load"),
            NavigationStatus::Loaded
        );
        assert_eq!(
            browser.current_url_string().as_deref(),
            Some("https://alpha.example/")
        );
        assert!(!browser.can_go_back());
        assert!(!browser.can_go_forward());
        assert_eq!(
            browser.evaluate_script("document.getElementById('out').textContent"),
            Ok("https://alpha.example|https:".to_string())
        );

        browser.click_id("go").expect("link click should navigate");
        assert_eq!(
            browser.current_url_string().as_deref(),
            Some("https://beta.example:8443/next")
        );
        assert!(browser.can_go_back());
        assert!(!browser.can_go_forward());

        assert!(browser.back().expect("back should succeed"));
        assert_eq!(
            browser.current_url_string().as_deref(),
            Some("https://alpha.example/")
        );
        assert!(browser.can_go_forward());
        assert!(browser.forward().expect("forward should succeed"));
        assert_eq!(
            browser.current_url_string().as_deref(),
            Some("https://beta.example:8443/next")
        );
        assert_eq!(
            browser.reload().expect("reload should succeed"),
            NavigationStatus::Loaded
        );

        assert_eq!(
            browser
                .navigate("https://alpha.example/redir")
                .expect("redirect should follow"),
            NavigationStatus::Loaded
        );
        assert_eq!(
            browser.current_url_string().as_deref(),
            Some("http://gamma.example/landed")
        );
        assert_eq!(
            browser.evaluate_script("location.protocol + '//' + location.host"),
            Ok("http://gamma.example".to_string())
        );

        browser
            .navigate("https://alpha.example/")
            .expect("reload alpha");
        browser
            .evaluate_script("document.getElementById('f').requestSubmit()")
            .expect("form submit");
        assert_eq!(
            browser.current_url_string().as_deref(),
            Some("https://beta.example:8443/next")
        );
    }

    #[test]
    fn web_mode_routes_target_blank_and_window_open_to_link_opener() {
        struct Opener(RefCell<Vec<String>>);
        impl LinkOpener for Opener {
            fn open(&self, url: &str) {
                self.0.borrow_mut().push(url.to_string());
            }
        }
        struct StaticWeb;
        impl ResourceProvider for StaticWeb {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(Some(Resource::new(
                    "text/html",
                    br#"<a id="blank" target="_blank" href="/tab">tab</a>
                    <a id="same" href="/stay">stay</a>
                    <script>window.open("https://other.example/pop");</script>"#
                        .to_vec(),
                )))
            }
        }

        let opened = Rc::new(Opener(RefCell::new(Vec::new())));
        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(StaticWeb))
                .with_web_mode(true)
                .with_link_opener(opened.clone());
        browser
            .navigate("https://site.example/home")
            .expect("page loads");
        browser.click_id("blank").expect("target=_blank click");
        assert_eq!(
            browser.current_url_string().as_deref(),
            Some("https://site.example/home")
        );
        assert_eq!(
            *opened.0.borrow(),
            vec![
                "https://other.example/pop".to_string(),
                "https://site.example/tab".to_string(),
            ]
        );
        browser.click_id("same").expect("normal link navigates");
        assert_eq!(
            browser.current_url_string().as_deref(),
            Some("https://site.example/stay")
        );
    }

    #[test]
    fn web_mode_isolates_storage_by_origin_and_applies_user_css_and_scroll() {
        struct MultiOrigin;
        impl ResourceProvider for MultiOrigin {
            fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                let html = format!(
                    r#"<!doctype html><html><head><style>body {{ margin: 0; background: #ffffff; }}</style></head>
                    <body><div id="box" style="width: 100px; height: 600px;">{}</div></body></html>"#,
                    url.origin()
                );
                Ok(Some(Resource::new("text/html", html.into_bytes())))
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "ceri_web_storage_test_{}_{}",
            std::process::id(),
            next_generation()
        ));
        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(MultiOrigin))
                .with_storage_directory(&dir)
                .expect("storage dir")
                .with_web_mode(true)
                .with_see_through(true);

        browser.navigate("https://one.example/").expect("one loads");
        browser
            .evaluate_script("localStorage.setItem('k', 'v1'); sessionStorage.setItem('s', 's1')")
            .expect("storage set");

        browser.navigate("https://two.example/").expect("two loads");
        assert_eq!(
            browser.evaluate_script("localStorage.getItem('k')"),
            Ok("null".to_string())
        );
        assert_eq!(
            browser.evaluate_script("sessionStorage.getItem('s')"),
            Ok("null".to_string())
        );
        browser
            .evaluate_script("localStorage.setItem('k', 'v2')")
            .expect("two sets");

        browser
            .navigate("https://one.example/sub")
            .expect("one sub loads");
        assert_eq!(
            browser.evaluate_script("localStorage.getItem('k')"),
            Ok("v1".to_string())
        );
        assert_eq!(
            browser.evaluate_script("sessionStorage.getItem('s')"),
            Ok("s1".to_string())
        );

        let viewport = Size {
            width: 100.0,
            height: 100.0,
        };
        browser.set_viewport(viewport, 1.0);
        let before = browser.paint(viewport).expect("paint before user css");
        assert_eq!(pixel_at(&before, 10, 10), [255, 255, 255, 255]);

        browser.set_user_stylesheet(Some("body { background: #102030 !important; }".to_string()));
        let after = browser.paint(viewport).expect("paint with user css");
        assert_eq!(pixel_at(&after, 10, 10), [16, 32, 48, 255]);

        browser.set_user_stylesheet(None);
        let restored = browser.paint(viewport).expect("paint restored");
        assert_eq!(pixel_at(&restored, 10, 10), [255, 255, 255, 255]);

        browser.set_document_scroll_offset(0.0, 120.0);
        assert_eq!(browser.document_scroll_offset(), (0.0, 120.0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn web_mode_zoom_scales_layout_and_keeps_canvas_dimensions() {
        struct ZoomPage;
        impl ResourceProvider for ZoomPage {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                let html = r#"<!doctype html><html><head><style>
                    html, body { margin: 0; padding: 0; }
                    #btn { display: block; width: 40px; height: 40px; background: #123456; }
                </style></head><body>
                    <button id="btn" onclick="window.__clicked = true;">go</button>
                </body></html>"#;
                Ok(Some(Resource::new("text/html", html.as_bytes().to_vec())))
            }
        }

        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(ZoomPage))
                .with_web_mode(true);
        let viewport = Size {
            width: 100.0,
            height: 100.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser.navigate("https://zoom.test/").expect("load");
        assert_eq!(browser.zoom(), 1.0);

        browser.set_zoom(f32::NAN);
        assert_eq!(browser.zoom(), 1.0);
        browser.set_zoom(0.05);
        assert_eq!(browser.zoom(), 0.25);
        browser.set_zoom(9.0);
        assert_eq!(browser.zoom(), 5.0);

        browser.set_zoom(2.0);
        assert_eq!(browser.zoom(), 2.0);
        assert_eq!(
            browser.evaluate_script("window.innerWidth").as_deref(),
            Ok("50")
        );
        assert_eq!(
            browser
                .evaluate_script("window.devicePixelRatio")
                .as_deref(),
            Ok("2")
        );

        let canvas = browser.paint(viewport).expect("paint at 2x zoom");
        assert_eq!(canvas.width(), 100);
        assert_eq!(canvas.height(), 100);

        // 40px button at 2x zoom spans 80x80 physical CSS pixels; (60, 60) would miss at 1x
        assert!(
            browser
                .click_at(viewport, 60.0, 60.0)
                .expect("zoomed click")
        );
        assert_eq!(
            browser
                .evaluate_script("Boolean(window.__clicked)")
                .as_deref(),
            Ok("true")
        );
    }

    #[test]
    fn web_mode_console_logs_metrics_dom_tree_and_audio_mute() {
        struct ConsolePage;
        impl ResourceProvider for ConsolePage {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                let html = r#"<!doctype html><html><head><title>Log</title></head><body>
                    <main id="root"><p class="lead">Hello world</p><details id="d" open><summary>S</summary></details></main>
                    <script>
                        console.log('boot', 1);
                        console.warn('heads up');
                        console.error('oops');
                        if (!(document.getElementById('d') instanceof HTMLDetailsElement)) {
                            console.error('missing HTMLDetailsElement');
                        }
                    </script>
                </body></html>"#;
                Ok(Some(Resource::new("text/html", html.as_bytes().to_vec())))
            }
        }

        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(ConsolePage))
                .with_web_mode(true);
        let viewport = Size {
            width: 320.0,
            height: 240.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser.navigate("https://console.test/").expect("load");
        let _ = browser.paint(viewport).expect("paint");

        let logs = browser.take_console_logs();
        assert!(
            logs.iter()
                .any(|(lvl, msg)| lvl == "log" && msg.contains("boot 1"))
        );
        assert!(
            logs.iter()
                .any(|(lvl, msg)| lvl == "warn" && msg.contains("heads up"))
        );
        assert!(
            logs.iter()
                .any(|(lvl, msg)| lvl == "error" && msg.contains("oops"))
        );
        assert!(browser.take_console_logs().is_empty());

        let metrics: serde_json::Value =
            serde_json::from_str(&browser.frame_metrics_json()).expect("valid metrics json");
        let first_layout_ms = metrics["layoutMs"].as_f64().unwrap_or(0.0);
        assert!(first_layout_ms > 0.0);
        assert!(metrics["elementCount"].as_u64().unwrap_or(0) >= 4);
        assert!(metrics["frameCount"].as_u64().unwrap_or(0) >= 1);
        assert_eq!(metrics["zoom"].as_f64(), Some(1.0));
        // second cached paint keeps real layoutMs instead of overwriting with cache lookup time
        let _ = browser.paint(viewport).expect("cached paint");
        let metrics2: serde_json::Value =
            serde_json::from_str(&browser.frame_metrics_json()).expect("valid metrics json 2");
        assert_eq!(metrics2["layoutMs"].as_f64(), Some(first_layout_ms));
        assert!(
            !logs
                .iter()
                .any(|(_, msg)| msg.contains("missing HTMLDetailsElement"))
        );

        let dom: serde_json::Value =
            serde_json::from_str(&browser.dom_tree_json(6)).expect("valid dom json");
        assert_eq!(dom["tag"].as_str(), Some("html"));
        let dom_str = dom.to_string();
        assert!(dom_str.contains("main"));
        assert!(dom_str.contains("Hello world"));

        assert!(!browser.is_playing_audio());
        browser.set_muted(true);
        browser.set_muted(false);
        let parsed: serde_json::Value =
            serde_json::from_str(&browser.frame_metrics_json()).expect("metrics json");
        assert_eq!(parsed["playingAudio"].as_bool(), Some(false));
    }

    #[test]
    fn resource_request_marks_top_level_across_redirects_but_not_fetch() {
        use std::sync::{Arc, Mutex};
        let seen = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
        struct TopLevelProbe(Arc<Mutex<Vec<(String, bool)>>>);
        impl ResourceProvider for TopLevelProbe {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }
            fn provide_response(
                &self,
                request: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let path = request.url().path().to_string();
                self.0
                    .lock()
                    .unwrap()
                    .push((path.clone(), request.is_top_level()));
                match path.as_str() {
                    "/start" => {
                        let mut headers = BTreeMap::new();
                        headers.insert("location".to_string(), "/landing".to_string());
                        Ok(Some(ResourceResponse::new(
                            302,
                            "text/plain",
                            headers,
                            Vec::new(),
                        )?))
                    }
                    "/landing" => Ok(Some(ResourceResponse::new(
                        200,
                        "text/html",
                        BTreeMap::new(),
                        b"<!doctype html><html><body><script>fetch('/api');</script></body></html>"
                            .to_vec(),
                    )?)),
                    "/api" => Ok(Some(ResourceResponse::new(
                        200,
                        "application/json",
                        BTreeMap::new(),
                        b"{}".to_vec(),
                    )?)),
                    _ => Ok(None),
                }
            }
        }
        let mut browser = Browser::with_resource_provider(
            ResourceBundle::default(),
            Rc::new(TopLevelProbe(seen.clone())),
        )
        .with_web_mode(true);
        browser.navigate("https://site.test/start").expect("nav");
        let _ = browser.advance_time(20);
        let recorded = seen.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                ("/start".to_string(), true),
                ("/landing".to_string(), true),
                ("/api".to_string(), false),
            ]
        );
    }

    #[test]
    fn noscript_content_is_raw_text_when_scripting_is_enabled() {
        let resources = bundle(
            r#"<noscript><style>div,p{display:none}</style><div id="fallback">no-js</div></noscript>
            <div id="shown" style="width: 120px; height: 30px;">visible</div>"#,
        );
        let mut browser = Browser::new(resources);
        let viewport = Size {
            width: 400.0,
            height: 200.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let layout = browser.layout(viewport).expect("layout should succeed");
        let doc = browser.document().expect("document");
        let doc = doc.borrow();
        let shown = doc.find_element_by_id("shown").expect("shown div");
        let shown_box = find_node_box(&layout.root, shown).expect("shown box should lay out");
        assert_eq!(shown_box.rect.width, 120.0);
        assert_eq!(shown_box.rect.height, 30.0);
        assert!(doc.find_element_by_id("fallback").is_none());
    }

    #[test]
    fn external_data_script_executes_without_scheme_error() {
        struct DataScriptPage;
        impl ResourceProvider for DataScriptPage {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                let html = r#"<!doctype html><html><body>
                    <p id="out"></p>
                    <script src="data:text/javascript,window.__a%3D'percent'"></script>
                    <script src="data:text/javascript;base64,d2luZG93Ll9fYiA9ICdiYXNlNjQnOw=="></script>
                    <script>document.getElementById('out').textContent = window.__a + '|' + window.__b;</script>
                </body></html>"#;
                Ok(Some(Resource::new("text/html", html.as_bytes().to_vec())))
            }
        }

        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(DataScriptPage))
                .with_web_mode(true);
        browser.set_viewport(
            Size {
                width: 400.0,
                height: 200.0,
            },
            1.0,
        );
        browser
            .navigate("https://example.com/")
            .expect("navigate should succeed");
        let logs = browser.take_console_logs();
        assert!(!logs.iter().any(|(lvl, _)| lvl == "error"), "logs={logs:?}");
        let out = browser.evaluate_script("document.getElementById('out').textContent");
        assert_eq!(out.as_deref(), Ok("percent|base64"));
    }

    #[cfg(feature = "native-http")]
    #[test]
    #[ignore]
    fn live_web_smoke_targets() {
        use std::sync::Arc;
        use ureq::Agent;
        use ureq::http::Request;
        use ureq::tls::{RootCerts, TlsConfig};

        struct LiveProvider {
            agent: Agent,
            cache: RefCell<BTreeMap<String, ResourceResponse>>,
        }
        impl ResourceProvider for LiveProvider {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }
            fn provide_response(
                &self,
                request: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let target = request.url().to_string();
                if request.method() == "GET"
                    && let Some(cached) = self.cache.borrow().get(&target)
                {
                    return Ok(Some(cached.clone()));
                }
                let started = std::time::Instant::now();
                let mut builder = Request::builder().method(request.method()).uri(&target);
                builder = builder.header("user-agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36");
                let mut has_accept = false;
                let mut has_accept_lang = false;
                for (name, value) in request.headers() {
                    if name.eq_ignore_ascii_case("accept") {
                        has_accept = true;
                    } else if name.eq_ignore_ascii_case("accept-language") {
                        has_accept_lang = true;
                    }
                    if !name.eq_ignore_ascii_case("user-agent") {
                        builder = builder.header(name, value);
                    }
                }
                if !has_accept {
                    builder = builder.header(
                        "accept",
                        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                    );
                }
                if !has_accept_lang {
                    builder = builder.header("accept-language", "en-US,en;q=0.9");
                }
                let req = builder
                    .body(request.body().to_vec())
                    .map_err(|e| NavigationError::ResourceProvider(e.to_string()))?;
                let mut resp = crate::native_http::run_request(&self.agent, req)
                    .map_err(|e| NavigationError::ResourceProvider(e.to_string()))?;
                let status = resp.status().as_u16();
                let mut headers = BTreeMap::new();
                for (name, value) in resp.headers() {
                    if let Ok(val) = value.to_str() {
                        headers.insert(name.as_str().to_ascii_lowercase(), val.to_string());
                    }
                }
                let mime = headers
                    .get("content-type")
                    .and_then(|v| v.split(';').next())
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .unwrap_or("application/octet-stream")
                    .to_string();
                let body = resp
                    .body_mut()
                    .with_config()
                    .limit(16 * 1024 * 1024)
                    .read_to_vec()
                    .map_err(|e| NavigationError::ResourceProvider(e.to_string()))?;
                let ms = started.elapsed().as_millis();
                if ms > 800 || status >= 400 {
                    eprintln!("  HTTP {status} {ms}ms {}B {target}", body.len());
                }
                let response = ResourceResponse {
                    status,
                    mime_type: mime,
                    headers,
                    body,
                };
                if request.method() == "GET" && status == 200 {
                    self.cache.borrow_mut().insert(target, response.clone());
                }
                Ok(Some(response))
            }
        }

        let agent: Agent = Arc::new(
            Agent::config_builder()
                .https_only(false)
                .http_status_as_error(false)
                .max_redirects(0)
                .timeout_global(Some(std::time::Duration::from_secs(6)))
                .tls_config(
                    TlsConfig::builder()
                        .root_certs(RootCerts::PlatformVerifier)
                        .build(),
                )
                .build()
                .new_agent(),
        )
        .as_ref()
        .clone();

        let viewport = Size {
            width: 1280.0,
            height: 720.0,
        };
        let only = std::env::var("CERI_TARGET").ok();
        for target in [
            "https://www.google.com/",
            "https://github.com/",
            "https://en.wikipedia.org/wiki/Rust_(programming_language)",
            "https://developer.mozilla.org/en-US/docs/Web/HTML",
            "https://old.reddit.com/",
            "https://react.dev/",
            "https://nextjs.org/",
            "https://linear.app/",
            "https://www.youtube.com/",
            "https://docs.rs/",
            "https://crates.io/",
            "https://duckduckgo.com/",
            "https://tailwindcss.com/",
            "https://github.com/rust-lang/rust",
            "https://www.rust-lang.org/",
            "https://svelte.dev/",
            "https://htmx.org/",
            "https://vite.dev/",
            "https://astro.build/",
            "https://www.solidjs.com/",
            "https://ziglang.org/",
            "https://bun.sh/",
            "https://playwright.dev/",
            "https://tauri.app/",
            "https://deno.com/",
            "https://vuejs.org/",
            "https://esbuild.github.io/",
            "https://www.typescriptlang.org/",
            "https://go.dev/",
            "https://gleam.run/",
            "https://elixir-lang.org/",
            "https://starlight.astro.build/",
            "https://preactjs.com/",
            "https://biomejs.dev/",
            "https://stripe.com/",
        ] {
            if let Some(ref f) = only
                && !f.split(',').any(|part| target.contains(part))
            {
                continue;
            }
            let target_agent = agent.clone();
            let target_owned = target.to_string();
            let handle = std::thread::Builder::new()
                .name(format!("live-smoke-{target}"))
                .stack_size(crate::host::ENGINE_STACK)
                .spawn(move || {
                    let provider = Rc::new(LiveProvider {
                        agent: target_agent,
                        cache: RefCell::default(),
                    });
                    let mut browser =
                        Browser::with_resource_provider(ResourceBundle::default(), provider)
                            .with_web_mode(true);
                    browser.set_viewport(viewport, 1.0);
                    let nav = browser.navigate(&target_owned);
                    assert!(nav.is_ok(), "{target_owned} navigate failed: {nav:?}");
                    let lay = browser.layout(viewport);
                    assert!(lay.is_ok(), "{target_owned} layout failed: {lay:?}");
                    let _ = browser.advance_time(750);
                    let lay = browser.layout(viewport);
                    assert!(lay.is_ok(), "{target_owned} layout failed: {lay:?}");
                    let painted = browser.paint(viewport);
                    assert!(painted.is_ok(), "{target_owned} paint failed: {painted:?}");
                    let canvas = painted.unwrap();
                    let logs = browser.take_console_logs();
                    if std::env::var("CERI_PROBE").is_ok() {
                        let js = if target_owned.contains("preact") {
                            r#"(() => {
                                const mk = document.querySelector('._page_sqynl_1 .markup') || document.querySelector('.markup');
                                const walk = (el, d) => {
                                    if (!el || d > 3) return [];
                                    const cs = getComputedStyle(el);
                                    const out = [{d, tag: el.tagName, cls: el.className, rect: el.getBoundingClientRect(), txt: el.childNodes.length <= 2 ? el.textContent?.slice(0,40) : undefined, cs: {disp: cs.display, vis: cs.visibility, op: cs.opacity, col: cs.color, bg: cs.backgroundColor, zi: cs.zIndex, pos: cs.position, tf: cs.transform, pe: cs.pointerEvents}}];
                                    for (const ch of [...el.children].slice(0, 8)) out.push(...walk(ch, d + 1));
                                    return out;
                                };
                                return JSON.stringify(walk(mk, 0).slice(0, 30));
                            })()"#
                        } else {
                            r#"(() => {
                                const a = document.querySelector('.social-icons a');
                                const svg = a?.querySelector('svg');
                                const sr = a?.querySelector('.sr-only');
                                const rg = document.querySelector('.right-group');
                                const hdr = document.querySelector('header.header')?.firstElementChild;
                                return JSON.stringify({
                                    aRect: a?.getBoundingClientRect(),
                                    svgRect: svg?.getBoundingClientRect(),
                                    svgCs: svg ? {w: getComputedStyle(svg).width, h: getComputedStyle(svg).height, bs: getComputedStyle(svg).boxSizing} : null,
                                    srRect: sr?.getBoundingClientRect(),
                                    aBs: a ? getComputedStyle(a).boxSizing : null,
                                    rgMinW: rg ? getComputedStyle(rg).minWidth : null,
                                    hdrCols: hdr ? getComputedStyle(hdr).gridTemplateColumns : null
                                });
                            })()"#
                        };
                        eprintln!("PROBE {target_owned}: {}", browser.evaluate_script(js).unwrap_or_else(|e| format!("ERR {e}")));
                    }
                    let errs: Vec<_> = logs.iter().filter(|(l, _)| l == "error").collect();
                    let metrics = browser.frame_metrics_json();
                    eprintln!(
                        "LIVE {target_owned}: final={:?} metrics={metrics} non_bg={} audio={} logs={} errors={}",
                        browser.current_url_string(),
                        canvas.non_background_pixels(),
                        browser.is_playing_audio(),
                        logs.len(),
                        errs.len()
                    );
                    if !errs.is_empty() {
                        eprintln!("  ERRS {target_owned}: {errs:?}");
                    }
                    for (lvl, msg) in errs.iter().take(12) {
                        eprintln!("  [{lvl}] {msg}");
                    }
                })
                .expect("spawn smoke worker");
            handle.join().expect("smoke worker should finish");
        }
    }

    #[test]
    fn wave16_nested_calc_max_grid_svg_flex_aspect_abspos_and_supports() {
        struct Provider;
        impl ResourceProvider for Provider {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }
            fn provide_response(
                &self,
                _request: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let html = r##"<!doctype html><html><head><style>
                    @layer properties {
                        @supports((-webkit-hyphens:none)and(not(margin-trim:inline)))or((display:flex)and(not(display:run-in))) {
                            * { --tw-x: 0; --tw-y: 0; }
                        }
                    }
                    body { margin: 0; }
                    header.e { position: sticky; top: 0; border-bottom: 1px solid #333; }
                    .e-inner { display: flex; align-items: center; justify-content: space-between; height: 80px; width: 1000px; }
                    .logo-box { display: inline-flex; align-items: center; height: 46px; }
                    .logo-box > svg { display: block; height: 100%; width: auto; }
                    nav.center {
                        position: absolute; left: 50%; top: 50%;
                        width: 200px; height: 24px;
                        --tw-x: -50%; --tw-y: -50%;
                        translate: var(--tw-x)var(--tw-y);
                    }
                    .grid-hdr {
                        --pad: 1.5rem; --col: 40rem;
                        display: grid; align-content: center; height: 64px; width: 1000px;
                        grid-template-columns: minmax(calc(max(0rem, 0rem - var(--pad)) + max(0rem, calc((100% - var(--col)) / 2) - var(--pad))), auto) 1fr auto;
                    }
                    .g-left { height: 40px; }
                    .g-mid { height: 40px; }
                    .g-right { width: 120px; height: 40px; }
                </style></head><body>
                    <header class="e">
                        <div class="e-inner">
                            <span id="logo" class="logo-box"><svg id="svg" viewBox="0 0 583 245" xmlns="http://www.w3.org/2000/svg"><rect width="583" height="245" fill="#8847B9"/></svg></span>
                            <nav id="nav" class="center">Nav</nav>
                            <div id="cta" style="height:24px;">Start</div>
                        </div>
                    </header>
                    <div id="ghdr" class="grid-hdr">
                        <div id="g1" class="g-left">Logo</div>
                        <div id="g2" class="g-mid">Search</div>
                        <div id="g3" class="g-right">Links</div>
                    </div>
                </body></html>"##;
                Ok(Some(ResourceResponse::new(
                    200,
                    "text/html",
                    BTreeMap::new(),
                    html.as_bytes().to_vec(),
                )?))
            }
        }
        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Provider))
                .with_web_mode(true);
        let viewport = Size {
            width: 1000.0,
            height: 600.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser.navigate("https://example.test/").expect("nav");
        browser.layout(viewport).expect("layout");
        let json = browser
            .evaluate_script(
                r#"(() => {
                    const svg = document.getElementById('svg').getBoundingClientRect();
                    const nav = document.getElementById('nav').getBoundingClientRect();
                    const g1 = document.getElementById('g1').getBoundingClientRect();
                    const g2 = document.getElementById('g2').getBoundingClientRect();
                    const g3 = document.getElementById('g3').getBoundingClientRect();
                    return JSON.stringify({svg, nav, g1, g2, g3, twx: getComputedStyle(document.body).getPropertyValue('--tw-x')});
                })()"#,
            )
            .expect("eval");
        let v: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(v["twx"].as_str(), Some("0"));
        let svg_w = v["svg"]["width"].as_f64().unwrap();
        assert!(
            (svg_w - 46.0 * 583.0 / 245.0).abs() < 0.5,
            "svg width={svg_w}"
        );
        let nav_x = v["nav"]["left"].as_f64().unwrap();
        let nav_y = v["nav"]["top"].as_f64().unwrap();
        assert!((nav_x - 400.0).abs() < 0.5, "nav left={nav_x}");
        assert!((nav_y - 28.0).abs() < 0.5, "nav top={nav_y}");
        let g1_top = v["g1"]["top"].as_f64().unwrap();
        let g2_top = v["g2"]["top"].as_f64().unwrap();
        let g3_top = v["g3"]["top"].as_f64().unwrap();
        assert!(
            (g1_top - g2_top).abs() < 0.5 && (g2_top - g3_top).abs() < 0.5,
            "grid tops={g1_top},{g2_top},{g3_top}"
        );
        assert!(v["g2"]["left"].as_f64().unwrap() >= v["g1"]["right"].as_f64().unwrap() - 0.1);
        assert!(v["g3"]["left"].as_f64().unwrap() >= v["g2"]["right"].as_f64().unwrap() - 0.1);
    }

    #[test]
    fn wave15_css_clip_rect_and_oversized_viewbox_svg() {
        struct Provider;
        impl ResourceProvider for Provider {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }
            fn provide_response(
                &self,
                _request: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let svg_uri = "data:image/svg+xml,%3Csvg%20width%3D%222119%22%20height%3D%222500%22%20viewBox%3D%220%200%20256%20302%22%20xmlns%3D%22http%3A%2F%2Fwww.w3.org%2F2000%2Fsvg%22%3E%3Crect%20width%3D%22256%22%20height%3D%22302%22%20fill%3D%22%232790C3%22%2F%3E%3C%2Fsvg%3E";
                let html = format!(
                    r##"<!doctype html><html><head><style>
                    body {{ margin: 0; background: #fff; }}
                    .skip-hidden {{
                        position: absolute;
                        top: 0; left: 0;
                        width: 140px; height: 32px;
                        background: #ff0000;
                        clip: rect(0 0 0 0);
                    }}
                    .skip-comma {{
                        position: fixed;
                        top: 40px; left: 0;
                        width: 120px; height: 24px;
                        background: #00ff00;
                        clip: rect(1px, 1px, 1px, 1px);
                    }}
                    .skip-unset {{
                        position: absolute;
                        top: 80px; left: 0;
                        width: 80px; height: 24px;
                        background: #0000ff;
                        clip: rect(0 0 0 0);
                        clip: unset;
                    }}
                    .static-clip {{
                        position: static;
                        width: 60px; height: 20px;
                        margin-top: 120px;
                        background: #222222;
                        clip: rect(0 0 0 0);
                    }}
                    img.logo {{
                        display: block;
                        margin-top: 10px;
                        height: auto;
                        width: auto;
                        max-height: 32px;
                        max-width: 150px;
                    }}
                </style></head><body>
                    <a id="skip1" class="skip-hidden" href="#main">Skip</a>
                    <a id="skip2" class="skip-comma" href="#main">Skip2</a>
                    <a id="skip3" class="skip-unset" href="#main">Shown</a>
                    <div id="stat" class="static-clip"></div>
                    <img id="logo" class="logo" height="48" width="30%" src="{svg_uri}" alt="">
                </body></html>"##
                );
                Ok(Some(ResourceResponse::new(
                    200,
                    "text/html",
                    BTreeMap::new(),
                    html.into_bytes(),
                )?))
            }
        }
        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Provider))
                .with_web_mode(true);
        let viewport = Size {
            width: 400.0,
            height: 300.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser.navigate("https://example.test/").expect("nav");
        browser.layout(viewport).expect("layout");
        let painted = browser.paint(viewport).expect("paint");
        let px = painted.rgba_pixels();
        let at = |x: u32, y: u32| -> [u8; 4] {
            let idx = (y as usize * painted.width() as usize + x as usize) * 4;
            [px[idx], px[idx + 1], px[idx + 2], px[idx + 3]]
        };

        // clip: rect(0 0 0 0) and rect(1px, 1px, 1px, 1px) hide abspos/fixed boxes completely
        assert_eq!(at(20, 12), [255, 255, 255, 255]);
        assert_eq!(at(20, 50), [255, 255, 255, 255]);
        assert_eq!(
            browser
                .evaluate_script("document.elementFromPoint(20, 12)?.id || ''")
                .as_deref(),
            Ok("")
        );
        // clip: unset restores painting and static ignores clip
        assert_eq!(at(60, 90), [0, 0, 255, 255]);
        assert_eq!(at(20, 130), [34, 34, 34, 255]);

        // 2119x2500 svg with viewBox scales within raster cap and paints its #2790C3 fill
        let mut blue_pixels = 0usize;
        for y in 140..200 {
            for x in 0..80 {
                let [r, _, b, _] = at(x, y);
                if b > 180 && r < 80 {
                    blue_pixels += 1;
                }
            }
        }
        assert!(
            blue_pixels > 400,
            "oversized viewbox svg logo must rasterize and paint cleanly: blue_pixels={blue_pixels}"
        );
    }

    #[test]
    fn wave14_inline_clip_mask_col_flex_balance_and_inline_abs_static() {
        struct Provider;
        impl ResourceProvider for Provider {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }
            fn provide_response(
                &self,
                _request: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let html = r#"<!doctype html><html><head><style>
                    body { margin: 0; background: #fff; }
                    .col-flex { display: flex; flex-direction: column; align-items: flex-start; gap: 16px; width: 420px; }
                    .col-flex h1 { margin: 0; font-size: 40px; line-height: 1.2; text-wrap: balance; }
                    .accent {
                        background: -webkit-linear-gradient(315deg, #42d392 25%, #647eff);
                        background-clip: text;
                        -webkit-background-clip: text;
                        -webkit-text-fill-color: transparent;
                    }
                    .sub { margin: 0; font-size: 16px; }
                    pre.twoslash { position: relative; margin: 0; font-size: 14px; line-height: 1.4; }
                    pre .line { display: block; height: 20px; }
                    pre .error, pre .error-behind { display: block; margin-top: 8px; height: 24px; }
                    pre .error { position: absolute; }
                </style></head><body>
                    <div class="col-flex">
                        <h1 id="hero-h1">The <span id="accent" class="accent">Progressive</span> JavaScript Framework</h1>
                        <p id="hero-sub" class="sub">Subtitle paragraph below multi-line heading.</p>
                    </div>
                    <pre class="twoslash"><code><div class="line" id="line0">const x = 1;</div><div class="line" id="line1">console.log(x);</div><span id="err" class="error">Missing prop</span><span id="behind" class="error-behind">Missing prop</span></code></pre>
                </body></html>"#;
                Ok(Some(ResourceResponse::new(
                    200,
                    "text/html",
                    BTreeMap::new(),
                    html.as_bytes().to_vec(),
                )?))
            }
        }
        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Provider))
                .with_web_mode(true);
        let viewport = Size {
            width: 800.0,
            height: 600.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser
            .navigate("https://example.test/")
            .expect("navigate should succeed");
        let _ = browser.layout(viewport).expect("layout should succeed");
        let painted = browser.paint(viewport).expect("paint should succeed");
        let json = browser
            .evaluate_script(
                r#"(() => {
                    const accent = document.getElementById("accent").getBoundingClientRect();
                    const h1 = document.getElementById("hero-h1").getBoundingClientRect();
                    const sub = document.getElementById("hero-sub").getBoundingClientRect();
                    const line1 = document.getElementById("line1").getBoundingClientRect();
                    const err = document.getElementById("err").getBoundingClientRect();
                    const behind = document.getElementById("behind").getBoundingClientRect();
                    return JSON.stringify({
                        ax: Math.floor(accent.left),
                        ay: Math.floor(accent.top),
                        aw: Math.ceil(accent.width),
                        ah: Math.ceil(accent.height),
                        h1Bottom: h1.bottom,
                        subTop: sub.top,
                        line1Bottom: line1.bottom,
                        errTop: err.top,
                        behindTop: behind.top
                    });
                })()"#,
            )
            .expect("eval should succeed");
        let v: serde_json::Value = serde_json::from_str(&json).expect("json");
        let h1_bottom = v["h1Bottom"].as_f64().unwrap();
        let sub_top = v["subTop"].as_f64().unwrap();
        assert!(
            sub_top >= h1_bottom + 15.0,
            "wrapped col-flex heading must clear subtitle: h1Bottom={h1_bottom} subTop={sub_top}"
        );
        let line1_bottom = v["line1Bottom"].as_f64().unwrap();
        let err_top = v["errTop"].as_f64().unwrap();
        let behind_top = v["behindTop"].as_f64().unwrap();
        assert!(
            err_top >= line1_bottom + 7.5 && (err_top - behind_top).abs() < 0.5,
            "inline absolute child static y must sit after preceding block lines: line1Bottom={line1_bottom} errTop={err_top} behindTop={behind_top}"
        );
        let x0 = v["ax"].as_u64().unwrap() as u32;
        let y0 = v["ay"].as_u64().unwrap() as u32;
        let x1 = x0 + v["aw"].as_u64().unwrap() as u32;
        let y1 = y0 + v["ah"].as_u64().unwrap() as u32;
        let (mut white, mut colored) = (0_usize, 0_usize);
        let px = painted.rgba_pixels();
        for py in y0..y1.min(painted.height()) {
            for px_x in x0..x1.min(painted.width()) {
                let idx = (py as usize * painted.width() as usize + px_x as usize) * 4;
                let [r, g, b, _] = [px[idx], px[idx + 1], px[idx + 2], px[idx + 3]];
                if r > 245 && g > 245 && b > 245 {
                    white += 1;
                } else if g > r.saturating_add(30) || b > r.saturating_add(30) {
                    colored += 1;
                }
            }
        }
        assert!(
            colored > 80 && white > colored,
            "inline background-clip:text must mask to glyph alpha without filling a solid box: white={white} colored={colored}"
        );
    }

    #[test]
    fn wave13_webkit_gradient_text_calc_z_index_and_empty_var_fallback() {
        struct Provider;
        impl ResourceProvider for Provider {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }
            fn provide_response(
                &self,
                _request: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let html = r#"<!doctype html><html><head><style>
                    * { --tw-blur: initial; --tw-brightness: initial; --a: 4px; --c: 12px; }
                    body { margin: 0; background: #fff; }
                    h1 { font-size: 64px; margin: 0; color: #213547; }
                    .accent {
                        background: -webkit-linear-gradient(315deg, #42d392 25%, #647eff);
                        background-clip: text;
                        -webkit-background-clip: text;
                        -webkit-text-fill-color: transparent;
                    }
                    .blur-box {
                        position: relative;
                        width: 120px;
                        height: 40px;
                        --tw-blur: blur(8px);
                        filter: var(--tw-blur,) var(--tw-brightness,);
                        z-index: calc(10 * -1);
                        padding: var(--a)var(--b,)var(--c);
                    }
                </style></head><body>
                    <h1>The <span id="accent" class="accent">Progressive</span> Framework</h1>
                    <div id="blur-box" class="blur-box" data-mode="test">x</div>
                </body></html>"#;
                Ok(Some(ResourceResponse::new(
                    200,
                    "text/html",
                    BTreeMap::new(),
                    html.as_bytes().to_vec(),
                )?))
            }
        }
        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Provider))
                .with_web_mode(true);
        let viewport = Size {
            width: 800.0,
            height: 400.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser
            .navigate("https://example.test/")
            .expect("navigate should succeed");
        let _ = browser.layout(viewport).expect("layout should succeed");
        let painted = browser.paint(viewport).expect("paint should succeed");
        let rect_json = browser
            .evaluate_script(
                r#"(() => {
                    const accent = document.getElementById("accent");
                    const r = accent.getBoundingClientRect();
                    const bb = document.getElementById("blur-box");
                    const bbCs = getComputedStyle(bb);
                    const attrs = {};
                    for (let i = 0; i < bb.attributes.length; i++) {
                        const a = bb.attributes[i];
                        attrs[a.nodeName] = [a.nodeValue, a.nodeType, a.textContent];
                    }
                    return JSON.stringify({
                        x: Math.floor(r.left),
                        y: Math.floor(r.top),
                        w: Math.ceil(r.width),
                        h: Math.ceil(r.height),
                        zIndex: bbCs.zIndex,
                        padTop: bbCs.paddingTop,
                        padRight: bbCs.paddingRight,
                        zSupports: CSS.supports("z-index", "calc(10 * -1)"),
                        attrs
                    });
                })()"#,
            )
            .expect("eval should succeed");
        let parsed: serde_json::Value = serde_json::from_str(&rect_json).expect("json");
        assert_eq!(parsed["zIndex"], "-10");
        assert_eq!(parsed["zSupports"], true);
        assert_eq!(parsed["padTop"], "4px");
        assert_eq!(parsed["padRight"], "12px");
        assert_eq!(parsed["attrs"]["class"][0], "blur-box");
        assert_eq!(parsed["attrs"]["class"][1], 2);
        assert_eq!(parsed["attrs"]["data-mode"][0], "test");
        // confirm gradient pixels from #42d392/#647eff painted inside the transparent-fill span
        let x0 = parsed["x"].as_u64().unwrap() as u32;
        let y0 = parsed["y"].as_u64().unwrap() as u32;
        let x1 = x0 + parsed["w"].as_u64().unwrap() as u32;
        let y1 = y0 + parsed["h"].as_u64().unwrap() as u32;
        let mut green_blue_pixels = 0_usize;
        let w = painted.width();
        let px = painted.rgba_pixels();
        for py in y0..y1.min(painted.height()) {
            for px_x in x0..x1.min(w) {
                let idx = (py as usize * w as usize + px_x as usize) * 4;
                let [r, g, b, _a] = [px[idx], px[idx + 1], px[idx + 2], px[idx + 3]];
                if g > r.saturating_add(40) || b > r.saturating_add(40) {
                    green_blue_pixels += 1;
                }
            }
        }
        assert!(
            green_blue_pixels > 50,
            "expected -webkit-linear-gradient text-clipped pixels, got {green_blue_pixels}"
        );
    }

    #[test]
    fn wave12_var_token_spacing_and_flex_item_percent_bounds() {
        struct Provider;
        impl ResourceProvider for Provider {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }
            fn provide_response(
                &self,
                _request: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let html = r#"<!doctype html><html><head><style>
                    :root { --v: .25rem; --h: .75rem; --gutter: 1rem; --col: calc(4/12*100%); }
                    * { box-sizing: border-box; }
                    body { margin: 0; }
                    .nav { padding:var(--v)var(--h); }
                    .tight { margin:var(--v)0 calc(var(--gutter)*-1) var(--h); }
                    .row { display: flex; flex-wrap: wrap; width: 1140px; }
                    .nowrap-row { display: flex; flex-wrap: nowrap; width: 1140px; }
                    .col4 { flex: 0 0 var(--col); max-width: var(--col); padding: 0 16px; }
                    .col-pct-shrink { flex: 0 1 60%; max-width: 100%; }
                </style></head><body>
                    <div id="nav" class="nav">Docs</div>
                    <div id="tight" class="tight">x</div>
                    <div id="row" class="row">
                        <div id="c0" class="col4">One</div>
                        <div id="c1" class="col4">Two</div>
                        <div id="c2" class="col4">Three</div>
                    </div>
                    <div id="shrink-row" class="nowrap-row">
                        <div id="s0" class="col-pct-shrink">A</div>
                        <div id="s1" class="col-pct-shrink">B</div>
                    </div>
                </body></html>"#;
                Ok(Some(ResourceResponse::new(
                    200,
                    "text/html",
                    BTreeMap::new(),
                    html.as_bytes().to_vec(),
                )?))
            }
        }
        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Provider))
                .with_web_mode(true);
        let viewport = Size {
            width: 1280.0,
            height: 720.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser
            .navigate("https://example.test/")
            .expect("navigate should succeed");
        let _ = browser.layout(viewport).expect("layout should succeed");
        let out = browser
            .evaluate_script(
                r#"(() => {
                    const navCs = getComputedStyle(document.getElementById("nav"));
                    const tightCs = getComputedStyle(document.getElementById("tight"));
                    const c0 = document.getElementById("c0");
                    const s0 = document.getElementById("s0");
                    return JSON.stringify({
                        navPadTop: navCs.paddingTop,
                        navPadLeft: navCs.paddingLeft,
                        tightTop: tightCs.marginTop,
                        tightRight: tightCs.marginRight,
                        tightBottom: tightCs.marginBottom,
                        c0Width: Math.round(c0.getBoundingClientRect().width),
                        s0Width: Math.round(s0.getBoundingClientRect().width)
                    });
                })()"#,
            )
            .expect("eval should succeed");
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(parsed["navPadTop"], "4px");
        assert_eq!(parsed["navPadLeft"], "12px");
        assert_eq!(parsed["tightTop"], "4px");
        assert_eq!(parsed["tightRight"], "0px");
        assert_eq!(parsed["tightBottom"], "-16px");
        assert_eq!(parsed["c0Width"], 380);
        assert_eq!(parsed["s0Width"], 570);
    }

    #[test]
    fn wave12_delete_optional_chain_and_unicode_script_properties() {
        struct EmptyHtml;
        impl ResourceProvider for EmptyHtml {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }
            fn provide_response(
                &self,
                _request: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                Ok(Some(ResourceResponse::new(
                    200,
                    "text/html",
                    BTreeMap::new(),
                    b"<!doctype html><html><body></body></html>".to_vec(),
                )?))
            }
        }
        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(EmptyHtml))
                .with_web_mode(true);
        browser
            .navigate("https://example.test/")
            .expect("navigate should succeed");
        let out = browser
            .evaluate_script(
                r#"(() => {
                    "use strict";
                    let undef = undefined;
                    let nil = null;
                    let nested = { a: null, b: { k: 1 } };
                    let k = "sidebarAbout";
                    let r1 = delete undef?.[k];
                    let r2 = delete nil?.prop;
                    let r3 = delete nested.a?.b;
                    let r4 = delete nested?.[k]?.sub;
                    let r5 = delete nested?.b?.["k"];
                    let parenThrows = false;
                    try {
                        delete (undef?.x).y;
                    } catch (e) {
                        parenThrows = e instanceof TypeError;
                    }
                    let mn = /\p{Mn}/u.test("\u0301") && !/\p{Mn}/u.test("a");
                    let mc = /\p{Mc}/u.test("\u0903");
                    let cf = /\p{gc=Cf}/u.test("\u200d");
                    let gr = /\p{Script=Greek}/u.test("\u03b1") && !/\p{Script=Greek}/u.test("a");
                    let ar = /\p{Script=Arabic}/u.test("\u0627");
                    let he = /\p{Script=Hebrew}/u.test("\u05d0");
                    let hi = /\p{Script=Hiragana}/u.test("\u3042");
                    let ka = /\p{Script=Katakana}/u.test("\u30a2");
                    let ma = /\p{Script=Mandaic}/u.test("\u0840");
                    let sy = /\p{Script=Syriac}/u.test("\u0710");
                    let th = /\p{Script=Thaana}/u.test("\u0780");
                    return JSON.stringify({
                        r1, r2, r3, r4, r5, remaining: "k" in nested.b, parenThrows,
                        mn, mc, cf, gr, ar, he, hi, ka, ma, sy, th
                    });
                })()"#,
            )
            .expect("script should succeed");
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("valid json");
        for key in [
            "r1",
            "r2",
            "r3",
            "r4",
            "r5",
            "parenThrows",
            "mn",
            "mc",
            "cf",
            "gr",
            "ar",
            "he",
            "hi",
            "ka",
            "ma",
            "sy",
            "th",
        ] {
            assert_eq!(parsed[key], true, "expected {key} == true in {parsed}");
        }
        assert_eq!(parsed["remaining"], false);
    }

    #[test]
    fn wave5_web_mode_csp_self_and_x_javascript_script_and_trim_runtime() {
        struct Wave5Provider;
        impl ResourceProvider for Wave5Provider {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }
            fn provide_response(
                &self,
                request: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let res = match request.url().path() {
                    "/" => ResourceResponse::new(
                        200,
                        "text/html",
                        BTreeMap::new(),
                        br#"<!doctype html><html><head>
                            <meta http-equiv="Content-Security-Policy" content="style-src 'self'; script-src 'self';">
                            <link rel="stylesheet" href="/app.css">
                            <script src="/legacy.js"></script>
                        </head><body><div id="box">hi</div></body></html>"#.to_vec(),
                    )?,
                    "/app.css" => ResourceResponse::new(
                        200,
                        "text/css",
                        BTreeMap::new(),
                        b"#box { width: 120px; height: 40px; background: #123456; }".to_vec(),
                    )?,
                    "/legacy.js" => ResourceResponse::new(
                        200,
                        "application/x-javascript",
                        BTreeMap::new(),
                        b"window.__ran = 0; function bump(o){ return o.v + 1; } const obj = { v: 41 }; for (let i = 0; i < 64; i++) window.__ran = bump(obj);".to_vec(),
                    )?,
                    _ => return Ok(None),
                };
                Ok(Some(res))
            }
        }
        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Wave5Provider))
                .with_web_mode(true);
        let viewport = Size {
            width: 300.0,
            height: 200.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser
            .navigate("https://site.test/")
            .expect("navigate should succeed");
        let logs = browser.take_console_logs();
        assert!(!logs.iter().any(|(lvl, _)| lvl == "error"), "logs={logs:?}");
        assert_eq!(
            browser.evaluate_script("String(window.__ran)").as_deref(),
            Ok("42")
        );
        let layout_before = browser.layout(viewport).expect("layout before trim");
        let box_node = browser
            .document()
            .unwrap()
            .borrow()
            .find_element_by_id("box")
            .unwrap();
        let rect = find_node_box(&layout_before.root, box_node)
            .expect("styled box")
            .rect;
        assert_eq!(rect.width, 120.0);
        assert_eq!(rect.height, 40.0);

        browser.trim_runtime();
        assert_eq!(
            browser.evaluate_script("bump({ v: 99 })").as_deref(),
            Ok("100")
        );
        assert!(browser.paint(viewport).is_ok());
    }

    #[test]
    fn a_style_attribute_the_policy_refused_reads_empty_and_stays_out_of_later_edits() {
        let mut browser = scrolling_page(
            r#"<meta http-equiv="Content-Security-Policy" content="style-src 'none'">
            <p id="a" style="color: red; margin-left: 7px">a</p>"#,
        );
        let answer = browser.evaluate_script(
            "const a = document.getElementById('a'), seen = [];
            const note = () => seen.push([a.style.length, a.style.cssText, getComputedStyle(a).marginLeft].join());
            note(); a.style.paddingTop = '3px'; note();
            seen.join(' / ') + ' / ' + a.getAttribute('style')",
        );
        assert_eq!(
            answer.as_deref(),
            Ok("0,,0px / 1,padding-top: 3px;,0px / padding-top: 3px;")
        );
    }

    #[test]
    fn justified_lines_fill_their_block_save_the_last_one() {
        let mut browser = scrolling_page(
            "<style>div { width: 100px; text-align: justify } i { display: inline-block; width: 40px; height: 5px }</style>
            <div><i></i> <i></i> <i></i> <i></i> <i></i></div><div><i></i> <i></i><br><i></i></div>
            <div><i></i> <i></i> <i></i><p><i></i> <i></i></p></div><div style='direction: rtl'><i></i></div>
            <div id=text>aa aa aa aa aa aa aa aa aa aa aa aa aa aa aa aa aa</div>",
        );
        let ends = browser.evaluate_script(
            "const ends = [...document.querySelectorAll('i')].map(box => Math.round(box.getBoundingClientRect().right - 8));
            [6, 12].map(index => ends.splice(index, 1, 'short')[0] < 95).join() + ' ' + ends
                + ' ' + getComputedStyle(document.querySelector('p')).textAlign",
        );
        assert_eq!(
            ends.as_deref(),
            Ok("true,true 40,100,40,100,40,40,short,40,40,100,40,40,short,100 justify")
        );
        let lines = browser.evaluate_script(
            "const range = document.createRange(); range.selectNodeContents(document.getElementById('text'));
            const rows = new Map(); for (const box of range.getClientRects()) rows.set(box.top, Math.max(rows.get(box.top) ?? 0, box.right - 8));
            const ends2 = [...rows.values()].map(Math.round); ends2.slice(0, -1).every(end => end === 100) + ' ' + (ends2.length > 2) + ' ' + (ends2.at(-1) < 100)",
        );
        assert_eq!(lines.as_deref(), Ok("true true true"));
    }

    #[test]
    fn justified_text_widens_between_ideographs_and_kept_spaces_and_a_word_ends_before_its_space() {
        let mut browser = scrolling_page(
            "<style>div { width: 100px; text-align: justify }</style><div>中文字符测试排版对齐效果很好看的文字内容在这里</div>
            <div style='white-space: pre-wrap'>aa  aa aa   aa aa aa aa aa aa aa</div>
            <div style='text-wrap: pretty'>aa aa aa aa aa aa aa aa aa aa aa</div>
            <div style='display: flex'>aa aa aa aa aa aa aa aa aa aa aa</div>
            <p><span>aa </span><b>aa</b> <u>aa</u></p>",
        );
        let lines = browser.evaluate_script(
            "const range = document.createRange(); [...document.querySelectorAll('div')].map(div => {
                range.selectNodeContents(div); const rows = new Map();
                for (const box of range.getClientRects()) rows.set(box.top, Math.max(rows.get(box.top) ?? 0, Math.round(box.right - 8)));
                const ends = [...rows.values()]; return ends.slice(0, -1).every(end => end >= 100) + ' ' + (ends.length > 1) + ' ' + (ends.at(-1) < 100);
            }).join()",
        );
        assert_eq!(
            lines.as_deref(),
            Ok("true true true,true true true,true true true,true true true")
        );
        let widths = browser.evaluate_script(
            "const width = text => { range.setStart(text, 0); range.setEnd(text, 2); return range.getBoundingClientRect().width };
            const [spaced, plain] = ['span', 'u'].map(name => width(document.querySelector(name).firstChild));
            range.selectNodeContents(document.querySelector('span')); Math.abs(spaced - plain) < 0.1 && range.getBoundingClientRect().width > plain + 1",
        );
        assert_eq!(widths.as_deref(), Ok("true"));
    }

    #[test]
    fn a_br_has_a_box_without_width_where_its_line_ends() {
        let mut browser = scrolling_page(
            "<style>div { width: 100px; font: 16px/30px sans-serif } i { display: inline-block; width: 40px; height: 5px }</style>
            <div><br></div><div style='text-align: center'><br></div><div style='direction: rtl'><br></div>
            <div><i></i><br><br><i></i></div><div style='text-align: right'><i></i><br></div><div style='direction: rtl'><i></i><br></div>
            <div><i></i><br style='display: none'><i></i></div>",
        );
        let boxes = browser.evaluate_script(
            "[...document.querySelectorAll('br:not([style])')].map(br => {
                const box = br.getBoundingClientRect(), outer = br.parentNode.getBoundingClientRect();
                return [Math.round(box.left - outer.left), Math.floor((box.top - outer.top) / 30), box.width, box.height > 10].join(' ');
            }).join() + ' ' + document.querySelector('div:last-of-type').offsetHeight",
        );
        assert_eq!(
            boxes.as_deref(),
            Ok(
                "0 0 0 true,50 0 0 true,100 0 0 true,40 0 0 true,0 1 0 true,100 0 0 true,60 0 0 true 30"
            )
        );
    }

    #[test]
    fn a_tab_reaches_the_next_stop_its_tab_size_sets() {
        let mut browser = scrolling_page(
            "<style>pre { margin: 0; width: max-content; font: 16px/20px sans-serif }</style>
            <pre style='tab-size: 50px'>\t<b></b></pre><pre style='tab-size: 50px'>a\t\t<b></b></pre><pre style='tab-size: 4'>\t<b></b></pre>
            <pre>\t<b></b></pre><pre style='tab-size: 0'>\t<b></b></pre><p style='tab-size: 3em; font-size: 20px'><u></u></p>",
        );
        let ends = browser.evaluate_script(
            "const ends = [...document.querySelectorAll('b')].map(b => b.getBoundingClientRect().left - 8);
            const widths = [...document.querySelectorAll('pre')].map(pre => pre.offsetWidth);
            const tab = document.createRange(); tab.selectNodeContents(document.querySelector('pre').firstChild);
            [ends[0], ends[1], ends[3] / ends[2], ends[4], widths[0], widths[1], tab.getBoundingClientRect().width,
                getComputedStyle(document.querySelector('u')).tabSize, getComputedStyle(document.body).tabSize].join()",
        );
        assert_eq!(ends.as_deref(), Ok("50,100,2,0,50,100,50,60px,8"));
    }

    #[test]
    fn a_text_indent_moves_the_first_line_of_a_block() {
        let mut browser = scrolling_page(
            "<style>div { width: 100px; text-indent: 20px } i { display: inline-block; width: 40px; height: 5px; text-indent: 0 } p { margin: 0 }</style>
            <div><i></i><i></i><br><i></i></div><div><p><i></i></p><i></i></div><div><br><i></i></div>
            <div style='text-align: center'><i></i></div><div style='direction: rtl'><i></i></div><div style='text-indent: -10%'><i></i></div>
            <div><u style='float: left; width: 30px; height: 5px'></u><i></i></div><div style='text-indent: 0'><i></i></div>
            <section style='font-size: 20px; text-indent: 2em; letter-spacing: .1em; width: fit-content'><i></i><b style='font-size: 40px'></b></section>",
        );
        let lefts = browser.evaluate_script(
            "[...document.querySelectorAll('i')].map(box => Math.round(box.getBoundingClientRect().left - 8)).join()",
        );
        assert_eq!(lefts.as_deref(), Ok("20,60,0,20,0,0,40,40,-10,50,0,40"));
        let computed = browser.evaluate_script(
            "const b = getComputedStyle(document.querySelector('b')); [b.textIndent, b.letterSpacing,
                getComputedStyle(document.querySelectorAll('div')[5]).textIndent, document.querySelector('section').offsetWidth].join()",
        );
        assert_eq!(computed.as_deref(), Ok("40px,2px,-10%,80"));
    }

    #[test]
    fn a_grid_as_wide_as_its_content_gives_every_fr_the_room_the_widest_item_asks_for() {
        let mut browser = scrolling_page(
            "<style>section { display: grid; width: max-content } i { display: inline-block; width: 50px; height: 5px } u { display: block; width: 10px }</style>
            <section style='grid-template-columns: 1fr 1fr'><b><i></i><i></i></b><u></u></section>
            <section style='grid-template-columns: 2fr 1fr'><b><i></i><i></i></b><u></u></section>
            <section style='grid-template-columns: .2fr .3fr'><b><i></i><i></i></b><u></u></section>
            <section style='grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 5px'><b><i></i><i></i></b><u></u></section>
            <section style='grid-auto-flow: column; grid-auto-columns: 1fr'><b><i></i><i></i></b><u></u></section>
            <section style='grid-template-columns: 1fr 1fr'><b style='grid-column: span 2'><i></i><i></i></b><u></u><u></u></section>
            <section style='grid-template-columns: 1fr 1fr; width: min-content'><b><i></i><i></i></b><u></u></section>
            <section style='grid-template-columns: 30px auto'><u></u><b><i></i><i></i></b></section>",
        );
        let widths = browser.evaluate_script(
            "[...document.querySelectorAll('section')].map(grid => grid.offsetWidth).join()",
        );
        assert_eq!(widths.as_deref(), Ok("200,150,65,310,200,100,60,130"));
    }

    #[test]
    fn a_block_button_shrinks_to_fit_where_no_container_stretches_it() {
        let mut browser = scrolling_page(
            "<style>section { width: 300px; margin: 0 } button { padding: 0; border: 0 } i { display: block; width: 40px; height: 5px }</style>
            <section><button style='display: flex'><i></i><i></i></button></section>
            <section><button style='display: block; margin: 0 auto'><i></i></button></section>
            <section><button style='display: block; width: 100%'><i></i></button></section>
            <section style='width: 30px'><button style='display: block'><i></i></button></section>
            <section style='display: grid'><button style='display: flex'><i></i></button></section>
            <section style='display: flex; flex-direction: column'><button><i></i></button></section>
            <section style='display: grid; height: 45px; place-content: center'><button><i></i></button></section>
            <section style='display: grid; height: 45px; place-content: end start'><button><i></i></button></section>",
        );
        let boxes = browser.evaluate_script(
            "[...document.querySelectorAll('button')].map(box => {
                const own = box.getBoundingClientRect(), outer = box.parentNode.getBoundingClientRect();
                return [own.left - outer.left, own.top - outer.top, own.width].join(' ');
            }).join()",
        );
        assert_eq!(
            boxes.as_deref(),
            Ok("0 0 80,130 0 40,0 0 300,0 0 40,0 0 300,0 0 300,130 20 40,0 40 40")
        );
    }

    #[test]
    fn the_columns_of_a_wrapping_flexbox_are_as_wide_as_what_is_in_them() {
        let mut browser = scrolling_page(
            "<style>.f { display: flex; flex-flow: column wrap; width: 300px; height: 50px; align-content: flex-start }
                .f > * { height: 40px } i { display: block; width: 30px; height: 5px }</style>
            <div class=f><b><i></i></b><b><i></i><i style='width: 70px'></i></b><b style='width: 20px'></b></div>
            <div class=f style='align-content: normal'><b><i></i></b><b><i></i></b><b style='align-self: center'><i></i></b></div>
            <div class=f style='height: auto'><b><i></i></b><b><i></i></b></div>
            <div class=f style='height: auto; max-height: 50px'><b><i></i></b><b><i></i></b></div>",
        );
        let boxes = browser.evaluate_script(
            "[...document.querySelectorAll('b')].map(box => box.offsetLeft - box.parentNode.offsetLeft + ' ' + box.offsetWidth).join()",
        );
        assert_eq!(
            boxes.as_deref(),
            Ok("0 30,30 70,100 20,0 100,100 100,235 30,0 30,0 30,0 30,30 30")
        );
    }

    #[test]
    fn a_clamped_box_shows_so_many_lines_and_cuts_the_last_one_where_more_follows() {
        let mut browser = scrolling_page(
            "<style>.c { display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: 2;
                font: 16px/20px sans-serif; overflow: hidden } .c * { margin: 0 }</style>
            <div class=c>a<br>b<br>c<br>d</div>
            <div class=c>a<br>b</div>
            <div class=c style='padding: 5px 0 7px'>a<br>b<br>c</div>
            <div class=c><p style='padding: 3px 0 9px'>a<br>b<br>c</p></div>
            <div class=c><p>a</p><p>b</p><p></p></div>
            <div class=c><p>a</p><p style='margin-bottom: 8px'>b</p></div>
            <div class=c><p>a</p><p style='margin-bottom: 8px'>b</p><p>c</p></div>
            <div class=c><i style='float: left; height: 70px'></i>a</div>
            <div class=c><div style='overflow: hidden'>a<br>b<br>c</div></div>
            <div class=c style='min-height: 90px'>a<br>b<br>c</div>
            <div class=c style='-webkit-box-orient: horizontal'>a<br>b<br>c</div>
            <div class=c style='display: block'>a<br>b<br>c</div>
            <div class=c style='-webkit-line-clamp: none'>a<br>b<br>c</div>
            <div class=c style='-webkit-line-clamp: 0; white-space: pre-wrap'>a\n\nc</div>",
        );
        let boxes = browser.evaluate_script(
            "[...document.querySelectorAll('.c')].map(box => box.offsetHeight + ' ' + box.scrollHeight).join()",
        );
        assert_eq!(
            boxes.as_deref(),
            Ok(
                "40 80,40 40,52 72,52 63,40 40,48 48,40 68,20 70,60 60,90 90,60 60,60 60,60 60,40 60"
            )
        );
        let display = browser.evaluate_script(
            "const style = getComputedStyle(document.querySelector('.c')); style.display + style.webkitLineClamp",
        );
        assert_eq!(display.as_deref(), Ok("flow-root2"));
        let layout = browser
            .layout(Size {
                width: 300.0,
                height: 200.0,
            })
            .expect("the page lays out");
        let mut cut = Vec::new();
        let mut waiting = vec![&layout.root];
        while let Some(layout) = waiting.pop() {
            cut.extend(
                layout
                    .text
                    .windows(2)
                    .filter(|runs| runs[1].text == "\u{2026}")
                    .map(|runs| runs[0].text.trim().to_string()),
            );
            waiting.extend(layout.children.iter().map(|child| &**child));
        }
        assert_eq!(cut, ["", "b", "b", "b", "b", "b", "b"]);
    }

    #[test]
    fn wave6_dynamic_link_stylesheet_fires_load_error_and_applies_styles() {
        struct LinkProvider;
        impl ResourceProvider for LinkProvider {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }
            fn provide_response(
                &self,
                request: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let res = match request.url().path() {
                    "/" => ResourceResponse::new(
                        200,
                        "text/html",
                        BTreeMap::new(),
                        br#"<!doctype html><html><head></head><body>
                        <div id="box">hi</div>
                        <script>
                            window.__events = [];
                            const ok = document.createElement("link");
                            ok.rel = "stylesheet";
                            ok.href = "/late.css";
                            ok.addEventListener("load", () => window.__events.push("ok-load"));
                            ok.addEventListener("error", () => window.__events.push("ok-err"));
                            document.head.appendChild(ok);

                            const bad = document.createElement("link");
                            bad.rel = "stylesheet";
                            bad.href = "/missing.css";
                            bad.addEventListener("load", () => window.__events.push("bad-load"));
                            bad.addEventListener("error", () => window.__events.push("bad-err"));
                            document.head.appendChild(bad);
                        </script>
                        </body></html>"#
                            .to_vec(),
                    ),
                    "/late.css" => ResourceResponse::new(
                        200,
                        "text/css",
                        BTreeMap::new(),
                        b"#box { width: 140px; height: 48px; }".to_vec(),
                    ),
                    _ => ResourceResponse::new(
                        404,
                        "text/plain",
                        BTreeMap::new(),
                        b"missing".to_vec(),
                    ),
                };
                Ok(Some(res?))
            }
        }
        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(LinkProvider))
                .with_web_mode(true);
        let viewport = Size {
            width: 300.0,
            height: 200.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser
            .navigate("https://site.test/")
            .expect("navigate should succeed");
        let _ = browser.advance_time(50);
        assert_eq!(
            browser
                .evaluate_script("window.__events.join(',')")
                .as_deref(),
            Ok("ok-load,bad-err")
        );
        let layout = browser.layout(viewport).expect("layout should succeed");
        let box_node = browser
            .document()
            .unwrap()
            .borrow()
            .find_element_by_id("box")
            .unwrap();
        let rect = find_node_box(&layout.root, box_node).expect("box").rect;
        assert_eq!(rect.width, 140.0);
        assert_eq!(rect.height, 48.0);
    }

    #[test]
    fn wave6_location_to_string_and_headers_prototype_proxy() {
        let mut browser = Browser::new(bundle(
            r#"<!doctype html><html><body><script>
                window.__out = {
                    locStr: window.location.toString(),
                    urlFromLocStr: new URL(window.location.toString()).href,
                    urlFromLoc: new URL(window.location).href,
                    hasReqProto: typeof Request.prototype === "object",
                    hasRespProto: typeof Response.prototype === "object",
                    hasHdrProto: typeof Headers.prototype === "object" && typeof Headers.prototype.set === "function",
                };
                window.__seen = [];
                window.Headers.prototype.set = new Proxy(window.Headers.prototype.set, {
                    apply(target, thisArg, args) {
                        window.__seen.push(args[0] + "=" + args[1]);
                        return Reflect.apply(target, thisArg, args);
                    }
                });
                const h = new Headers();
                h.set("X-Test", "abc");
                window.__out.hdrVal = h.get("x-test");
                window.__out.seen = window.__seen.join(",");
            </script></body></html>"#,
        ));
        browser
            .navigate("https://app.ceri.invalid/login?a=1")
            .expect("navigate should succeed");
        let logs = browser.take_console_logs();
        assert!(!logs.iter().any(|(lvl, _)| lvl == "error"), "logs={logs:?}");
        assert_eq!(
            browser
                .evaluate_script(
                    "JSON.stringify([window.__out.locStr === window.location.href, window.__out.urlFromLocStr === window.location.href, window.__out.urlFromLoc === window.location.href, window.__out.hasReqProto, window.__out.hasRespProto, window.__out.hasHdrProto, window.__out.hdrVal, window.__out.seen])"
                )
                .as_deref(),
            Ok(r#"[true,true,true,true,true,true,"abc","X-Test=abc"]"#)
        );
    }

    #[test]
    fn wave6_see_through_scroll_repaint_matches_full_paint() {
        for body_bg in ["transparent", "#ffffff"] {
            let html = format!(
                r#"<!doctype html><html><body style="margin:0;background:{body_bg};">
                <div style="height:400px;">
                    <div style="height:60px;background:#e11d48;">top</div>
                    <div style="height:180px;background:#2563eb;">mid</div>
                    <div style="height:160px;background:#16a34a;">bot</div>
                </div></body></html>"#
            );
            let viewport = Size {
                width: 120.0,
                height: 100.0,
            };
            let mut browser = Browser::new(bundle(&html)).with_see_through(true);
            browser.set_viewport(viewport, 1.0);
            browser
                .navigate("https://app.ceri.invalid/")
                .expect("navigate should succeed");
            let first_layout = browser.layout(viewport).expect("layout 1");
            let first_canvas = browser.paint(viewport).expect("paint 1");
            browser.set_document_scroll_offset(0.0, 40.0);
            let scrolled_layout = browser.layout(viewport).expect("layout 2");
            assert!(
                crate::paint::scroll_repaint(&first_canvas, &first_layout, &scrolled_layout)
                    .is_some(),
                "expected scroll_repaint fast path for see_through body_bg={body_bg}"
            );
            let incremental = browser.paint(viewport).expect("paint 2");

            let mut fresh = Browser::new(bundle(&html)).with_see_through(true);
            fresh.set_viewport(viewport, 1.0);
            fresh
                .navigate("https://app.ceri.invalid/")
                .expect("fresh navigate");
            fresh.set_document_scroll_offset(0.0, 40.0);
            let reference = fresh.paint(viewport).expect("fresh paint");
            assert_eq!(
                incremental.rgba_pixels(),
                reference.rgba_pixels(),
                "see_through scroll_repaint diverged for body_bg={body_bg}"
            );
        }
    }

    #[cfg(feature = "media")]
    #[test]
    fn wave6_web_mode_media_and_webgl() {
        struct MediaProvider;
        impl ResourceProvider for MediaProvider {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }
            fn provide_response(
                &self,
                request: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let res = match request.url().path() {
                    "/" => ResourceResponse::new(
                        200,
                        "text/html",
                        BTreeMap::new(),
                        br##"<!doctype html><html><body style="margin:0;">
                        <video id="vid" src="https://media.test/clip.mp4" width="40" height="20"></video>
                        <audio id="aud" src="https://media.test/tone.bin"></audio>
                        <canvas id="c2d" width="32" height="32"></canvas>
                        <canvas id="glc" width="32" height="32"></canvas>
                        <script>
                            const c2 = document.getElementById("c2d").getContext("2d");
                            c2.fillStyle = "#ff0000";
                            c2.fillRect(0, 0, 16, 16);
                            const px2 = c2.getImageData(4, 4, 1, 1).data;

                            const gl = document.getElementById("glc").getContext("webgl");
                            gl.clearColor(0, 1, 0, 1);
                            gl.clear(gl.COLOR_BUFFER_BIT);
                            const glPx = new Uint8Array(4);
                            gl.readPixels(4, 4, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, glPx);

                            const vid = document.getElementById("vid");
                            const aud = document.getElementById("aud");
                            vid.play().catch(() => {});
                            window.__media = {
                                px2: [px2[0], px2[1], px2[2], px2[3]],
                                glPx: [glPx[0], glPx[1], glPx[2], glPx[3]],
                                vidSrc: vid.src,
                                audSrc: aud.src,
                                vidPaused: vid.paused,
                            };
                        </script>
                        </body></html>"##
                            .to_vec(),
                    ),
                    "/clip.mp4" => ResourceResponse::new(
                        200,
                        "video/mp4",
                        BTreeMap::new(),
                        b"reel".to_vec(),
                    ),
                    "/tone.bin" => ResourceResponse::new(
                        200,
                        "application/octet-stream",
                        BTreeMap::new(),
                        vec![0u8; 32],
                    ),
                    _ => ResourceResponse::new(404, "text/plain", BTreeMap::new(), Vec::new()),
                };
                Ok(Some(res?))
            }
        }
        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(MediaProvider))
                .with_web_mode(true)
                .with_media_decoder(Arc::new(Reel));
        let viewport = Size {
            width: 240.0,
            height: 160.0,
        };
        browser.set_viewport(viewport, 1.0);
        browser
            .navigate("https://site.test/")
            .expect("navigate should succeed");
        for _ in 0..500 {
            browser.pump().expect("pump");
            let _ = browser.advance_time(16);
            if browser
                .evaluate_script("document.getElementById('vid').readyState >= 2")
                .as_deref()
                == Ok("true")
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let logs = browser.take_console_logs();
        assert!(!logs.iter().any(|(lvl, _)| lvl == "error"), "logs={logs:?}");
        assert_eq!(
            browser
                .evaluate_script(
                    "JSON.stringify([window.__media.px2, window.__media.glPx, window.__media.vidSrc, window.__media.audSrc, window.__media.vidPaused, document.getElementById('vid').readyState >= 2])"
                )
                .as_deref(),
            Ok(
                r#"[[255,0,0,255],[0,255,0,255],"https://media.test/clip.mp4","https://media.test/tone.bin",false,true]"#
            )
        );
        let painted = browser.paint(viewport).expect("paint should succeed");
        assert!(painted.non_background_pixels() > 0);
    }

    #[test]
    fn wave7_noscript_hidden_even_when_author_sets_display_grid() {
        let mut bundle = ResourceBundle::default();
        bundle
            .insert(
                "/index.html",
                "text/html",
                b"<!doctype html><html><head><style>noscript { display: grid !important; }</style></head><body><noscript><p>Please enable JS</p></noscript><h1>Ok</h1></body></html>".to_vec(),
            )
            .unwrap();
        let mut browser = Browser::new(bundle);
        browser.navigate("https://app.ceri.invalid/").unwrap();
        let disp = browser
            .evaluate_script("getComputedStyle(document.querySelector('noscript')).display")
            .unwrap();
        assert_eq!(disp, "none");
    }

    #[test]
    fn wave7_es_module_fetch_deduplicates_static_and_dynamic_imports() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct CountingProvider(Arc<AtomicUsize>);
        impl ResourceProvider for CountingProvider {
            fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                match url.path() {
                    "/" | "/index.html" => Ok(Some(Resource {
                        mime_type: "text/html".into(),
                        body: br#"<!doctype html><script type="module" src="/entry.js"></script>"#
                            .to_vec(),
                    })),
                    "/entry.js" => Ok(Some(Resource {
                        mime_type: "text/javascript".into(),
                        body: br#"
                            import { a } from '/a.js';
                            import { b } from '/b.js';
                            window.__mods = [a, b];
                            import('/shared.js').then((m) => { window.__dyn = m.n; });
                        "#
                        .to_vec(),
                    })),
                    "/a.js" => Ok(Some(Resource {
                        mime_type: "text/javascript".into(),
                        body: b"import { n } from '/shared.js'; export const a = n + 1;".to_vec(),
                    })),
                    "/b.js" => Ok(Some(Resource {
                        mime_type: "text/javascript".into(),
                        body: b"import { n } from '/shared.js'; export const b = n + 2;".to_vec(),
                    })),
                    "/shared.js" => {
                        self.0.fetch_add(1, Ordering::Relaxed);
                        Ok(Some(Resource {
                            mime_type: "text/javascript".into(),
                            body: b"export const n = 40;".to_vec(),
                        }))
                    }
                    _ => Ok(None),
                }
            }
        }

        let shared_fetches = Arc::new(AtomicUsize::new(0));
        let mut browser = Browser::with_resource_provider(
            ResourceBundle::default(),
            Rc::new(CountingProvider(shared_fetches.clone())),
        )
        .with_web_mode(true);
        browser.navigate("https://mod.test/").unwrap();
        let _ = browser.advance_time(50);
        assert_eq!(shared_fetches.load(Ordering::Relaxed), 1);
        assert_eq!(
            browser
                .evaluate_script("JSON.stringify([window.__mods, window.__dyn])")
                .as_deref(),
            Ok("[[41,42],40]")
        );
    }

    #[test]
    fn wave7_web_mode_print_pdf_returns_valid_pdf_bytes() {
        struct PdfSite;
        impl ResourceProvider for PdfSite {
            fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                match url.path() {
                    "/" => Ok(Some(Resource {
                        mime_type: "text/html".into(),
                        body: b"<!doctype html><html><body><h1>Wave 7 PDF</h1><p>Page body</p></body></html>".to_vec(),
                    })),
                    _ => Ok(None),
                }
            }
        }
        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(PdfSite))
                .with_web_mode(true);
        browser.navigate("https://pdf.test/").unwrap();
        let bytes = browser
            .print_pdf(crate::host::PrintOptions::default())
            .expect("web_mode print_pdf should succeed");
        assert!(bytes.starts_with(b"%PDF-"), "expected PDF header");

        let mut host = crate::host::EngineHost::new(
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(PdfSite))
                .with_web_mode(true),
            Size {
                width: 800.0,
                height: 600.0,
            },
        );
        host.navigate("https://pdf.test/").unwrap();
        let host_bytes = host
            .print_pdf_bytes(crate::host::PrintOptions::default())
            .expect("host print_pdf_bytes should succeed");
        assert!(host_bytes.starts_with(b"%PDF-"));
    }
}
