// a devtools protocol endpoint on loopback: /json lists each live window's page, a websocket at
// /devtools/page/<id> carries one session's messages to that window's engine thread, and one at
// /devtools/browser/<id> carries the Target domain with each page's sessions inside it

use crate::deflate::zlib_compress;
use crate::host::{A11yNode, AccessibilitySnapshot, EngineWorkerCommand};
use crate::inflate::zlib_decompress;
use crate::script::accept_key;
use serde_json::{Value as Json, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const MAX_HEAD: usize = 16 * 1024;
const MAX_MESSAGE: usize = 64 * 1024 * 1024;

static SERVER: OnceLock<SocketAddr> = OnceLock::new();
static TARGETS: Mutex<Vec<Target>> = Mutex::new(Vec::new());
static BROWSERS: Mutex<Vec<Arc<BrowserState>>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
// every page belongs to the one context a ceri process has
const CONTEXT_ID: &str = "CERI-DEFAULT-CONTEXT";

pub(crate) enum Inbound {
    Attach {
        session: u64,
        outgoing: mpsc::Sender<String>,
    },
    Detach {
        session: u64,
    },
    Message {
        session: u64,
        text: String,
    },
}

#[derive(Default)]
pub(crate) struct PageInfo {
    pub(crate) title: String,
    pub(crate) url: String,
}

struct Target {
    id: String,
    page: Arc<Mutex<PageInfo>>,
    commands: SyncSender<EngineWorkerCommand>,
}

// a window's place in the target list, for as long as the window lives
pub(crate) struct Registration {
    pub(crate) id: String,
    pub(crate) page: Arc<Mutex<PageInfo>>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        lock(&TARGETS).retain(|target| target.id != self.id);
        let subscribers: Vec<Arc<BrowserState>> = lock(&BROWSERS).clone();
        for subscriber in subscribers {
            if subscriber.discovering.load(Ordering::Acquire) {
                subscriber.event("Target.targetDestroyed", json!({ "targetId": self.id }));
            }
        }
    }
}

pub(crate) fn register(commands: SyncSender<EngineWorkerCommand>) -> Option<Registration> {
    SERVER.get()?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed).to_string();
    let page = Arc::new(Mutex::new(PageInfo::default()));
    let created_info = json!({
        "targetId": id,
        "type": "page",
        "title": "",
        "url": "",
        "attached": false,
        "canAccessOpener": false,
        "browserContextId": CONTEXT_ID,
    });
    lock(&TARGETS).push(Target {
        id: id.clone(),
        page: page.clone(),
        commands,
    });
    let subscribers: Vec<Arc<BrowserState>> = lock(&BROWSERS).clone();
    for subscriber in subscribers {
        if subscriber.discovering.load(Ordering::Acquire) {
            subscriber.event(
                "Target.targetCreated",
                json!({ "targetInfo": created_info }),
            );
        }
        if subscriber.auto_attach.load(Ordering::Acquire) && !subscriber.attached_to(&id) {
            let _ = subscriber.attach(&id);
        }
    }
    Some(Registration { id, page })
}

pub fn devtools_serving() -> bool {
    SERVER.get().is_some()
}

// serves the protocol on 127.0.0.1 at the port, or at any free port for 0; once per process
pub fn serve_devtools(port: u16) -> io::Result<SocketAddr> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    let address = listener.local_addr()?;
    if SERVER.set(address).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "devtools are already being served",
        ));
    }
    thread::Builder::new()
        .name("ceri-devtools".to_string())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = thread::Builder::new()
                    .name("ceri-devtools-connection".to_string())
                    .spawn(move || serve_connection(stream));
            }
        })?;
    Ok(address)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn headers<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers
            .iter()
            .filter(move |(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

fn read_request(reader: &mut impl BufRead) -> io::Result<Request> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "malformed request");
    let mut lines = Vec::new();
    let mut total = 0;
    loop {
        let mut line = String::new();
        total += reader
            .take((MAX_HEAD - total) as u64)
            .read_line(&mut line)?;
        if !line.ends_with('\n') {
            return Err(invalid());
        }
        let line = line.trim_end().to_string();
        if line.is_empty() {
            break;
        }
        lines.push(line);
    }
    let mut first = lines.first().ok_or_else(invalid)?.split(' ');
    let method = first.next().ok_or_else(invalid)?.to_string();
    let path = first.next().ok_or_else(invalid)?.to_string();
    let headers = lines[1..]
        .iter()
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim().to_string(), value.trim().to_string()))
        .collect();
    Ok(Request {
        method,
        path,
        headers,
    })
}

fn valid_port(digits: &str) -> bool {
    !digits.is_empty()
        && digits.len() <= 5
        && digits.bytes().all(|byte| byte.is_ascii_digit())
        && digits.parse::<u16>().is_ok_and(|port| port > 0)
}

// a page elsewhere could reach a loopback port by rebinding its own name to 127.0.0.1, so only
// loopback names are served, as chromium does
fn loopback_host(host: &str) -> bool {
    if host.is_empty()
        || host.bytes().any(|byte| {
            byte <= 0x20 || byte == 0x7f || matches!(byte, b'/' | b'\\' | b'?' | b'#' | b'@')
        })
    {
        return false;
    }
    if let Some(rest) = host.strip_prefix('[') {
        let Some((addr, tail)) = rest.split_once(']') else {
            return false;
        };
        if addr != "::1" {
            return false;
        }
        return tail.is_empty() || tail.strip_prefix(':').is_some_and(valid_port);
    }
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    if let Some(port) = port
        && !valid_port(port)
    {
        return false;
    }
    name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1"
}

fn valid_ws_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 128 && key.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

fn serve_connection(stream: TcpStream) -> io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let request = read_request(&mut reader)?;
    let mut stream = stream;
    let hosts: Vec<&str> = request.headers("Host").collect();
    let host = match hosts.as_slice() {
        [single] if loopback_host(single) => (*single).to_string(),
        _ => {
            return respond(
                &mut stream,
                "403 Forbidden",
                "text/plain",
                "Host header is not allowed",
            );
        }
    };
    let path = request.path.split('?').next().unwrap_or_default();
    let page = path.strip_prefix("/devtools/page/");
    if page.is_some() || path == browser_path() {
        let connection_upgrade = request.headers("Connection").any(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        });
        let upgrade = request.method == "GET"
            && connection_upgrade
            && request
                .header("Upgrade")
                .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
        let key = request
            .header("Sec-WebSocket-Key")
            .filter(|value| valid_ws_key(value))
            .map(str::to_string);
        // pages could open a websocket to loopback too, so only the devtools frontend and clients
        // that send no origin get a session; duplicate origin headers are always rejected
        let origins: Vec<&str> = request.headers("Origin").collect();
        let origin_allowed = match origins.as_slice() {
            [] => true,
            [single] => *single == "devtools://devtools",
            _ => false,
        };
        // the browser target is always there, and has no engine thread of its own
        let target_endpoint = match page {
            Some(id) => lock(&TARGETS)
                .iter()
                .find(|target| target.id == id)
                .map(|target| Some((target.commands.clone(), target.page.clone()))),
            None => Some(None),
        };
        return match (upgrade, key, origin_allowed, target_endpoint) {
            (_, _, false, _) => respond(
                &mut stream,
                "403 Forbidden",
                "text/plain",
                "Rejected an incoming WebSocket connection from a disallowed origin",
            ),
            (true, Some(key), true, Some(Some((commands, page_info)))) => {
                serve_session(stream, reader, &key, commands, page_info)
            }
            (true, Some(key), true, Some(None)) => serve_browser(stream, reader, &key),
            (_, _, true, None) => respond(
                &mut stream,
                "404 Not Found",
                "text/plain",
                "No such target id",
            ),
            _ => respond(
                &mut stream,
                "400 Bad Request",
                "text/plain",
                "Not a WebSocket handshake",
            ),
        };
    }
    // chromium serves its listings with a trailing slash too, and clients ask for both
    let listing = path.strip_suffix('/').unwrap_or(path);
    let body = match (request.method.as_str(), listing) {
        ("GET", "/json" | "/json/list") => {
            let targets: Vec<_> = lock(&TARGETS)
                .iter()
                .map(|target| {
                    let page = lock(&target.page);
                    let socket = format!("{host}/devtools/page/{}", target.id);
                    json!({
                        "description": "",
                        "devtoolsFrontendUrl": format!("devtools://devtools/bundled/inspector.html?ws={socket}"),
                        "id": target.id,
                        "title": if page.title.is_empty() { &page.url } else { &page.title },
                        "type": "page",
                        "url": page.url,
                        "webSocketDebuggerUrl": format!("ws://{socket}"),
                    })
                })
                .collect();
            json!(targets)
        }
        ("GET", "/json/version") => json!({
            "Browser": product(),
            "Protocol-Version": "1.3",
            "User-Agent": user_agent(),
            "webSocketDebuggerUrl": format!("ws://{host}{}", browser_path()),
        }),
        _ => return respond(&mut stream, "404 Not Found", "text/plain", "Unknown path"),
    };
    respond(
        &mut stream,
        "200 OK",
        "application/json; charset=UTF-8",
        &body.to_string(),
    )
}

fn respond(stream: &mut TcpStream, status: &str, kind: &str, body: &str) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()
}

fn accept_upgrade(stream: &mut TcpStream, key: &str) -> io::Result<()> {
    let accept = accept_key(key);
    write!(
        stream,
        "HTTP/1.1 101 WebSocket Protocol Handshake\r\nUpgrade: WebSocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    )?;
    stream.flush()
}

fn serve_session(
    mut stream: TcpStream,
    mut reader: BufReader<TcpStream>,
    key: &str,
    commands: SyncSender<EngineWorkerCommand>,
    page_info: Arc<Mutex<PageInfo>>,
) -> io::Result<()> {
    accept_upgrade(&mut stream, key)?;
    let session = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (outgoing, messages) = mpsc::channel::<String>();
    let obs = Arc::new(SessionObservability::new(
        commands.clone(),
        page_info,
        outgoing.clone(),
    ));
    let writer = Arc::new(Mutex::new(stream));
    let deliver = |inbound| {
        commands
            .send(EngineWorkerCommand::Inspector(inbound))
            .is_ok()
    };
    if !deliver(Inbound::Attach { session, outgoing }) {
        return Ok(());
    }
    let sender = writer.clone();
    let obs_writer = obs.clone();
    thread::Builder::new()
        .name("ceri-devtools-writer".to_string())
        .spawn(move || {
            for message in messages {
                let polished = obs_writer.transform_outbound(message);
                if write_frame(&mut lock(&sender), 0x1, polished.as_bytes()).is_err() {
                    break;
                }
            }
        })?;
    let result = read_messages(&mut reader, &writer, |text| {
        match obs.handle_inbound(text) {
            Some(forwarded) => deliver(Inbound::Message {
                session,
                text: forwarded,
            }),
            None => true,
        }
    });
    deliver(Inbound::Detach { session });
    let _ = lock(&writer).shutdown(std::net::Shutdown::Both);
    result
}

fn product() -> String {
    format!("Ceri/{}", env!("CARGO_PKG_VERSION"))
}

pub(crate) fn user_agent() -> String {
    let platform = match std::env::consts::OS {
        "windows" => "Windows NT 10.0; Win64; x64",
        "macos" => "Macintosh; Intel Mac OS X 10_15_7",
        _ => "X11; Linux x86_64",
    };
    format!("Mozilla/5.0 ({platform}) {}", product())
}

// one name for the process, as chromium gives its browser target
fn browser_path() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| format!("/devtools/browser/ceri-{}", std::process::id()))
}

// a page session opened through the browser connection, whose messages carry its name
struct Attached {
    name: String,
    target: String,
    session: u64,
    commands: SyncSender<EngineWorkerCommand>,
    obs: Arc<SessionObservability>,
    active: bool,
}

struct BrowserState {
    id: u64,
    writer: Arc<Mutex<TcpStream>>,
    attached: Arc<Mutex<Vec<Attached>>>,
    discovering: AtomicBool,
    auto_attach: AtomicBool,
}

struct BrowserSubscription {
    id: u64,
}

impl Drop for BrowserSubscription {
    fn drop(&mut self) {
        lock(&BROWSERS).retain(|entry| entry.id != self.id);
    }
}

impl BrowserState {
    fn write(&self, message: &Json) {
        let _ = write_frame(&mut lock(&self.writer), 0x1, message.to_string().as_bytes());
    }

    fn event(&self, method: &str, params: Json) {
        self.write(&json!({ "method": method, "params": params }));
    }

    fn attached_to(&self, target: &str) -> bool {
        lock(&self.attached)
            .iter()
            .any(|held| held.active && held.target == target)
    }

    fn target_info(&self, target: &Target) -> Json {
        let page = lock(&target.page);
        json!({
            "targetId": target.id,
            "type": "page",
            "title": if page.title.is_empty() { &page.url } else { &page.title },
            "url": page.url,
            "attached": self.attached_to(&target.id),
            "canAccessOpener": false,
            "browserContextId": CONTEXT_ID,
        })
    }

    fn infos(&self) -> Vec<Json> {
        lock(&TARGETS)
            .iter()
            .map(|target| self.target_info(target))
            .collect()
    }

    fn named(
        &self,
        name: &str,
    ) -> Option<(
        u64,
        SyncSender<EngineWorkerCommand>,
        Arc<SessionObservability>,
    )> {
        lock(&self.attached)
            .iter()
            .find(|held| held.active && held.name == name)
            .map(|held| (held.session, held.commands.clone(), held.obs.clone()))
    }

    fn first_for_target(
        &self,
        target_id: &str,
    ) -> Option<(
        u64,
        SyncSender<EngineWorkerCommand>,
        Arc<SessionObservability>,
    )> {
        lock(&self.attached)
            .iter()
            .find(|held| held.active && held.target == target_id)
            .map(|held| (held.session, held.commands.clone(), held.obs.clone()))
    }

    // opens a session on the target's engine thread whose messages come back named
    fn attach(&self, id: &str) -> Option<String> {
        let (mut info, commands, page_info) = {
            let targets = lock(&TARGETS);
            let target = targets.iter().find(|target| target.id == id)?;
            (
                self.target_info(target),
                target.commands.clone(),
                target.page.clone(),
            )
        };
        info["attached"] = json!(true);
        let session = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let name = format!("{session:032X}");
        let (outgoing, messages) = mpsc::channel::<String>();
        let obs = Arc::new(SessionObservability::new(
            commands.clone(),
            page_info,
            outgoing.clone(),
        ));
        self.event(
            "Target.attachedToTarget",
            json!({ "sessionId": name, "targetInfo": info, "waitingForDebugger": false }),
        );
        lock(&self.attached).push(Attached {
            name: name.clone(),
            target: id.to_string(),
            session,
            commands: commands.clone(),
            obs: obs.clone(),
            active: true,
        });
        let (writer, attached) = (self.writer.clone(), self.attached.clone());
        let (forwarded, target) = (name.clone(), id.to_string());
        thread::Builder::new()
            .name("ceri-devtools-session".to_string())
            .spawn(move || {
                // every message an engine sends is an object, so the name opens it
                for message in messages {
                    let polished = obs.transform_outbound(message);
                    let body = polished.strip_prefix('{').unwrap_or(&polished);
                    let joint = if body.trim_start().starts_with('}') {
                        ""
                    } else {
                        ","
                    };
                    let named = format!("{{\"sessionId\":\"{forwarded}\"{joint}{body}");
                    if write_frame(&mut lock(&writer), 0x1, named.as_bytes()).is_err() {
                        break;
                    }
                }
                // the window closed or the session detached, and its engine dropped the sender
                lock(&attached).retain(|held| held.name != forwarded);
                let event = json!({
                    "method": "Target.detachedFromTarget",
                    "params": { "sessionId": forwarded, "targetId": target },
                });
                let _ = write_frame(&mut lock(&writer), 0x1, event.to_string().as_bytes());
            })
            .ok()?;
        let _ = commands.send(EngineWorkerCommand::Inspector(Inbound::Attach {
            session,
            outgoing,
        }));
        Some(name)
    }

    fn detach(&self, name: &str) -> bool {
        let target = {
            let mut attached = lock(&self.attached);
            let Some(entry) = attached
                .iter_mut()
                .find(|held| held.active && held.name == name)
            else {
                return false;
            };
            entry.active = false;
            (entry.session, entry.commands.clone())
        };
        let _ = target
            .1
            .send(EngineWorkerCommand::Inspector(Inbound::Detach {
                session: target.0,
            }));
        true
    }

    fn detach_target(&self, target_id: &str) -> bool {
        let sessions: Vec<(u64, SyncSender<EngineWorkerCommand>)> = {
            let mut attached = lock(&self.attached);
            let mut found = Vec::new();
            for entry in attached.iter_mut() {
                if entry.active && entry.target == target_id {
                    entry.active = false;
                    found.push((entry.session, entry.commands.clone()));
                }
            }
            found
        };
        if sessions.is_empty() {
            return false;
        }
        for (session, commands) in sessions {
            let _ = commands.send(EngineWorkerCommand::Inspector(Inbound::Detach { session }));
        }
        true
    }

    fn receive(&self, text: String) {
        let Ok(message) = serde_json::from_str::<Json>(&text) else {
            self.write(&json!({ "id": 0, "error": { "code": -32700, "message": "Message must be a valid JSON" } }));
            return;
        };
        let id = message["id"].as_u64().unwrap_or_default();
        if let Some(name) = message["sessionId"].as_str() {
            let delivered = self.named(name).is_some_and(|(session, commands, obs)| {
                match obs.handle_inbound(text) {
                    Some(forwarded) => commands
                        .send(EngineWorkerCommand::Inspector(Inbound::Message {
                            session,
                            text: forwarded,
                        }))
                        .is_ok(),
                    None => true,
                }
            });
            if !delivered {
                self.write(&json!({
                    "id": id,
                    "sessionId": name,
                    "error": { "code": -32001, "message": "Session with given id not found." },
                }));
            }
            return;
        }
        let method = message["method"].as_str().unwrap_or_default();
        let answer = self.answer(method, &message["params"]);
        self.write(&match answer {
            Ok(result) => json!({ "id": id, "result": result }),
            Err((code, message)) => {
                json!({ "id": id, "error": { "code": code, "message": message } })
            }
        });
    }

    fn answer(&self, method: &str, params: &Json) -> Result<Json, (i64, String)> {
        let missing = || (-32602, "No target with given id found".to_string());
        let target_id = params["targetId"].as_str();
        match method {
            "Browser.getVersion" => Ok(json!({
                "protocolVersion": "1.3",
                "product": product(),
                "revision": "",
                "userAgent": user_agent(),
                "jsVersion": "",
            })),
            // a page can't download, so there is nothing for the behavior to steer
            "Browser.setDownloadBehavior" => Ok(json!({})),
            // turning it on attaches to open pages now and to new pages as they register
            "Target.setAutoAttach" => {
                let enable = params["autoAttach"].as_bool() == Some(true);
                self.auto_attach.store(enable, Ordering::Release);
                if enable {
                    let ids: Vec<_> = lock(&TARGETS)
                        .iter()
                        .map(|target| target.id.clone())
                        .collect();
                    for id in ids.iter().filter(|id| !self.attached_to(id)) {
                        self.attach(id);
                    }
                }
                Ok(json!({}))
            }
            "Target.setDiscoverTargets" => {
                let discover = params["discover"].as_bool() == Some(true);
                let was = self.discovering.swap(discover, Ordering::AcqRel);
                if discover && !was {
                    for info in self.infos() {
                        self.event("Target.targetCreated", json!({ "targetInfo": info }));
                    }
                }
                Ok(json!({}))
            }
            "Target.getTargets" => Ok(json!({ "targetInfos": self.infos() })),
            "Target.getTargetInfo" => match target_id {
                None => Ok(json!({ "targetInfo": {
                    "targetId": browser_path().rsplit('/').next(),
                    "type": "browser",
                    "title": "",
                    "url": "",
                    "attached": true,
                    "canAccessOpener": false,
                }})),
                Some(id) => self
                    .infos()
                    .into_iter()
                    .find(|info| info["targetId"] == id)
                    .map(|info| json!({ "targetInfo": info }))
                    .ok_or_else(missing),
            },
            "Target.activateTarget" => match target_id {
                Some(id) if lock(&TARGETS).iter().any(|target| target.id == id) => Ok(json!({})),
                _ => Err(missing()),
            },
            "Target.attachToTarget" => target_id
                .and_then(|id| self.attach(id))
                .map(|name| json!({ "sessionId": name }))
                .ok_or_else(missing),
            "Target.detachFromTarget" => {
                if let Some(name) = params["sessionId"].as_str() {
                    if self.detach(name) {
                        Ok(json!({}))
                    } else {
                        Err((-32602, "No session with given id".to_string()))
                    }
                } else if let Some(id) = target_id {
                    if self.detach_target(id) {
                        Ok(json!({}))
                    } else {
                        Err((-32602, "No session with given id".to_string()))
                    }
                } else {
                    Err((-32602, "No session with given id".to_string()))
                }
            }
            "Target.sendMessageToTarget" => {
                let Some(payload) = params["message"].as_str() else {
                    return Err((-32602, "Invalid parameters: message".to_string()));
                };
                let routed = params["sessionId"]
                    .as_str()
                    .and_then(|name| self.named(name))
                    .or_else(|| target_id.and_then(|id| self.first_for_target(id)));
                match routed {
                    Some((session, commands, obs)) => match obs.handle_inbound(payload.to_string())
                    {
                        Some(forwarded) => {
                            if commands
                                .send(EngineWorkerCommand::Inspector(Inbound::Message {
                                    session,
                                    text: forwarded,
                                }))
                                .is_ok()
                            {
                                Ok(json!({}))
                            } else {
                                Err((-32001, "Session with given id not found.".to_string()))
                            }
                        }
                        None => Ok(json!({})),
                    },
                    None => Err((-32001, "Session with given id not found.".to_string())),
                }
            }
            _ => Err((-32601, format!("'{method}' wasn't found"))),
        }
    }
}

fn serve_browser(
    mut stream: TcpStream,
    mut reader: BufReader<TcpStream>,
    key: &str,
) -> io::Result<()> {
    accept_upgrade(&mut stream, key)?;
    let writer = Arc::new(Mutex::new(stream));
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let connection = Arc::new(BrowserState {
        id,
        writer: writer.clone(),
        attached: Arc::new(Mutex::new(Vec::new())),
        discovering: AtomicBool::new(false),
        auto_attach: AtomicBool::new(false),
    });
    lock(&BROWSERS).push(connection.clone());
    let _subscription = BrowserSubscription { id };
    let result = read_messages(&mut reader, &writer, |text| {
        connection.receive(text);
        true
    });
    let names: Vec<_> = lock(&connection.attached)
        .iter()
        .filter(|held| held.active)
        .map(|held| held.name.clone())
        .collect();
    for name in names {
        connection.detach(&name);
    }
    let _ = lock(&writer).shutdown(std::net::Shutdown::Both);
    result
}

// reads client frames until a close, handing each whole text message on
fn read_messages(
    reader: &mut impl Read,
    writer: &Mutex<TcpStream>,
    mut deliver: impl FnMut(String) -> bool,
) -> io::Result<()> {
    let mut message = Vec::new();
    let mut in_fragment = false;
    loop {
        let mut head = [0; 2];
        reader.read_exact(&mut head)?;
        let (fin, rsv, opcode) = (head[0] & 0x80 != 0, head[0] & 0x70, head[0] & 0x0f);
        if rsv != 0 {
            return close(writer, 1002);
        }
        let length = match head[1] & 0x7f {
            126 => {
                let mut bytes = [0; 2];
                reader.read_exact(&mut bytes)?;
                u64::from(u16::from_be_bytes(bytes))
            }
            127 => {
                let mut bytes = [0; 8];
                reader.read_exact(&mut bytes)?;
                let len = u64::from_be_bytes(bytes);
                if len >> 63 != 0 {
                    return close(writer, 1002);
                }
                len
            }
            length => u64::from(length),
        };
        // clients mask every frame
        if head[1] & 0x80 == 0 {
            return close(writer, 1002);
        }
        // control frames must carry fin and at most 125 payload bytes per rfc 6455
        if opcode >= 0x8 {
            if !fin || length > 125 || !matches!(opcode, 0x8..=0xA) {
                return close(writer, 1002);
            }
        } else if !matches!(opcode, 0x0..=0x2) || (opcode == 0x0) != in_fragment {
            return close(writer, 1002);
        }
        if length > (MAX_MESSAGE - message.len()) as u64 {
            return close(writer, 1009);
        }
        let mut mask = [0; 4];
        reader.read_exact(&mut mask)?;
        let mut payload = vec![0; length as usize];
        reader.read_exact(&mut payload)?;
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
        match opcode {
            0x0..=0x2 => {
                message.extend_from_slice(&payload);
                if fin {
                    in_fragment = false;
                    let Ok(text) = String::from_utf8(std::mem::take(&mut message)) else {
                        return close(writer, 1007);
                    };
                    if !deliver(text) {
                        return close(writer, 1001);
                    }
                } else {
                    in_fragment = true;
                }
            }
            0x8 => return close(writer, 1000),
            0x9 => write_frame(&mut lock(writer), 0xA, &payload)?,
            0xA => {}
            _ => return close(writer, 1002),
        }
    }
}

fn close(writer: &Mutex<TcpStream>, code: u16) -> io::Result<()> {
    write_frame(&mut lock(writer), 0x8, &code.to_be_bytes())
}

fn write_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let mut frame = vec![0x80 | opcode];
    match payload.len() {
        length @ 0..=125 => frame.push(length as u8),
        length @ 126..=0xffff => {
            frame.push(126);
            frame.extend_from_slice(&(length as u16).to_be_bytes());
        }
        length => {
            frame.push(127);
            frame.extend_from_slice(&(length as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(payload);
    stream.write_all(&frame)?;
    stream.flush()
}

struct PendingPdfTag {
    tagged: bool,
    outline: bool,
    scale: f32,
    margins_pt: [f32; 4],
}

#[derive(Default)]
struct SessionObsState {
    pending_pdf: HashMap<u64, PendingPdfTag>,
    pending_perf_metrics: HashSet<u64>,
    request_times: HashMap<String, f64>,
    extra_headers: BTreeMap<String, String>,
    blocked_urls: Vec<String>,
    cache_disabled: bool,
    offline: bool,
    latency_ms: f64,
    download_throughput: f64,
    upload_throughput: f64,
    user_agent_override: Option<String>,
    time_domain: &'static str,
}

struct SessionObservability {
    commands: SyncSender<EngineWorkerCommand>,
    page_info: Arc<Mutex<PageInfo>>,
    outgoing: mpsc::Sender<String>,
    origin: Instant,
    state: Mutex<SessionObsState>,
}

impl SessionObservability {
    fn new(
        commands: SyncSender<EngineWorkerCommand>,
        page_info: Arc<Mutex<PageInfo>>,
        outgoing: mpsc::Sender<String>,
    ) -> Self {
        Self {
            commands,
            page_info,
            outgoing,
            origin: Instant::now(),
            state: Mutex::new(SessionObsState {
                time_domain: "timeTicks",
                ..SessionObsState::default()
            }),
        }
    }

    fn reply_ok(&self, id: u64, result: Json) {
        let _ = self
            .outgoing
            .send(json!({ "id": id, "result": result }).to_string());
    }

    fn reply_err(&self, id: u64, code: i64, message: &str) {
        let _ = self
            .outgoing
            .send(json!({ "id": id, "error": { "code": code, "message": message } }).to_string());
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn fetch_accessibility(&self, timeout: Duration) -> Option<Arc<AccessibilitySnapshot>> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.commands
            .try_send(EngineWorkerCommand::AccessibilitySnapshot { reply: tx })
            .ok()?;
        rx.recv_timeout(timeout).ok().flatten()
    }

    // validates and intercepts cdp observability methods before forwarding to engine
    #[cfg_attr(debug_assertions, inline(never))]
    fn handle_inbound(&self, text: String) -> Option<String> {
        let Ok(message) = serde_json::from_str::<Json>(&text) else {
            return Some(text);
        };
        let Some(method) = message["method"].as_str() else {
            return Some(text);
        };
        let id = message["id"].as_u64().unwrap_or_default();
        let params = &message["params"];
        match method {
            "Page.printToPDF" => {
                let tagged = match params.get("generateTaggedPDF") {
                    None | Some(Json::Null) => true,
                    Some(Json::Bool(v)) => *v,
                    Some(_) => {
                        self.reply_err(
                            id,
                            -32602,
                            "Invalid parameters: generateTaggedPDF must be boolean",
                        );
                        return None;
                    }
                };
                let outline = match params.get("generateDocumentOutline") {
                    None | Some(Json::Null) => true,
                    Some(Json::Bool(v)) => *v,
                    Some(_) => {
                        self.reply_err(
                            id,
                            -32602,
                            "Invalid parameters: generateDocumentOutline must be boolean",
                        );
                        return None;
                    }
                };
                let scale = params["scale"].as_f64().unwrap_or(1.0).clamp(0.1, 2.0) as f32;
                let margin_pt = |key: &str| {
                    params[key]
                        .as_f64()
                        .map_or(28.8f32, |v| (v * 72.0).clamp(0.0, 1440.0) as f32)
                };
                let margins_pt = [
                    margin_pt("marginTop"),
                    margin_pt("marginRight"),
                    margin_pt("marginBottom"),
                    margin_pt("marginLeft"),
                ];
                lock(&self.state).pending_pdf.insert(
                    id,
                    PendingPdfTag {
                        tagged,
                        outline,
                        scale,
                        margins_pt,
                    },
                );
                Some(text)
            }
            "Performance.enable" => {
                if let Some(domain) = params.get("timeDomain")
                    && !domain.is_null()
                {
                    match domain.as_str() {
                        Some("timeTicks") => lock(&self.state).time_domain = "timeTicks",
                        Some("threadTicks") => lock(&self.state).time_domain = "threadTicks",
                        _ => {
                            self.reply_err(
                                id,
                                -32602,
                                "Invalid parameters: timeDomain must be 'timeTicks' or 'threadTicks'",
                            );
                            return None;
                        }
                    }
                }
                Some(text)
            }
            "Performance.setTimeDomain" => {
                match params["timeDomain"].as_str() {
                    Some("timeTicks") => {
                        lock(&self.state).time_domain = "timeTicks";
                        self.reply_ok(id, json!({}));
                    }
                    Some("threadTicks") => {
                        lock(&self.state).time_domain = "threadTicks";
                        self.reply_ok(id, json!({}));
                    }
                    _ => self.reply_err(
                        id,
                        -32602,
                        "Invalid parameters: timeDomain must be 'timeTicks' or 'threadTicks'",
                    ),
                }
                None
            }
            "Performance.getMetrics" => {
                lock(&self.state).pending_perf_metrics.insert(id);
                Some(text)
            }
            "Network.setCacheDisabled" => {
                let Some(disabled) = params["cacheDisabled"].as_bool() else {
                    self.reply_err(
                        id,
                        -32602,
                        "Invalid parameters: cacheDisabled must be boolean",
                    );
                    return None;
                };
                lock(&self.state).cache_disabled = disabled;
                self.reply_ok(id, json!({}));
                None
            }
            "Network.clearBrowserCache" => {
                lock(&self.state).request_times.clear();
                self.reply_ok(id, json!({}));
                None
            }
            "Network.setExtraHTTPHeaders" => {
                let Some(map) = params["headers"].as_object() else {
                    self.reply_err(id, -32602, "Invalid parameters: headers must be object");
                    return None;
                };
                let mut parsed = BTreeMap::new();
                for (k, v) in map {
                    let Some(val) = v.as_str() else {
                        self.reply_err(
                            id,
                            -32602,
                            "Invalid parameters: header values must be strings",
                        );
                        return None;
                    };
                    parsed.insert(k.clone(), val.to_string());
                }
                lock(&self.state).extra_headers = parsed;
                self.reply_ok(id, json!({}));
                None
            }
            "Network.emulateNetworkConditions" => {
                let (Some(offline), Some(latency), Some(down), Some(up)) = (
                    params["offline"].as_bool(),
                    params["latency"].as_f64(),
                    params["downloadThroughput"].as_f64(),
                    params["uploadThroughput"].as_f64(),
                ) else {
                    self.reply_err(
                        id,
                        -32602,
                        "Invalid parameters: offline, latency, downloadThroughput, uploadThroughput required",
                    );
                    return None;
                };
                if !latency.is_finite()
                    || latency < 0.0
                    || !down.is_finite()
                    || down < -1.0
                    || !up.is_finite()
                    || up < -1.0
                {
                    self.reply_err(
                        id,
                        -32602,
                        "Invalid parameters: network emulation metrics out of range",
                    );
                    return None;
                }
                let mut st = lock(&self.state);
                st.offline = offline;
                st.latency_ms = latency;
                st.download_throughput = down;
                st.upload_throughput = up;
                drop(st);
                self.reply_ok(id, json!({}));
                None
            }
            "Network.setBlockedURLs" => {
                let Some(arr) = params["urls"].as_array() else {
                    self.reply_err(id, -32602, "Invalid parameters: urls must be array");
                    return None;
                };
                let mut urls = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str() else {
                        self.reply_err(
                            id,
                            -32602,
                            "Invalid parameters: blocked url entries must be strings",
                        );
                        return None;
                    };
                    urls.push(s.to_string());
                }
                lock(&self.state).blocked_urls = urls;
                self.reply_ok(id, json!({}));
                None
            }
            "Network.setUserAgentOverride" => {
                let Some(ua) = params["userAgent"].as_str().filter(|s| !s.is_empty()) else {
                    self.reply_err(
                        id,
                        -32602,
                        "Invalid parameters: userAgent must be a non-empty string",
                    );
                    return None;
                };
                lock(&self.state).user_agent_override = Some(ua.to_string());
                self.reply_ok(id, json!({}));
                None
            }
            _ => Some(text),
        }
    }

    // enriches outbound cdp replies and events with pdf/ua tags, performance metrics, network timing, and console stack traces
    #[cfg_attr(debug_assertions, inline(never))]
    fn transform_outbound(&self, message: String) -> String {
        let has_pending = {
            let st = lock(&self.state);
            !st.pending_pdf.is_empty() || !st.pending_perf_metrics.is_empty()
        };
        let is_watched_event = message.contains("\"Runtime.consoleAPICalled\"")
            || message.contains("\"Network.requestWillBeSent\"")
            || message.contains("\"Network.responseReceived\"")
            || message.contains("\"Network.loadingFinished\"")
            || message.contains("\"Network.loadingFailed\"");
        if !has_pending && !is_watched_event {
            return message;
        }
        let Ok(mut val) = serde_json::from_str::<Json>(&message) else {
            return message;
        };
        if let Some(id) = val["id"].as_u64() {
            let pdf_req = lock(&self.state).pending_pdf.remove(&id);
            if let Some(req) = pdf_req {
                if let Some(b64) = val["result"]["data"].as_str()
                    && (req.tagged || req.outline)
                    && let Some(raw_pdf) = crate::image::decode_base64(b64)
                {
                    let snap = self.fetch_accessibility(Duration::from_secs(2));
                    if let Ok(tagged) = pdf_ua::tag_pdf_bytes(
                        &raw_pdf,
                        snap.as_deref(),
                        req.tagged,
                        req.outline,
                        req.scale,
                        req.margins_pt,
                    ) {
                        val["result"]["data"] = Json::String(encode_base64(&tagged));
                    }
                }
                return val.to_string();
            }
            let is_perf = lock(&self.state).pending_perf_metrics.remove(&id);
            if is_perf {
                self.enrich_performance_metrics(&mut val);
                return val.to_string();
            }
        }
        if let Some(method) = val["method"].as_str() {
            match method {
                "Network.requestWillBeSent" => {
                    self.polish_network_request(&mut val);
                    return val.to_string();
                }
                "Network.responseReceived" => {
                    self.polish_network_response(&mut val);
                    return val.to_string();
                }
                "Network.loadingFinished" | "Network.loadingFailed" => {
                    if let Some(rid) = val["params"]["requestId"].as_str() {
                        lock(&self.state).request_times.remove(rid);
                    }
                    return message;
                }
                "Runtime.consoleAPICalled" => {
                    self.polish_console_event(&mut val);
                    return val.to_string();
                }
                _ => {}
            }
        }
        message
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn enrich_performance_metrics(&self, val: &mut Json) {
        let Some(metrics) = val["result"]["metrics"].as_array_mut() else {
            return;
        };
        let mut names = HashSet::with_capacity(metrics.len() + 8);
        let mut task_dur = 0.0f64;
        metrics.retain_mut(|item| {
            let Some(name) = item["name"].as_str() else {
                return false;
            };
            let is_task = matches!(
                name,
                "LayoutDuration" | "RecalcStyleDuration" | "ScriptDuration"
            );
            if !names.insert(name.to_string()) {
                return false;
            }
            let raw = item["value"].as_f64().unwrap_or(0.0);
            let clean = if raw.is_finite() && raw >= 0.0 {
                raw
            } else {
                0.0
            };
            if raw != clean {
                item["value"] = json!(clean);
            }
            if is_task {
                task_dur += clean;
            }
            true
        });
        let node_count = self
            .fetch_accessibility(Duration::from_millis(500))
            .map_or(1usize, |s| s.nodes.len().max(1));
        let timestamp = self.origin.elapsed().as_secs_f64();
        let defaults = [
            ("Timestamp", timestamp),
            ("Documents", 1.0),
            ("Frames", 1.0),
            ("Nodes", node_count as f64),
            ("TaskDuration", task_dur),
        ];
        for (name, value) in defaults {
            if !names.contains(name) {
                metrics.push(json!({ "name": name, "value": value }));
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn polish_network_request(&self, val: &mut Json) {
        let mut st = lock(&self.state);
        if let (Some(rid), Some(ts)) = (
            val["params"]["requestId"].as_str(),
            val["params"]["timestamp"].as_f64(),
        ) {
            if st.request_times.len() >= 512 {
                st.request_times.clear();
            }
            st.request_times.insert(rid.to_string(), ts);
        }
        if !st.extra_headers.is_empty()
            && let Some(hdrs) = val["params"]["request"]["headers"].as_object_mut()
        {
            for (k, v) in &st.extra_headers {
                hdrs.entry(k.clone())
                    .or_insert_with(|| Json::String(v.clone()));
            }
        }
        if let Some(ua) = &st.user_agent_override
            && let Some(hdrs) = val["params"]["request"]["headers"].as_object_mut()
        {
            hdrs.insert("User-Agent".to_string(), Json::String(ua.clone()));
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn polish_network_response(&self, val: &mut Json) {
        let req_id = val["params"]["requestId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let resp_ts = val["params"]["timestamp"].as_f64().unwrap_or(0.0);
        let (req_ts, latency_ms) = {
            let st = lock(&self.state);
            let rts = st.request_times.get(&req_id).copied().unwrap_or(resp_ts);
            (rts, st.latency_ms)
        };
        let elapsed_ms = ((resp_ts - req_ts).max(0.0) * 1000.0).max(latency_ms);
        if let Some(resp) = val["params"]["response"].as_object_mut() {
            resp.entry("protocol")
                .or_insert_with(|| Json::String("http/1.1".to_string()));
            resp.entry("fromDiskCache")
                .or_insert_with(|| Json::Bool(false));
            resp.entry("fromServiceWorker")
                .or_insert_with(|| Json::Bool(false));
            resp.entry("timing").or_insert_with(|| {
                json!({
                    "requestTime": req_ts,
                    "proxyStart": -1,
                    "proxyEnd": -1,
                    "dnsStart": -1,
                    "dnsEnd": -1,
                    "connectStart": -1,
                    "connectEnd": -1,
                    "sslStart": -1,
                    "sslEnd": -1,
                    "workerStart": -1,
                    "workerReady": -1,
                    "sendStart": 0.0,
                    "sendEnd": 0.0,
                    "pushStart": 0,
                    "pushEnd": 0,
                    "receiveHeadersEnd": elapsed_ms,
                })
            });
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn polish_console_event(&self, val: &mut Json) {
        let page_url = lock(&self.page_info).url.clone();
        let Some(params) = val["params"].as_object_mut() else {
            return;
        };
        if let Some(kind) = params.get("type").and_then(Json::as_str)
            && kind == "warn"
        {
            params.insert("type".to_string(), Json::String("warning".to_string()));
        }
        if !params.contains_key("args") || !params["args"].is_array() {
            params.insert("args".to_string(), Json::Array(Vec::new()));
        }
        if params
            .get("executionContextId")
            .and_then(Json::as_u64)
            .unwrap_or(0)
            == 0
        {
            params.insert("executionContextId".to_string(), json!(1));
        }
        if !params.contains_key("stackTrace") || params["stackTrace"].is_null() {
            let frames = if page_url.is_empty() {
                Vec::new()
            } else {
                vec![json!({
                    "functionName": "",
                    "scriptId": "0",
                    "url": page_url,
                    "lineNumber": 0,
                    "columnNumber": 0,
                })]
            };
            params.insert("stackTrace".to_string(), json!({ "callFrames": frames }));
        }
    }
}

pub(crate) fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

mod pdf_ua {
    use super::*;

    struct ParsedPdf {
        objects: Vec<Vec<u8>>,
        page_count: usize,
        page_boxes: Vec<[f32; 4]>,
    }

    struct TagElement {
        tag: &'static str,
        title: Option<String>,
        alt: Option<String>,
        actual_text: Option<String>,
        page_idx: usize,
        y_pt: f32,
        heading_level: Option<u8>,
        mcid: Option<usize>,
        children: Vec<TagElement>,
    }

    struct OutlineEntry {
        title: String,
        page_obj: usize,
        y_pt: f32,
        children: Vec<OutlineEntry>,
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_base_pdf(bytes: &[u8]) -> Result<ParsedPdf, String> {
        if !bytes.starts_with(b"%PDF-1.4\n") {
            return Err("missing %PDF-1.4 header".to_string());
        }
        let startxref_tag = b"startxref\n";
        let startxref_pos = bytes
            .windows(startxref_tag.len())
            .rposition(|w| w == startxref_tag)
            .ok_or_else(|| "missing startxref".to_string())?;
        let after = &bytes[startxref_pos + startxref_tag.len()..];
        let nl = after
            .iter()
            .position(|&b| b == b'\n')
            .ok_or_else(|| "malformed startxref".to_string())?;
        let xref_offset: usize = std::str::from_utf8(&after[..nl])
            .map_err(|_| "non-utf8 startxref".to_string())?
            .trim()
            .parse()
            .map_err(|_| "invalid startxref".to_string())?;
        let xref_slice = bytes
            .get(xref_offset..)
            .ok_or_else(|| "startxref out of bounds".to_string())?;
        let trailer_pos = xref_slice
            .windows(b"trailer\n".len())
            .position(|w| w == b"trailer\n")
            .ok_or_else(|| "missing trailer".to_string())?;
        let xref_text = std::str::from_utf8(&xref_slice[..trailer_pos])
            .map_err(|_| "non-utf8 xref".to_string())?;
        let mut lines = xref_text.lines();
        if lines.next() != Some("xref") {
            return Err("missing xref header".to_string());
        }
        let range = lines.next().ok_or("missing xref range")?;
        let mut parts = range.split_whitespace();
        let first: usize = parts
            .next()
            .ok_or("missing xref start")?
            .parse()
            .map_err(|_| "invalid xref start")?;
        let count: usize = parts
            .next()
            .ok_or("missing xref count")?
            .parse()
            .map_err(|_| "invalid xref count")?;
        if first != 0 || count < 4 {
            return Err("unexpected xref range".to_string());
        }
        let mut offsets = Vec::with_capacity(count);
        for line in lines.take(count) {
            if line.len() < 18 {
                return Err("truncated xref entry".to_string());
            }
            offsets.push(
                line[..10]
                    .parse::<usize>()
                    .map_err(|_| "bad xref offset".to_string())?,
            );
        }
        if offsets.len() != count {
            return Err("xref count mismatch".to_string());
        }
        let mut objects = Vec::with_capacity(count);
        objects.push(Vec::new());
        for (id, &start) in offsets.iter().enumerate().skip(1) {
            let prefix = format!("{id} 0 obj\n");
            let tail = bytes
                .get(start..)
                .filter(|t| t.starts_with(prefix.as_bytes()))
                .ok_or_else(|| format!("object {id} header mismatch"))?;
            let after_hdr = &tail[prefix.len()..];
            let end = after_hdr
                .windows(b"\nendobj\n".len())
                .position(|w| w == b"\nendobj\n")
                .ok_or_else(|| format!("object {id} missing endobj"))?;
            objects.push(after_hdr[..end].to_vec());
        }
        let pages_text = std::str::from_utf8(&objects[2]).map_err(|_| "non-utf8 pages")?;
        let count_at = pages_text.find("/Count ").ok_or("missing /Count")?;
        let page_count: usize = pages_text[count_at + "/Count ".len()..]
            .split_whitespace()
            .next()
            .ok_or("empty /Count")?
            .parse()
            .map_err(|_| "invalid /Count")?;
        if 3 + page_count * 3 > objects.len() - 1 {
            return Err("missing page objects".to_string());
        }
        let mut page_boxes = Vec::with_capacity(page_count);
        for i in 0..page_count {
            let page_str = std::str::from_utf8(&objects[6 + i * 3]).map_err(|_| "non-utf8 page")?;
            let mb_at =
                page_str.find("/MediaBox [").ok_or("missing /MediaBox")? + "/MediaBox [".len();
            let mb_end = page_str[mb_at..].find(']').ok_or("unclosed /MediaBox")?;
            let nums: Vec<f32> = page_str[mb_at..mb_at + mb_end]
                .split_whitespace()
                .map(|s| s.parse::<f32>().map_err(|_| "bad MediaBox".to_string()))
                .collect::<Result<_, _>>()?;
            if nums.len() != 4 {
                return Err("bad MediaBox length".to_string());
            }
            page_boxes.push([nums[0], nums[1], nums[2], nums[3]]);
        }
        Ok(ParsedPdf {
            objects,
            page_count,
            page_boxes,
        })
    }

    fn write_pdf_string(out: &mut Vec<u8>, text: &str) {
        if text.is_ascii() {
            out.push(b'(');
            for byte in text.bytes() {
                match byte {
                    b'\\' | b'(' | b')' => {
                        out.push(b'\\');
                        out.push(byte);
                    }
                    b'\r' => out.extend_from_slice(b"\\r"),
                    b'\n' => out.extend_from_slice(b"\\n"),
                    b'\t' => out.extend_from_slice(b"\\t"),
                    0x20..=0x7e => out.push(byte),
                    _ => out.push(b' '),
                }
            }
            out.push(b')');
        } else {
            out.extend_from_slice(b"<FEFF");
            for unit in text.encode_utf16() {
                let _ = write!(out, "{unit:04X}");
            }
            out.push(b'>');
        }
    }

    fn map_position(
        bounds: Option<[f32; 4]>,
        page_boxes: &[[f32; 4]],
        scale: f32,
        margins: [f32; 4],
    ) -> (usize, f32) {
        let page_count = page_boxes.len().max(1);
        let Some([_, y_css, _, _]) = bounds else {
            return (0, page_boxes.first().map_or(792.0, |b| b[3]));
        };
        let mut rem_css = if y_css.is_finite() && y_css > 0.0 {
            y_css
        } else {
            0.0
        };
        for (idx, box_pt) in page_boxes.iter().enumerate() {
            let paper_h = box_pt[3].max(1.0);
            let printable_h = (paper_h - margins[0] - margins[2]).max(1.0);
            let page_css_h = (printable_h * (96.0 / 72.0) / scale).max(1.0);
            if rem_css < page_css_h || idx + 1 == page_count {
                let y_pt = (rem_css * scale * (72.0 / 96.0)).clamp(0.0, printable_h);
                return (idx, (paper_h - margins[0] - y_pt).clamp(0.0, paper_h));
            }
            rem_css -= page_css_h;
        }
        (page_count - 1, page_boxes[page_count - 1][3])
    }

    fn children_of(nodes: &[A11yNode], idx: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut cur = nodes.get(idx).and_then(|n| n.first_child);
        let mut guard = 0usize;
        while let Some(ci) = cur {
            if ci >= nodes.len() || guard > nodes.len() {
                break;
            }
            out.push(ci);
            cur = nodes[ci].next_sibling;
            guard += 1;
        }
        out
    }

    fn pdf_tag(role: &str, heading_level: Option<u8>) -> Option<&'static str> {
        match role {
            "heading" => Some(match heading_level.unwrap_or(1).clamp(1, 6) {
                1 => "H1",
                2 => "H2",
                3 => "H3",
                4 => "H4",
                5 => "H5",
                _ => "H6",
            }),
            "img" | "image" | "figure" | "graphics-document" | "svg" => Some("Figure"),
            "list" => Some("L"),
            "listitem" => Some("LI"),
            "link" => Some("Link"),
            "table" => Some("Table"),
            "row" => Some("TR"),
            "columnheader" | "rowheader" => Some("TH"),
            "cell" | "gridcell" => Some("TD"),
            "main" | "navigation" | "banner" | "contentinfo" | "complementary" | "region" => {
                Some("Sect")
            }
            "article" => Some("Art"),
            "blockquote" => Some("BlockQuote"),
            "code" => Some("Code"),
            "caption" => Some("Caption"),
            "paragraph" | "text" | "statictext" | "label" => Some("P"),
            "form" | "button" | "checkbox" | "textbox" | "combobox" | "radio" | "slider"
            | "switch" => Some("Form"),
            _ => None,
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn build_tags(
        nodes: &[A11yNode],
        idx: usize,
        page_boxes: &[[f32; 4]],
        scale: f32,
        margins: [f32; 4],
        page_mcids: &mut [usize],
        depth: usize,
    ) -> Vec<TagElement> {
        if idx >= nodes.len() || depth > 64 {
            return Vec::new();
        }
        let node = &nodes[idx];
        let mut children = Vec::new();
        for ci in children_of(nodes, idx) {
            children.extend(build_tags(
                nodes,
                ci,
                page_boxes,
                scale,
                margins,
                page_mcids,
                depth + 1,
            ));
        }
        if node.role == "document" {
            return children;
        }
        let name = node.name.trim();
        let val = node
            .value
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let (page_idx, y_pt) = map_position(node.bounds, page_boxes, scale, margins);
        if let Some(tag) = pdf_tag(&node.role, node.heading_level) {
            let is_heading = node.role == "heading";
            let is_figure = tag == "Figure";
            let text = if !name.is_empty() {
                Some(name.to_string())
            } else {
                val.map(str::to_string)
            };
            if !is_figure && !is_heading && text.is_none() && children.is_empty() {
                return Vec::new();
            }
            let mcid = if children.is_empty() {
                let id = page_mcids[page_idx];
                page_mcids[page_idx] += 1;
                Some(id)
            } else {
                None
            };
            return vec![TagElement {
                tag,
                title: is_heading.then(|| text.clone()).flatten(),
                alt: is_figure.then(|| name.to_string()),
                actual_text: (!is_figure).then_some(text).flatten(),
                page_idx,
                y_pt,
                heading_level: is_heading.then(|| node.heading_level.unwrap_or(1).clamp(1, 6)),
                mcid,
                children,
            }];
        }
        if !children.is_empty() {
            return children;
        }
        if !name.is_empty() {
            let mcid = page_mcids[page_idx];
            page_mcids[page_idx] += 1;
            return vec![TagElement {
                tag: "P",
                title: None,
                alt: None,
                actual_text: Some(name.to_string()),
                page_idx,
                y_pt,
                heading_level: None,
                mcid: Some(mcid),
                children: Vec::new(),
            }];
        }
        Vec::new()
    }

    fn collect_element_text(elem: &TagElement, out: &mut String) {
        if let Some(t) = elem.title.as_deref().or(elem.actual_text.as_deref()) {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(trimmed);
            }
        }
        for child in &elem.children {
            collect_element_text(child, out);
        }
    }

    fn collect_headings(elements: &[TagElement], out: &mut Vec<(u8, String, usize, f32)>) {
        for elem in elements {
            if let Some(level) = elem.heading_level {
                let direct = elem
                    .title
                    .as_deref()
                    .or(elem.actual_text.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let title = direct.or_else(|| {
                    let mut nested = String::new();
                    for child in &elem.children {
                        collect_element_text(child, &mut nested);
                    }
                    let trimmed = nested.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_string())
                });
                if let Some(title) = title {
                    out.push((level, title, 6 + elem.page_idx * 3, elem.y_pt));
                }
            }
            collect_headings(&elem.children, out);
        }
    }

    fn build_outline(headings: &[(u8, String, usize, f32)]) -> Vec<OutlineEntry> {
        let mut roots: Vec<OutlineEntry> = Vec::new();
        let mut stack: Vec<(u8, usize)> = Vec::new();
        for (level, title, page_obj, y_pt) in headings {
            let entry = OutlineEntry {
                title: title.clone(),
                page_obj: *page_obj,
                y_pt: *y_pt,
                children: Vec::new(),
            };
            while let Some(&(top, _)) = stack.last() {
                if top < *level {
                    break;
                }
                stack.pop();
            }
            if stack.is_empty() {
                let idx = roots.len();
                roots.push(entry);
                stack.push((*level, idx));
            } else {
                let mut cur = &mut roots[stack[0].1];
                for &(_, idx) in &stack[1..] {
                    cur = &mut cur.children[idx];
                }
                let idx = cur.children.len();
                cur.children.push(entry);
                stack.push((*level, idx));
            }
        }
        roots
    }

    fn count_outlines(entries: &[OutlineEntry]) -> usize {
        entries
            .iter()
            .map(|e| 1 + count_outlines(&e.children))
            .sum()
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn emit_struct_elem(
        elem: &TagElement,
        parent_obj: usize,
        objects: &mut Vec<Vec<u8>>,
        parent_tree: &mut [Vec<usize>],
        page_marked: &mut [Vec<(&'static str, usize)>],
    ) -> usize {
        let my_id = objects.len();
        objects.push(Vec::new());
        let mut child_ids = Vec::with_capacity(elem.children.len());
        for child in &elem.children {
            child_ids.push(emit_struct_elem(
                child,
                my_id,
                objects,
                parent_tree,
                page_marked,
            ));
        }
        let page_obj = 6 + elem.page_idx * 3;
        let mut body = Vec::with_capacity(128);
        let _ = write!(
            body,
            "<< /Type /StructElem /S /{} /P {parent_obj} 0 R",
            elem.tag
        );
        if let Some(t) = elem.title.as_deref() {
            body.extend_from_slice(b" /T ");
            write_pdf_string(&mut body, t);
        }
        if let Some(a) = elem.alt.as_deref() {
            body.extend_from_slice(b" /Alt ");
            write_pdf_string(&mut body, a);
        }
        if let Some(actual) = elem.actual_text.as_deref() {
            body.extend_from_slice(b" /ActualText ");
            write_pdf_string(&mut body, actual);
        }
        if let Some(mcid) = elem.mcid {
            let _ = write!(body, " /Pg {page_obj} 0 R /K {mcid}");
            if elem.page_idx < parent_tree.len() {
                parent_tree[elem.page_idx].push(my_id);
                page_marked[elem.page_idx].push((elem.tag, mcid));
            }
        } else if !child_ids.is_empty() {
            body.extend_from_slice(b" /K [");
            for cid in child_ids {
                let _ = write!(body, " {cid} 0 R");
            }
            body.extend_from_slice(b" ]");
        }
        body.extend_from_slice(b" >>");
        objects[my_id] = body;
        my_id
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn emit_outline_level(
        entries: &[OutlineEntry],
        parent_id: usize,
        objects: &mut Vec<Vec<u8>>,
    ) -> Option<(usize, usize)> {
        if entries.is_empty() {
            return None;
        }
        let mut ids = Vec::with_capacity(entries.len());
        for _ in entries {
            ids.push(objects.len());
            objects.push(Vec::new());
        }
        for (idx, entry) in entries.iter().enumerate() {
            let my_id = ids[idx];
            let span = emit_outline_level(&entry.children, my_id, objects);
            let child_count = count_outlines(&entry.children);
            let mut body = Vec::with_capacity(128);
            body.extend_from_slice(b"<< /Title ");
            write_pdf_string(&mut body, &entry.title);
            let _ = write!(body, " /Parent {parent_id} 0 R");
            if idx > 0 {
                let _ = write!(body, " /Prev {} 0 R", ids[idx - 1]);
            }
            if idx + 1 < ids.len() {
                let _ = write!(body, " /Next {} 0 R", ids[idx + 1]);
            }
            if let Some((first_c, last_c)) = span {
                let _ = write!(
                    body,
                    " /First {first_c} 0 R /Last {last_c} 0 R /Count {child_count}"
                );
            }
            let y_pt = if entry.y_pt.is_finite() {
                entry.y_pt
            } else {
                0.0
            };
            let _ = write!(
                body,
                " /Dest [ {} 0 R /XYZ 0 {:.2} null ] >>",
                entry.page_obj, y_pt
            );
            objects[my_id] = body;
        }
        Some((ids[0], *ids.last().unwrap()))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn rewrite_pages(
        parsed: &mut ParsedPdf,
        page_marked: &[Vec<(&'static str, usize)>],
    ) -> Result<(), String> {
        for (page_idx, marked) in page_marked.iter().enumerate() {
            let content_id = 5 + page_idx * 3;
            let page_id = 6 + page_idx * 3;
            let raw = &parsed.objects[content_id];
            let stream_at = raw
                .windows(b"stream\n".len())
                .position(|w| w == b"stream\n")
                .ok_or("missing content stream")?;
            let dict = std::str::from_utf8(&raw[..stream_at]).map_err(|_| "non-utf8 dict")?;
            let len_at = dict.find("/Length ").ok_or("missing /Length")?;
            let len: usize = dict[len_at + "/Length ".len()..]
                .split_whitespace()
                .next()
                .ok_or("empty /Length")?
                .parse()
                .map_err(|_| "bad /Length")?;
            let start = stream_at + b"stream\n".len();
            let comp = raw.get(start..start + len).ok_or("truncated stream")?;
            let orig = zlib_decompress(comp, 256 * 1024).map_err(|e| e.to_string())?;
            let orig_str = String::from_utf8(orig).map_err(|_| "non-utf8 content")?;
            let mut updated = String::with_capacity(orig_str.len() + marked.len() * 32 + 48);
            updated.push_str("/Artifact << /Type /Pagination >> BDC\n");
            updated.push_str(&orig_str);
            if !orig_str.ends_with('\n') {
                updated.push('\n');
            }
            updated.push_str("EMC\n");
            for &(tag, mcid) in marked {
                let _ = std::fmt::Write::write_fmt(
                    &mut updated,
                    format_args!("/{tag} << /MCID {mcid} >> BDC\nEMC\n"),
                );
            }
            let recomp = zlib_compress(updated.as_bytes());
            let mut new_obj = Vec::with_capacity(recomp.len() + 64);
            let _ = write!(
                new_obj,
                "<< /Filter /FlateDecode /Length {} >>\nstream\n",
                recomp.len()
            );
            new_obj.extend_from_slice(&recomp);
            new_obj.extend_from_slice(b"\nendstream");
            parsed.objects[content_id] = new_obj;

            let page_str =
                std::str::from_utf8(&parsed.objects[page_id]).map_err(|_| "non-utf8 page")?;
            let prefix = page_str
                .trim_end()
                .strip_suffix(">>")
                .ok_or("malformed page dict")?;
            parsed.objects[page_id] =
                format!("{prefix} /StructParents {page_idx} /Tabs /S >>").into_bytes();
        }
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn tag_pdf_bytes(
        pdf: &[u8],
        accessibility: Option<&AccessibilitySnapshot>,
        tagged: bool,
        outline: bool,
        scale: f32,
        margins: [f32; 4],
    ) -> Result<Vec<u8>, String> {
        if !tagged && !outline {
            return Ok(pdf.to_vec());
        }
        let mut parsed = parse_base_pdf(pdf)?;
        let page_count = parsed.page_count;
        let mut page_mcids = vec![0usize; page_count];
        let elements = match accessibility {
            Some(snap) if !snap.nodes.is_empty() => build_tags(
                &snap.nodes,
                0,
                &parsed.page_boxes,
                scale,
                margins,
                &mut page_mcids,
                0,
            ),
            _ => Vec::new(),
        };
        let doc_title = accessibility
            .map(|s| s.title.trim())
            .filter(|t| !t.is_empty())
            .unwrap_or("Document");

        let mut struct_root_id = None;
        if tagged {
            let root_id = parsed.objects.len();
            parsed.objects.push(Vec::new());
            let pt_id = parsed.objects.len();
            parsed.objects.push(Vec::new());
            let doc_id = parsed.objects.len();
            parsed.objects.push(Vec::new());

            let mut parent_tree: Vec<Vec<usize>> = vec![Vec::new(); page_count];
            let mut page_marked: Vec<Vec<(&'static str, usize)>> = vec![Vec::new(); page_count];
            let mut child_ids = Vec::with_capacity(elements.len());
            for elem in &elements {
                child_ids.push(emit_struct_elem(
                    elem,
                    doc_id,
                    &mut parsed.objects,
                    &mut parent_tree,
                    &mut page_marked,
                ));
            }
            let mut doc_body = Vec::with_capacity(128);
            let _ = write!(
                doc_body,
                "<< /Type /StructElem /S /Document /P {root_id} 0 R /T "
            );
            write_pdf_string(&mut doc_body, doc_title);
            doc_body.extend_from_slice(b" /Lang (en-US) /K [");
            for cid in &child_ids {
                let _ = write!(doc_body, " {cid} 0 R");
            }
            doc_body.extend_from_slice(b" ] >>");
            parsed.objects[doc_id] = doc_body;

            let mut pt_body = Vec::with_capacity(64);
            pt_body.extend_from_slice(b"<< /Nums [");
            for (pi, refs) in parent_tree.iter().enumerate() {
                let _ = write!(pt_body, " {pi} [");
                for &oid in refs {
                    let _ = write!(pt_body, " {oid} 0 R");
                }
                pt_body.extend_from_slice(b" ]");
            }
            pt_body.extend_from_slice(b" ] >>");
            parsed.objects[pt_id] = pt_body;

            parsed.objects[root_id] = format!(
                "<< /Type /StructTreeRoot /K [ {doc_id} 0 R ] /ParentTree {pt_id} 0 R /ParentTreeNextKey {page_count} /RoleMap << /H1 /H1 /H2 /H2 /H3 /H3 /H4 /H4 /H5 /H5 /H6 /H6 /P /P /Figure /Figure /L /L /LI /LI /Link /Link /Table /Table /TR /TR /TH /TH /TD /TD /Sect /Sect /Art /Art /BlockQuote /BlockQuote /Code /Code /Caption /Caption /Form /Form >> >>"
            )
            .into_bytes();
            rewrite_pages(&mut parsed, &page_marked)?;
            struct_root_id = Some(root_id);
        }

        let mut outlines_id = None;
        if outline {
            let mut headings = Vec::new();
            collect_headings(&elements, &mut headings);
            if !headings.is_empty() {
                let tree = build_outline(&headings);
                let total = count_outlines(&tree);
                let root_id = parsed.objects.len();
                parsed.objects.push(Vec::new());
                if let Some((first_id, last_id)) =
                    emit_outline_level(&tree, root_id, &mut parsed.objects)
                {
                    parsed.objects[root_id] = format!(
                        "<< /Type /Outlines /First {first_id} 0 R /Last {last_id} 0 R /Count {total} >>"
                    )
                    .into_bytes();
                    outlines_id = Some(root_id);
                }
            }
        }

        let mut catalog = Vec::with_capacity(160);
        catalog.extend_from_slice(
            b"<< /Type /Catalog /Pages 2 0 R /Lang (en-US) /ViewerPreferences << /DisplayDocTitle true >>",
        );
        if let Some(rid) = struct_root_id {
            let _ = write!(
                catalog,
                " /MarkInfo << /Marked true >> /StructTreeRoot {rid} 0 R"
            );
        }
        if let Some(oid) = outlines_id {
            let _ = write!(catalog, " /Outlines {oid} 0 R /PageMode /UseOutlines");
        }
        catalog.extend_from_slice(b" >>");
        parsed.objects[1] = catalog;

        let total_objects = parsed.objects.len() - 1;
        let mut out = Vec::with_capacity(4096 + total_objects * 128);
        let mut offsets = vec![0usize; parsed.objects.len()];
        out.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");
        for (id, body) in parsed.objects.iter().enumerate().skip(1) {
            offsets[id] = out.len();
            let _ = writeln!(out, "{id} 0 obj");
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref_offset = out.len();
        let _ = write!(out, "xref\n0 {}\n0000000000 65535 f \n", total_objects + 1);
        for &off in &offsets[1..] {
            let _ = writeln!(out, "{off:010} 00000 n ");
        }
        let _ = write!(
            out,
            "trailer\n<< /Size {} /Root 1 0 R /Info 3 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            total_objects + 1
        );
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{EngineWorker, EngineWorkerEvent};
    use crate::layout::Size;
    use crate::navigation::{Browser, ResourceBundle};

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn server_address() -> SocketAddr {
        if let Some(&addr) = SERVER.get() {
            return addr;
        }
        match serve_devtools(0) {
            Ok(addr) => addr,
            Err(_) => *SERVER.get().expect("devtools server should be initialized"),
        }
    }

    fn exchange(address: SocketAddr, request: &str) -> (TcpStream, String) {
        let mut stream = TcpStream::connect(address).expect("the server should accept");
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        stream
            .write_all(request.as_bytes())
            .expect("the request should send");
        let mut reader = BufReader::new(stream.try_clone().expect("the stream should clone"));
        let mut head = String::new();
        loop {
            let mut line = String::new();
            reader
                .read_line(&mut line)
                .expect("the response should read");
            head.push_str(&line);
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }
        if let Some(length) = head
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: "))
        {
            let mut body = vec![0; length.parse().unwrap()];
            reader.read_exact(&mut body).unwrap();
            head.push_str(&String::from_utf8(body).unwrap());
        }
        (stream, head)
    }

    fn handshake(id: &str, origin: &str) -> String {
        upgrade(&format!("/devtools/page/{id}"), origin)
    }

    // a masked text frame, as a client must send
    fn send(socket: &mut TcpStream, text: &str) {
        let mask = [1, 2, 3, 4];
        let mut frame = vec![0x81];
        match text.len() {
            length @ 0..126 => frame.push(0x80 | length as u8),
            length @ 126..=0xffff => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(length as u16).to_be_bytes());
            }
            length => {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(length as u64).to_be_bytes());
            }
        }
        frame.extend_from_slice(&mask);
        frame.extend(
            text.bytes()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % 4]),
        );
        socket.write_all(&frame).unwrap();
    }

    fn next_message(socket: &mut TcpStream) -> Json {
        let mut head = [0; 2];
        socket.read_exact(&mut head).unwrap();
        let length = match head[1] & 0x7f {
            126 => {
                let mut bytes = [0; 2];
                socket.read_exact(&mut bytes).unwrap();
                u16::from_be_bytes(bytes) as usize
            }
            127 => {
                let mut bytes = [0; 8];
                socket.read_exact(&mut bytes).unwrap();
                u64::from_be_bytes(bytes) as usize
            }
            length => length as usize,
        };
        let mut body = vec![0; length];
        socket.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).expect("the server sends JSON")
    }

    fn recv_reply(socket: &mut TcpStream, id: u64, session: Option<&str>) -> Json {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let msg = next_message(socket);
            let session_matches = match session {
                Some(expected) => msg["sessionId"].as_str() == Some(expected),
                None => msg.get("sessionId").is_none(),
            };
            if msg["id"].as_u64() == Some(id) && session_matches {
                return msg;
            }
        }
        panic!("timed out waiting for reply id={id} session={session:?}");
    }

    fn spawn_live_page(html: &str) -> EngineWorker {
        let body = format!("<style>body {{ margin: 0 }}</style>{html}");
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 400.0,
                height: 300.0,
            },
            move || {
                let mut resources = ResourceBundle::default();
                resources
                    .insert("/index.html", "text/html; charset=utf-8", body.into_bytes())
                    .expect("page should be accepted");
                Ok(Browser::new(resources))
            },
            Arc::new(|| {}),
        )
        .expect("live worker should start");
        worker
            .navigate("https://app.ceri.invalid/")
            .expect("navigate should queue");
        loop {
            if matches!(worker.wait(), Ok(EngineWorkerEvent::Navigated { .. })) {
                break;
            }
        }
        worker.render().expect("initial render");
        loop {
            if matches!(worker.wait(), Ok(EngineWorkerEvent::Frame { .. })) {
                break;
            }
        }
        worker
    }

    fn upgrade(path: &str, origin: &str) -> String {
        format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{origin}\r\n"
        )
    }

    #[test]
    fn serves_targets_and_sessions_to_loopback_clients_only() {
        let _guard = lock(&TEST_LOCK);
        let address = server_address();
        assert!(devtools_serving());
        let (commands, inbound) = mpsc::sync_channel(4);
        let registration = register(commands).expect("a target should register");
        lock(&registration.page).url = "https://app.ceri.invalid/".to_string();
        let id = registration.id.clone();

        let (_, list) = exchange(
            address,
            "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:9\r\n\r\n",
        );
        assert!(list.starts_with("HTTP/1.1 200 OK"), "{list}");
        // live workers in other tests register while the server is up, so this looks for its own
        let body: Vec<Json> = serde_json::from_str(list.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let page = body
            .iter()
            .find(|page| page["id"] == id)
            .expect("the page is listed");
        assert_eq!(page["title"], "https://app.ceri.invalid/");
        assert_eq!(
            page["webSocketDebuggerUrl"],
            format!("ws://127.0.0.1:9/devtools/page/{id}")
        );

        let (_, rebound) = exchange(
            address,
            "GET /json HTTP/1.1\r\nHost: attacker.example:9\r\n\r\n",
        );
        assert!(rebound.starts_with("HTTP/1.1 403"), "{rebound}");
        let (_, web) = exchange(
            address,
            &handshake(&id, "Origin: https://attacker.example\r\n"),
        );
        assert!(web.starts_with("HTTP/1.1 403"), "{web}");
        let (_, missing) = exchange(address, &handshake("nope", ""));
        assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");

        let (mut socket, accepted) =
            exchange(address, &handshake(&id, "Origin: devtools://devtools\r\n"));
        // the accept value from rfc 6455's own example
        assert!(
            accepted.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n"),
            "{accepted}"
        );
        let Ok(EngineWorkerCommand::Inspector(Inbound::Attach { session, outgoing })) =
            inbound.recv()
        else {
            panic!("the session should attach first");
        };
        send(&mut socket, "hello");
        let Ok(EngineWorkerCommand::Inspector(Inbound::Message {
            session: from,
            text,
        })) = inbound.recv()
        else {
            panic!("the message should arrive");
        };
        assert_eq!((from, text.as_str()), (session, "hello"));
        outgoing.send("world".to_string()).unwrap();
        let mut answer = [0; 7];
        socket.read_exact(&mut answer).unwrap();
        assert_eq!(&answer, b"\x81\x05world");
        socket.write_all(&[0x88, 0x80, 0, 0, 0, 0]).unwrap();
        let Ok(EngineWorkerCommand::Inspector(Inbound::Detach { session: closed })) =
            inbound.recv()
        else {
            panic!("a close should detach the session");
        };
        assert_eq!(closed, session);

        // the browser endpoint attaches to the page and routes each session's messages by name
        let (_, version) = exchange(
            address,
            "GET /json/version HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        let body: Json = serde_json::from_str(version.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let browser = body["webSocketDebuggerUrl"].as_str().unwrap();
        assert!(browser.ends_with(browser_path()), "{browser}");
        let (mut socket, accepted) = exchange(address, &upgrade(browser_path(), ""));
        assert!(accepted.starts_with("HTTP/1.1 101"), "{accepted}");
        send(
            &mut socket,
            &json!({ "id": 1, "method": "Target.getTargets" }).to_string(),
        );
        let targets = next_message(&mut socket);
        let target = targets["result"]["targetInfos"]
            .as_array()
            .and_then(|infos| infos.iter().find(|info| info["targetId"] == id))
            .expect("the page is a target");
        assert_eq!(target["type"], "page");
        let attach = json!({ "id": 2, "method": "Target.attachToTarget", "params": { "targetId": id, "flatten": true } });
        send(&mut socket, &attach.to_string());
        let attached = next_message(&mut socket);
        assert_eq!(attached["method"], "Target.attachedToTarget");
        let name = attached["params"]["sessionId"].clone();
        assert_eq!(attached["params"]["targetInfo"]["attached"], true);
        assert_eq!(
            next_message(&mut socket),
            json!({ "id": 2, "result": { "sessionId": name } })
        );
        let Ok(EngineWorkerCommand::Inspector(Inbound::Attach { session, outgoing })) =
            inbound.recv()
        else {
            panic!("the browser session should attach the page");
        };
        let call = json!({ "id": 3, "sessionId": name, "method": "Runtime.enable" }).to_string();
        send(&mut socket, &call);
        let Ok(EngineWorkerCommand::Inspector(Inbound::Message {
            session: from,
            text,
        })) = inbound.recv()
        else {
            panic!("the session's message should reach the page");
        };
        assert_eq!((from, text), (session, call));
        outgoing
            .send(r#"{"id":3,"result":{}}"#.to_string())
            .unwrap();
        assert_eq!(
            next_message(&mut socket),
            json!({ "sessionId": name, "id": 3, "result": {} })
        );
        let stray = json!({ "id": 4, "sessionId": "nope", "method": "Runtime.enable" });
        send(&mut socket, &stray.to_string());
        assert_eq!(next_message(&mut socket)["error"]["code"], -32001);
        socket.write_all(&[0x88, 0x80, 0, 0, 0, 0]).unwrap();
        let Ok(EngineWorkerCommand::Inspector(Inbound::Detach { session: closed })) =
            inbound.recv()
        else {
            panic!("closing the browser connection should detach its sessions");
        };
        assert_eq!(closed, session);

        drop(registration);
        let (_, list) = exchange(address, "GET /json HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(!list.contains(&format!("/devtools/page/{id}\"")), "{list}");
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_cdp_accessibility_tree(
        socket: &mut TcpStream,
        call: &dyn Fn(&mut TcpStream, u64, &str, Json) -> Json,
    ) {
        assert!(call(socket, 1, "Accessibility.enable", json!({}))["result"].is_object());
        let full = call(socket, 2, "Accessibility.getFullAXTree", json!({}));
        let nodes = full["result"]["nodes"].as_array().expect("AX nodes array");
        assert!(!nodes.is_empty());
        assert_eq!(nodes[0]["role"]["value"], "RootWebArea");
        assert_eq!(nodes[0]["name"]["value"], "CDP Fidelity");
        assert!(nodes[0]["frameId"].is_string());

        let shallow = call(
            socket,
            3,
            "Accessibility.getFullAXTree",
            json!({ "depth": 0 }),
        );
        assert_eq!(shallow["result"]["nodes"].as_array().unwrap().len(), 1);

        let root_node = call(socket, 4, "Accessibility.getRootAXNode", json!({}));
        let root_id = root_node["result"]["node"]["nodeId"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(root_node["result"]["node"]["role"]["value"], "RootWebArea");

        let children = call(
            socket,
            5,
            "Accessibility.getChildAXNodes",
            json!({ "id": root_id }),
        );
        assert!(!children["result"]["nodes"].as_array().unwrap().is_empty());

        let button_query = call(
            socket,
            6,
            "Accessibility.queryAXTree",
            json!({ "role": "button", "accessibleName": "Launch" }),
        );
        let buttons = button_query["result"]["nodes"].as_array().unwrap();
        assert_eq!(buttons.len(), 1, "{button_query}");
        let button_ax_id = buttons[0]["nodeId"].as_str().unwrap().to_string();

        let partial = call(
            socket,
            7,
            "Accessibility.getPartialAXTree",
            json!({ "nodeId": button_ax_id, "fetchRelatives": true }),
        );
        assert!(
            partial["result"]["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["nodeId"] == button_ax_id)
        );

        let heading_query = call(
            socket,
            8,
            "Accessibility.queryAXTree",
            json!({ "role": "heading" }),
        );
        let headings = heading_query["result"]["nodes"].as_array().unwrap();
        assert_eq!(headings.len(), 1);
        assert!(
            headings[0]["properties"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["name"] == "level" && p["value"]["value"] == 1)
        );

        let bad_frame = call(
            socket,
            9,
            "Accessibility.getFullAXTree",
            json!({ "frameId": "missing-frame" }),
        );
        assert_eq!(bad_frame["error"]["code"], -32000);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_cdp_dom_and_runtime_await(
        socket: &mut TcpStream,
        call: &dyn Fn(&mut TcpStream, u64, &str, Json) -> Json,
    ) -> (f64, f64) {
        let doc = call(socket, 10, "DOM.getDocument", json!({ "depth": 1 }));
        let doc_id = doc["result"]["root"]["nodeId"].as_u64().unwrap();
        let found = call(
            socket,
            11,
            "DOM.querySelector",
            json!({ "nodeId": doc_id, "selector": "#go" }),
        );
        let go_node_id = found["result"]["nodeId"].as_u64().unwrap();
        assert!(go_node_id > 0);
        let box_model = call(
            socket,
            12,
            "DOM.getBoxModel",
            json!({ "nodeId": go_node_id }),
        );
        let model = &box_model["result"]["model"];
        assert!(model["width"].as_i64().unwrap() >= 120, "{box_model}");
        assert!(model["height"].as_i64().unwrap() >= 36, "{box_model}");
        let border = model["border"].as_array().unwrap();
        let click_x = (border[0].as_f64().unwrap() + border[2].as_f64().unwrap()) * 0.5;
        let click_y = (border[1].as_f64().unwrap() + border[5].as_f64().unwrap()) * 0.5;

        let immediate = call(
            socket,
            13,
            "Runtime.evaluate",
            json!({ "expression": "Promise.resolve(21 * 2)", "awaitPromise": true }),
        );
        assert_eq!(immediate["result"]["result"]["value"], 42.0);

        let delayed = call(
            socket,
            14,
            "Runtime.evaluate",
            json!({
                "expression": "new Promise(r => setTimeout(() => r({ ok: true, n: 9 }), 20))",
                "awaitPromise": true,
                "returnByValue": true,
            }),
        );
        assert_eq!(
            delayed["result"]["result"]["value"],
            json!({ "ok": true, "n": 9 })
        );

        let rejected = call(
            socket,
            15,
            "Runtime.evaluate",
            json!({ "expression": "Promise.reject(new Error('fail-async'))", "awaitPromise": true }),
        );
        assert!(rejected["result"]["exceptionDetails"].is_object());
        (click_x, click_y)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_cdp_input_fidelity(
        socket: &mut TcpStream,
        call: &dyn Fn(&mut TcpStream, u64, &str, Json) -> Json,
        click_x: f64,
        click_y: f64,
    ) {
        // click count 0 on release suppresses synthetic click while buttons and modifiers propagate
        call(
            socket,
            16,
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": click_x, "y": click_y, "buttons": 1, "modifiers": 1 }),
        );
        call(
            socket,
            17,
            "Input.dispatchMouseEvent",
            json!({ "type": "mousePressed", "x": click_x, "y": click_y, "button": "left", "clickCount": 2, "modifiers": 8 }),
        );
        call(
            socket,
            18,
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseReleased", "x": click_x, "y": click_y, "button": "left", "clickCount": 2, "modifiers": 8 }),
        );
        call(
            socket,
            19,
            "Input.dispatchMouseEvent",
            json!({ "type": "mousePressed", "x": click_x, "y": click_y, "button": "left", "clickCount": 1 }),
        );
        call(
            socket,
            20,
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseReleased", "x": click_x, "y": click_y, "button": "left", "clickCount": 0 }),
        );

        // virtual key fallback resolves enter and ctrl+a must not insert stray text
        call(
            socket,
            21,
            "Runtime.evaluate",
            json!({ "expression": "document.getElementById('field').focus()" }),
        );
        call(
            socket,
            22,
            "Input.dispatchKeyEvent",
            json!({ "type": "keyDown", "windowsVirtualKeyCode": 13 }),
        );
        call(
            socket,
            23,
            "Input.dispatchKeyEvent",
            json!({ "type": "keyDown", "key": "a", "code": "KeyA", "text": "a", "modifiers": 2 }),
        );

        let inspect = call(
            socket,
            24,
            "Runtime.evaluate",
            json!({
                "expression": "({ log: document.getElementById('log').textContent, val: document.getElementById('field').value })",
                "returnByValue": true,
            }),
        );
        let value = &inspect["result"]["result"]["value"];
        let log_text = value["log"].as_str().unwrap();
        assert!(log_text.contains("move:1:1;"), "{log_text}");
        assert!(log_text.contains("click:2:1;dbl:2;"), "{log_text}");
        assert!(
            !log_text.contains("click:1:"),
            "clickCount:0 must suppress click: {log_text}"
        );
        assert!(log_text.contains("key:Enter:Enter:0;"), "{log_text}");
        assert!(log_text.contains("key:a:KeyA:1;"), "{log_text}");
        assert_eq!(value["val"], "abc", "ctrl+a must not insert 'a'");
    }

    #[test]
    fn accessibility_dom_runtime_await_and_input_fidelity_over_cdp() {
        let _guard = lock(&TEST_LOCK);
        let address = server_address();
        let worker = spawn_live_page(
            r#"<title>CDP Fidelity</title>
            <h1 id="title">Dashboard</h1>
            <button id="go" style="display:block;width:120px;height:36px;padding:4px;border:2px solid #000;margin:6px">Launch</button>
            <input id="chk" type="checkbox" checked aria-label="Remember">
            <input id="field" type="text" value="abc" aria-label="Query">
            <p id="log"></p>
            <script>
                const log = document.getElementById("log");
                const go = document.getElementById("go");
                go.addEventListener("click", (e) => {
                    log.textContent += `click:${e.detail}:${e.shiftKey?1:0};`;
                });
                go.addEventListener("dblclick", (e) => {
                    log.textContent += `dbl:${e.detail};`;
                });
                go.addEventListener("mousemove", (e) => {
                    log.textContent += `move:${e.buttons}:${e.altKey?1:0};`;
                });
                const field = document.getElementById("field");
                field.addEventListener("keydown", (e) => {
                    log.textContent += `key:${e.key}:${e.code}:${e.ctrlKey?1:0};`;
                });
            </script>"#,
        );

        let (_, list) = exchange(
            address,
            "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        let body: Vec<Json> = serde_json::from_str(list.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let target_id = body
            .iter()
            .find(|entry| entry["title"] == "CDP Fidelity")
            .expect("live page should appear in /json/list")["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (mut socket, accepted) = exchange(address, &handshake(&target_id, ""));
        assert!(accepted.starts_with("HTTP/1.1 101"), "{accepted}");

        let call = |socket: &mut TcpStream, id: u64, method: &str, params: Json| -> Json {
            send(
                socket,
                &json!({ "id": id, "method": method, "params": params }).to_string(),
            );
            recv_reply(socket, id, None)
        };

        assert_cdp_accessibility_tree(&mut socket, &call);
        let (click_x, click_y) = assert_cdp_dom_and_runtime_await(&mut socket, &call);
        assert_cdp_input_fidelity(&mut socket, &call, click_x, click_y);

        let _ = socket.write_all(&[0x88, 0x80, 0, 0, 0, 0]);
        worker.shutdown();
    }

    #[test]
    fn multi_target_session_isolation_discovery_and_auto_attach() {
        let _guard = lock(&TEST_LOCK);
        let address = server_address();
        let (mut browser_sock, accepted) = exchange(address, &upgrade(browser_path(), ""));
        assert!(accepted.starts_with("HTTP/1.1 101"), "{accepted}");

        // enable live discovery and live auto-attach before spawning targets
        send(
            &mut browser_sock,
            &json!({ "id": 1, "method": "Target.setDiscoverTargets", "params": { "discover": true } })
                .to_string(),
        );
        assert!(recv_reply(&mut browser_sock, 1, None)["result"].is_object());
        send(
            &mut browser_sock,
            &json!({ "id": 2, "method": "Target.setAutoAttach", "params": { "autoAttach": true, "flatten": true } })
                .to_string(),
        );
        assert!(recv_reply(&mut browser_sock, 2, None)["result"].is_object());

        let worker_a = spawn_live_page("<title>Target Alpha</title><button>AlphaBtn</button>");
        let worker_b = spawn_live_page("<title>Target Beta</title><button>BetaBtn</button>");

        let (_, list) = exchange(
            address,
            "GET /json/list HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        let listed: Vec<Json> =
            serde_json::from_str(list.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let id_a = listed
            .iter()
            .find(|t| t["title"] == "Target Alpha")
            .expect("alpha target listed")["id"]
            .as_str()
            .unwrap()
            .to_string();
        let id_b = listed
            .iter()
            .find(|t| t["title"] == "Target Beta")
            .expect("beta target listed")["id"]
            .as_str()
            .unwrap()
            .to_string();

        // collect live creation and auto-attach events for both dynamically spawned targets
        let mut created_a = false;
        let mut created_b = false;
        let mut session_a: Option<String> = None;
        let mut session_b: Option<String> = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && !(created_a && created_b && session_a.is_some() && session_b.is_some())
        {
            let msg = next_message(&mut browser_sock);
            match msg["method"].as_str() {
                Some("Target.targetCreated") => {
                    let tid = msg["params"]["targetInfo"]["targetId"].as_str();
                    if tid == Some(id_a.as_str()) {
                        created_a = true;
                    } else if tid == Some(id_b.as_str()) {
                        created_b = true;
                    }
                }
                Some("Target.attachedToTarget") => {
                    let tid = msg["params"]["targetInfo"]["targetId"].as_str();
                    let sid = msg["params"]["sessionId"].as_str().map(str::to_string);
                    if tid == Some(id_a.as_str()) {
                        session_a = sid;
                    } else if tid == Some(id_b.as_str()) {
                        session_b = sid;
                    }
                }
                _ => {}
            }
        }
        assert!(
            created_a && created_b,
            "both targets should fire targetCreated"
        );
        let session_a = session_a.expect("alpha should auto-attach");
        let session_b = session_b.expect("beta should auto-attach");
        assert_ne!(session_a, session_b);

        // open a second isolated session on target_a
        send(
            &mut browser_sock,
            &json!({ "id": 3, "method": "Target.attachToTarget", "params": { "targetId": id_a, "flatten": true } })
                .to_string(),
        );
        let session_a2 = recv_reply(&mut browser_sock, 3, None)["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(session_a2, session_a);

        // cross-session evaluation and accessibility queries remain strictly isolated
        send(
            &mut browser_sock,
            &json!({ "id": 10, "sessionId": session_a, "method": "Runtime.evaluate", "params": { "expression": "document.title" } })
                .to_string(),
        );
        send(
            &mut browser_sock,
            &json!({ "id": 10, "sessionId": session_b, "method": "Runtime.evaluate", "params": { "expression": "document.title" } })
                .to_string(),
        );
        let mut got_a = None;
        let mut got_b = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && (got_a.is_none() || got_b.is_none()) {
            let msg = next_message(&mut browser_sock);
            if msg["id"].as_u64() == Some(10) {
                if msg["sessionId"] == session_a {
                    got_a = msg["result"]["result"]["value"]
                        .as_str()
                        .map(str::to_string);
                } else if msg["sessionId"] == session_b {
                    got_b = msg["result"]["result"]["value"]
                        .as_str()
                        .map(str::to_string);
                }
            }
        }
        assert_eq!(got_a.as_deref(), Some("Target Alpha"));
        assert_eq!(got_b.as_deref(), Some("Target Beta"));

        // detaching session_a must reject subsequent calls on session_a while leaving session_a2 and session_b alive
        send(
            &mut browser_sock,
            &json!({ "id": 11, "method": "Target.detachFromTarget", "params": { "sessionId": session_a } })
                .to_string(),
        );
        assert!(recv_reply(&mut browser_sock, 11, None)["result"].is_object());
        send(
            &mut browser_sock,
            &json!({ "id": 12, "sessionId": session_a, "method": "Runtime.evaluate", "params": { "expression": "1" } })
                .to_string(),
        );
        assert_eq!(
            recv_reply(&mut browser_sock, 12, Some(&session_a))["error"]["code"],
            -32001
        );

        send(
            &mut browser_sock,
            &json!({ "id": 13, "sessionId": session_a2, "method": "Accessibility.queryAXTree", "params": { "role": "button" } })
                .to_string(),
        );
        let ax_a2 = recv_reply(&mut browser_sock, 13, Some(&session_a2));
        assert_eq!(ax_a2["result"]["nodes"][0]["name"]["value"], "AlphaBtn");

        // shutting down target_a emits target destroyed while target_b stays responsive
        worker_a.shutdown();
        let mut destroyed_a = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !destroyed_a {
            let msg = next_message(&mut browser_sock);
            if msg["method"] == "Target.targetDestroyed"
                && msg["params"]["targetId"].as_str() == Some(id_a.as_str())
            {
                destroyed_a = true;
            }
        }
        assert!(destroyed_a, "closing target_a must emit targetDestroyed");

        send(
            &mut browser_sock,
            &json!({ "id": 14, "sessionId": session_b, "method": "Accessibility.queryAXTree", "params": { "role": "button" } })
                .to_string(),
        );
        let ax_b = recv_reply(&mut browser_sock, 14, Some(&session_b));
        assert_eq!(ax_b["result"]["nodes"][0]["name"]["value"], "BetaBtn");

        // disable discovery and auto-attach before closing so later tests observe clean state
        send(
            &mut browser_sock,
            &json!({ "id": 15, "method": "Target.setAutoAttach", "params": { "autoAttach": false } })
                .to_string(),
        );
        assert!(recv_reply(&mut browser_sock, 15, None)["result"].is_object());
        send(
            &mut browser_sock,
            &json!({ "id": 16, "method": "Target.setDiscoverTargets", "params": { "discover": false } })
                .to_string(),
        );
        assert!(recv_reply(&mut browser_sock, 16, None)["result"].is_object());

        let _ = browser_sock.write_all(&[0x88, 0x80, 0, 0, 0, 0]);
        worker_b.shutdown();
    }

    #[test]
    fn rejects_dns_rebinding_duplicate_headers_and_malformed_ws_frames() {
        let _guard = lock(&TEST_LOCK);
        let address = server_address();

        // loopback host checks reject suffix injection, zero ports, and trailing paths
        for ok in [
            "localhost",
            "LOCALHOST:9222",
            "127.0.0.1",
            "127.0.0.1:9222",
            "[::1]",
            "[::1]:9222",
        ] {
            assert!(loopback_host(ok), "expected loopback host {ok:?}");
        }
        for bad in [
            "",
            "evil.com",
            "localhost.evil.com",
            "localhost:0",
            "localhost:9222/evil",
            "localhost:9222@evil.com",
            "localhost:+9222",
            "localhost:99999",
            "127.0.0.1:9222:1",
            "[::1]evil.com",
            "[::1]:0",
            "[::1]:9222/evil",
            "[::ffff:127.0.0.1]",
            "localhost\r\nX-Inject: 1",
        ] {
            assert!(!loopback_host(bad), "expected rejection for host {bad:?}");
        }

        // duplicate host headers and spoofed host suffixes return 403
        for req in [
            "GET /json/version HTTP/1.1\r\nHost: localhost\r\nHost: evil.com\r\n\r\n",
            "GET /json/version HTTP/1.1\r\nHost: localhost:9222/evil\r\n\r\n",
            "GET /json/version HTTP/1.1\r\nHost: [::1]evil.com\r\n\r\n",
        ] {
            let (_, reply) = exchange(address, req);
            assert!(reply.starts_with("HTTP/1.1 403"), "{req:?} -> {reply}");
        }

        // duplicate origin smuggling on websocket upgrade returns 403
        let smuggled_origin = format!(
            "GET {} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nOrigin: devtools://devtools\r\nOrigin: https://evil.example\r\n\r\n",
            browser_path()
        );
        let (_, reply) = exchange(address, &smuggled_origin);
        assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");

        // non-get upgrade or missing connection upgrade returns 400
        let post_ws = format!(
            "POST {} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            browser_path()
        );
        assert!(exchange(address, &post_ws).1.starts_with("HTTP/1.1 400"));

        let no_conn = format!(
            "GET {} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            browser_path()
        );
        assert!(exchange(address, &no_conn).1.starts_with("HTTP/1.1 400"));

        // malformed rfc 6455 control frames and unexpected continuations close with 1002
        for bad_frame in [
            // rsv1 bit set on masked text frame
            vec![0xc1, 0x80, 1, 2, 3, 4],
            // fragmented ping control frame (fin = 0)
            vec![0x09, 0x80, 1, 2, 3, 4],
            // oversized ping control frame (payload length 126)
            vec![0x89, 0xfe, 0, 126, 1, 2, 3, 4],
            // unexpected continuation frame without an open fragmented message
            vec![0x80, 0x80, 1, 2, 3, 4],
        ] {
            let (mut sock, head) = exchange(address, &upgrade(browser_path(), ""));
            assert!(head.starts_with("HTTP/1.1 101"), "{head}");
            let _ = sock.write_all(&bad_frame);
            let mut close_head = [0u8; 4];
            sock.read_exact(&mut close_head).expect("close frame");
            assert_eq!(close_head[0], 0x88);
            assert_eq!(u16::from_be_bytes([close_head[2], close_head[3]]), 1002);
        }
    }

    #[test]
    fn cdp_request_animation_frame_flushes_promptly_after_dom_updates() {
        let _guard = lock(&TEST_LOCK);
        let address = server_address();
        let worker = spawn_live_page(
            r#"<title>CDP RAF Pacing</title>
            <div id="swatch" style="width:40px;height:40px;background:#cc0000"></div>
            <p id="status">init</p>"#,
        );

        let (_, list) = exchange(
            address,
            "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        let body: Vec<Json> = serde_json::from_str(list.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let target_id = body
            .iter()
            .find(|entry| entry["title"] == "CDP RAF Pacing")
            .expect("raf page should appear in /json/list")["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (mut socket, accepted) = exchange(address, &handshake(&target_id, ""));
        assert!(accepted.starts_with("HTTP/1.1 101"), "{accepted}");

        let call = |socket: &mut TcpStream, id: u64, method: &str, params: Json| -> Json {
            send(
                socket,
                &json!({ "id": id, "method": method, "params": params }).to_string(),
            );
            recv_reply(socket, id, None)
        };

        // mutate dom synchronously and chain two raf callbacks; awaited promise must settle promptly
        let started = Instant::now();
        let eval = call(
            &mut socket,
            1,
            "Runtime.evaluate",
            json!({
                "expression": r##"new Promise(resolve => {
                    const st = document.getElementById("status");
                    const sw = document.getElementById("swatch");
                    st.textContent = "sync";
                    requestAnimationFrame(t1 => {
                        st.textContent = "raf1";
                        requestAnimationFrame(t2 => {
                            st.textContent = "raf2";
                            sw.style.background = "#00cc44";
                            resolve({ text: st.textContent, advanced: t2 >= t1 });
                        });
                    });
                })"##,
                "awaitPromise": true,
                "returnByValue": true,
            }),
        );
        let elapsed = started.elapsed();
        assert_eq!(
            eval["result"]["result"]["value"],
            json!({ "text": "raf2", "advanced": true }),
            "raf chain failed: {eval}"
        );
        assert!(
            elapsed < Duration::from_millis(750),
            "chained raf under background/cdp took too long: {elapsed:?}"
        );

        let shot = call(
            &mut socket,
            2,
            "Page.captureScreenshot",
            json!({ "format": "png", "clip": { "x": 4, "y": 4, "width": 8, "height": 8, "scale": 1 } }),
        );
        let png_b64 = shot["result"]["data"].as_str().expect("png screenshot");
        let png = crate::image::decode_base64(png_b64).expect("base64 png");
        let (w, h, rgba) = crate::image::decode_rgba(&png).expect("decode png");
        assert_eq!((w, h), (8, 8));
        // top-left swatch pixel should reflect the green background applied inside raf2
        assert!(
            rgba[0] <= 10 && rgba[1] >= 190 && rgba[2] <= 80,
            "{:?}",
            &rgba[..4]
        );

        drop(socket);
        worker.shutdown();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_cdp_print_to_pdf(
        socket: &mut TcpStream,
        call: &dyn Fn(&mut TcpStream, u64, &str, Json) -> Json,
    ) {
        // verify Page.printToPDF with @page, @media print, and break-before: page
        let full_pdf_res = call(
            socket,
            1,
            "Page.printToPDF",
            json!({ "printBackground": true, "scale": 1.0 }),
        );
        let full_b64 = full_pdf_res["result"]["data"]
            .as_str()
            .expect("printToPDF data");
        let full_pdf = crate::image::decode_base64(full_b64).expect("base64 pdf");
        assert!(full_pdf.starts_with(b"%PDF-1.4\n"), "missing pdf header");
        assert!(full_pdf.ends_with(b"%%EOF\n"), "missing pdf trailer");
        let full_pdf_lossy = String::from_utf8_lossy(&full_pdf);
        assert!(
            full_pdf_lossy.contains("/Count 2"),
            "expected 2 paginated pages from break-before: page"
        );
        // @page { size: 4in 5in } -> 288 x 360 pt MediaBox
        assert!(
            full_pdf_lossy.contains("/MediaBox [0 0 288.0000 360.0000]"),
            "expected @page MediaBox 288x360 pt"
        );

        let range_pdf_res = call(
            socket,
            2,
            "Page.printToPDF",
            json!({ "printBackground": true, "pageRanges": "2" }),
        );
        let range_pdf = crate::image::decode_base64(
            range_pdf_res["result"]["data"].as_str().expect("range pdf"),
        )
        .expect("decode range pdf");
        assert!(
            String::from_utf8_lossy(&range_pdf).contains("/Count 1"),
            "pageRanges '2' should yield 1 page"
        );

        // invalid pageRanges and out-of-range scale return -32602
        let bad_range = call(
            socket,
            3,
            "Page.printToPDF",
            json!({ "pageRanges": "9-10" }),
        );
        assert_eq!(bad_range["error"]["code"], -32602);
        let bad_scale = call(socket, 4, "Page.printToPDF", json!({ "scale": 5.0 }));
        assert_eq!(bad_scale["error"]["code"], -32602);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_cdp_device_metrics_override(
        socket: &mut TcpStream,
        call: &dyn Fn(&mut TcpStream, u64, &str, Json) -> Json,
    ) {
        // verify Emulation.setDeviceMetricsOverride and clearDeviceMetricsOverride
        let set_emul = call(
            socket,
            5,
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": 320,
                "height": 480,
                "deviceScaleFactor": 2.0,
                "mobile": true,
            }),
        );
        assert!(set_emul["result"].is_object(), "{set_emul}");

        let emul_state = call(
            socket,
            6,
            "Runtime.evaluate",
            json!({
                "expression": "({ w: window.innerWidth, h: window.innerHeight, dpr: window.devicePixelRatio, mq: window.matchMedia('(max-width: 390px)').matches, sw: window.screen.width })",
                "returnByValue": true,
            }),
        );
        let ev = &emul_state["result"]["result"]["value"];
        assert_eq!(ev["w"], 320.0);
        assert_eq!(ev["h"], 480.0);
        assert_eq!(ev["dpr"], 2.0);
        assert_eq!(ev["mq"], true);
        assert_eq!(ev["sw"], 320.0);

        let metrics = call(socket, 7, "Page.getLayoutMetrics", json!({}));
        assert_eq!(metrics["result"]["cssLayoutViewport"]["clientWidth"], 320.0);
        assert_eq!(
            metrics["result"]["cssLayoutViewport"]["clientHeight"],
            480.0
        );
        assert_eq!(metrics["result"]["layoutViewport"]["clientWidth"], 640.0);
        assert_eq!(metrics["result"]["layoutViewport"]["clientHeight"], 960.0);

        let emul_shot = call(
            socket,
            8,
            "Page.captureScreenshot",
            json!({ "format": "png" }),
        );
        let emul_png =
            crate::image::decode_base64(emul_shot["result"]["data"].as_str().unwrap()).unwrap();
        let (shot_w, shot_h, _) = crate::image::decode_rgba(&emul_png).unwrap();
        assert_eq!((shot_w, shot_h), (640, 960));

        // keep Emulation.setEmulatedMedia routing to inspector.rs untouched
        let media_emul = call(
            socket,
            9,
            "Emulation.setEmulatedMedia",
            json!({ "features": [{ "name": "prefers-color-scheme", "value": "dark" }] }),
        );
        assert!(media_emul["result"].is_object(), "{media_emul}");

        let cleared = call(
            socket,
            10,
            "Emulation.clearDeviceMetricsOverride",
            json!({}),
        );
        assert!(cleared["result"].is_object(), "{cleared}");
        let restored = call(
            socket,
            11,
            "Runtime.evaluate",
            json!({
                "expression": "({ w: window.innerWidth, h: window.innerHeight, dpr: window.devicePixelRatio, mq: window.matchMedia('(max-width: 390px)').matches })",
                "returnByValue": true,
            }),
        );
        let rv = &restored["result"]["result"]["value"];
        assert_eq!(rv["w"], 400.0);
        assert_eq!(rv["h"], 300.0);
        assert_eq!(rv["dpr"], 1.0);
        assert_eq!(rv["mq"], false);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_cdp_touch_dispatch(
        socket: &mut TcpStream,
        call: &dyn Fn(&mut TcpStream, u64, &str, Json) -> Json,
    ) {
        // verify Input.dispatchTouchEvent for tap, multi-touch, cancel, and preventDefault
        assert!(
            call(
                socket,
                12,
                "Emulation.setTouchEmulationEnabled",
                json!({ "enabled": true }),
            )["result"]
                .is_object()
        );
        // tap on #pad (y = 24..104, x = 0..160)
        call(
            socket,
            13,
            "Input.dispatchTouchEvent",
            json!({
                "type": "touchStart",
                "touchPoints": [{ "x": 40, "y": 50, "id": 1, "radiusX": 4, "force": 0.5 }],
                "modifiers": 8,
            }),
        );
        call(
            socket,
            14,
            "Input.dispatchTouchEvent",
            json!({
                "type": "touchMove",
                "touchPoints": [{ "x": 42, "y": 52, "id": 1, "radiusX": 4, "force": 0.5 }],
            }),
        );
        call(
            socket,
            15,
            "Input.dispatchTouchEvent",
            json!({ "type": "touchEnd", "touchPoints": [] }),
        );
        // 2-finger start then lift 1 finger (passing remaining touch) then touchCancel
        call(
            socket,
            16,
            "Input.dispatchTouchEvent",
            json!({
                "type": "touchStart",
                "touchPoints": [
                    { "x": 30, "y": 50, "id": 10 },
                    { "x": 70, "y": 60, "id": 11 },
                ],
            }),
        );
        call(
            socket,
            17,
            "Input.dispatchTouchEvent",
            json!({
                "type": "touchEnd",
                "touchPoints": [{ "x": 30, "y": 50, "id": 10 }],
            }),
        );
        call(
            socket,
            18,
            "Input.dispatchTouchEvent",
            json!({ "type": "touchCancel", "touchPoints": [] }),
        );
        // tap on #cancel-pad (y = 104..144) calls preventDefault() -> suppresses synthetic click
        call(
            socket,
            19,
            "Input.dispatchTouchEvent",
            json!({
                "type": "touchStart",
                "touchPoints": [{ "x": 40, "y": 120, "id": 20 }],
            }),
        );
        call(
            socket,
            20,
            "Input.dispatchTouchEvent",
            json!({ "type": "touchEnd", "touchPoints": [] }),
        );
        // touchStart with empty touchPoints returns -32602
        let bad_touch = call(
            socket,
            21,
            "Input.dispatchTouchEvent",
            json!({ "type": "touchStart", "touchPoints": [] }),
        );
        assert_eq!(bad_touch["error"]["code"], -32602);

        let touch_log = call(
            socket,
            22,
            "Runtime.evaluate",
            json!({ "expression": "document.getElementById('log').textContent", "returnByValue": true }),
        );
        let text = touch_log["result"]["result"]["value"].as_str().unwrap();
        assert!(text.contains("ts:1:1:1:40,50:4:0.5:1;"), "{text}");
        assert!(text.contains("tm:1:42,52;"), "{text}");
        assert!(text.contains("te:0:1:1;"), "{text}");
        assert!(text.contains("click:pad;"), "{text}");
        assert!(text.contains("ts:2:2:2:30,50:"), "{text}");
        assert!(text.contains("te:1:1:1;"), "{text}");
        assert!(text.contains("tc:0:1:0;"), "{text}");
        assert!(text.contains("ts:prevent;"), "{text}");
        assert!(
            !text.contains("click:prevent;"),
            "preventDefault on touchstart must suppress synthetic click: {text}"
        );
    }

    #[test]
    fn print_to_pdf_touch_dispatch_and_device_metrics_override_over_cdp() {
        let _guard = lock(&TEST_LOCK);
        let address = server_address();
        let worker = spawn_live_page(
            r#"<title>CDP Wave 16</title>
            <style>
                @page { size: 4in 5in; margin: 0.25in; }
                @media print { .screen-only { display: none; } .print-banner { background: #1030b0; } }
                @media (max-width: 390px) { #badge { width: 123px; } }
                #badge { width: 250px; height: 24px; background: #224466; }
                #pad { width: 160px; height: 80px; background: #208040; }
                #cancel-pad { width: 160px; height: 40px; background: #804020; }
                .page-two { break-before: page; height: 60px; background: #cc2244; }
            </style>
            <div id="badge" class="screen-only">Desktop</div>
            <div id="pad" class="print-banner">Touch Pad</div>
            <div id="cancel-pad">Prevent Pad</div>
            <div class="page-two">Second Page</div>
            <p id="log"></p>
            <script>
                const log = document.getElementById("log");
                const pad = document.getElementById("pad");
                const cancelPad = document.getElementById("cancel-pad");
                pad.addEventListener("touchstart", (e) => {
                    const t = e.changedTouches[0];
                    log.textContent += `ts:${e.touches.length}:${e.changedTouches.length}:${e.targetTouches.length}:${Math.round(t.clientX)},${Math.round(t.clientY)}:${t.radiusX}:${t.force}:${e.shiftKey?1:0};`;
                });
                pad.addEventListener("touchmove", (e) => {
                    const t = e.changedTouches[0];
                    log.textContent += `tm:${e.touches.length}:${Math.round(t.clientX)},${Math.round(t.clientY)};`;
                });
                pad.addEventListener("touchend", (e) => {
                    log.textContent += `te:${e.touches.length}:${e.changedTouches.length}:${e.cancelable?1:0};`;
                });
                pad.addEventListener("touchcancel", (e) => {
                    log.textContent += `tc:${e.touches.length}:${e.changedTouches.length}:${e.cancelable?1:0};`;
                });
                pad.addEventListener("click", () => {
                    log.textContent += "click:pad;";
                });
                cancelPad.addEventListener("touchstart", (e) => {
                    e.preventDefault();
                    log.textContent += "ts:prevent;";
                });
                cancelPad.addEventListener("click", () => {
                    log.textContent += "click:prevent;";
                });
            </script>"#,
        );

        let (_, list) = exchange(
            address,
            "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        let body: Vec<Json> = serde_json::from_str(list.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let target_id = body
            .iter()
            .find(|entry| entry["title"] == "CDP Wave 16")
            .expect("wave 16 page listed")["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (mut socket, accepted) = exchange(address, &handshake(&target_id, ""));
        assert!(accepted.starts_with("HTTP/1.1 101"), "{accepted}");

        let call = |socket: &mut TcpStream, id: u64, method: &str, params: Json| -> Json {
            send(
                socket,
                &json!({ "id": id, "method": method, "params": params }).to_string(),
            );
            recv_reply(socket, id, None)
        };

        assert_cdp_print_to_pdf(&mut socket, &call);
        assert_cdp_device_metrics_override(&mut socket, &call);
        assert_cdp_touch_dispatch(&mut socket, &call);

        drop(socket);
        worker.shutdown();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn spawn_live_page_with_resources(resources: ResourceBundle) -> EngineWorker {
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 400.0,
                height: 300.0,
            },
            move || Ok(Browser::new(resources)),
            Arc::new(|| {}),
        )
        .expect("live resource worker should start");
        worker
            .navigate("https://app.ceri.invalid/")
            .expect("navigate should queue");
        loop {
            if matches!(worker.wait(), Ok(EngineWorkerEvent::Navigated { .. })) {
                break;
            }
        }
        worker.render().expect("initial render");
        loop {
            if matches!(worker.wait(), Ok(EngineWorkerEvent::Frame { .. })) {
                break;
            }
        }
        worker
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_cdp_pdf_ua_and_outlines(
        socket: &mut TcpStream,
        call: &dyn Fn(&mut TcpStream, u64, &str, Json) -> Json,
    ) {
        let tagged_res = call(
            socket,
            101,
            "Page.printToPDF",
            json!({ "printBackground": true }),
        );
        let tagged_pdf =
            crate::image::decode_base64(tagged_res["result"]["data"].as_str().expect("tagged pdf"))
                .expect("decode tagged pdf");
        let text = String::from_utf8_lossy(&tagged_pdf);
        assert!(text.contains("/MarkInfo << /Marked true >>"), "{text}");
        assert!(text.contains("/StructTreeRoot "));
        assert!(text.contains("/Type /StructTreeRoot"));
        assert!(text.contains("/S /Document"));
        assert!(text.contains("/S /H1"));
        assert!(text.contains("/S /H2"));
        assert!(text.contains("/S /P"));
        assert!(text.contains("/S /Figure"));
        assert!(text.contains("/Alt (Architecture diagram)"));
        assert!(text.contains("/ActualText (Intro paragraph for PDF/UA.)"));
        assert!(text.contains("/Type /Outlines"));
        assert!(text.contains("/PageMode /UseOutlines"));
        assert!(text.contains("/Title (Main Heading)"));
        assert!(text.contains("/Title (Sub Heading)"));
        assert!(text.contains("/StructParents 0 /Tabs /S"));
        assert!(text.contains("/StructParents 1 /Tabs /S"));

        // generateDocumentOutline: false omits /Outlines while keeping /StructTreeRoot
        let no_out_res = call(
            socket,
            102,
            "Page.printToPDF",
            json!({ "generateTaggedPDF": true, "generateDocumentOutline": false }),
        );
        let no_out_pdf =
            crate::image::decode_base64(no_out_res["result"]["data"].as_str().expect("no outline"))
                .expect("decode no outline");
        let no_out_text = String::from_utf8_lossy(&no_out_pdf);
        assert!(no_out_text.contains("/StructTreeRoot "));
        assert!(!no_out_text.contains("/Type /Outlines"));

        // disabling both returns raw untagged pdf
        let raw_res = call(
            socket,
            103,
            "Page.printToPDF",
            json!({ "generateTaggedPDF": false, "generateDocumentOutline": false }),
        );
        let raw_pdf =
            crate::image::decode_base64(raw_res["result"]["data"].as_str().expect("raw pdf"))
                .expect("decode raw pdf");
        let raw_text = String::from_utf8_lossy(&raw_pdf);
        assert!(!raw_text.contains("/StructTreeRoot "));
        assert!(!raw_text.contains("/Type /Outlines"));

        // non-boolean flags return -32602
        let bad_tag = call(
            socket,
            104,
            "Page.printToPDF",
            json!({ "generateTaggedPDF": "yes" }),
        );
        assert_eq!(bad_tag["error"]["code"], -32602);
        let bad_out = call(
            socket,
            105,
            "Page.printToPDF",
            json!({ "generateDocumentOutline": 1 }),
        );
        assert_eq!(bad_out["error"]["code"], -32602);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_cdp_network_performance_and_console_polish(
        socket: &mut TcpStream,
        call: &dyn Fn(&mut TcpStream, u64, &str, Json) -> Json,
    ) {
        // performance time domain, enable, and standard metrics polish
        assert!(
            call(
                socket,
                201,
                "Performance.setTimeDomain",
                json!({ "timeDomain": "timeTicks" }),
            )["result"]
                .is_object()
        );
        assert_eq!(
            call(
                socket,
                202,
                "Performance.setTimeDomain",
                json!({ "timeDomain": "bogus" }),
            )["error"]["code"],
            -32602
        );
        assert!(call(socket, 203, "Performance.enable", json!({}))["result"].is_object());
        let perf1 = call(socket, 204, "Performance.getMetrics", json!({}));
        let m1 = perf1["result"]["metrics"]
            .as_array()
            .expect("metrics array");
        let metric_val = |arr: &[Json], name: &str| -> f64 {
            arr.iter()
                .find(|m| m["name"] == name)
                .unwrap_or_else(|| panic!("missing metric {name} in {arr:?}"))["value"]
                .as_f64()
                .unwrap()
        };
        let ts1 = metric_val(m1, "Timestamp");
        assert!(ts1 >= 0.0);
        assert_eq!(metric_val(m1, "Documents"), 1.0);
        assert_eq!(metric_val(m1, "Frames"), 1.0);
        assert!(metric_val(m1, "Nodes") >= 4.0);
        assert!(metric_val(m1, "TaskDuration") >= 0.0);
        let _ = metric_val(m1, "LayoutCount");
        let _ = metric_val(m1, "RecalcStyleCount");
        let _ = metric_val(m1, "ScriptDuration");
        let perf2 = call(socket, 205, "Performance.getMetrics", json!({}));
        let ts2 = metric_val(perf2["result"]["metrics"].as_array().unwrap(), "Timestamp");
        assert!(ts2 >= ts1);

        // network session configuration and response timing, protocol, and headers polish
        assert!(call(socket, 210, "Network.enable", json!({}))["result"].is_object());
        assert!(
            call(
                socket,
                211,
                "Network.setCacheDisabled",
                json!({ "cacheDisabled": true }),
            )["result"]
                .is_object()
        );
        assert!(call(socket, 212, "Network.clearBrowserCache", json!({}))["result"].is_object());
        assert!(
            call(
                socket,
                213,
                "Network.setExtraHTTPHeaders",
                json!({ "headers": { "X-Trace-Id": "w25-trace" } }),
            )["result"]
                .is_object()
        );
        assert!(
            call(
                socket,
                214,
                "Network.emulateNetworkConditions",
                json!({
                    "offline": false,
                    "latency": 5,
                    "downloadThroughput": 500000,
                    "uploadThroughput": 250000,
                }),
            )["result"]
                .is_object()
        );
        assert!(
            call(
                socket,
                215,
                "Network.setBlockedURLs",
                json!({ "urls": ["*.tracker.invalid"] }),
            )["result"]
                .is_object()
        );
        assert!(
            call(
                socket,
                216,
                "Network.setUserAgentOverride",
                json!({ "userAgent": "CeriAudit/1.0" }),
            )["result"]
                .is_object()
        );
        assert_eq!(
            call(
                socket,
                217,
                "Network.setCacheDisabled",
                json!({ "cacheDisabled": "nope" }),
            )["error"]["code"],
            -32602
        );
        assert_eq!(
            call(
                socket,
                218,
                "Network.emulateNetworkConditions",
                json!({ "offline": false, "latency": -5, "downloadThroughput": 1, "uploadThroughput": 1 }),
            )["error"]["code"],
            -32602
        );

        // trigger a real fetch and runtime console calls, then collect events
        assert!(call(socket, 220, "Runtime.enable", json!({}))["result"].is_object());
        send(
            socket,
            &json!({
                "id": 221,
                "method": "Runtime.evaluate",
                "params": {
                    "expression": "fetch('/api/status').then(r => r.text()); console.log('alpha', 7); console.warn('caution'); console.error('err');",
                }
            })
            .to_string(),
        );
        let mut saw_req = None;
        let mut saw_resp = None;
        let mut saw_finished = false;
        let mut console_events = Vec::new();
        let mut eval_replied = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        socket
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        while Instant::now() < deadline
            && !(eval_replied
                && saw_req.is_some()
                && saw_resp.is_some()
                && saw_finished
                && console_events.len() >= 3)
        {
            if let Some(frame) = recv_json_timeout(socket) {
                if frame["id"] == 221 {
                    eval_replied = true;
                }
                match frame["method"].as_str() {
                    Some("Network.requestWillBeSent") => {
                        if frame["params"]["request"]["url"]
                            .as_str()
                            .is_some_and(|u| u.ends_with("/api/status"))
                        {
                            saw_req = Some(frame);
                        }
                    }
                    Some("Network.responseReceived") => {
                        if frame["params"]["response"]["url"]
                            .as_str()
                            .is_some_and(|u| u.ends_with("/api/status"))
                        {
                            saw_resp = Some(frame);
                        }
                    }
                    Some("Network.loadingFinished") => {
                        saw_finished = true;
                    }
                    Some("Runtime.consoleAPICalled") => {
                        console_events.push(frame);
                    }
                    _ => {}
                }
            }
        }
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let req = saw_req.expect("Network.requestWillBeSent for /api/status");
        assert_eq!(
            req["params"]["request"]["headers"]["X-Trace-Id"],
            "w25-trace"
        );
        assert_eq!(
            req["params"]["request"]["headers"]["User-Agent"],
            "CeriAudit/1.0"
        );
        let resp = saw_resp.expect("Network.responseReceived for /api/status");
        assert_eq!(resp["params"]["response"]["status"], 200);
        assert_eq!(resp["params"]["response"]["protocol"], "http/1.1");
        assert_eq!(resp["params"]["response"]["fromDiskCache"], false);
        assert_eq!(resp["params"]["response"]["fromServiceWorker"], false);
        assert!(
            resp["params"]["response"]["timing"]["receiveHeadersEnd"]
                .as_f64()
                .is_some_and(|ms| ms >= 5.0),
            "{resp}"
        );
        assert!(saw_finished, "Network.loadingFinished");

        let req_id = resp["params"]["requestId"].as_str().unwrap().to_string();
        let body = call(
            socket,
            222,
            "Network.getResponseBody",
            json!({ "requestId": req_id }),
        );
        assert_eq!(body["result"]["body"], "{\"ok\":true}");

        assert!(
            console_events.len() >= 3,
            "expected >= 3 console events, got {}",
            console_events.len()
        );
        let types: Vec<&str> = console_events
            .iter()
            .filter_map(|e| e["params"]["type"].as_str())
            .collect();
        assert!(types.contains(&"log"), "{types:?}");
        assert!(types.contains(&"warning"), "{types:?}");
        assert!(types.contains(&"error"), "{types:?}");
        for ev in &console_events {
            assert!(ev["params"]["args"].is_array(), "{ev}");
            assert!(
                ev["params"]["executionContextId"].as_u64().unwrap_or(0) >= 1,
                "{ev}"
            );
            assert!(
                ev["params"]["stackTrace"]["callFrames"]
                    .as_array()
                    .is_some_and(|f| !f.is_empty()),
                "console event missing stackTrace.callFrames: {ev}"
            );
        }
    }

    fn recv_json_timeout(socket: &mut TcpStream) -> Option<Json> {
        let mut head = [0u8; 2];
        socket.read_exact(&mut head).ok()?;
        let len = match head[1] & 0x7f {
            126 => {
                let mut b = [0u8; 2];
                socket.read_exact(&mut b).ok()?;
                u16::from_be_bytes(b) as usize
            }
            127 => {
                let mut b = [0u8; 8];
                socket.read_exact(&mut b).ok()?;
                u64::from_be_bytes(b) as usize
            }
            n => n as usize,
        };
        let mut body = vec![0u8; len];
        socket.read_exact(&mut body).ok()?;
        serde_json::from_slice(&body).ok()
    }

    #[test]
    fn cdp_pdf_ua_tagging_network_performance_and_console_polish() {
        let _guard = lock(&TEST_LOCK);
        let address = server_address();
        let mut resources = ResourceBundle::default();
        resources
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                br#"<!doctype html><html><head><title>CDP Wave 25 Obs</title>
                <style>
                    @page { size: 4in 5in; margin: 0.25in; }
                    .p2 { break-before: page; }
                </style></head><body>
                <main>
                    <h1>Main Heading</h1>
                    <p>Intro paragraph for PDF/UA.</p>
                    <img src="/diagram.png" alt="Architecture diagram">
                    <div class="p2"><h2>Sub Heading</h2><p>Page two details.</p></div>
                </main>
                </body></html>"#
                    .to_vec(),
            )
            .expect("insert index");
        resources
            .insert("/api/status", "application/json", b"{\"ok\":true}".to_vec())
            .expect("insert api");
        let worker = spawn_live_page_with_resources(resources);

        let (_, list) = exchange(
            address,
            "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        let body: Vec<Json> = serde_json::from_str(list.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let target_id = body
            .iter()
            .find(|entry| entry["title"] == "CDP Wave 25 Obs")
            .expect("wave 25 page listed")["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (mut socket, accepted) = exchange(address, &handshake(&target_id, ""));
        assert!(accepted.starts_with("HTTP/1.1 101"), "{accepted}");

        let call = |socket: &mut TcpStream, id: u64, method: &str, params: Json| -> Json {
            send(
                socket,
                &json!({ "id": id, "method": method, "params": params }).to_string(),
            );
            recv_reply(socket, id, None)
        };

        assert_cdp_pdf_ua_and_outlines(&mut socket, &call);
        assert_cdp_network_performance_and_console_polish(&mut socket, &call);

        drop(socket);
        worker.shutdown();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_pdf_xref_and_outline_topology(pdf: &[u8]) {
        let needle = b"startxref\n";
        let startxref_pos = pdf
            .windows(needle.len())
            .rposition(|w| w == needle)
            .expect("startxref present");
        let after =
            std::str::from_utf8(&pdf[startxref_pos + needle.len()..]).expect("utf-8 pdf trailer");
        let xref_offset: usize = after
            .lines()
            .next()
            .expect("xref offset line")
            .trim()
            .parse()
            .expect("valid xref offset");
        assert!(
            pdf.get(xref_offset..xref_offset + 5) == Some(b"xref\n"),
            "xref offset {xref_offset} must point to xref table"
        );
        let xref_section =
            std::str::from_utf8(&pdf[xref_offset..startxref_pos]).expect("utf-8 xref section");
        let mut lines = xref_section.lines();
        assert_eq!(lines.next(), Some("xref"));
        let header = lines.next().expect("xref range");
        let count: usize = header
            .split_whitespace()
            .nth(1)
            .expect("xref count")
            .parse()
            .expect("numeric xref count");
        let entries: Vec<&str> = lines.take(count).collect();
        assert_eq!(entries.len(), count);
        for (id, entry) in entries.iter().enumerate().skip(1) {
            let off: usize = entry[..10].parse().expect("object byte offset");
            let expected = format!("{id} 0 obj\n");
            assert!(
                pdf.get(off..off + expected.len()) == Some(expected.as_bytes()),
                "xref entry {id} at {off} must match object header"
            );
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_cdp_performance_metrics_edges(
        socket: &mut TcpStream,
        call: &dyn Fn(&mut TcpStream, u64, &str, Json) -> Json,
    ) {
        let validate_metrics = |metrics: &[Json]| -> std::collections::HashMap<String, f64> {
            let mut map = std::collections::HashMap::new();
            for item in metrics {
                let name = item["name"].as_str().expect("metric name").to_string();
                let val = item["value"].as_f64().expect("metric value");
                assert!(
                    val.is_finite() && val >= 0.0,
                    "metric {name} must be finite and >= 0, got {val}"
                );
                assert!(
                    map.insert(name.clone(), val).is_none(),
                    "duplicate metric name {name}"
                );
            }
            for req in [
                "Timestamp",
                "Documents",
                "Frames",
                "Nodes",
                "TaskDuration",
                "LayoutCount",
                "LayoutDuration",
                "RecalcStyleCount",
                "RecalcStyleDuration",
                "ScriptDuration",
            ] {
                assert!(map.contains_key(req), "missing metric {req}");
            }
            let sum = map["LayoutDuration"] + map["RecalcStyleDuration"] + map["ScriptDuration"];
            assert!(
                map["TaskDuration"] + 1e-9 >= sum,
                "TaskDuration {} < component sum {sum}",
                map["TaskDuration"]
            );
            map
        };

        // performance metrics remain readable before explicit enable
        let before = call(socket, 301, "Performance.getMetrics", json!({}));
        let m_before = validate_metrics(before["result"]["metrics"].as_array().unwrap());

        // invalid Performance.enable timeDomain and missing/non-string setTimeDomain return -32602
        assert_eq!(
            call(
                socket,
                302,
                "Performance.enable",
                json!({ "timeDomain": "invalid" })
            )["error"]["code"],
            -32602
        );
        assert_eq!(
            call(socket, 303, "Performance.setTimeDomain", json!({}))["error"]["code"],
            -32602
        );
        assert_eq!(
            call(
                socket,
                304,
                "Performance.setTimeDomain",
                json!({ "timeDomain": 42 })
            )["error"]["code"],
            -32602
        );

        // threadTicks timeDomain + Performance.enable
        assert!(
            call(
                socket,
                305,
                "Performance.enable",
                json!({ "timeDomain": "threadTicks" })
            )["result"]
                .is_object()
        );
        // mutate DOM via Runtime.evaluate to grow Nodes and verify live reflection
        assert!(call(socket, 306, "Runtime.enable", json!({}))["result"].is_object());
        let eval_res = call(
            socket,
            307,
            "Runtime.evaluate",
            json!({
                "expression": "(() => { for (let i = 0; i < 10; i++) { const p = document.createElement('p'); p.textContent = 'row ' + i; document.body.appendChild(p); } return document.querySelectorAll('p').length; })()",
                "returnByValue": true
            }),
        );
        assert!(
            eval_res["result"]["result"]["value"]
                .as_f64()
                .unwrap_or(0.0)
                >= 10.0
        );

        let after = call(socket, 308, "Performance.getMetrics", json!({}));
        let m_after = validate_metrics(after["result"]["metrics"].as_array().unwrap());
        assert!(
            m_after["Timestamp"] >= m_before["Timestamp"],
            "Timestamp must be monotonic"
        );
        assert!(
            m_after["Nodes"] > m_before["Nodes"],
            "Nodes must reflect live DOM growth ({} -> {})",
            m_before["Nodes"],
            m_after["Nodes"]
        );

        // disabling performance resets profiler phases while keeping valid finite core metrics
        assert!(call(socket, 309, "Performance.disable", json!({}))["result"].is_object());
        let disabled = call(socket, 310, "Performance.getMetrics", json!({}));
        let m_dis = validate_metrics(disabled["result"]["metrics"].as_array().unwrap());
        assert!(m_dis["Timestamp"] >= m_after["Timestamp"]);
        assert_eq!(m_dis["Documents"], 1.0);
        assert_eq!(m_dis["Frames"], 1.0);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_pdf_ua_bookmark_edge_cases(
        socket: &mut TcpStream,
        call: &dyn Fn(&mut TcpStream, u64, &str, Json) -> Json,
    ) {
        // 1. multi-page skipped heading levels + special ASCII escaping + UTF-16BE Unicode + empty heading skip
        let full_res = call(
            socket,
            401,
            "Page.printToPDF",
            json!({ "printBackground": true, "generateTaggedPDF": true, "generateDocumentOutline": true }),
        );
        let full_pdf =
            crate::image::decode_base64(full_res["result"]["data"].as_str().expect("full pdf"))
                .expect("decode full pdf");
        assert_pdf_xref_and_outline_topology(&full_pdf);
        let text = String::from_utf8_lossy(&full_pdf);
        assert!(text.contains("/Type /Outlines"), "{text}");
        assert!(text.contains("/PageMode /UseOutlines"));
        // skipped level root (h3 before h1) + nested h1 -> h4 -> h2 -> h5 + special chars escaped
        assert!(
            text.contains("/Title (Preface \\(v1\\) \\\\ intro)"),
            "ascii parentheses and backslash must be escaped: {text}"
        );
        assert!(text.contains("/Title (Chapter One)"));
        assert!(text.contains("/Title (Deep Jump H4)"));
        assert!(text.contains("/Title (Section 1.1)"));
        assert!(text.contains("/Title (Nested Inline Heading)"));
        // unicode title "日本語 🚀" encoded as UTF-16BE with FEFF BOM + surrogate pair D83DDE80
        assert!(
            text.contains("<FEFF65E5672C8A9E0020D83DDE80>"),
            "unicode bookmark must use utf-16be bom: {text}"
        );
        // multi-page destinations span page 1 (6 0 R), page 2 (9 0 R), and page 3 (12 0 R)
        assert!(text.contains("/Dest [ 6 0 R /XYZ 0 "));
        assert!(text.contains("/Dest [ 9 0 R /XYZ 0 "));
        assert!(text.contains("/Dest [ 12 0 R /XYZ 0 "));
        // outline linked list siblings (/Next, /Prev) and nested (/First, /Last, /Count)
        assert!(text.contains("/Next "));
        assert!(text.contains("/Prev "));
        assert!(text.contains("/First "));
        assert!(text.contains("/Last "));
        assert!(
            !text.contains("/Title ()"),
            "empty heading must not emit blank bookmark"
        );
        assert!(!text.contains("NaN") && !text.contains("inf"));

        // 2. outlines-only mode (generateTaggedPDF: false, generateDocumentOutline: true)
        let out_only_res = call(
            socket,
            402,
            "Page.printToPDF",
            json!({ "generateTaggedPDF": false, "generateDocumentOutline": true }),
        );
        let out_only_pdf = crate::image::decode_base64(
            out_only_res["result"]["data"]
                .as_str()
                .expect("outlines only"),
        )
        .expect("decode outlines only");
        assert_pdf_xref_and_outline_topology(&out_only_pdf);
        let out_only_text = String::from_utf8_lossy(&out_only_pdf);
        assert!(out_only_text.contains("/Type /Outlines"));
        assert!(out_only_text.contains("/PageMode /UseOutlines"));
        assert!(!out_only_text.contains("/StructTreeRoot "));
        assert!(!out_only_text.contains("/MarkInfo "));

        // 3. remove all headings via JS -> generateDocumentOutline: true omits /Outlines cleanly
        let _ = call(
            socket,
            403,
            "Runtime.evaluate",
            json!({
                "expression": "document.querySelectorAll('h1,h2,h3,h4,h5,h6').forEach(h => h.remove()); true",
                "returnByValue": true
            }),
        );
        let no_hdr_res = call(
            socket,
            404,
            "Page.printToPDF",
            json!({ "generateTaggedPDF": true, "generateDocumentOutline": true }),
        );
        let no_hdr_pdf = crate::image::decode_base64(
            no_hdr_res["result"]["data"]
                .as_str()
                .expect("no headings pdf"),
        )
        .expect("decode no headings pdf");
        assert_pdf_xref_and_outline_topology(&no_hdr_pdf);
        let no_hdr_text = String::from_utf8_lossy(&no_hdr_pdf);
        assert!(no_hdr_text.contains("/StructTreeRoot "));
        assert!(!no_hdr_text.contains("/Type /Outlines"));
        assert!(!no_hdr_text.contains("/PageMode /UseOutlines"));
    }

    #[test]
    fn cdp_performance_metrics_and_pdf_ua_bookmark_edge_cases() {
        let _guard = lock(&TEST_LOCK);
        let address = server_address();
        let mut resources = ResourceBundle::default();
        resources
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                r#"<!doctype html><html><head><title>CDP Wave 27 Edge</title>
                <style>
                    @page { size: 4in 5in; margin: 0.25in; }
                    .sec { min-height: 500px; }
                    .pb { break-before: page; }
                </style></head><body>
                <main>
                    <div class="sec">
                        <h3>Preface (v1) \ intro</h3>
                        <h2>   </h2>
                        <h1>Chapter One</h1>
                        <h4>Deep Jump H4</h4>
                        <p>Page one body.</p>
                    </div>
                    <div class="sec pb">
                        <h2>Section 1.1</h2>
                        <h5><span>Nested</span> <em>Inline Heading</em></h5>
                        <p>Page two body.</p>
                    </div>
                    <div class="sec pb">
                        <h1>日本語 🚀</h1>
                        <p>Page three body.</p>
                    </div>
                </main>
                </body></html>"#
                    .as_bytes()
                    .to_vec(),
            )
            .expect("insert edge index");
        let worker = spawn_live_page_with_resources(resources);

        let (_, list) = exchange(
            address,
            "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        let body: Vec<Json> = serde_json::from_str(list.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let target_id = body
            .iter()
            .find(|entry| entry["title"] == "CDP Wave 27 Edge")
            .expect("wave 27 edge page listed")["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (mut socket, accepted) = exchange(address, &handshake(&target_id, ""));
        assert!(accepted.starts_with("HTTP/1.1 101"), "{accepted}");

        let call = |socket: &mut TcpStream, id: u64, method: &str, params: Json| -> Json {
            send(
                socket,
                &json!({ "id": id, "method": method, "params": params }).to_string(),
            );
            recv_reply(socket, id, None)
        };

        assert_pdf_ua_bookmark_edge_cases(&mut socket, &call);
        assert_cdp_performance_metrics_edges(&mut socket, &call);

        drop(socket);
        worker.shutdown();
    }
}
