// what a page, the host and a service worker say to each other. the host keeps the registrations
// and decides who hears whom, so a page never talks to a worker but through it

use super::{ResourceDestination, ResourceRequest, ResourceResponse};
use crate::navigation::isolation::RequestMode;
use serde_json::{Value, json};
use std::sync::Arc;

// a json head that says what it is about, and the bytes of the body or message it carries
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorkerPacket {
    pub head: Value,
    pub body: Vec<u8>,
}

impl WorkerPacket {
    pub fn new(head: Value) -> Self {
        Self::with_body(head, Vec::new())
    }

    pub fn with_body(head: Value, body: Vec<u8>) -> Self {
        Self { head, body }
    }

    pub(crate) fn text(&self, key: &str) -> &str {
        self.head[key].as_str().unwrap_or_default()
    }
}

// takes what the host has to say, on whichever thread it says it
pub type PacketSink = Arc<dyn Fn(WorkerPacket) + Send + Sync>;

// what a page sends the host through; dropping it tells the host that the page is gone
pub type ServiceWorkerLine = Box<dyn Fn(WorkerPacket) + Send>;

// what fetch() was asked for beyond the request that goes out
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FetchTerms {
    pub(crate) mode: &'static str,
    pub(crate) credentials: &'static str,
    pub(crate) redirect: &'static str,
    pub(crate) integrity: String,
    pub(crate) keepalive: bool,
}

// a request the service worker of a page hears of before the network does
#[derive(Clone, Debug, PartialEq)]
pub struct WorkerAsk {
    // the name the host gave the page with its document
    pub client: String,
    // the network is not to be asked when the worker leaves the request alone
    pub only: bool,
    // the request as the worker's fetch event shows it
    pub request: Value,
}

impl Eq for WorkerAsk {}

// how a worker's response differs from one the network gave
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkerAnswer {
    pub kind: String,
    // empty for a response the worker made itself
    pub url: String,
    pub redirected: bool,
    pub status_text: String,
}

impl ResourceRequest {
    pub fn worker_ask(&self) -> Option<&WorkerAsk> {
        self.worker.as_deref()
    }

    pub fn for_worker(mut self, ask: Option<WorkerAsk>) -> Self {
        self.worker = ask.map(Arc::new);
        self
    }

    pub(crate) fn with_terms(mut self, terms: FetchTerms) -> Self {
        self.terms = Some(Box::new(terms));
        self
    }

    pub(crate) fn terms(&self) -> Option<&FetchTerms> {
        self.terms.as_deref()
    }

    pub(crate) fn is_past_worker(&self) -> bool {
        self.past_worker
    }

    // a redirect the network gave and the request after a preflight are none of the worker's
    pub(crate) fn past_worker(mut self) -> Self {
        self.past_worker = true;
        self.worker = None;
        self
    }

    // asks the worker alone, ahead of a preflight
    pub(crate) fn worker_only(mut self) -> Self {
        self.worker_only = true;
        self
    }

    pub(crate) fn asked_by(self, client: &str) -> Self {
        // a frame's document has a worker of its own, which the host finds by its address
        let navigates = matches!(
            self.destination(),
            ResourceDestination::Document | ResourceDestination::Frame
        );
        if navigates || self.past_worker || self.worker.is_some() || !self.url.is_web() {
            return self;
        }
        let ask = WorkerAsk {
            client: client.to_string(),
            only: self.worker_only,
            request: self.as_event_shows(),
        };
        self.for_worker(Some(ask))
    }

    /// the request as a fetch event shows it
    pub fn as_event_shows(&self) -> Value {
        let navigates = self.top_level
            || matches!(
                self.destination,
                ResourceDestination::Document | ResourceDestination::Frame
            );
        let (mode, credentials, redirect) = match &self.terms {
            Some(terms) => (terms.mode, terms.credentials, terms.redirect),
            None if navigates => ("navigate", "include", "manual"),
            None if self.mode == RequestMode::Cors => ("cors", "same-origin", "follow"),
            None => ("no-cors", "include", "follow"),
        };
        let headers: Vec<(&String, &String)> = self
            .headers
            .iter()
            .filter(|(name, _)| {
                !matches!(name.as_str(), "origin" | "referer" | "cookie")
                    && !name.starts_with("sec-")
            })
            .collect();
        json!({
            "url": self.url.to_string(),
            "method": self.method,
            "headers": headers,
            "mode": mode,
            "credentials": credentials,
            "redirect": redirect,
            "destination": Some(self.purpose()).filter(|name| *name != "empty").unwrap_or_default(),
            "referrer": self.headers.get("referer").map_or("", String::as_str),
            "integrity": self.terms.as_ref().map_or("", |terms| terms.integrity.as_str()),
            "keepalive": self.terms.as_ref().is_some_and(|terms| terms.keepalive),
            "cache": crate::script::fetch_cache_mode_name(&self.cache_mode),
        })
    }
}

impl ResourceResponse {
    /// with a body that came after the head
    pub fn with_body(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self
    }

    pub fn answered_by_worker(mut self, answer: WorkerAnswer) -> Self {
        self.worker = Some(Box::new(answer));
        self
    }

    pub fn worker_answer(&self) -> Option<&WorkerAnswer> {
        self.worker.as_deref()
    }

    // names the document a page for service workers, with the registration that controls it
    pub fn with_client(mut self, client: Option<String>) -> Self {
        self.client = client.map(String::into_boxed_str);
        self
    }

    pub fn client(&self) -> Option<&str> {
        self.client.as_deref()
    }
}
