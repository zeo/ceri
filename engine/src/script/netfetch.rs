// fetches that run off the page's thread: the promise settles when the head arrives, and the body
// streams in as its pieces come

use super::ahead::Parts;
use super::perf_entries::{initiator_of, timing_allowed};
use super::realm::Native;
use super::streams::Readable;
use super::*;
use crate::navigation::{BodySink, ExternalEvent, ExternalReport, ExternalRequest};
use std::cell::Cell;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::Instant;

// how much of the bodies on their way one turn of the page takes before it goes on to other work
const PER_TURN: usize = 8 * 1024 * 1024;
// how much of a body that came in pieces the log of requests shows
const MAX_LOGGED: usize = 4 * 1024 * 1024;

// who a fetch that is out answers to: the page's promise, or a request object, an event source
// or a media element as it was then
#[derive(Clone)]
pub(super) enum Asker {
    Page,
    Xhr(u32, u64),
    Source(u32, Sender<ExternalEvent>),
    Media(crate::dom::NodeId, u64),
}

impl Asker {
    // whether it makes something of a body that is only half there. an answer whose digest is to
    // be checked has to be whole for that, and one that the page learns nothing of or that goes
    // on without the page is of use to the cache and the server alone
    fn takes_pieces(&self, asked: &Asked) -> bool {
        !matches!(self, Self::Media(..))
            && asked.policy.integrity.is_empty()
            && asked.policy.mode != "no-cors"
            && !asked.policy.keepalive
            && asked.request.method() != "HEAD"
    }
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
    // nobody answered, which may be different a moment later
    pub(super) unreached: bool,
}

impl Sending {
    // goes through the preflight, the redirects and their checks to the final answer. one that
    // the relay handed over is none here, or an error when it broke off
    pub(super) fn send(
        mut self,
        provider: Option<&dyn ResourceProvider>,
        relay: Option<&Relay<'_>>,
    ) -> Answered {
        let sent = crate::netlog::send();
        let started = Instant::now();
        let resolved = resolve_runtime_response_with_redirects(
            &self.resources,
            provider,
            &self.request,
            self.redirect,
            self.web.as_mut(),
            relay.map_or(Manner::Plain, Manner::InPieces),
            &mut self.route,
        );
        let ended = Instant::now();
        let logged = relay.and_then(|relay| relay.logged.take());
        crate::netlog::record(sent, &self.request, Some(self.kind), || match &resolved {
            Ok(None) if logged.is_some() => Ok(logged.expect("checked above")),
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
            unreached: relay.is_some_and(|relay| relay.unreached.get()),
        }
    }
}

// hands an answer that takes its time on to the page as it comes
pub(super) struct Relay<'a> {
    parts: &'a Parts<'a, Part>,
    started: Instant,
    handed_over: Cell<bool>,
    unreached: Cell<bool>,
    refused: RefCell<Option<ScriptError>>,
    logged: RefCell<Option<crate::netlog::Reply>>,
}

impl<'a> Relay<'a> {
    fn new(parts: &'a Parts<'a, Part>) -> Self {
        Self {
            parts,
            started: Instant::now(),
            handed_over: Cell::new(false),
            unreached: Cell::new(false),
            refused: RefCell::default(),
            logged: RefCell::default(),
        }
    }

    // whether the page has the head of the answer
    pub(super) fn handed_over(&self) -> bool {
        self.handed_over.get()
    }

    // asks at one address on the way to the answer
    pub(super) fn ask(
        &self,
        provider: &dyn ResourceProvider,
        request: &ResourceRequest,
        redirected: bool,
        web: Option<&cors::WebFetch>,
        route: &Route,
    ) -> Result<Option<ResourceResponse>, ScriptError> {
        let hop = Hop {
            relay: self,
            request,
            redirected,
            web,
            route,
        };
        let answer = provider.provide_in_pieces(request, &hop);
        if let Some(error) = self.refused.take() {
            return Err(error);
        }
        self.unreached.set(answer.is_err());
        answer.map_err(|error| runtime_error(error.to_string()))
    }
}

struct Hop<'a> {
    relay: &'a Relay<'a>,
    request: &'a ResourceRequest,
    redirected: bool,
    web: Option<&'a cors::WebFetch>,
    route: &'a Route,
}

impl BodySink for Hop<'_> {
    fn head(&self, head: ResourceResponse) -> bool {
        let url = self.request.url();
        if let Some(Err(error)) = self.web.map(|web| web.check(url, Some(&head))) {
            self.relay.refused.replace(Some(error));
            return false;
        }
        if crate::netlog::recording().is_some() {
            let reply = crate::netlog::Reply::response(url, &head);
            self.relay.logged.replace(Some(reply));
        }
        let mut route = self.route.clone();
        route.answered(&head);
        self.relay.handed_over.set(true);
        self.relay.parts.leave_line();
        self.relay.parts.send(Part::Head(Box::new(Answered {
            resolved: Ok(Some(ResolvedRuntimeResponse::new(
                self.request,
                head,
                self.redirected,
            ))),
            web: self.web.cloned(),
            route,
            started: self.relay.started,
            ended: Instant::now(),
            unreached: false,
        })))
    }

    fn piece(&self, bytes: Vec<u8>) -> bool {
        if let Some(reply) = &mut *self.relay.logged.borrow_mut() {
            let room = MAX_LOGGED.saturating_sub(reply.body.len());
            reply.body.extend(&bytes[..bytes.len().min(room)]);
        }
        self.relay.parts.send(Part::Piece(bytes))
    }

    fn is_wanted(&self) -> bool {
        self.relay.parts.is_wanted()
    }

    fn when_unwanted(&self, stop: Box<dyn FnOnce() + Send>) {
        self.relay.parts.when_unwanted(stop);
    }
}

pub(super) type Exchanges = Vec<crate::netlog::Exchange>;

// makes requests on a thread that may go on to another page's, so their log starts and ends with
// this one's
fn logged<T>(recording: Option<(u64, String)>, work: impl FnOnce() -> T) -> (T, Exchanges) {
    crate::netlog::set_recording(recording);
    let made = work();
    let exchanges = crate::netlog::take();
    crate::netlog::set_recording(None);
    (made, exchanges)
}

// what the page's thread is told of a fetch: all of the answer, or its head and then the body
pub(super) enum Part {
    Whole(Box<Answered>, Exchanges),
    Head(Box<Answered>),
    Piece(Vec<u8>),
    // with the reason when it broke off
    End(Result<(), String>, Exchanges),
}

enum Incoming {
    Web(ahead::Incoming<Part>),
    Extension(Receiver<crate::bridge::CommandResult>, Instant),
}

pub(super) struct ApartFetch {
    id: u32,
    // the window whose script asked, which takes it along when it goes
    realm: u16,
    asked: Asked,
    asker: Asker,
    incoming: Incoming,
    promise: PromiseHandle,
    signal: Option<AbortSignalHandle>,
    // the load, once its head has come, and the stream the page reads the body from
    arriving: Option<(Load, Option<ArrivingBody>)>,
}

impl ApartFetch {
    pub(super) fn is_arriving(&self) -> bool {
        self.arriving.is_some()
    }

    // whether script of a window that is gone asked for it, with nobody left to tell
    pub(super) fn goes_with(&self, realm: u16) -> bool {
        self.realm == realm
            && !self.asked.policy.keepalive
            && !matches!(self.asker, Asker::Media(..))
    }

    // the element that waits for it
    pub(super) fn node(&self) -> Option<crate::dom::NodeId> {
        match self.asker {
            Asker::Media(node, _) => Some(node),
            _ => None,
        }
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        tracer.trace_promise(&self.promise);
        if let Some((_, Some((readable, _)))) = &self.arriving {
            super::streams::trace_readable(readable, tracer);
        }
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
            logged(recording, || sending.send(Some(&*provider), None))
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
        let recording = crate::netlog::recording();
        let origin = sending.request.url().origin().to_string();
        let in_pieces = asker.takes_pieces(&asked);
        let sent = self.ahead.run_in_parts(&origin, true, move |parts| {
            let relay = in_pieces.then(|| Relay::new(parts));
            let (answered, exchanges) =
                logged(recording, || sending.send(Some(&*provider), relay.as_ref()));
            parts.send(match relay.is_some_and(|relay| relay.handed_over()) {
                true => {
                    let end = answered.resolved.map(|_| ()).map_err(|error| error.message);
                    Part::End(end, exchanges)
                }
                false => Part::Whole(Box::new(answered), exchanges),
            });
        });
        let Some(mut incoming) = sent else {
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
            realm: self.active_realm,
            asked,
            asker,
            incoming,
            promise: promise.clone(),
            signal,
            arriving: None,
        });
        promise
    }

    // takes what has come for the fetches that are out since the last turn
    pub(super) fn pump_apart(&mut self) -> Result<usize, ScriptError> {
        let mut settled = 0;
        let mut index = 0;
        let mut room = PER_TURN;
        while let Some(fetch) = self.apart.get(index) {
            let mut unreached = false;
            let (asker, promise, outcome) = match &fetch.incoming {
                Incoming::Web(incoming) => {
                    // the page has read as much of it as it wants
                    if let Some((_, Some((_, canceled)))) = &fetch.arriving
                        && canceled.get()
                    {
                        self.apart.remove(index);
                        continue;
                    }
                    let Some(part) = (room > 0).then(|| incoming.poll()).flatten() else {
                        index += 1;
                        continue;
                    };
                    settled += 1;
                    let outcome = match part {
                        Ok(Part::Head(answered)) => {
                            self.take_head(index, *answered);
                            continue;
                        }
                        Ok(Part::Piece(bytes)) => {
                            room = room.saturating_sub(bytes.len());
                            self.take_piece(index, bytes)?;
                            continue;
                        }
                        Ok(Part::End(end, exchanges)) => {
                            crate::netlog::adopt(exchanges);
                            self.take_end(index, end);
                            continue;
                        }
                        Err(()) if fetch.is_arriving() => {
                            self.take_end(index, Err("the connection closed early".to_string()));
                            continue;
                        }
                        Ok(Part::Whole(answered, exchanges)) => {
                            crate::netlog::adopt(exchanges);
                            unreached = answered.unreached;
                            let asked = self.apart[index].asked.clone();
                            self.conclude_fetch(asked, *answered)
                        }
                        Err(()) => Err("Failed to fetch".to_string()),
                    };
                    let fetch = self.apart.remove(index);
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
                Asker::Source(id, sender) => {
                    if let Ok(Value::Response(response)) = outcome {
                        self.source_answered(id, &sender, &response);
                        let _ =
                            sender.send(ExternalEvent::Chunk(response.body.borrow_mut().empty()));
                        let _ = sender.send(ExternalEvent::Done);
                    } else {
                        // a source tries again later where nobody answered
                        let _ = sender.send(match unreached {
                            true => ExternalEvent::Done,
                            false => ExternalEvent::Failed("Failed to fetch".to_string()),
                        });
                    }
                }
                Asker::Media(node, generation) => {
                    let answer = match outcome {
                        Ok(response) => PromiseOutcome::Fulfilled(response),
                        Err(reason) => PromiseOutcome::Rejected(Value::String(reason.into())),
                    };
                    self.media_answered(node, generation, answer);
                }
            }
        }
        if room == 0
            && let Some(wake) = self.socket_waker()
        {
            wake();
        }
        Ok(settled)
    }

    // the head of an answer whose body is still to come
    fn take_head(&mut self, index: usize, answered: Answered) {
        let fetch = &self.apart[index];
        let (asked, asker, promise) = (
            fetch.asked.clone(),
            fetch.asker.clone(),
            fetch.promise.clone(),
        );
        let (load, outcome) = self.judge_answer(asked, answered);
        let response = match outcome {
            Ok(Value::Response(response)) => response,
            _ => unreachable!("a head that arrived is an answer"),
        };
        let mut body = None;
        match asker {
            Asker::Page => {
                if !response.null_body {
                    let (stream, readable, canceled) = self.network_stream();
                    if let Value::Object(stream) = stream {
                        response.stream.borrow_mut().object = Some(stream);
                    }
                    body = Some((readable, canceled));
                }
                self.settle_promise(
                    &promise,
                    PromiseOutcome::Fulfilled(Value::Response(response)),
                );
            }
            Asker::Xhr(id, generation) => self.xhr_begins(id, generation, response),
            Asker::Source(id, sender) => self.source_answered(id, &sender, &response),
            Asker::Media(..) => unreachable!("a media element takes no pieces"),
        }
        self.apart[index].arriving = Some((load, body));
    }

    fn take_piece(&mut self, index: usize, bytes: Vec<u8>) -> Result<(), ScriptError> {
        let fetch = &mut self.apart[index];
        let Some((load, body)) = &mut fetch.arriving else {
            return Ok(());
        };
        load.size += bytes.len();
        let body = body.as_ref().map(|(readable, _)| readable.clone());
        match fetch.asker.clone() {
            Asker::Page => {
                if let Some(readable) = body {
                    self.network_chunk(&readable, bytes)?;
                }
            }
            Asker::Xhr(id, generation) => self.xhr_grows(id, generation, bytes),
            Asker::Source(_, sender) => {
                let _ = sender.send(ExternalEvent::Chunk(bytes));
            }
            Asker::Media(..) => {}
        }
        Ok(())
    }

    fn take_end(&mut self, index: usize, end: Result<(), String>) {
        let fetch = self.apart.remove(index);
        let Some((mut load, body)) = fetch.arriving else {
            return;
        };
        load.ended = Instant::now();
        self.note_load(load);
        match fetch.asker {
            Asker::Page => {
                let Some((readable, _)) = body else { return };
                match end {
                    Ok(()) => self.network_done(&readable),
                    Err(reason) => {
                        self.report(format!("{} broke off: {reason}", fetch.asked.url));
                        let reason = self.make_error("TypeError", "network error");
                        self.network_failed(&readable, reason);
                    }
                }
            }
            Asker::Xhr(id, generation) => self.xhr_ends(id, generation, end.is_ok()),
            Asker::Source(_, sender) => {
                let _ = sender.send(ExternalEvent::Done);
            }
            Asker::Media(..) => {}
        }
    }

    pub(super) fn forget_source_fetch(&mut self, id: u32) {
        self.apart
            .retain(|fetch| !matches!(fetch.asker, Asker::Source(asker, _) if asker == id));
    }

    // the bytes a request object that has yet to be answered sends
    pub(super) fn xhr_upload_size(&self, id: u32, generation: u64) -> usize {
        self.apart
            .iter()
            .find(|fetch| {
                matches!(fetch.asker, Asker::Xhr(asker, asked) if (asker, asked) == (id, generation))
            })
            .map_or(0, |fetch| fetch.asked.request.body().len())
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
            match &fetch.arriving {
                Some((_, Some((readable, _)))) => self.network_failed(readable, reason),
                _ => self.settle_promise(&fetch.promise, PromiseOutcome::Rejected(reason)),
            }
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

    enum Step {
        Head(u16, Vec<(&'static str, &'static str)>),
        Piece(Vec<u8>),
        End,
        Break,
        Unwanted,
    }

    // a request that waits for the test to say what comes next
    struct Line {
        request: ResourceRequest,
        steps: Sender<Step>,
    }

    impl Line {
        fn head(&self, status: u16, headers: &[(&'static str, &'static str)]) {
            self.steps
                .send(Step::Head(status, headers.to_vec()))
                .unwrap();
        }

        fn piece(&self, bytes: impl AsRef<[u8]>) {
            self.steps
                .send(Step::Piece(bytes.as_ref().to_vec()))
                .unwrap();
        }
    }

    // a site whose answers come as slowly as a test wants
    #[derive(Clone, Default)]
    struct SlowSite {
        page: String,
        lines: Arc<Mutex<Vec<Line>>>,
        unwanted: Arc<Mutex<Vec<String>>>,
        // the one for other threads, which has no other to give
        apart: bool,
    }

    impl ResourceProvider for SlowSite {
        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
            let site = self.clone();
            (!self.apart).then(|| {
                Arc::new(Self {
                    apart: true,
                    ..site
                }) as _
            })
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            let (kind, body) = match request.url().path() {
                "/" => ("text/html", self.page.clone()),
                path => ("text/plain", format!("{} {path}", request.method())),
            };
            ResourceResponse::new(200, kind, BTreeMap::new(), body.into_bytes()).map(Some)
        }

        fn provide_in_pieces(
            &self,
            request: &ResourceRequest,
            sink: &dyn BodySink,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            match request.url().path() {
                "/down" => {
                    return Err(NavigationError::ResourceProvider("nobody is there".into()));
                }
                "/whole" => return self.provide_response(request),
                "/moved" => {
                    let headers = BTreeMap::from([("location".into(), "/slow".into())]);
                    return ResourceResponse::new(302, "text/plain", headers, Vec::new()).map(Some);
                }
                _ => {}
            }
            let (steps, coming) = channel();
            let stop = steps.clone();
            sink.when_unwanted(Box::new(move || {
                let _ = stop.send(Step::Unwanted);
            }));
            self.lines.lock().unwrap().push(Line {
                request: request.clone(),
                steps,
            });
            for step in coming {
                let goes_on = match step {
                    Step::Head(status, headers) => {
                        let headers: BTreeMap<String, String> = (headers.into_iter())
                            .map(|(name, value)| (name.to_string(), value.to_string()))
                            .collect();
                        let kind = headers.get("content-type").cloned();
                        let kind = kind.unwrap_or_else(|| "text/plain".to_string());
                        sink.head(ResourceResponse::new(status, kind, headers, Vec::new())?)
                    }
                    Step::Piece(bytes) => sink.piece(bytes),
                    Step::End => return Ok(None),
                    Step::Break => {
                        return Err(NavigationError::ResourceProvider("the line broke".into()));
                    }
                    Step::Unwanted => false,
                };
                if !goes_on {
                    break;
                }
            }
            let path = request.url().path().to_string();
            self.unwanted.lock().unwrap().push(path);
            Err(NavigationError::ResourceProvider("nobody wants it".into()))
        }
    }

    impl SlowSite {
        fn open(script: &str) -> (Self, crate::Browser) {
            let site = Self {
                page: format!("<script>const log = []; {script}</script>"),
                ..Self::default()
            };
            let resources = ResourceBundle::default();
            let mut browser =
                crate::Browser::with_resource_provider(resources, Rc::new(site.clone()))
                    .with_web_mode(true);
            browser
                .navigate("https://site.test/")
                .expect("the page should load");
            (site, browser)
        }

        fn line(&self) -> Line {
            let started = Instant::now();
            loop {
                if let Some(line) = self.lines.lock().unwrap().pop() {
                    return line;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(20),
                    "nothing asked for"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        // the next request, for one that the page makes when its time has come
        fn line_after(&self, page: &mut crate::Browser) -> Line {
            let started = Instant::now();
            while self.lines.lock().unwrap().is_empty() {
                assert!(
                    started.elapsed() < Duration::from_secs(20),
                    "nothing asked for"
                );
                page.pump().expect("the pump should run");
                page.advance_time(1).expect("tasks should run");
            }
            self.line()
        }

        fn wait_for_unwanted(&self, paths: &[&str]) {
            let started = Instant::now();
            while *self.unwanted.lock().unwrap() != paths {
                let unwanted = self.unwanted.lock().unwrap().clone();
                assert!(started.elapsed() < Duration::from_secs(20), "{unwanted:?}");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    // turns the page over until its log is as long, and gives what it holds then
    fn log_of(browser: &mut crate::Browser, length: usize) -> String {
        let started = Instant::now();
        let whole = format!("String(log.length >= {length})");
        while browser.evaluate_script(&whole).expect("a condition") != "true" {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{:?} {:?}",
                browser.evaluate_script("log.join('|')"),
                browser.console_logs()
            );
            browser.pump().expect("the pump should run");
            browser.advance_time(1).expect("tasks should run");
            std::thread::sleep(Duration::from_millis(1));
        }
        let log = browser.evaluate_script("log.splice(0).join('|')");
        log.expect("a log")
    }

    #[test]
    fn a_page_reads_a_body_while_it_arrives() {
        let (site, mut page) = SlowSite::open(
            r#"(async () => {
                const answer = await fetch('/moved');
                log.push(answer.status, answer.redirected, answer.headers.get('x-kind'), answer.bodyUsed);
                const reader = answer.body.pipeThrough(new TextDecoderStream()).getReader();
                for (;;) {
                    const { value, done } = await reader.read();
                    log.push(done ? 'end' : value);
                    if (done) break;
                }
                log.push(performance.getEntriesByType('resource').at(-1).decodedBodySize);
                const broken = await fetch('/broken');
                log.push(broken.status);
                await broken.text().catch(error => log.push(error.name));
                log.push(await (await fetch('/whole')).text());
            })();"#,
        );
        let line = site.line();
        assert_eq!(line.request.url().path(), "/slow");
        line.head(200, &[("x-kind", "slow")]);
        assert_eq!(log_of(&mut page, 4), "200|true|slow|false");
        line.piece("one ");
        assert_eq!(log_of(&mut page, 1), "one ");
        line.piece("two");
        assert_eq!(log_of(&mut page, 1), "two");
        line.steps.send(Step::End).unwrap();
        assert_eq!(log_of(&mut page, 2), "end|7");
        let line = site.line();
        line.head(200, &[]);
        line.piece("half");
        line.steps.send(Step::Break).unwrap();
        assert_eq!(log_of(&mut page, 3), "200|TypeError|GET /whole");
    }

    #[test]
    fn a_worker_reads_a_body_while_it_arrives() {
        for kind in ["Worker", "SharedWorker"] {
            let (site, mut page) = SlowSite::open(&format!(
                r#"const source = `
                    const read = async (tell) => {{
                        const reader = (await fetch("https://site.test/slow")).body.getReader();
                        for (let step; !(step = await reader.read()).done;)
                            tell(new TextDecoder().decode(step.value));
                        tell("end");
                    }};
                    if (self.postMessage) read(postMessage);
                    onconnect = (event) => read((text) => event.source.postMessage(text));`;
                const worker = new {kind}(URL.createObjectURL(new Blob([source])));
                (worker.port ?? worker).onmessage = (event) => log.push(event.data);"#
            ));
            let line = site.line_after(&mut page);
            line.head(200, &[]);
            line.piece("one");
            assert_eq!(log_of(&mut page, 1), "one");
            line.piece("two");
            line.steps.send(Step::End).unwrap();
            assert_eq!(log_of(&mut page, 2), "two|end");
        }
    }

    #[test]
    fn a_worker_with_nothing_else_to_do_hears_of_its_loads() {
        let (_, mut page) = SlowSite::open(
            r#"const source = `
                const tell = (list) => postMessage(list.getEntries().map(({ name }) => name));
                new PerformanceObserver(tell).observe({ type: "resource" });
                fetch("https://site.test/whole");`;
            const worker = new Worker(URL.createObjectURL(new Blob([source])));
            worker.onmessage = (event) => log.push(event.data);"#,
        );
        assert_eq!(log_of(&mut page, 1), "https://site.test/whole");
    }

    #[test]
    fn a_request_nobody_waits_for_any_more_is_stopped() {
        let (site, mut page) = SlowSite::open(
            r#"const stop = new AbortController();
            const read = async (url, init) => {
                const answer = await fetch(url, init);
                log.push(answer.status);
                return answer;
            };
            read('/aborted', { signal: stop.signal })
                .then(answer => answer.text())
                .catch(error => log.push(error.name));"#,
        );
        let line = site.line();
        line.head(200, &[]);
        line.piece("some");
        assert_eq!(log_of(&mut page, 1), "200");
        page.evaluate_script("stop.abort()").unwrap();
        assert_eq!(log_of(&mut page, 1), "AbortError");
        site.wait_for_unwanted(&["/aborted"]);
        page.evaluate_script(
            "read('/canceled').then(answer => answer.body.cancel()).then(() => log.push('done'))",
        )
        .unwrap();
        site.line().head(200, &[]);
        assert_eq!(log_of(&mut page, 2), "200|done");
        page.pump().unwrap();
        site.wait_for_unwanted(&["/aborted", "/canceled"]);
        page.evaluate_script("read('/left')").unwrap();
        site.line().head(200, &[]);
        assert_eq!(log_of(&mut page, 1), "200");
        page.navigate("https://site.test/").unwrap();
        site.wait_for_unwanted(&["/aborted", "/canceled", "/left"]);
    }

    #[test]
    fn an_event_source_is_a_fetch_that_never_has_to_end() {
        let (site, mut page) = SlowSite::open(
            r#"const listen = (url, init) => {
                const source = new EventSource(url, init);
                source.onopen = () => log.push('open');
                source.onmessage = event => log.push([event.data, event.lastEventId, event.origin].join(' '));
                source.onerror = () => log.push('error ' + source.readyState);
                return source;
            };
            let source = listen('/moved');"#,
        );
        let stream = ("content-type", "text/event-stream");
        let line = site.line();
        let asked = line.request.headers();
        assert_eq!(asked["accept"], "text/event-stream");
        assert!(!asked.contains_key("last-event-id"));
        line.head(200, &[stream]);
        assert_eq!(log_of(&mut page, 1), "open");
        line.piece("retry: 30\nid: 7\ndata: a");
        line.piece("b\n\n");
        assert_eq!(log_of(&mut page, 1), "ab 7 https://site.test");
        line.steps.send(Step::Break).unwrap();
        assert_eq!(log_of(&mut page, 1), "error 0");
        let line = site.line_after(&mut page);
        assert_eq!(line.request.headers()["last-event-id"], "7");
        line.head(200, &[stream]);
        assert_eq!(log_of(&mut page, 1), "open");
        page.evaluate_script("source.close(); log.push(source.readyState)")
            .unwrap();
        assert_eq!(log_of(&mut page, 1), "2");
        site.wait_for_unwanted(&["/slow"]);

        // another site has to let the page in, and is asked without a preflight
        let ask = "source = listen('https://other.test/feed', { withCredentials: true })";
        page.evaluate_script(ask).unwrap();
        site.line().head(200, &[stream]);
        assert_eq!(log_of(&mut page, 1), "error 2");
        page.evaluate_script(ask).unwrap();
        let line = site.line();
        assert!(line.request.sends_credentials());
        let open = ("access-control-allow-origin", "https://site.test");
        line.head(
            200,
            &[stream, open, ("access-control-allow-credentials", "true")],
        );
        line.piece("data: c\n\n");
        assert_eq!(log_of(&mut page, 2), "open|c  https://other.test");
        page.evaluate_script("source.close(); source = listen('/whole')")
            .unwrap();
        assert_eq!(log_of(&mut page, 1), "error 2", "it is no event stream");

        page.evaluate_script("source = listen('/down')").unwrap();
        assert_eq!(log_of(&mut page, 1), "error 0", "it is tried again");
    }

    #[test]
    fn the_requests_of_a_frame_go_with_it() {
        let (site, mut page) = SlowSite::open(
            r#"window.log = log;
            const frame = document.createElement('iframe');
            document.documentElement.append(frame);
            frame.contentWindow.eval("new EventSource('https://site.test/feed'); fetch('https://site.test/body').then(() => top.log.push('open'))");"#,
        );
        for _ in 0..2 {
            site.line()
                .head(200, &[("content-type", "text/event-stream")]);
        }
        assert_eq!(log_of(&mut page, 1), "open");
        page.evaluate_script("frame.remove()").unwrap();
        page.pump().unwrap();
        let started = Instant::now();
        while site.unwanted.lock().unwrap().len() < 2 {
            assert!(started.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn answers_that_never_end_leave_the_line_to_others() {
        let (site, mut page) = SlowSite::open(
            "for (let n = 0; n < 20; n++) fetch('/endless' + n).then(() => log.push('open'));",
        );
        for _ in 0..20 {
            site.line().head(200, &[]);
        }
        assert_eq!(log_of(&mut page, 20).matches("open").count(), 20);
        page.evaluate_script("fetch('/whole').then(answer => log.push(answer.status))")
            .unwrap();
        assert_eq!(log_of(&mut page, 1), "200");
    }

    #[test]
    fn the_page_may_read_no_more_of_another_site_than_its_head_allows() {
        let (site, mut page) = SlowSite::open(
            r#"const ask = init => fetch('https://other.test/slow', init)
                .then(answer => log.push(answer.type, answer.headers.get('x-secret')), error => log.push(error.message));
            ask();"#,
        );
        site.line().head(200, &[("x-secret", "1")]);
        assert_eq!(log_of(&mut page, 1), "Failed to fetch");
        site.wait_for_unwanted(&["/slow"]);
        page.evaluate_script("ask()").unwrap();
        let open = ("access-control-allow-origin", "*");
        site.line().head(200, &[open, ("x-secret", "1")]);
        assert_eq!(log_of(&mut page, 2), "cors|");
    }

    #[test]
    fn a_request_object_tells_of_a_body_as_it_grows() {
        let (site, mut page) = SlowSite::open(
            r#"const ask = (url, more = () => {}) => {
                const request = new XMLHttpRequest();
                request.open('POST', url);
                request.onreadystatechange = () => log.push(request.readyState + ':' + request.responseText);
                for (const kind of ['progress', 'load', 'error', 'abort', 'timeout', 'loadend']) {
                    request['on' + kind] = event => log.push(kind + ' ' + event.loaded + '/' + event.total);
                    request.upload['on' + kind] = event => log.push('up ' + kind + ' ' + event.loaded);
                }
                more(request);
                request.send('hello');
                return request;
            };
            let request = ask('/slow');"#,
        );
        let line = site.line();
        line.head(200, &[("content-length", "9")]);
        assert_eq!(
            log_of(&mut page, 4),
            "up progress 5|up load 5|up loadend 5|2:"
        );
        // the euro sign comes in two halves
        line.piece(b"ab \xe2\x82");
        assert_eq!(log_of(&mut page, 2), "3:ab |progress 5/9");
        line.piece(b"\xac cd");
        assert_eq!(log_of(&mut page, 2), "3:ab \u{20ac} cd|progress 9/9");
        line.steps.send(Step::End).unwrap();
        assert_eq!(
            log_of(&mut page, 3),
            "4:ab \u{20ac} cd|load 9/9|loadend 9/9"
        );

        page.evaluate_script("request = ask('/broken')").unwrap();
        let line = site.line();
        line.head(200, &[]);
        line.piece("abc");
        assert_eq!(
            log_of(&mut page, 6).split_once("2:").unwrap().1,
            "|3:abc|progress 3/0"
        );
        line.steps.send(Step::Break).unwrap();
        assert_eq!(log_of(&mut page, 3), "4:|error 0/0|loadend 0/0");

        page.evaluate_script("request = ask('/late', it => { it.timeout = 40 })")
            .unwrap();
        let line = site.line();
        assert_eq!(
            log_of(&mut page, 5),
            "4:|up timeout 0|up loadend 0|timeout 0/0|loadend 0/0"
        );
        site.wait_for_unwanted(&["/late"]);
        drop(line);

        page.evaluate_script("request = ask('/given-up')").unwrap();
        let line = site.line();
        line.head(200, &[]);
        assert_eq!(log_of(&mut page, 4).split_once("2:").unwrap().1, "");
        page.evaluate_script("request.abort()").unwrap();
        assert_eq!(log_of(&mut page, 3), "4:|abort 0/0|loadend 0/0");
        site.wait_for_unwanted(&["/late", "/given-up"]);
    }
}
