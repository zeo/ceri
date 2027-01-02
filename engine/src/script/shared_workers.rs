// what shared workers add to workers: documents with the same storage that name the same script
// and name get the same one, each with a port to it, and it ends once the last of them is gone

use super::messaging::PortEnd;
use super::workers::{ParentLink, ProviderCall, WorkerCommand, WorkerHold, WorkerScriptType};
use super::*;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{MutexGuard, PoisonError, Weak as ArcWeak};
use std::time::Duration;

// how long one that asked for it goes on without a document
const EXTENDED: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 300 });

// what a document finds a worker by, and the terms it then has to ask for alike
pub(super) struct Wanted {
    pub(super) address: String,
    pub(super) name: String,
    pub(super) same_site_cookies: &'static str,
    pub(super) terms: Terms,
}

impl Wanted {
    fn same(&self, other: &Self) -> bool {
        self.address == other.address
            && self.name == other.name
            && self.same_site_cookies == other.same_site_cookies
    }
}

#[derive(Clone, Copy)]
pub(super) struct Terms {
    pub(super) script_type: WorkerScriptType,
    pub(super) credentials: &'static str,
    pub(super) extended: bool,
}

impl Terms {
    fn differ(self, others: Self) -> Option<&'static str> {
        let same_script =
            (self.script_type, self.credentials) == (others.script_type, others.credentials);
        match (same_script, self.extended == others.extended) {
            (false, _) => Some("type or credentials"),
            (true, false) => Some("extendedLifetime"),
            (true, true) => None,
        }
    }
}

// a document's place among those of a worker
struct Client {
    id: u64,
    link: ParentLink,
    // where its thread takes questions for its resource provider
    calls: Option<Sender<ProviderCall>>,
}

struct Shared {
    id: u64,
    wanted: Wanted,
    clients: Vec<Client>,
    hold: WorkerHold,
    // it called close(), so no other document gets it
    closing: bool,
    // while it has no document, dropped when one comes back or the worker ends before its time
    deserted: Option<Sender<()>>,
}

#[derive(Default)]
struct List {
    last_id: u64,
    workers: Vec<Shared>,
}

// the shared workers of an origin, which end with it whatever lifetime they asked for
#[derive(Default)]
pub(crate) struct SharedWorkers(Mutex<List>);

pub(super) enum Joined {
    // the worker is new and has yet to be started
    Started(Membership),
    Found(Membership),
    // there is one that was started on other terms, and which those are
    Refused(&'static str),
}

impl SharedWorkers {
    // every page of the program that keeps its storage here gets to know the same workers
    pub(super) fn under(directory: &Path) -> Arc<Self> {
        static OPEN: Mutex<BTreeMap<PathBuf, ArcWeak<SharedWorkers>>> = Mutex::new(BTreeMap::new());
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(workers) = open.get(directory).and_then(ArcWeak::upgrade) {
            return workers;
        }
        let workers = Arc::new(Self::default());
        open.retain(|_, workers| workers.strong_count() > 0);
        open.insert(directory.to_path_buf(), Arc::downgrade(&workers));
        workers
    }

    fn list(&self) -> MutexGuard<'_, List> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // connects a document to the worker it wants, which is the one that `hold` ends where there
    // is none yet
    pub(super) fn join(
        self: &Arc<Self>,
        wanted: Wanted,
        link: ParentLink,
        calls: Option<Sender<ProviderCall>>,
        port: PortEnd,
        hold: WorkerHold,
    ) -> Joined {
        let mut list = self.list();
        list.last_id += 1;
        let id = list.last_id;
        let client = Client { id, link, calls };
        let membership = |worker| Membership {
            workers: self.clone(),
            worker,
            client: id,
        };
        let found = (list.workers.iter_mut()).find(|it| !it.closing && it.wanted.same(&wanted));
        if let Some(shared) = found {
            if let Some(differs) = shared.wanted.terms.differ(wanted.terms) {
                return Joined::Refused(differs);
            }
            shared.deserted = None;
            shared.clients.push(client);
            shared.hold.tell(WorkerCommand::Connect(port));
            return Joined::Found(membership(shared.id));
        }
        hold.tell(WorkerCommand::Connect(port));
        list.workers.push(Shared {
            id,
            wanted,
            clients: vec![client],
            hold,
            closing: false,
            deserted: None,
        });
        Joined::Started(membership(id))
    }

    fn leave(self: &Arc<Self>, worker: u64, client: u64) {
        let over = {
            let mut list = self.list();
            let Some(index) = list.workers.iter().position(|it| it.id == worker) else {
                return;
            };
            let shared = &mut list.workers[index];
            shared.clients.retain(|it| it.id != client);
            if !shared.clients.is_empty() {
                return;
            }
            if !shared.wanted.terms.extended || shared.closing {
                list.workers.remove(index);
                return;
            }
            let (waiting, over) = channel();
            shared.deserted = Some(waiting);
            over
        };
        // a worker in an endless loop would not look at the time itself
        let workers = Arc::downgrade(self);
        thread::spawn(move || {
            if over.recv_timeout(EXTENDED) == Err(RecvTimeoutError::Timeout)
                && let Some(workers) = workers.upgrade()
            {
                (workers.list().workers).retain(|it| it.id != worker || !it.clients.is_empty());
            }
        });
    }
}

// keeps a worker for a document until dropped
pub(super) struct Membership {
    workers: Arc<SharedWorkers>,
    worker: u64,
    client: u64,
}

impl Membership {
    pub(super) fn sharers(&self) -> Sharers {
        Sharers {
            workers: Arc::downgrade(&self.workers),
            worker: self.worker,
        }
    }
}

impl Drop for Membership {
    fn drop(&mut self) {
        self.workers.leave(self.worker, self.client);
    }
}

// the documents of a shared worker as the worker reaches them
#[derive(Clone)]
pub(super) struct Sharers {
    workers: ArcWeak<SharedWorkers>,
    worker: u64,
}

impl Sharers {
    fn with<T>(&self, work: impl FnOnce(&mut Shared) -> T) -> Option<T> {
        let workers = self.workers.upgrade()?;
        let mut list = workers.list();
        (list.workers.iter_mut())
            .find(|it| it.id == self.worker)
            .map(work)
    }

    pub(super) fn links(&self) -> Vec<ParentLink> {
        let links = |it: &mut Shared| (it.clients.iter()).map(|it| it.link.clone()).collect();
        self.with(links).unwrap_or_default()
    }

    // has the thread of one of them answer a question
    pub(super) fn ask(&self, mut call: ProviderCall) -> bool {
        let askers: Vec<_> = self
            .with(|it| {
                (it.clients.iter())
                    .filter_map(|client| Some((client.calls.clone()?, client.link.clone())))
                    .collect()
            })
            .unwrap_or_default();
        for (calls, link) in askers {
            match calls.send(call) {
                Ok(()) => {
                    link.wake();
                    return true;
                }
                Err(unsent) => call = unsent.0,
            }
        }
        false
    }

    pub(super) fn close(&self) {
        self.with(|it| it.closing = true);
    }

    // takes the worker off the list, and gives who was still there
    pub(super) fn end(&self) -> Vec<ParentLink> {
        let ended = self.workers.upgrade().and_then(|workers| {
            let mut list = workers.list();
            let index = list.workers.iter().position(|it| it.id == self.worker)?;
            Some(list.workers.remove(index))
        });
        let clients = ended.map(|worker| worker.clients).into_iter().flatten();
        clients.map(|client| client.link).collect()
    }
}

// the worker is on the list for as long as its thread has this
pub(super) struct Listed(pub(super) Sharers);

impl Drop for Listed {
    fn drop(&mut self) {
        self.0.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scripts;
    impl ResourceProvider for Scripts {
        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            let source = match url.path() {
                "/w.js" => {
                    "let count = 0;
                    onconnect = ({ ports: [port] }) => {
                        port.onmessage = ({ data }) => port.postMessage(eval(data));
                        port.onmessageerror = ({ data }) => port.postMessage(`unreadable ${data}`);
                        port.postMessage(`${name} ${++count}`);
                    };"
                }
                "/late.js" => "self.late = 'imported';",
                "/throws.js" => {
                    "onconnect = ({ ports: [port] }) => { port.postMessage('on'); later; };\nearly;"
                }
                "/endless.js" => "for (;;) {}",
                _ => return Ok(None),
            };
            Ok(Some(Resource::new(
                "text/javascript",
                source.as_bytes().to_vec(),
            )))
        }
    }

    const TOLD: &str = "
        const told = (label, worker) => {
            worker.port.onmessage = ({ data }) => console.log(label, data);
            worker.onerror = (event) => console.log(label, String(event), event.message, event.lineno);
            return worker;
        };";

    fn page(storage: &StorageHandle, source: &str) -> ScriptRuntime {
        let document = Document::parse("<body><iframe id='f'></iframe></body>").unwrap();
        let mut runtime = ScriptRuntime::with_context(
            Rc::new(RefCell::new(document)),
            None,
            Some(Rc::new(Scripts)),
            Some(AppUrl::parse("https://app.ceri.invalid/").unwrap()),
            Some(storage.clone()),
            None,
            None,
        );
        runtime.follow_real_time();
        runtime.load_document_frames();
        runtime.execute(&format!("{TOLD}{source}")).unwrap();
        runtime
    }

    fn until(runtime: &mut ScriptRuntime, done: impl Fn(&ScriptRuntime) -> bool) {
        let start = Instant::now();
        while !done(runtime) {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{:?}",
                runtime.logs()
            );
            thread::sleep(Duration::from_millis(1));
            runtime.advance_tick(1).unwrap();
            runtime.pump().unwrap();
        }
    }

    // what the page logs by the time it has so many lines, those of several workers in no order
    fn logs(runtime: &mut ScriptRuntime, lines: usize) -> Vec<String> {
        until(runtime, |runtime| runtime.logs().len() >= lines);
        let mut logs = runtime.logs().to_vec();
        logs.sort();
        logs
    }

    fn storage() -> StorageHandle {
        Rc::new(RefCell::new(StorageData::new()))
    }

    // a worker's thread holds what the page that started it made addresses for
    fn threads_end(runtime: ScriptRuntime) {
        let held = runtime.object_urls.clone();
        drop(runtime);
        let start = Instant::now();
        while Arc::strong_count(&held) > 1 {
            assert!(start.elapsed() < Duration::from_secs(20));
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_page_gets_one_worker_for_each_script_and_name_on_the_terms_it_has() {
        let mut runtime = page(
            &storage(),
            r#"
            told("a", new SharedWorker("/w.js"));
            told("b", new SharedWorker("/w.js", null));
            told("c", new SharedWorker("/w.js", { name: "n" }));
            told("d", new SharedWorker("/w.js", "n"));
            told("e", new SharedWorker("/w.js", { sameSiteCookies: "none" }));
            told("f", new SharedWorker("/w.js#part"));
            told("g", new SharedWorker("/w.js", { type: "module" }));
            told("h", new SharedWorker("/w.js", { credentials: "omit" }));
            told("i", new SharedWorker("/w.js", { extendedLifetime: true }));
            told("j", new SharedWorker("/missing.js"));
            told("m", new SharedWorker("data:,1", { type: "module" }));
            "#,
        );
        let refused = |differs: &str| {
            format!(
                "Failed to connect an existing shared worker because the {differs} given on the \
                 SharedWorker constructor doesn't match the existing shared worker's {differs}."
            )
        };
        let mut expected = vec![
            "a  1".to_string(),
            "b  2".into(),
            "c n 1".into(),
            "d n 2".into(),
            "e  1".into(),
            "f  1".into(),
            "g [object Event] undefined undefined".into(),
            "h [object Event] undefined undefined".into(),
            "i [object Event] undefined undefined".into(),
            "j [object Event] undefined undefined".into(),
            "m [object Event] undefined undefined".into(),
            refused("type or credentials"),
            refused("type or credentials"),
            refused("extendedLifetime"),
            "worker script /missing.js was not found".into(),
            "worker script data:,1 was not found".into(),
        ];
        expected.sort();
        assert_eq!(logs(&mut runtime, 16), expected);

        // a worker that closes itself is done with, and the next page to ask starts another
        runtime
            .execute(r#"const last = told("k", new SharedWorker("/w.js", "k")); last.port.postMessage("close(); 'closing'");"#)
            .unwrap();
        until(&mut runtime, |runtime| runtime.logs().len() == 18);
        runtime
            .execute(r#"told("l", new SharedWorker("/w.js", "k"));"#)
            .unwrap();
        until(&mut runtime, |runtime| runtime.logs().len() == 19);
        assert_eq!(runtime.logs()[16..], ["k k 1", "k closing", "l k 1"]);
        threads_end(runtime);
    }

    #[test]
    fn a_shared_worker_has_a_scope_and_an_object_of_its_own() {
        let mut runtime = page(
            &storage(),
            r#"
            const worker = told("port", new SharedWorker("/w.js", "bob"));
            const own = Object.getOwnPropertyDescriptor(SharedWorker.prototype, "port");
            console.log([worker, worker.port, worker.port === worker.port, worker instanceof EventTarget,
                Object.keys(worker).length, own.enumerable, own.set, SharedWorker.length, typeof worker.onerror].join());
            worker.port.postMessage(new SharedArrayBuffer(8));
            const fails = (run) => { try { run(); console.log("ran"); } catch (e) { console.log(e.name + " " + e.message); } };
            fails(() => new SharedWorker());
            fails(() => SharedWorker("/w.js"));
            fails(() => new SharedWorker("http://["));
            fails(() => new SharedWorker("/w.js", { sameSiteCookies: "x" }));
            fails(() => own.get.call({}));
            worker.port.postMessage(`onconnect = ({ type, data, source, ports, target, constructor }) =>
                source.postMessage([type, data, ports.length, source === ports[0], target === self, constructor.name,
                    self, self instanceof SharedWorkerGlobalScope, self instanceof WorkerGlobalScope, name,
                    typeof DedicatedWorkerGlobalScope, typeof Worker, typeof SharedWorker, typeof postMessage,
                    typeof requestAnimationFrame, typeof FileReaderSync, "onmessage" in self, "onconnect" in self].join());
                importScripts("/late.js"); late`);
            "#,
        );
        until(&mut runtime, |runtime| runtime.logs().len() == 9);
        runtime
            .execute(r#"told("scope", new SharedWorker("/w.js", "bob"));"#)
            .unwrap();
        until(&mut runtime, |runtime| runtime.logs().len() == 10);
        assert_eq!(
            runtime.logs(),
            [
                "[object SharedWorker],[object MessagePort],true,true,0,true,,1,function",
                "TypeError Failed to construct 'SharedWorker': 1 argument required, but only 0 present.",
                "TypeError Failed to construct 'SharedWorker': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
                "SyntaxError Failed to construct 'SharedWorker': 'http://[' is not a valid URL.",
                "TypeError Failed to construct 'SharedWorker': Failed to read the 'sameSiteCookies' property from 'SharedWorkerOptions': The provided value 'x' is not a valid enum value of type SharedWorkerSameSiteCookies.",
                "TypeError Illegal invocation",
                "port bob 1",
                "port unreadable null",
                "port imported",
                "scope connect,,1,true,true,MessageEvent,[object SharedWorkerGlobalScope],true,true,bob,undefined,undefined,undefined,undefined,undefined,function,false,true",
            ]
        );
    }

    #[test]
    fn every_document_hears_what_a_script_throws_as_it_starts_and_nothing_later() {
        let mut runtime = page(
            &storage(),
            r#"
            addEventListener("error", () => console.log("the window heard it"));
            told("a", new SharedWorker("/throws.js"));
            told("b", new SharedWorker("/throws.js"));
            "#,
        );
        let thrown = "Uncaught ReferenceError: early is not defined";
        assert_eq!(
            logs(&mut runtime, 6),
            [
                thrown.to_string(),
                thrown.to_string(),
                format!("a [object ErrorEvent] {thrown} 2"),
                "a on".into(),
                format!("b [object ErrorEvent] {thrown} 2"),
                "b on".into(),
            ]
        );
        threads_end(runtime);
    }

    #[test]
    fn a_worker_lasts_as_long_as_a_document_has_it() {
        let shared = storage();
        let mut first = page(
            &shared,
            r#"
            const inner = told("frame", new f.contentWindow.SharedWorker("/w.js", "both"));
            told("alone", new f.contentWindow.SharedWorker("/w.js", "alone"));
            new f.contentWindow.Worker("/endless.js");
            const outer = told("page", new SharedWorker("/w.js", "both"));
            console.log(inner.port instanceof f.contentWindow.MessagePort, inner instanceof SharedWorker);
            "#,
        );
        assert_eq!(
            logs(&mut first, 4),
            ["alone alone 1", "frame both 1", "page both 2", "true false"]
        );
        // the document of the frame goes, and with it all that nobody else has
        first
            .execute(r#"f.remove(); outer.port.postMessage("'still here'"); told("new", new SharedWorker("/w.js", "alone"));"#)
            .unwrap();
        assert_eq!(first.workers.len(), 2);
        until(&mut first, |runtime| runtime.logs().len() == 6);
        let mut later = first.logs()[4..].to_vec();
        later.sort();
        assert_eq!(later, ["new alone 1", "page still here"]);

        // the worker goes on for another page once the one that started it is gone, and has that
        // one answer for its scripts
        let mut second = page(
            &shared,
            r#"const other = told("second", new SharedWorker("/w.js", "both"));"#,
        );
        until(&mut second, |runtime| runtime.logs().len() == 1);
        let held = first.object_urls.clone();
        drop(first);
        second
            .execute(r#"other.port.postMessage("importScripts('/late.js'); late + count");"#)
            .unwrap();
        until(&mut second, |runtime| runtime.logs().len() == 2);
        assert_eq!(second.logs(), ["second both 3", "second imported3"]);
        drop(second);
        let start = Instant::now();
        while Arc::strong_count(&held) > 1 {
            assert!(start.elapsed() < Duration::from_secs(20));
            thread::sleep(Duration::from_millis(1));
        }

        // not even one that never comes to an end outlasts its page
        let endless = page(&shared, r#"new SharedWorker("/endless.js");"#);
        thread::sleep(Duration::from_millis(20));
        threads_end(endless);
        assert!(shared.borrow().shared_workers.list().workers.is_empty());
    }

    #[test]
    fn an_extended_lifetime_bridges_the_time_between_two_pages() {
        let shared = storage();
        let source =
            r#"told("w", new SharedWorker("/w.js", { name: "x", extendedLifetime: true }));"#;
        let mut first = page(&shared, source);
        assert_eq!(logs(&mut first, 1), ["w x 1"]);
        let held = first.object_urls.clone();
        drop(first);
        let mut second = page(&shared, source);
        assert_eq!(logs(&mut second, 1), ["w x 2"]);
        drop(second);
        assert_eq!(Arc::strong_count(&held), 2);
        let start = Instant::now();
        while Arc::strong_count(&held) > 1 {
            assert!(start.elapsed() < Duration::from_secs(20));
            thread::sleep(Duration::from_millis(1));
        }
        assert!(start.elapsed() > EXTENDED / 2);
    }

    #[test]
    fn pages_that_keep_their_storage_in_one_folder_know_the_same_workers() {
        let folder = std::env::temp_dir().join(format!("ceri-shared-{}", std::process::id()));
        let open = || {
            let data = StorageData::load_from_directory(&folder).unwrap();
            Rc::new(RefCell::new(data))
        };
        let (one, two) = (open(), open());
        let source = r#"told("w", new SharedWorker("/w.js"));"#;
        let (mut first, mut second) = (page(&one, source), page(&two, source));
        assert_eq!(logs(&mut first, 1), ["w  1"]);
        assert_eq!(logs(&mut second, 1), ["w  2"]);
        drop((first, second, one, two));
        fs::remove_dir_all(&folder).unwrap();
    }
}
