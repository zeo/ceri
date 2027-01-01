// requests a page makes on threads of their own: the answers sent for before the page's thread
// asks for them, and the lines that hold a page to so many requests to one origin at a time

use super::*;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};

// what browsers keep open to one origin over http/1.1
const PER_ORIGIN: usize = 6;

// the line work that asks nobody waits its turn in, beside those of the origins
pub(super) const OWN_WORK: &str = "";

// what may run at one time; work of its own leaves the page's thread and the window room
fn room(origin: &str) -> usize {
    match origin {
        OWN_WORK => std::thread::available_parallelism()
            .map_or(1, |cores| cores.get() / 2)
            .clamp(1, PER_ORIGIN),
        _ => PER_ORIGIN,
    }
}

const QUEUED: u8 = 0;
const SENT: u8 = 1;
const CALLED_OFF: u8 = 2;

type Job = Box<dyn FnOnce(&Place) + Send>;
type Answer = Result<Option<ResourceResponse>, NavigationError>;

#[derive(Default)]
struct Line {
    running: usize,
    urgent: VecDeque<Job>,
    rest: VecDeque<Job>,
}

#[derive(Clone, Default)]
struct Lines(Arc<Mutex<HashMap<String, Line>>>);

// a job's place among those that run for its origin
struct Place {
    lines: Lines,
    origin: String,
    left: Cell<bool>,
}

impl Place {
    // lets the next one go while this job goes on
    fn leave(&self) {
        if !self.left.replace(true) {
            self.lines.hand_on(&self.origin);
        }
    }
}

impl Lines {
    // false when the system gives no thread, and the job is gone
    fn run(&self, origin: String, urgent: bool, job: Job) -> bool {
        {
            let mut lines = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let line = lines.entry(origin.clone()).or_default();
            if line.running >= room(&origin) {
                match urgent {
                    true => line.urgent.push_back(job),
                    false => line.rest.push_back(job),
                }
                return true;
            }
            line.running += 1;
        }
        let started = self.start(origin.clone(), job);
        if !started {
            self.hand_on(&origin);
        }
        started
    }

    // gives a place to the next job in line, on a thread of its own
    fn hand_on(&self, origin: &str) {
        while let Some(job) = self.next(origin) {
            if self.start(origin.to_string(), job) {
                break;
            }
        }
    }

    // a thread for a job that has its place, and for those that take the place after it
    fn start(&self, origin: String, job: Job) -> bool {
        let place = Place {
            lines: self.clone(),
            origin,
            left: Cell::new(false),
        };
        std::thread::Builder::new()
            .name("page request".to_string())
            .spawn(move || {
                let mut next = Some(job);
                while let Some(job) = next {
                    // whoever waits for a job that panicked sees its answer never come
                    let _ = catch_unwind(AssertUnwindSafe(|| job(&place)));
                    if place.left.get() {
                        break;
                    }
                    next = place.lines.next(&place.origin);
                }
            })
            .is_ok()
    }

    // what a script that came compiles to, so the page's thread goes on meanwhile
    fn compile(&self, request: &ResourceRequest, answer: &Answer) -> Option<compiler::Ready> {
        let (ResourceDestination::Script, Ok(Some(response))) = (request.destination(), answer)
        else {
            return None;
        };
        let source = response.script_text()?;
        let may_be_module = request.mode == RequestMode::Cors;
        let (sender, ready) = channel();
        let job = Box::new(move |_: &Place| {
            let _ = sender.send(compiler::compile_apart(source, may_be_module));
        });
        self.run(OWN_WORK.to_string(), true, job);
        ready.recv().ok()?
    }

    // the job a thread that is done with one goes on to, or none, which ends it
    fn next(&self, origin: &str) -> Option<Job> {
        let mut lines = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let line = lines.get_mut(origin)?;
        let next = line.urgent.pop_front().or_else(|| line.rest.pop_front());
        if next.is_none() {
            line.running -= 1;
            if line.running == 0 {
                lines.remove(origin);
            }
        }
        next
    }
}

// tells work that is under way that nobody waits for it any more
#[derive(Default)]
struct CallOff {
    called: AtomicBool,
    then: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl CallOff {
    fn call(&self) {
        self.called.store(true, Ordering::Release);
        let then = self.then.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(then) = then {
            then();
        }
    }

    fn when_called(&self, then: Box<dyn FnOnce() + Send>) {
        {
            let mut waiting = self.then.lock().unwrap_or_else(|e| e.into_inner());
            if !self.called.load(Ordering::Acquire) {
                *waiting = Some(then);
                return;
            }
        }
        then();
    }
}

// what work tells the page while it goes on
pub(super) struct Parts<'a, T> {
    sender: Sender<T>,
    waker: Option<crate::bridge::Waker>,
    off: &'a CallOff,
    place: &'a Place,
}

impl<T> Parts<'_, T> {
    // false once nobody waits
    pub(super) fn send(&self, part: T) -> bool {
        let sent = self.is_wanted() && self.sender.send(part).is_ok();
        if let Some(wake) = &self.waker {
            wake();
        }
        sent
    }

    pub(super) fn is_wanted(&self) -> bool {
        !self.off.called.load(Ordering::Acquire)
    }

    // what is still to come may take for ever, and others of the origin go on meanwhile
    pub(super) fn leave_line(&self) {
        self.place.leave();
    }

    pub(super) fn when_unwanted(&self, stop: Box<dyn FnOnce() + Send>) {
        self.off.when_called(stop);
    }
}

// what a thread will answer with. dropping it calls off a request that has not been sent, and
// one that is under way where it listens
pub(super) struct Incoming<T> {
    answer: Receiver<T>,
    stage: Arc<AtomicU8>,
    off: Arc<CallOff>,
    // sent even when nobody waits for it any more
    pub(super) kept: bool,
}

impl<T> Incoming<T> {
    // none while it is on its way, and an error when it will never come
    pub(super) fn poll(&self) -> Option<Result<T, ()>> {
        match self.answer.try_recv() {
            Ok(answer) => Some(Ok(answer)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(())),
        }
    }

    // whether this kept the request from being sent
    fn call_off(&self) -> bool {
        self.stage
            .compare_exchange(QUEUED, CALLED_OFF, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

impl<T> Drop for Incoming<T> {
    fn drop(&mut self) {
        if !self.kept && !self.call_off() {
            self.off.call();
        }
    }
}

// an answer, and for a script what it compiled to
type Served = (Answer, Option<compiler::Ready>);

struct Early {
    id: u64,
    tentative: bool,
    request: ResourceRequest,
    // none for one that came with others
    incoming: Option<Incoming<Served>>,
    arrived: Option<Result<Served, ()>>,
}

// a document that is sent on from address to address, with what each of them answers
struct Passage {
    id: u64,
    incoming: Incoming<Vec<(ResourceRequest, Answer)>>,
}

#[derive(Default)]
pub(super) struct Ahead {
    lines: Lines,
    early: RefCell<Vec<Early>>,
    passages: RefCell<Vec<Passage>>,
    next_id: Cell<u64>,
    waker: RefCell<Option<crate::bridge::Waker>>,
}

// the referrer is already among the headers
fn same_request(a: &ResourceRequest, b: &ResourceRequest) -> bool {
    a.url() == b.url()
        && a.destination() == b.destination()
        && a.method() == b.method()
        && a.headers() == b.headers()
        && a.body() == b.body()
        && a.cache_mode() == b.cache_mode()
        && a.mode == b.mode
        && a.tainted == b.tainted
        && a.sends_credentials() == b.sends_credentials()
        && a.is_top_level() == b.is_top_level()
        && a.framing() == b.framing()
}

impl Ahead {
    // a later base or policy can change what the whole page asks for
    pub(super) fn mark_tentative(&self) {
        for early in self.early.borrow_mut().iter_mut() {
            early.tentative = true;
        }
    }

    pub(super) fn drop_unconfirmed(&self) {
        self.early.borrow_mut().retain(|early| !early.tentative);
    }

    pub(super) fn set_waker(&self, waker: Option<crate::bridge::Waker>) {
        *self.waker.borrow_mut() = waker;
    }

    // does work on another thread once its origin has room for it, then wakes the page
    pub(super) fn run<T: Send + 'static>(
        &self,
        origin: &str,
        urgent: bool,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<Incoming<T>> {
        self.run_in_parts(origin, urgent, move |parts| {
            parts.send(work());
        })
    }

    // does work that has more than one thing to tell, each of which wakes the page
    pub(super) fn run_in_parts<T: Send + 'static>(
        &self,
        origin: &str,
        urgent: bool,
        work: impl FnOnce(&Parts<'_, T>) + Send + 'static,
    ) -> Option<Incoming<T>> {
        let (sender, answer) = channel();
        let stage = Arc::new(AtomicU8::new(QUEUED));
        let off = Arc::new(CallOff::default());
        let waker = self.waker.borrow().clone();
        let own = (stage.clone(), off.clone());
        let job = Box::new(move |place: &Place| {
            let (own, off) = own;
            if own
                .compare_exchange(QUEUED, SENT, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return;
            }
            let parts = Parts {
                sender,
                waker: waker.clone(),
                off: &off,
                place,
            };
            let finished = catch_unwind(AssertUnwindSafe(|| work(&parts)));
            drop(parts);
            // the page finds out that no answer will come
            if finished.is_err()
                && let Some(wake) = waker
            {
                wake();
            }
        });
        self.lines
            .run(origin.to_string(), urgent, job)
            .then_some(Incoming {
                answer,
                stage,
                off,
                kept: false,
            })
    }

    // sends for an answer the page will ask for, one time for all who will ask alike
    pub(super) fn send(
        &self,
        provider: Arc<dyn ResourceProvider + Send + Sync>,
        request: ResourceRequest,
        urgent: bool,
    ) -> Option<u64> {
        let sent = |early: &&mut Early| same_request(&early.request, &request);
        if let Some(early) = self.early.borrow_mut().iter_mut().find(sent) {
            early.tentative = false;
            return Some(early.id);
        }
        let asked = request.clone();
        let lines = self.lines.clone();
        let incoming = self.run_in_parts(request.url().origin(), urgent, move |parts| {
            let answer = provider.provide_response(&asked);
            parts.leave_line();
            let ready = lines.compile(&asked, &answer);
            parts.send((answer, ready));
        })?;
        let id = self.name();
        self.early.borrow_mut().push(Early {
            id,
            tentative: false,
            request,
            incoming: Some(incoming),
            arrived: None,
        });
        Some(id)
    }

    fn name(&self) -> u64 {
        self.next_id.replace(self.next_id.get() + 1)
    }

    // sends for a document the page will ask for, which comes once it is not sent on any more
    pub(super) fn send_through(
        &self,
        origin: &str,
        follow: impl FnOnce() -> Vec<(ResourceRequest, Answer)> + Send + 'static,
    ) -> Option<u64> {
        let incoming = self.run(origin, true, follow)?;
        let id = self.name();
        self.passages.borrow_mut().push(Passage { id, incoming });
        Some(id)
    }

    // lets go of what nobody will ask for after all
    pub(super) fn forget(&self, id: u64) {
        self.passages
            .borrow_mut()
            .retain(|passage| passage.id != id);
        self.early.borrow_mut().retain(|early| early.id != id);
    }

    pub(super) fn is_coming(&self, id: u64) -> bool {
        let mut passages = self.passages.borrow_mut();
        if let Some(at) = passages.iter().position(|passage| passage.id == id) {
            let Some(came) = passages[at].incoming.poll() else {
                return true;
            };
            passages.swap_remove(at);
            let answers = came.unwrap_or_default().into_iter();
            (self.early.borrow_mut()).extend(answers.map(|(request, answer)| Early {
                id,
                tentative: false,
                request,
                incoming: None,
                arrived: Some(Ok((answer, None))),
            }));
            return false;
        }
        self.early
            .borrow_mut()
            .iter_mut()
            .find(|early| early.id == id)
            .is_some_and(|early| {
                if early.arrived.is_none() {
                    early.arrived = early.incoming.as_ref().and_then(Incoming::poll);
                }
                early.arrived.is_none()
            })
    }

    // the answer sent for earlier, waited for when it is still on its way; none when there is
    // none, or it has yet to be sent and is quicker asked for in place
    pub(super) fn take(&self, request: &ResourceRequest) -> Option<Answer> {
        let mut early = {
            let mut waiting = self.early.borrow_mut();
            let index = waiting
                .iter()
                .position(|early| same_request(&early.request, request))?;
            waiting.remove(index)
        };
        let (answer, ready) = match early.arrived.take() {
            Some(arrived) => arrived.ok()?,
            None => {
                let incoming = early.incoming?;
                if incoming.call_off() {
                    return None;
                }
                incoming.answer.recv().ok()?
            }
        };
        if let Some(ready) = ready {
            compiler::keep_ready(ready);
        }
        Some(answer)
    }
}

// what waits for an answer sent for early before its task is queued
pub(super) struct Awaiting {
    id: u64,
    // the script or link element it is for, which the page's load event waits for
    node: Option<NodeId>,
    // runs in the order it was added among others like it
    ordered: bool,
    callback: Value,
}

impl Awaiting {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        tracer.trace_value(&self.callback);
    }

    pub(super) fn node(&self) -> Option<NodeId> {
        self.node
    }
}

impl ScriptRuntime {
    // queues a task for when the answer it asks for has come, at once when none is on its way
    pub(super) fn schedule_after(
        &mut self,
        id: Option<u64>,
        node: Option<NodeId>,
        ordered: bool,
        callback: Value,
    ) {
        match id {
            Some(id) => self.awaiting.push(Awaiting {
                id,
                node,
                ordered,
                callback,
            }),
            None => self.schedule_callback(callback, Vec::new()),
        }
    }

    pub(crate) fn request_pending(&self, id: u64) -> bool {
        self.ahead.is_coming(id)
    }

    // whether the load event has to wait for an element's answer
    pub(super) fn element_pending(&self) -> bool {
        self.awaiting.iter().any(|awaiting| awaiting.node.is_some())
    }

    pub(super) fn pump_awaiting(&mut self) -> usize {
        if self.awaiting.is_empty() {
            return 0;
        }
        let mut held_up = false;
        let mut ready = Vec::new();
        let ahead = self.ahead.clone();
        self.awaiting.retain(|awaiting| {
            let waits = (awaiting.ordered && held_up) || ahead.is_coming(awaiting.id);
            held_up |= awaiting.ordered && waits;
            if !waits {
                ready.push(awaiting.callback.clone());
            }
            waits
        });
        let count = ready.len();
        for callback in ready {
            self.schedule_callback(callback, Vec::new());
        }
        if count > 0 {
            self.release_page_load();
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use crate::navigation::{
        AppUrl, Browser, NavigationError, Resource, ResourceBundle, ResourceProvider,
        ResourceRequest, ResourceResponse,
    };
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct Seen {
        out: usize,
        most: usize,
        asked: Vec<String>,
        batch: Option<(usize, Arc<Condvar>)>,
        hold_delayed: Option<Arc<Condvar>>,
    }

    // a site whose every answer but the page's takes as long as its address says
    #[derive(Clone)]
    struct Site {
        page: String,
        seen: Arc<Mutex<Seen>>,
        shares: bool,
    }

    impl Site {
        fn new(page: &str) -> Self {
            Self {
                page: page.to_string(),
                seen: Arc::default(),
                shares: true,
            }
        }

        fn batch(&self, count: usize) {
            self.seen.lock().unwrap().batch = Some((count, Arc::default()));
        }

        fn asked(&self, part: &str) -> usize {
            let seen = self.seen.lock().unwrap();
            seen.asked.iter().filter(|url| url.contains(part)).count()
        }

        fn draw_early(&self) -> Browser {
            let mut browser =
                Browser::with_resource_provider(Default::default(), Rc::new(self.clone()))
                    .with_web_mode(true);
            browser.draw_early();
            browser.navigate("https://site.test/").unwrap();
            browser
        }

        fn open(&self) -> Browser {
            let resources = ResourceBundle::default();
            let mut browser = Browser::with_resource_provider(resources, Rc::new(self.clone()))
                .with_web_mode(true);
            browser
                .navigate("https://site.test/")
                .expect("the page should load");
            browser
        }
    }

    impl ResourceProvider for Site {
        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
            self.shares.then(|| Arc::new(self.clone()) as _)
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            let url = request.url().to_string();
            let path = request.url().path().to_string();
            let wait = url.split("ms=").nth(1).and_then(|ms| ms.parse().ok());
            {
                let mut seen = self.seen.lock().unwrap();
                seen.out += 1;
                seen.most = seen.most.max(seen.out);
                seen.asked.push(format!("{} {url}", request.method()));
                if wait.is_some()
                    && let Some((count, ready)) = seen.batch.clone()
                {
                    if seen.out == count {
                        seen.batch = None;
                        ready.notify_all();
                    } else {
                        (seen, _) = ready
                            .wait_timeout_while(seen, Duration::from_secs(5), |s| s.batch.is_some())
                            .unwrap();
                        if seen.batch.is_some() {
                            seen.out -= 1;
                            return Err(NavigationError::ResourceProvider(format!(
                                "expected {count} concurrent requests for {path}"
                            )));
                        }
                    }
                }
                if wait.is_some_and(|ms| ms > 0)
                    && let Some(released) = seen.hold_delayed.clone()
                {
                    let (mut seen, _) = released
                        .wait_timeout_while(seen, Duration::from_secs(5), |s| {
                            s.hold_delayed.is_some()
                        })
                        .unwrap();
                    if seen.hold_delayed.is_some() {
                        seen.out -= 1;
                        return Err(NavigationError::ResourceProvider(format!(
                            "still waiting for {path}"
                        )));
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(wait.unwrap_or(0)));
            self.seen.lock().unwrap().out -= 1;
            let mut headers = BTreeMap::new();
            let open = url.starts_with("https://open.test/");
            if open {
                headers.insert("access-control-allow-origin".to_string(), "*".to_string());
                headers.insert(
                    "access-control-allow-headers".to_string(),
                    "x-a".to_string(),
                );
            }
            let (status, mime_type, body) = match path.as_str() {
                "/" => (200, "text/html", self.page.clone()),
                "/other.js" | "/another.js" => {
                    headers.insert("location".to_string(), "/graph/other.js".to_string());
                    (302, "text/plain", String::new())
                }
                "/moved.js" | "/returned.js" => {
                    let target = match (path.as_str(), open) {
                        ("/moved.js", _) => "/first/load.js",
                        (_, true) => "https://site.test/opaque/load.js",
                        _ => "https://open.test/returned.js",
                    };
                    headers.insert("location".to_string(), target.to_string());
                    (302, "text/plain", String::new())
                }
                "/alias.json" => {
                    headers.insert("location".to_string(), "/graph/item.json".to_string());
                    (302, "text/plain", String::new())
                }
                "/graph/item.json" => (200, "application/json", "{}".into()),
                "/graph/alias.js" => {
                    headers.insert("location".to_string(), "/graph/shared.js".to_string());
                    (302, "text/plain", String::new())
                }
                "/moved" => {
                    headers.insert("location".to_string(), "/data".to_string());
                    (302, "text/plain", String::new())
                }
                "/away" => {
                    headers.insert("location".to_string(), "/further?ms=40".to_string());
                    (302, "text/plain", String::new())
                }
                "/further" => {
                    headers.insert("location".to_string(), "/inside?ms=40".to_string());
                    (307, "text/plain", String::new())
                }
                "/inside" => (200, "text/html", "<p id=it>in</p>".to_string()),
                "/left.css" => (200, "text/css", "@import 'children/left.css?ms=0';".into()),
                "/right.css" => (
                    200,
                    "text/css",
                    "@import 'children/middle.css?ms=0'; @import 'children/right.css?ms=0';".into(),
                ),
                "/children/right.css" => (200, "text/css", "body { margin-left: 31px }".into()),
                "/theme.css" => {
                    headers.insert("location".to_string(), "/assets/theme.css".to_string());
                    (302, "text/plain", String::new())
                }
                "/assets/theme.css" => (
                    200,
                    "text/css",
                    "@import 'colors/first.css?ms=160' layer(base) screen;
                     @import 'colors/last.css?ms=80' layer(base) screen;
                     @import 'https://other.test/blocked.css';"
                        .into(),
                ),
                "/assets/colors/first.css" => (
                    200,
                    "text/css",
                    "@import '../theme.css'; body { margin-left: 13px; background: url(tile.png) }"
                        .into(),
                ),
                "/assets/colors/last.css" => (200, "text/css", "body { margin-left: 23px }".into()),
                path if path.ends_with(".js") => {
                    let name = path.trim_matches('/').trim_end_matches(".js");
                    (200, "text/javascript", script(name))
                }
                path if path.ends_with(".css") => {
                    (200, "text/css", "body { margin: 7px }".to_string())
                }
                "/failed" => return Err(NavigationError::ResourceProvider("down".to_string())),
                _ => (200, "text/plain", format!("{} data", request.method())),
            };
            ResourceResponse::new(status, mime_type, headers, body.into_bytes()).map(Some)
        }
    }

    fn script(name: &str) -> String {
        match name {
            "measure" => "measure();".into(),
            "graph/root" => "import './slow.js?ms=1'; import './fast.js'; log.push('root');".into(),
            "graph/slow" => "import './shared.js'; log.push('slow');".into(),
            "graph/fast" => {
                "import './leaf.js?ms=1'; import './shared.js'; log.push('fast');".into()
            }
            "graph/shared" => "log.push('shared');".into(),
            "graph/other" => r#"
                import './leaf.js';
                const meta = import.meta;
                if (Object.getPrototypeOf(meta) !== null) log.push('prototype');
                function same() { return meta === import.meta; }
                log.push([meta.url.endsWith('/graph/other.js'), meta.tag, same()].join(','));
                meta.tag = 'set';
                export {meta};
            "#.into(),
            "first/load" | "later/load" | "opaque/load" | "cors/load" => r#"
                runs.push(() => import('./part.js'));
                runs.push(() => eval("import('./second.js')"));
            "#.into(),
            "graph/leaf" => "log.push('leaf');".into(),
            "graph/blocked" => {
                "import 'https://other.test/refused.js'; import './slow.js?ms=1'; log.push('blocked');".into()
            }
            "graph/failed" => "import '/failed'; import './slow.js?ms=1'; log.push('failed');".into(),
            "shared" => {
                "import './branch.js'; import './leaf.js?ms=60'; log.push('shared');".into()
            }
            "branch" => {
                "import './leaf.js?ms=60'; import './leaf.js?ms=10'; log.push('branch');".into()
            }
            "tree" => "import '/leaf1.js?ms=150'; import '/leaf2.js?ms=150'; \
                       import '/leaf3.js?ms=150'; log.push('tree'); export const n = 5;"
                .to_string(),
            "large" | "typed" => {
                let filler: String = (0..400)
                    .map(|i| format!("function f{i}(a) {{ return a + {i}; }}\n"))
                    .collect();
                let used = if name == "typed" { "import './leaf.js'; " } else { "" };
                format!("{used}{filler}log.push('{name}' + f7(1));")
            }
            name => format!("log.push('{name}');"),
        }
    }

    #[test]
    fn a_page_goes_on_while_its_frames_are_on_their_way() {
        let site = Site::new(
            "<iframe id=f src='/away?ms=40'></iframe><iframe id=g></iframe><script>
                const log = [];
                f.onload = () => log.push('frame ' + f.contentDocument.getElementById('it').textContent
                    + ' ' + f.contentWindow.location.pathname);
                g.onload = () => log.push('other ' + g.contentWindow.location.pathname);
                onload = () => log.push('page');
                g.src = '/inside?ms=5000';
                setTimeout(() => {
                    log.push('still here');
                    g.src = '/inside?ms=1';
                }, 1);
            </script>",
        );
        let started = Instant::now();
        let mut browser = site.open();
        let log = settle(&mut browser, "log.includes('page')");
        assert!(started.elapsed() < Duration::from_secs(4), "{log}");
        assert_eq!(log, "still here|other /inside|frame in /inside|page");
        for part in ["/away", "/further", "/inside?ms=40"] {
            assert_eq!(site.asked(part), 1, "{part}");
        }
        // one that is given up may not have been asked for yet
        assert!(site.asked("ms=5000") <= 1);
    }

    // turns the page over until the expression is true, and gives what its log then holds
    fn settle(browser: &mut Browser, done: &str) -> String {
        let started = Instant::now();
        while browser.evaluate_script(done).expect("a condition") != "true" {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{done} never came true: {:?} {:?}",
                browser.evaluate_script("log.join('|')"),
                browser.console_logs()
            );
            browser.pump().expect("the pump should run");
            browser.advance_time(1).expect("tasks should run");
            std::thread::sleep(Duration::from_millis(2));
        }
        browser.evaluate_script("log.join('|')").expect("a log")
    }

    #[test]
    fn a_streamed_head_starts_only_allowed_requests_and_reuses_their_answers() {
        #[derive(Clone, Default)]
        struct Stream(Arc<(Mutex<Vec<ResourceRequest>>, Condvar)>);

        impl ResourceProvider for Stream {
            fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }

            fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
                Some(Arc::new(self.clone()))
            }

            fn provide_document(
                &self,
                _: &ResourceRequest,
                on_head: crate::DocumentHead<'_>,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let head = r#"<head><base href="/assets/">
                    <meta http-equiv="Content-Security-Policy" content="style-src 'none'">
                    <link rel="stylesheet" href="blocked.css">
                    <script src="https://elsewhere.test/blocked.js"></script>
                    <template><script src="inert.js"></script></template>
                    <script nomodule src="old.js"></script>
                    <script src="one.js"></script>
                    <script src="two.js"></script></head>"#;
                let headers = BTreeMap::from([
                    ("content-security-policy".into(), "script-src 'self'".into()),
                    ("referrer-policy".into(), "origin".into()),
                ]);
                on_head(crate::PageHead {
                    bytes: head.as_bytes(),
                    headers: &headers,
                    frame_context: 0,
                    landed: None,
                });
                let (seen, arrived) = &*self.0;
                let (requests, _) = arrived
                    .wait_timeout_while(seen.lock().unwrap(), Duration::from_secs(5), |requests| {
                        requests.len() < 2
                    })
                    .unwrap();
                assert_eq!(requests.len(), 2, "{requests:?}");
                let html = format!("{head}<body>page</body>");
                ResourceResponse::new(200, "text/html", headers, html.into_bytes()).map(Some)
            }

            fn provide_response(
                &self,
                request: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let (seen, arrived) = &*self.0;
                seen.lock().unwrap().push(request.clone());
                arrived.notify_one();
                let js = format!("document.title += '{}';", request.url().path());
                let headers = BTreeMap::from([("cache-control".into(), "no-store".into())]);
                ResourceResponse::new(200, "text/javascript", headers, js.into_bytes()).map(Some)
            }
        }

        let stream = Stream::default();
        let mut browser =
            Browser::with_resource_provider(ResourceBundle::default(), Rc::new(stream.clone()))
                .with_web_mode(true)
                .with_local_files(true);
        let (wake, wakes) = std::sync::mpsc::channel();
        browser.set_waker(Arc::new(move || {
            let _ = wake.send(());
        }));
        browser
            .navigate("https://site.test/path/index.html")
            .unwrap();
        for _ in 0..2 {
            wakes
                .recv_timeout(Duration::from_secs(2))
                .expect("head response wakes the page");
        }
        assert_eq!(
            browser.title().as_deref(),
            Some("/assets/one.js/assets/two.js")
        );
        let seen = stream.0.0.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        for request in &*seen {
            assert_eq!(request.headers()["referer"], "https://site.test/");
        }
    }

    #[test]
    fn a_changed_referrer_discards_the_earlier_answer() {
        let ahead = super::Ahead::default();
        let site = Arc::new(Site::new(""));
        let request = ResourceRequest::get(AppUrl::parse_web("https://site.test/a.js").unwrap());
        let original = request.clone().led_from("https://site.test/page");
        let first = ahead.send(site.clone(), original.clone(), true).unwrap();
        ahead.mark_tentative();
        let confirmed = ahead.send(site, request, true).unwrap();
        assert_ne!(first, confirmed);
        ahead.drop_unconfirmed();
        assert!(ahead.take(&original).is_none());
        assert_eq!(ahead.early.borrow().len(), 1);
    }

    #[test]
    fn scripts_compile_on_the_way_and_run_as_ever() {
        let ahead = super::Ahead::default();
        let site = Arc::new(Site::new(""));
        let request =
            ResourceRequest::get(AppUrl::parse_web("https://site.test/large.js").unwrap());
        for (to, compiles) in [
            (crate::ResourceDestination::Script, true),
            (crate::ResourceDestination::Fetch, false),
        ] {
            let asked = request.clone().with_destination(to);
            ahead.send(site.clone(), asked, true).unwrap();
            let early = ahead.early.borrow_mut().pop().unwrap();
            let (answer, ready) = early.incoming.unwrap().answer.recv().unwrap();
            assert_eq!(answer.unwrap().unwrap().body(), script("large").as_bytes());
            assert_eq!(ready.is_some(), compiles);
        }
        let site = Site::new(
            "<body><script>const log = [];</script><script src=/large.js></script>
            <script type=module src=/typed.js></script><script async src=/large.js></script></body>",
        );
        let log = settle(&mut site.open(), "log.length > 3");
        let mut log: Vec<&str> = log.split('|').collect();
        log.sort_unstable();
        assert_eq!(log, ["large8", "large8", "leaf", "typed8"]);
    }

    #[test]
    fn a_preload_only_answers_requests_for_the_same_kind_of_resource() {
        use crate::ResourceDestination as To;
        let request = ResourceRequest::get(AppUrl::parse_web("https://site.test/shared").unwrap());
        let script = request.clone().with_destination(To::Script);
        let style = request.with_destination(To::Style);
        assert!(super::same_request(&script, &script.clone()));
        assert!(!super::same_request(&script, &style));
    }

    #[test]
    fn a_head_end_in_script_or_comment_is_not_a_complete_head() {
        for source in ["<head><script>let s = '</head>", "<head><!-- </head>"] {
            assert!(crate::dom::Document::parse_head(source).is_none());
        }
        assert!(crate::dom::Document::parse_head("<head></HEAD>").is_some());
    }

    #[test]
    fn sibling_imports_load_together_and_keep_their_order_and_base() {
        for shares in [true, false] {
            let mut site = Site::new(
                r#"<meta http-equiv="Content-Security-Policy" content="style-src 'self'">
                <link rel="stylesheet" href="/theme.css"><body>page"#,
            );
            site.shares = shares;
            if shares {
                site.batch(2);
            }
            let mut browser = site.open();
            let result = browser
                .evaluate_script(
                    "const css = getComputedStyle(document.body);
                 [css.marginLeft, css.backgroundImage].join('|')",
                )
                .unwrap();
            assert_eq!(
                result,
                r#"23px|url("https://site.test/assets/colors/tile.png")"#
            );
            assert_eq!(site.seen.lock().unwrap().most, if shares { 2 } else { 1 });
            assert_eq!(site.asked("blocked.css"), 0);
            for path in [
                "test/theme.css",
                "assets/theme.css",
                "first.css",
                "last.css",
            ] {
                assert_eq!(site.asked(path), 1, "{path}");
            }
        }
    }

    #[test]
    fn imports_from_separate_branches_load_together() {
        let site = Site::new("<style>@import '/left.css'; @import '/right.css';</style><body>page");
        site.batch(3);
        let mut browser = site.open();
        assert_eq!(
            browser
                .evaluate_script("getComputedStyle(document.body).marginLeft")
                .unwrap(),
            "31px"
        );
        let seen = site.seen.lock().unwrap();
        assert_eq!(seen.most, 3);
        assert_eq!(seen.asked.len(), 6, "{:?}", seen.asked);
    }

    #[test]
    fn added_style_imports_overlap_without_losing_valid_sheets_after_a_failure() {
        let site = Site::new("<head></head><body>page");
        site.batch(3);
        let mut browser = site.open();
        let result = browser.evaluate_script(
            r#"const style = document.createElement('style');
               style.textContent = "@import '/failed?ms=0'; @import '/note?ms=0'; @import '/a.css?ms=0';";
               document.head.append(style);
               getComputedStyle(document.body).marginLeft"#,
        ).unwrap();
        assert_eq!(result, "7px");
        assert_eq!(site.seen.lock().unwrap().most, 3);
        for path in ["failed?", "note?", "a.css?"] {
            assert_eq!(site.asked(path), 1, "{path}");
        }
    }

    #[test]
    fn reading_a_page_waiting_for_css_keeps_its_live_clock_and_timers_running() {
        use crate::{EngineWorker, EngineWorkerEvent, Size};

        let site = Site::new(
            r#"<script>
                 const start = performance.now(), date = Date.now();
                 let ticks = 0;
                 const timer = setInterval(() => ticks++, 35);
                 onload = () => {
                   clearInterval(timer);
                   const elapsed = performance.now() - start;
                   document.title = [ticks, Math.round(elapsed), Date.now() - date].join();
                 };
               </script><link rel=stylesheet href="/a.css?ms=400"><body>news"#,
        );
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 240.0,
                height: 160.0,
            },
            move || {
                Ok(
                    Browser::with_resource_provider(Default::default(), Rc::new(site))
                        .with_web_mode(true),
                )
            },
            Arc::new(|| {}),
        )
        .unwrap();
        worker.navigate("https://site.test/").unwrap();
        let began = Instant::now();
        let result = 'load: loop {
            assert!(began.elapsed() < Duration::from_secs(10), "no load event");
            worker.evaluate("document.title").unwrap();
            std::thread::sleep(Duration::from_millis(10));
            for event in worker.poll() {
                if let EngineWorkerEvent::Evaluated {
                    result: Ok(title), ..
                } = event
                    && title.contains(',')
                {
                    break 'load title;
                }
            }
        };
        worker.shutdown();
        let times: Vec<u64> = result.split(',').map(|s| s.parse().unwrap()).collect();
        assert!(times[1].abs_diff(times[2]) < 30, "{result}");
        assert!(times[0] >= 3, "{result}");
    }

    #[test]
    fn slow_sheets_hold_load_while_dom_content_loaded_and_timers_run() {
        for (sheet, callback, final_margin) in [
            (
                r#"<link rel=stylesheet href="/a.css?ms=350" onload="log.push('sheet:' + margin())">"#,
                "sheet:7px|",
                "7px",
            ),
            ("<style>@import '/a.css?ms=350';</style>", "", "7px"),
            (
                r#"<link rel=stylesheet href="/failed?ms=350" onerror="log.push('error')">"#,
                "error|",
                "3px",
            ),
        ] {
            let site = Site::new(&format!(
                r#"<style>body {{ margin-left: 3px }}</style>
                   <script>
                     window.log = ['script'];
                     function margin() {{ return getComputedStyle(document.body).marginLeft; }}
                     document.addEventListener('DOMContentLoaded', () => {{
                       log.push(document.readyState + ':' + margin());
                       setTimeout(() => log.push('timer:' + margin()), 1);
                     }});
                     onload = () => log.push(document.readyState + ':' + margin());
                   </script>{sheet}<body>story"#
            ));
            let mut browser = site.draw_early();
            browser.finish_page(Some(Duration::MAX)).unwrap();
            assert!(browser.is_unfinished(), "{sheet}");
            assert!(browser.waiting_for_style());
            assert!(browser.waiting_for_resource());
            if sheet.starts_with("<link") {
                assert_eq!(
                    browser
                        .evaluate_script("document.querySelector('link').sheet === null")
                        .unwrap(),
                    "true"
                );
            }
            assert_eq!(
                settle(&mut browser, "log.length >= 3"),
                "script|interactive:3px|timer:3px",
                "{sheet}"
            );
            browser.finish_page(None).unwrap();
            assert_eq!(
                settle(&mut browser, "document.readyState === 'complete'"),
                format!("script|interactive:3px|timer:3px|{callback}complete:{final_margin}"),
                "{sheet}"
            );
            assert_eq!(site.asked("ms=350"), 1);
        }
    }

    #[test]
    fn parser_blocking_and_deferred_scripts_wait_for_their_sheets() {
        let link = "<link rel=stylesheet href='/a.css?ms=80'>";
        for markup in [
            format!("{link}<body><script>measure()</script>"),
            format!("<script defer src='/measure.js'></script>{link}<body>"),
            format!("<script type=module>measure()</script>{link}<body>"),
        ] {
            let site = Site::new(&format!(
                r#"<script>
                     window.log = [];
                     function measure() {{ log.push(getComputedStyle(document.body).marginLeft); }}
                     document.addEventListener('DOMContentLoaded', () => log.push('ready'));
                   </script>{markup}story"#
            ));
            let mut browser = site.draw_early();
            browser.finish_page(None).unwrap();
            assert_eq!(
                settle(&mut browser, "document.readyState === 'complete'"),
                "7px|ready",
                "{markup}"
            );
            assert_eq!(site.asked("a.css"), 1);
        }
    }

    #[test]
    fn removing_a_pending_parser_link_discards_its_sheet_and_event() {
        let site = Site::new(
            r#"<style>body { margin-left: 3px }</style>
               <script>window.log = []; onload = () => log.push('loaded');</script>
               <link id=late rel=stylesheet href="/a.css?ms=300" onload="log.push('late')">
               <body>story"#,
        );
        let mut browser = site.draw_early();
        browser.finish_page(Some(Duration::MAX)).unwrap();
        browser
            .evaluate_script("document.getElementById('late').remove()")
            .unwrap();
        assert!(!browser.waiting_for_resource());
        browser.finish_page(Some(Duration::MAX)).unwrap();
        assert!(!browser.waiting_for_style());
        assert!(!browser.is_unfinished());
        assert_eq!(settle(&mut browser, "log.includes('loaded')"), "loaded");
        assert_eq!(
            browser
                .evaluate_script("getComputedStyle(document.body).marginLeft")
                .unwrap(),
            "3px"
        );
    }

    #[test]
    fn a_print_sheet_waits_for_load_without_blocking_a_screen_script_or_paint() {
        let site = Site::new(
            r#"<link rel=stylesheet media=print href="/a.css?ms=350" onload="log.push('sheet')">
                <body><script>window.log = ['script'];
                document.addEventListener('DOMContentLoaded', () => log.push('ready'));
                onload = () => log.push('loaded');</script>"#,
        );
        let mut browser = site.draw_early();
        assert!(!browser.waiting_for_style());
        assert!(browser.waiting_for_resource());
        assert_eq!(
            browser.evaluate_script("log.join('|')").unwrap(),
            "script|ready"
        );
        browser.finish_page(None).unwrap();
        assert_eq!(
            settle(&mut browser, "log.includes('loaded')"),
            "script|ready|sheet|loaded"
        );
    }

    #[test]
    fn a_sheet_beyond_the_first_body_script_leaves_the_first_frame_visible() {
        let site = Site::new(
            r#"<body>news<script>document.title = 'ran'</script>
            <link rel=stylesheet href="/a.css?ms=350">"#,
        );
        let mut browser = site.draw_early();
        assert!(browser.is_unfinished());
        assert!(!browser.waiting_for_style());
        assert_ne!(browser.evaluate_script("document.title").unwrap(), "ran");
        browser.finish_page(Some(Duration::MAX)).unwrap();
        assert!(browser.waiting_for_style());
        assert_eq!(browser.evaluate_script("document.title").unwrap(), "ran");
        browser.finish_page(None).unwrap();
        assert!(!browser.waiting_for_style());
    }

    #[test]
    fn stylesheet_redirects_and_imports_leave_time_for_timers_after_history_changes() {
        let site = Site::new(
            r#"<meta http-equiv="Content-Security-Policy" content="style-src 'self'">
            <script>window.log = [];
            history.replaceState(null, '', '/other');
            document.addEventListener('DOMContentLoaded', () => log.push('ready'));
            onload = () => log.push('loaded');</script>
            <link rel=stylesheet href="/theme.css" onload="log.push(getComputedStyle(document.body).marginLeft)">
            <body>news"#,
        );
        let mut browser = site.draw_early();
        let started = Instant::now();
        while site.asked("first.css") == 0 {
            assert!(started.elapsed() < Duration::from_secs(5));
            browser.finish_page(Some(Duration::MAX)).unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(browser.waiting_for_style());
        browser
            .evaluate_script("setTimeout(() => log.push('tick'), 1)")
            .unwrap();
        assert_eq!(settle(&mut browser, "log.includes('tick')"), "ready|tick");
        browser.finish_page(None).unwrap();
        assert_eq!(
            settle(&mut browser, "log.includes('loaded')"),
            "ready|tick|23px|loaded"
        );
        for name in [
            "test/theme.css",
            "assets/theme.css",
            "first.css",
            "last.css",
        ] {
            assert_eq!(site.asked(name), 1, "{name}");
        }
        assert_eq!(site.asked("blocked.css"), 0);
    }

    #[test]
    fn a_later_sheet_that_arrived_during_a_blocking_script_is_ready_before_dom_content_loaded() {
        let site = Site::new(
            r#"<script>
                window.log = [];
                function note(name) { log.push(name + ':' + getComputedStyle(document.body).marginLeft); }
                document.addEventListener('DOMContentLoaded', () => note('ready'));
                onload = () => note('load');
            </script>
            <link rel=stylesheet href="/a.css?ms=300" onload="note('first')">
            <body><script>note('script')</script>
            <link rel=stylesheet href="/children/right.css" onload="note('second')">"#,
        );
        let mut browser = site.draw_early();
        assert!(browser.waiting_for_style());
        browser.finish_page(None).unwrap();
        assert_eq!(
            settle(&mut browser, "document.readyState === 'complete'"),
            "script:7px|first:7px|second:31px|ready:31px|load:31px"
        );
        assert_eq!(site.asked("a.css"), 1);
        assert_eq!(site.asked("right.css"), 1);
    }

    #[test]
    fn slow_async_scripts_hold_load_but_not_defer_or_dom_content_loaded() {
        for kind in ["", "type=module"] {
            let site = Site::new(&format!(
                r#"<script>
                  window.log = [];
                  document.addEventListener('DOMContentLoaded', () => log.push('ready'));
                  addEventListener('load', () => log.push('loaded'));
                </script>
                <script {kind} async src="/slow.js?ms=300" onload="log.push('slow load')"></script>
                <script {kind} async src="/fast.js?ms=20" onload="log.push('fast load')"></script>
                <script defer src="/first.js?ms=30"></script>
                <script defer src="/second.js"></script><body>story"#
            ));
            let mut browser = site.open();
            assert_eq!(
                browser.evaluate_script("log.join('|')").unwrap(),
                "first|second|ready"
            );
            assert_eq!(
                settle(&mut browser, "log.includes('loaded')"),
                "first|second|ready|fast|fast load|slow|slow load|loaded"
            );
            for path in ["first.js", "second.js", "fast.js", "slow.js"] {
                assert_eq!(site.asked(path), 1, "{path}");
            }
        }
    }

    #[test]
    fn deferred_script_downloads_leave_time_for_ready_async_scripts_and_timers() {
        for asynchronous in ["", r#"<script async src="/fast.js?ms=20"></script>"#] {
            let site = Site::new(&format!(
                r#"<script>
                  window.log = [];
                  setTimeout(() => log.push('timer'), 1);
                  document.addEventListener('DOMContentLoaded', () => log.push('ready'));
                  addEventListener('load', () => log.push('loaded'));
                </script>
                {asynchronous}
                <script defer src="/first.js?ms=400"></script>
                <script defer src="/second.js"></script><body>story"#
            ));
            let mut browser = site.draw_early();
            browser.finish_page(Some(Duration::from_secs(2))).unwrap();
            assert!(browser.is_unfinished());
            assert_eq!(
                browser.evaluate_script("document.readyState").unwrap(),
                "interactive"
            );
            let log = if asynchronous.is_empty() {
                settle(&mut browser, "log.includes('timer')")
            } else {
                settle(
                    &mut browser,
                    "log.includes('timer') && log.includes('fast')",
                )
            };
            assert!(!log.contains("first"), "{log}");
            browser.finish_page(None).unwrap();
            assert_eq!(
                settle(&mut browser, "log.includes('loaded')"),
                format!("{log}|first|second|ready|loaded")
            );
            assert_eq!(site.asked("first.js"), 1);
        }
    }

    #[test]
    fn updating_history_does_not_repeat_a_script_request() {
        let site = Site::new(
            r#"<script>
                window.log = [];
                setTimeout(() => history.replaceState(null, '', '/story'), 1);
                onload = () => log.push('loaded');
            </script>
            <script async src="/slow.js?ms=150"></script>"#,
        );
        let mut browser = site.open();
        browser.advance_time(10).unwrap();
        assert_eq!(
            browser.evaluate_script("location.pathname").unwrap(),
            "/story"
        );
        assert_eq!(
            settle(&mut browser, "log.includes('loaded')"),
            "slow|loaded"
        );
        assert_eq!(site.asked("slow.js"), 1);
    }

    #[test]
    fn async_script_errors_do_not_block_the_page_or_skip_load() {
        let site = Site::new(
            r#"<meta http-equiv="Content-Security-Policy" content="script-src 'self' 'unsafe-inline'">
            <script>window.log = []; addEventListener('load', () => log.push('loaded'));</script>
            <script async src="/failed?ms=120" onerror="log.push('failed')"></script>
            <script async src="https://other.test/refused.js" onerror="log.push('refused')"></script>
            <script async src="/tampered.js" integrity="sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=" onerror="log.push('integrity')"></script>
            <script>document.addEventListener('DOMContentLoaded', () => log.push('ready'))</script>"#,
        );
        let mut browser = site.open();
        let log = settle(&mut browser, "log.includes('loaded')");
        let steps = log.split('|').collect::<Vec<_>>();
        assert_eq!(steps.len(), 5, "{log}");
        assert_eq!(steps[0], "ready");
        assert_eq!(steps[4], "loaded");
        for name in ["failed", "refused", "integrity"] {
            assert!(steps.contains(&name), "{log}");
        }
        assert_eq!(site.asked("refused.js"), 0);
    }

    #[test]
    fn eager_images_overlap_the_stylesheet_without_fetching_lazy_or_rejected_sources() {
        let site = Site::new(
            r#"<meta http-equiv="Content-Security-Policy" content="img-src 'self'">
               <link rel=stylesheet href="/main.css?ms=160">
               <img loading=lazy style="position:absolute;top:9000px" src="/later.svg">
               <img src="/cover.svg?ms=80">
               <img src="https://other.test/refused.svg">
               <picture><source srcset="/wide.svg"><img src="/fallback.svg"></picture>
               <script>window.log = []; onload = () => log.push('loaded');</script>"#,
        );
        let mut browser = site.open();
        assert_eq!(site.seen.lock().unwrap().most, 2);
        assert_eq!(settle(&mut browser, "log.includes('loaded')"), "loaded");
        for name in ["main.css", "cover.svg", "wide.svg"] {
            assert_eq!(site.asked(name), 1, "{name}");
        }
        for name in ["later.svg", "fallback.svg", "refused.svg"] {
            assert_eq!(site.asked(name), 0, "{name}");
        }
    }

    #[test]
    fn sheets_and_scripts_of_a_page_are_sent_for_together() {
        let site = Site::new(
            "<link rel=stylesheet href='/a.css?ms=200'><link rel=stylesheet href='/b.css?ms=200'>\
             <link rel=stylesheet href='/c.css?ms=200'><body><script>const log = [];</script>\
             <script src='/one.js?ms=200'></script><script src='/two.js?ms=200'></script>\
             <script>log.push(getComputedStyle(document.body).marginLeft);</script>",
        );
        let started = Instant::now();
        let mut browser = site.open();
        assert_eq!(settle(&mut browser, "log.length === 3"), "one|two|7px");
        // one after the other they would take a second
        assert!(started.elapsed() < Duration::from_millis(950));
        assert_eq!(site.seen.lock().unwrap().most, 5);
        for name in ["a.css", "b.css", "c.css", "one.js", "two.js"] {
            assert_eq!(site.asked(name), 1, "{name}");
        }
    }

    #[test]
    fn fetches_run_side_by_side_while_the_page_goes_on() {
        let site = Site::new(
            "<script>const log = []; for (const n of [1, 2, 3])
                fetch('/data' + n + '?ms=300').then(r => r.text()).then(t => log.push(t));
            log.push('on');</script>",
        );
        let started = Instant::now();
        let mut browser = site.open();
        assert_eq!(browser.evaluate_script("log.join()").unwrap(), "on");
        assert!(started.elapsed() < Duration::from_millis(290));
        let log = settle(&mut browser, "log.length === 4");
        assert_eq!(log, "on|GET data|GET data|GET data");
        assert_eq!(site.seen.lock().unwrap().most, 3);
    }

    #[test]
    fn one_origin_gets_six_requests_at_a_time_and_all_are_answered() {
        let site = Site::new(
            "<script>const log = []; for (let n = 0; n < 20; n++)
                fetch('/data' + n + '?ms=30').then(() => log.push(n));</script>",
        );
        let mut browser = site.open();
        settle(&mut browser, "log.length === 20");
        assert_eq!(site.seen.lock().unwrap().most, 6);
    }

    #[test]
    fn a_fetch_apart_keeps_the_cors_checks_redirects_and_failures() {
        let site = Site::new(
            "<script>const log = [];
            const say = (name, promise) => promise.then(
                async r => log.push([name, r.type, r.redirected, r.url, await r.text()].join()),
                e => log.push(name + ' ' + e.name + ' ' + e.message));
            (async () => {
                await say('closed', fetch('https://closed.test/data'));
                await say('open', fetch('https://open.test/data'));
                await say('asked', fetch('https://open.test/data', { headers: { 'x-a': '1' } }));
                await say('refused', fetch('https://open.test/data', { headers: { 'x-b': '1' } }));
                await say('opaque', fetch('https://closed.test/data', { mode: 'no-cors' }));
                await say('moved', fetch('/moved'));
                await say('failed', fetch('/failed'));
                await say('posted', fetch('/data', { method: 'POST', body: 'x' }));
                log.push('end');
            })();</script>",
        );
        let mut browser = site.open();
        let log = settle(&mut browser, "log.at(-1) === 'end'");
        assert_eq!(
            log.split('|').collect::<Vec<_>>(),
            [
                "closed TypeError Failed to fetch",
                "open,cors,false,https://open.test/data,GET data",
                "asked,cors,false,https://open.test/data,GET data",
                "refused TypeError Failed to fetch",
                "opaque,opaque,false,,",
                "moved,basic,true,https://site.test/data,GET data",
                "failed TypeError Failed to fetch",
                "posted,basic,false,https://site.test/data,POST data",
                "end",
            ]
        );
        assert_eq!(site.asked("OPTIONS"), 2);
    }

    #[test]
    fn an_aborted_fetch_rejects_at_once() {
        let site = Site::new(
            "<script>const log = []; const stop = new AbortController();
            fetch('/data?ms=400', { signal: stop.signal }).catch(e => log.push(e.name));
            stop.abort();</script>",
        );
        let mut browser = site.open();
        let started = Instant::now();
        assert_eq!(settle(&mut browser, "log.length === 1"), "AbortError");
        assert!(started.elapsed() < Duration::from_millis(390));
    }

    #[test]
    fn failed_synchronous_xhr_throws_without_dispatching_async_events() {
        let site = Site::new("<title>errors</title>");
        let mut browser = site.open();
        let log = browser
            .evaluate_script(
                r#"
            const events = [];
            const request = new XMLHttpRequest();
            request.open("GET", "/failed", false);
            for (const name of ["readystatechange", "error", "loadend"])
                request.addEventListener(name, () => events.push(name));
            try { request.send(); } catch (e) { events.push(e.name); }
            events.push(request.readyState, request.status, request.responseText);
            events.join("|")
        "#,
            )
            .unwrap();
        assert_eq!(log, "NetworkError|4|0|");
    }

    #[test]
    fn xhr_reports_when_its_answer_comes_and_stays_in_place_when_synchronous() {
        let site = Site::new(
            "<script>const log = [];
            const ask = (path, wait) => {
                const xhr = new XMLHttpRequest();
                xhr.open('GET', path, wait);
                for (const type of ['load', 'error', 'abort'])
                    xhr.addEventListener(type, () => log.push(type + ' ' + xhr.responseText));
                xhr.send();
                return xhr;
            };
            ask('/data?ms=100', true); ask('/failed', true);
            const gone = ask('/gone?ms=100', true); gone.abort();
            const again = ask('/old?ms=1', true);
            again.open('GET', '/new?ms=50'); again.send();
            log.push('sync ' + ask('/data', false).status);
            </script>",
        );
        let mut browser = site.open();
        let log = settle(&mut browser, "log.length === 6");
        let mut log: Vec<&str> = log.split('|').collect();
        assert_eq!(log[..3], ["abort ", "load GET data", "sync 200"]);
        log[3..].sort_unstable();
        assert_eq!(log[3..], ["error ", "load GET data", "load GET data"]);
    }

    #[test]
    fn added_scripts_load_together_run_in_their_order_and_hold_the_load_event() {
        let site = Site::new(
            "<body><script>const log = [];
            addEventListener('load', () => log.push('loaded'));
            const add = (src, ordered) => {
                const script = document.createElement('script');
                if (ordered) script.async = false;
                script.src = src;
                document.body.append(script);
            };
            add('/slow.js?ms=1', true); add('/quick.js?ms=0', true);
            add('/free.js?ms=0', false); add('/last.js?ms=1', false);
            </script></body>",
        );
        site.batch(4);
        site.seen.lock().unwrap().hold_delayed = Some(Arc::default());
        let mut browser = site.open();
        assert_eq!(settle(&mut browser, "log.includes('free')"), "free");
        {
            let mut seen = site.seen.lock().unwrap();
            assert_eq!(seen.most, 4);
            seen.hold_delayed.take().unwrap().notify_all();
        }
        let log = settle(&mut browser, "log.includes('loaded')");
        let parts: Vec<&str> = log.split('|').collect();
        assert_eq!(parts.len(), 5, "{log}");
        assert_eq!(parts.last(), Some(&"loaded"), "{log}");
        let pos = |name| parts.iter().position(|&p| p == name).expect(name);
        assert!(pos("slow") < pos("quick"), "{log}");
        assert!(pos("free") < pos("last"), "{log}");
        assert_eq!(site.asked(".js"), 4, "each file is asked for once");
    }

    #[test]
    fn a_deferred_module_loads_nested_imports_while_its_first_dependency_waits() {
        let site = Site::new(
            r#"<meta name="referrer" content="origin"><script>
              window.log = [];
              document.addEventListener('DOMContentLoaded', () => log.push('ready'));
              addEventListener('load', () => log.push('loaded'));
            </script>
            <script type="module" src="/graph/root.js" onload="log.push('root load')"></script>
            <body>story"#,
        );
        // keep both delayed requests open until the page has run a timer
        site.seen.lock().unwrap().hold_delayed = Some(Arc::default());
        let mut browser = site.draw_early();
        let started = Instant::now();
        while site.asked("slow.js") == 0 || site.asked("leaf.js") == 0 {
            assert!(
                browser.is_unfinished() && started.elapsed() < Duration::from_secs(5),
                "expected both branches in flight: {:?}",
                site.seen.lock().unwrap().asked
            );
            browser.finish_page(Some(Duration::MAX)).unwrap();
            browser.pump().unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
        browser
            .evaluate_script(
                "setTimeout(() => {
                document.querySelector('meta').content = 'no-referrer';
                log.push('timer:' + document.readyState);
            }, 1)",
            )
            .unwrap();
        browser.advance_time(16).unwrap();
        assert_eq!(
            browser.evaluate_script("log.join('|')").unwrap(),
            "timer:interactive"
        );
        {
            let mut seen = site.seen.lock().unwrap();
            assert!(seen.most >= 2 && seen.out >= 2, "{:?}", seen.asked);
            seen.hold_delayed.take().unwrap().notify_all();
        }
        browser.finish_page(None).unwrap();
        assert_eq!(
            settle(&mut browser, "log.includes('loaded')"),
            "timer:interactive|shared|slow|leaf|fast|root|root load|ready|loaded"
        );
        for path in ["root.js", "slow.js", "fast.js", "leaf.js", "shared.js"] {
            assert_eq!(site.asked(path), 1, "{path}");
        }
    }

    #[test]
    fn a_failed_import_does_not_hold_the_next_deferred_script_behind_an_unrelated_download() {
        for name in ["blocked", "failed"] {
            let site = Site::new(&format!(
                r#"<meta http-equiv="Content-Security-Policy" content="script-src 'self' 'unsafe-inline'">
                <script>window.log = []; addEventListener('load', () => log.push('loaded'));</script>
                <script type="module" src="/graph/{name}.js" onerror="log.push('error')"></script>
                <script defer src="/after.js"></script>"#,
            ));
            site.seen.lock().unwrap().hold_delayed = Some(Arc::default());
            let mut browser = site.draw_early();
            let started = Instant::now();
            while browser.is_unfinished() {
                assert!(started.elapsed() < Duration::from_secs(3));
                browser.finish_page(Some(Duration::MAX)).unwrap();
                browser.pump().unwrap();
                std::thread::sleep(Duration::from_millis(1));
            }
            site.seen
                .lock()
                .unwrap()
                .hold_delayed
                .take()
                .unwrap()
                .notify_all();
            assert_eq!(
                settle(&mut browser, "log.includes('loaded')"),
                "error|after|loaded"
            );
            assert_eq!(site.asked("refused.js"), 0);
        }
    }

    #[test]
    fn classic_scripts_resolve_later_imports_against_their_response_url() {
        let site = Site::new(
            r#"
            <script>const log = [], runs = [() => import('./inline.js')];</script>
            <script src="/moved.js"></script>
            <script>
                const added = document.createElement('script');
                added.src = '/later/load.js';
                added.onload = async () => {
                    const base = document.createElement('base');
                    base.href = '/changed/';
                    document.head.appendChild(base);
                    for (const run of runs) await run();
                    log.push('done');
                };
                document.head.appendChild(added);
            </script>
        "#,
        );
        let mut browser = site.open();
        assert_eq!(
            settle(&mut browser, "log.includes('done')"),
            "inline|first/part|first/second|later/part|later/second|done"
        );
    }

    #[test]
    fn opaque_classic_scripts_cannot_reveal_their_base_through_an_import() {
        let site = Site::new(
            r#"
            <script>const log = [], runs = [];</script>
            <script src="https://open.test/opaque/load.js"></script>
            <script src="/returned.js"></script>
            <script crossorigin src="https://open.test/cors/load.js"></script>
            <script>
                (async () => {
                    for (const run of runs) {
                        try { await run(); } catch (e) { log.push(e.name); }
                    }
                    log.push('done');
                })();
            </script>
        "#,
        );
        let mut browser = site.open();
        assert_eq!(
            settle(&mut browser, "log.includes('done')"),
            "TypeError|TypeError|TypeError|TypeError|cors/part|cors/second|done"
        );
        assert_eq!(site.asked("opaque/part.js"), 0);
        assert_eq!(site.asked("opaque/second.js"), 0);
    }

    #[test]
    fn module_requests_share_by_original_url_across_redirects() {
        let site = Site::new(
            "<script>window.log = [];</script>
             <script type=module>
                import '/graph/slow.js?ms=1';
                import '/graph/alias.js';
                import '/graph/alias.js';
                log.push('root');
             </script>",
        );
        let mut browser = site.draw_early();
        let started = Instant::now();
        while browser.is_unfinished() {
            assert!(started.elapsed() < Duration::from_secs(5));
            browser.finish_page(Some(Duration::MAX)).unwrap();
            browser.pump().unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            browser.evaluate_script("log.join('|')").unwrap(),
            "shared|slow|shared|root"
        );
        assert_eq!(site.asked("alias.js"), 1);
        assert_eq!(site.asked("shared.js"), 2);
    }

    #[test]
    fn redirected_modules_share_the_response_base_but_keep_their_own_metadata() {
        let site = Site::new(
            r#"<script>window.log = [];</script>
            <script type=module src="/other.js"></script>
            <script type=module>
                import {meta} from '/other.js';
                import {meta as direct} from '/graph/other.js';
                import.meta.tag = 'first';
                log.push(meta === direct);
            </script>
            <script type=module>
                log.push(typeof import.meta.tag);
                import('/another.js').then(async another => {
                    const again = await import('/another.js');
                    log.push(another === again, 'done');
                }).catch(e => log.push(e.message, 'done'));
            </script>"#,
        );
        let mut browser = site.open();
        let log = settle(&mut browser, "log.includes('done')");
        assert_eq!(
            log,
            "leaf|true,,true|true,,true|false|undefined|true,,true|true|done"
        );
        assert_eq!(site.asked("/graph/leaf.js"), 1);
        assert_eq!(site.asked("/another.js"), 1);
    }

    #[test]
    fn redirected_json_imports_use_their_requested_url_and_type() {
        let site = Site::new(
            r#"<script>window.log = [];</script>
            <script type=module>
                import via from '/alias.json' with { type: 'json' };
                import direct from '/graph/item.json' with { type: 'json' };
                import text from '/alias.json' with { type: 'text' };
                log.push(via === direct, text);
                import('/alias.json', { with: { type: 'json' } }).then(m => {
                    log.push(m.default === via, 'done');
                }).catch(e => log.push(e.message, 'done'));
            </script>"#,
        );
        let mut browser = site.open();
        assert_eq!(
            settle(&mut browser, "log.includes('done')"),
            "false|{}|true|done"
        );
        assert_eq!(site.asked("/alias.json"), 2);
    }

    #[test]
    fn a_module_added_later_reuses_its_requested_address() {
        let site = Site::new(
            r#"<script>window.log = [];</script>
            <script type=module>
                const tag = document.createElement('script');
                tag.type = 'module';
                tag.src = '/other.js';
                tag.onload = async () => {
                    await import('/other.js');
                    await import('/graph/other.js');
                    log.push('done');
                };
                document.head.appendChild(tag);
            </script>"#,
        );
        let mut browser = site.open();
        assert_eq!(
            settle(&mut browser, "log.includes('done')"),
            "leaf|true,,true|true,,true|done"
        );
        assert_eq!(site.asked("site.test/other.js"), 1);
    }

    #[test]
    fn two_importers_in_one_graph_share_the_first_request_for_each_url() {
        let site = Site::new(
            "<script>const log = []; import('/shared.js').then(() => log.push('done'));</script>",
        );
        let mut browser = site.open();
        let log = settle(&mut browser, "log.includes('done')");
        assert_eq!(log, "leaf|leaf|branch|shared|done");
        assert_eq!(site.asked("leaf.js?ms=60"), 1);
        assert_eq!(site.asked("leaf.js?ms=10"), 1);
    }

    #[test]
    fn a_modules_imports_load_together() {
        let site = Site::new(
            "<script>const log = [];
            import('/tree.js').then(m => log.push('n ' + m.n)); log.push('on');</script>",
        );
        let mut browser = site.open();
        let log = settle(&mut browser, "log.length === 6");
        assert_eq!(log, "on|leaf1|leaf2|leaf3|tree|n 5");
        assert_eq!(site.seen.lock().unwrap().most, 3);
        assert_eq!(site.asked(".js"), 4, "each file is asked for once");
    }

    #[test]
    fn a_pages_pictures_load_together() {
        let site = Site::new(
            "<body><script>const log = [];</script>
            <img src='/a?ms=150' onerror='log.push(1)'><img src='/b?ms=150' onerror='log.push(2)'>
            <img src='/c?ms=150' onerror='log.push(3)'></body>",
        );
        let mut browser = site.open();
        settle(&mut browser, "log.length === 3");
        assert_eq!(site.seen.lock().unwrap().most, 3);
    }

    #[test]
    fn a_provider_that_shares_nothing_answers_in_place() {
        let site = Site {
            shares: false,
            ..Site::new(
                "<script>const log = []; for (const n of [1, 2])
                    fetch('/data' + n + '?ms=20').then(() => log.push(n));</script>",
            )
        };
        let mut browser = site.open();
        assert_eq!(settle(&mut browser, "log.length === 2"), "1|2");
        assert_eq!(site.seen.lock().unwrap().most, 1);
    }
}
