// fetches to outside origins that the host runs off the page's thread: the promise settles
// when the head arrives, and the body streams in as the host reports its chunks

use super::perf_entries::{initiator_of, timing_allowed};
use super::realm::Native;
use super::streams::Readable;
use super::*;
use crate::navigation::{ExternalEvent, ExternalReport, ExternalRequest};
use std::cell::Cell;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::Instant;

// who a fetch that is out answers to: the page's promise, or a request object or a media
// element as it was then
pub(super) enum Asker {
    Page,
    Xhr(u32, u64),
    Media(crate::dom::NodeId, u64),
}

// a fetch as the page made it
#[derive(Clone)]
pub(super) struct Asked {
    pub(super) url: AppUrl,
    pub(super) request: ResourceRequest,
    pub(super) policy: cors::RequestPolicy,
    pub(super) kind: &'static str,
}

// all that sending a fetch takes, on whichever thread
pub(super) struct Sending {
    pub(super) resources: ResourceBundle,
    pub(super) request: ResourceRequest,
    pub(super) redirect: FetchRedirectMode,
    pub(super) web: Option<cors::WebFetch>,
    pub(super) route: Route,
    pub(super) kind: &'static str,
}

pub(super) struct Answered {
    pub(super) resolved: Result<Option<ResolvedRuntimeResponse>, ScriptError>,
    pub(super) web: Option<cors::WebFetch>,
    pub(super) route: Route,
    pub(super) started: Instant,
    pub(super) ended: Instant,
}

impl Sending {
    // goes through the preflight, the redirects and their checks to the final answer
    pub(super) fn send(mut self, provider: Option<&dyn ResourceProvider>) -> Answered {
        let sent = crate::netlog::send();
        let started = Instant::now();
        let resolved = resolve_runtime_response_with_redirects(
            &self.resources,
            provider,
            &self.request,
            self.redirect,
            self.web.as_mut(),
            None,
            &mut self.route,
        );
        let ended = Instant::now();
        crate::netlog::record(sent, &self.request, Some(self.kind), || match &resolved {
            Ok(Some(resolved)) => Ok(crate::netlog::Reply::response(
                &resolved.url,
                &resolved.response,
            )),
            Ok(None) => Ok(crate::netlog::Reply::status(self.request.url(), 404)),
            Err(error) => Err(error.message.clone()),
        });
        Answered {
            resolved,
            web: self.web,
            route: self.route,
            started,
            ended,
        }
    }
}

pub(super) type Exchanges = Vec<crate::netlog::Exchange>;

enum Incoming {
    Web(ahead::Incoming<(Answered, Exchanges)>),
    Extension(Receiver<crate::bridge::CommandResult>, Instant),
}

pub(super) struct ApartFetch {
    id: u32,
    asked: Asked,
    asker: Asker,
    incoming: Incoming,
    promise: PromiseHandle,
    signal: Option<AbortSignalHandle>,
}

impl ApartFetch {
    // the element that waits for it
    pub(super) fn node(&self) -> Option<crate::dom::NodeId> {
        match self.asker {
            Asker::Media(node, _) => Some(node),
            _ => None,
        }
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        tracer.trace_promise(&self.promise);
        if let Some(signal) = &self.signal {
            tracer.trace_abort_signal(signal);
        }
    }
}

// a response body as it streams in, and the flag its cancel sets
pub(super) type ArrivingBody = (Rc<RefCell<Readable>>, Rc<Cell<bool>>);

pub(super) struct PendingFetch {
    id: u32,
    url: String,
    head: bool,
    events: Receiver<ExternalEvent>,
    promise: PromiseHandle,
    // the response's body once the head has come
    body: Option<ArrivingBody>,
    signal: Option<AbortSignalHandle>,
    load: Load,
}

impl PendingFetch {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        tracer.trace_promise(&self.promise);
        if let Some((readable, _)) = &self.body {
            super::streams::trace_readable(readable, tracer);
        }
        if let Some(signal) = &self.signal {
            tracer.trace_abort_signal(signal);
        }
    }
}

impl ScriptRuntime {
    // none when the system gives no thread
    pub(super) fn send_apart(
        &self,
        provider: Arc<dyn ResourceProvider + Send + Sync>,
        sending: Sending,
        urgent: bool,
    ) -> Option<ahead::Incoming<(Answered, Exchanges)>> {
        let recording = crate::netlog::recording();
        let origin = sending.request.url().origin().to_string();
        self.ahead.run(&origin, urgent, move || {
            // the thread may go on to another page's request, so it starts and ends with none
            crate::netlog::set_recording(recording);
            let answered = sending.send(Some(&*provider));
            let exchanges = crate::netlog::take();
            crate::netlog::set_recording(None);
            (answered, exchanges)
        })
    }

    // sends a fetch on another thread; its answer settles the promise at a later pump
    pub(super) fn fetch_apart(
        &mut self,
        provider: Arc<dyn ResourceProvider + Send + Sync>,
        sending: Sending,
        asked: Asked,
        asker: Asker,
        signal: Option<AbortSignalHandle>,
    ) -> PromiseHandle {
        let Some(mut incoming) = self.send_apart(provider, sending, true) else {
            return self.rejected_promise("Failed to fetch");
        };
        incoming.kept = asked.policy.keepalive;
        self.track_fetch(Incoming::Web(incoming), asked, asker, signal)
    }

    pub(super) fn fetch_from_extension(
        &mut self,
        asked: Asked,
        asker: Asker,
        signal: Option<AbortSignalHandle>,
    ) -> PromiseHandle {
        let Some(bridge) = self
            .bridge
            .as_ref()
            .filter(|bridge| bridge.permits("network.fetch"))
        else {
            return self.rejected_promise("Failed to fetch");
        };
        let id = self.next_fetch_id.get();
        let Some(payload) = (self.apart.len() < 32)
            .then(|| extension_fetch::encode(&asked, id))
            .flatten()
        else {
            return self.rejected_promise("Extension request limit exceeded");
        };
        let (sender, receiver) = channel();
        let incoming = Incoming::Extension(receiver, Instant::now());
        bridge.send(
            "network.fetch",
            payload,
            crate::CommandReply::new(id.into(), sender),
        );
        self.track_fetch(incoming, asked, asker, signal)
    }

    fn track_fetch(
        &mut self,
        incoming: Incoming,
        asked: Asked,
        asker: Asker,
        signal: Option<AbortSignalHandle>,
    ) -> PromiseHandle {
        let promise = Self::pending_promise();
        let id = self.next_fetch_id.get();
        self.next_fetch_id.set(id.wrapping_add(1));
        if let Some(signal) = &signal {
            let listener = self.native_function(Native::FetchAbort(id), "", 1);
            signal.borrow_mut().steps.push(listener);
        }
        self.apart.push(ApartFetch {
            id,
            asked,
            asker,
            incoming,
            promise: promise.clone(),
            signal,
        });
        promise
    }

    // settles the fetches whose answers have come since the last turn
    pub(super) fn pump_apart(&mut self) -> usize {
        let mut settled = 0;
        let mut index = 0;
        while let Some(fetch) = self.apart.get(index) {
            let (asker, promise, outcome) = match &fetch.incoming {
                Incoming::Web(incoming) => {
                    let Some(answer) = incoming.poll() else {
                        index += 1;
                        continue;
                    };
                    let fetch = self.apart.remove(index);
                    let outcome = match answer {
                        Ok((answered, exchanges)) => {
                            crate::netlog::adopt(exchanges);
                            self.conclude_fetch(fetch.asked, answered)
                        }
                        Err(()) => Err("Failed to fetch".to_string()),
                    };
                    (fetch.asker, fetch.promise, outcome)
                }
                Incoming::Extension(incoming, started) => {
                    let reply = match incoming.try_recv() {
                        Err(TryRecvError::Empty) => {
                            index += 1;
                            continue;
                        }
                        Ok((_, Ok(text))) => extension_fetch::decode(&text),
                        _ => None,
                    };
                    let mut load = Load::begun(
                        *started,
                        fetch.asked.url.to_string(),
                        initiator_of(fetch.asked.kind),
                    );
                    let fetch = self.apart.remove(index);
                    load.answered = Instant::now();
                    load.ended = load.answered;
                    if let Some(response) = &reply {
                        load.status = response.status;
                        load.size = response.body.len();
                        load.mime_type = response.mime.clone();
                        load.readable = response.status != 0;
                        load.timed = response.kind == "basic";
                    }
                    self.note_load(load);
                    let outcome = reply
                        .map(|response| response.value(fetch.asked.request.method() == "HEAD"))
                        .ok_or_else(|| "Failed to fetch".to_string());
                    (fetch.asker, fetch.promise, outcome)
                }
            };
            settled += 1;
            match asker {
                Asker::Page => {
                    let outcome = match outcome {
                        Ok(response) => PromiseOutcome::Fulfilled(response),
                        Err(reason) => {
                            PromiseOutcome::Rejected(self.make_error("TypeError", &reason))
                        }
                    };
                    self.settle_promise(&promise, outcome);
                }
                Asker::Xhr(id, generation) => self.xhr_answered(id, generation, outcome.ok()),
                Asker::Media(node, generation) => {
                    let answer = match outcome {
                        Ok(response) => PromiseOutcome::Fulfilled(response),
                        Err(reason) => PromiseOutcome::Rejected(Value::String(reason.into())),
                    };
                    self.media_answered(node, generation, answer);
                }
            }
        }
        settled
    }

    // after open() or abort() nobody waits for what the request object had out
    pub(super) fn forget_xhr_fetch(&mut self, id: u32) {
        let mut forgotten = None;
        self.apart.retain(|fetch| match fetch.asker {
            Asker::Xhr(asker, generation) if asker == id => {
                if matches!(fetch.incoming, Incoming::Extension(..))
                    && let Some(bridge) = &self.bridge
                {
                    bridge.abort_extension_fetch(fetch.id);
                }
                forgotten = Some(generation);
                false
            }
            _ => true,
        });
        // the task finds nothing to report and lets go of the request object
        if let Some(generation) = forgotten {
            self.schedule_native_task(Native::XhrDeliver(id, generation));
        }
    }

    pub(super) fn forget_media_fetch(&mut self, node: crate::dom::NodeId) {
        self.apart
            .retain(|fetch| !matches!(fetch.asker, Asker::Media(asker, _) if asker == node));
    }

    // hands the request to the host's thread when it takes one; none leaves it to be answered in place
    pub(super) fn spawn_fetch(
        &self,
        provider: &dyn ResourceProvider,
        url: String,
        external: &ExternalRequest,
        signal: Option<AbortSignalHandle>,
        kind: &'static str,
    ) -> Option<PromiseHandle> {
        let mut load = Load::begun(Instant::now(), url.clone(), initiator_of(kind));
        load.readable = true;
        let (sender, events) = channel();
        let waker = self.socket_waker();
        let report: ExternalReport = Box::new(move |event| {
            let _ = sender.send(event);
            if let Some(waker) = &waker {
                waker();
            }
        });
        if !provider.spawn_external(external, report) {
            return None;
        }
        let promise = Self::pending_promise();
        let id = self.next_fetch_id.get();
        self.next_fetch_id.set(id.wrapping_add(1));
        if let Some(signal) = &signal {
            let listener = self.native_function(Native::FetchAbort(id), "", 1);
            signal.borrow_mut().steps.push(listener);
        }
        self.fetches.borrow_mut().push(PendingFetch {
            id,
            url,
            head: external.method() == "HEAD",
            events,
            promise: promise.clone(),
            body: None,
            signal,
            load,
        });
        Some(promise)
    }

    // what the host has reported for the fetches in flight since the last turn
    pub(super) fn pump_fetches(&mut self) -> Result<usize, ScriptError> {
        if self.fetches.borrow().is_empty() {
            return Ok(0);
        }
        let pending = std::mem::take(&mut *self.fetches.borrow_mut());
        let mut processed = 0;
        let mut kept = Vec::new();
        for mut fetch in pending {
            let mut finished = false;
            loop {
                let event = match fetch.events.try_recv() {
                    Ok(event) => event,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        ExternalEvent::Failed("the connection closed early".to_string())
                    }
                };
                processed += 1;
                match event {
                    ExternalEvent::Head {
                        status,
                        mime_type,
                        headers,
                    } => {
                        fetch.load.answered = Instant::now();
                        fetch.load.status = status;
                        fetch.load.mime_type.clone_from(&mime_type);
                        fetch.load.timed = timing_allowed(
                            headers.get("timing-allow-origin").map(String::as_str),
                            Some(self.location.borrow().origin()),
                        );
                        let response = Rc::new(response_data(
                            fetch.url.clone(),
                            status,
                            String::new(),
                            mime_type,
                            headers_handle(headers, false),
                            (!fetch.head).then(Vec::new),
                            ResponseMetadata {
                                redirected: false,
                                response_type: "cors".to_string(),
                            },
                        ));
                        if !response.null_body {
                            let (stream, readable, canceled) = self.network_stream();
                            if let Value::Object(stream) = stream {
                                response.stream.borrow_mut().object = Some(stream);
                            }
                            fetch.body = Some((readable, canceled));
                        }
                        self.settle_promise(
                            &fetch.promise,
                            PromiseOutcome::Fulfilled(Value::Response(response)),
                        );
                    }
                    ExternalEvent::Chunk(bytes) => {
                        fetch.load.size += bytes.len();
                        if let Some((readable, canceled)) = &fetch.body {
                            if canceled.get() {
                                finished = true;
                                break;
                            }
                            self.network_chunk(readable, bytes)?;
                        }
                    }
                    ExternalEvent::Done => {
                        fetch.load.ended = Instant::now();
                        self.note_load(fetch.load.clone());
                        if let Some((readable, _)) = &fetch.body {
                            self.network_done(readable);
                        }
                        finished = true;
                        break;
                    }
                    ExternalEvent::Failed(message) => {
                        fetch.load.ended = Instant::now();
                        self.note_load(fetch.load.clone());
                        let reason =
                            self.make_error("TypeError", &format!("Failed to fetch: {message}"));
                        match &fetch.body {
                            Some((readable, _)) => self.network_failed(readable, reason),
                            None => self
                                .settle_promise(&fetch.promise, PromiseOutcome::Rejected(reason)),
                        }
                        finished = true;
                        break;
                    }
                }
            }
            if !finished {
                kept.push(fetch);
            }
        }
        let mut fetches = self.fetches.borrow_mut();
        kept.append(&mut fetches);
        *fetches = kept;
        Ok(processed)
    }

    // an aborted fetch rejects, or errors its body when that has started to arrive
    pub(super) fn abort_fetch(&mut self, id: u32) -> Result<Value, ScriptError> {
        let found = {
            let mut fetches = self.fetches.borrow_mut();
            fetches
                .iter()
                .position(|fetch| fetch.id == id)
                .map(|index| fetches.remove(index))
        };
        let Some(fetch) = found else {
            let Some(index) = self.apart.iter().position(|fetch| fetch.id == id) else {
                return Ok(Value::Undefined);
            };
            let fetch = self.apart.remove(index);
            if matches!(fetch.incoming, Incoming::Extension(..))
                && let Some(bridge) = &self.bridge
            {
                bridge.abort_extension_fetch(id);
            }
            let reason = (fetch.signal.as_ref())
                .and_then(|signal| signal.borrow().reason.clone())
                .unwrap_or_else(abort_error_value);
            self.settle_promise(&fetch.promise, PromiseOutcome::Rejected(reason));
            return Ok(Value::Undefined);
        };
        let reason = fetch
            .signal
            .as_ref()
            .and_then(|signal| signal.borrow().reason.clone())
            .unwrap_or_else(abort_error_value);
        match &fetch.body {
            Some((readable, _)) => self.network_failed(readable, reason),
            None => self.settle_promise(&fetch.promise, PromiseOutcome::Rejected(reason)),
        }
        Ok(Value::Undefined)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::navigation::{NavigationError, Resource, ResourceBundle};
    use std::time::{Duration, Instant};

    // answers on a thread of its own, the body in two pieces with a pause between
    struct Streaming;

    impl ResourceProvider for Streaming {
        fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn spawn_external(&self, request: &ExternalRequest, report: ExternalReport) -> bool {
            let slow = request.url().contains("slow");
            std::thread::spawn(move || {
                if slow {
                    std::thread::sleep(Duration::from_millis(200));
                }
                report(ExternalEvent::Head {
                    status: 200,
                    mime_type: "text/plain".to_string(),
                    headers: BTreeMap::new(),
                });
                report(ExternalEvent::Chunk(b"da".to_vec()));
                std::thread::sleep(Duration::from_millis(30));
                report(ExternalEvent::Chunk(b"ta".to_vec()));
                report(ExternalEvent::Done);
            });
            true
        }
    }

    #[test]
    fn outside_fetches_answer_off_the_thread_and_stream_their_bodies() {
        let document =
            crate::dom::Document::parse(r#"<p id="out">idle</p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let base = AppUrl::parse("https://app.ceri.invalid/").expect("base URL should parse");
        let mut runtime = ScriptRuntime::with_resources_and_storage_and_runtime_info(
            document.clone(),
            ResourceBundle::default(),
            Some(Rc::new(Streaming)),
            base,
            Rc::new(RefCell::new(StorageData::new())),
            Rc::new(RefCell::new(StorageData::new())),
            None,
        );
        runtime
            .execute(
                r#"
                const out = document.getElementById("out");
                const seen = [];
                (async () => {
                    const response = await fetch("https://api.example.test/stream");
                    seen.push(response.status);
                    for await (const chunk of response.body.pipeThrough(new TextDecoderStream())) seen.push(chunk);
                    const again = await (await fetch("https://api.example.test/text")).text();
                    seen.push(again);
                    const controller = new AbortController();
                    const slow = fetch("https://api.example.test/slow", { signal: controller.signal });
                    controller.abort();
                    try { await slow; } catch (error) { seen.push(error.name); }
                    out.textContent = seen.join("|");
                })();
                "#,
            )
            .expect("script should run");
        let text = |document: &Rc<RefCell<crate::dom::Document>>| {
            let node = document.borrow().find_element_by_id("out").unwrap();
            document
                .borrow()
                .element_text_content(node)
                .unwrap_or_default()
        };
        assert_eq!(
            text(&document),
            "idle",
            "the page thread is not held while the host answers"
        );
        let started = Instant::now();
        while text(&document) == "idle" && started.elapsed() < Duration::from_secs(5) {
            runtime.pump().expect("the pump should run");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(text(&document), "200|da|ta|data|AbortError");
    }
}
