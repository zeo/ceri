// a devtools protocol endpoint on loopback: /json lists each live window's page, a websocket at
// /devtools/page/<id> carries one session's messages to that window's engine thread, and one at
// /devtools/browser/<id> carries the Target domain with each page's sessions inside it

use crate::host::EngineWorkerCommand;
use crate::script::accept_key;
use serde_json::{Value as Json, json};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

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
        let commands = match page {
            Some(id) => lock(&TARGETS)
                .iter()
                .find(|target| target.id == id)
                .map(|target| Some(target.commands.clone())),
            None => Some(None),
        };
        return match (upgrade, key, origin_allowed, commands) {
            (_, _, false, _) => respond(
                &mut stream,
                "403 Forbidden",
                "text/plain",
                "Rejected an incoming WebSocket connection from a disallowed origin",
            ),
            (true, Some(key), true, Some(Some(commands))) => {
                serve_session(stream, reader, &key, commands)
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
) -> io::Result<()> {
    accept_upgrade(&mut stream, key)?;
    let session = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (outgoing, messages) = mpsc::channel::<String>();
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
    thread::Builder::new()
        .name("ceri-devtools-writer".to_string())
        .spawn(move || {
            for message in messages {
                if write_frame(&mut lock(&sender), 0x1, message.as_bytes()).is_err() {
                    break;
                }
            }
        })?;
    let result = read_messages(&mut reader, &writer, |text| {
        deliver(Inbound::Message { session, text })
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

    fn named(&self, name: &str) -> Option<(u64, SyncSender<EngineWorkerCommand>)> {
        lock(&self.attached)
            .iter()
            .find(|held| held.active && held.name == name)
            .map(|held| (held.session, held.commands.clone()))
    }

    fn first_for_target(&self, target_id: &str) -> Option<(u64, SyncSender<EngineWorkerCommand>)> {
        lock(&self.attached)
            .iter()
            .find(|held| held.active && held.target == target_id)
            .map(|held| (held.session, held.commands.clone()))
    }

    // opens a session on the target's engine thread whose messages come back named
    fn attach(&self, id: &str) -> Option<String> {
        let (mut info, commands) = {
            let targets = lock(&TARGETS);
            let target = targets.iter().find(|target| target.id == id)?;
            (self.target_info(target), target.commands.clone())
        };
        info["attached"] = json!(true);
        let session = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let name = format!("{session:032X}");
        let (outgoing, messages) = mpsc::channel::<String>();
        self.event(
            "Target.attachedToTarget",
            json!({ "sessionId": name, "targetInfo": info, "waitingForDebugger": false }),
        );
        lock(&self.attached).push(Attached {
            name: name.clone(),
            target: id.to_string(),
            session,
            commands: commands.clone(),
            active: true,
        });
        let (writer, attached) = (self.writer.clone(), self.attached.clone());
        let (forwarded, target) = (name.clone(), id.to_string());
        thread::Builder::new()
            .name("ceri-devtools-session".to_string())
            .spawn(move || {
                // every message an engine sends is an object, so the name opens it
                for message in messages {
                    let body = message.strip_prefix('{').unwrap_or(&message);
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
            let delivered = self.named(name).is_some_and(|(session, commands)| {
                commands
                    .send(EngineWorkerCommand::Inspector(Inbound::Message {
                        session,
                        text,
                    }))
                    .is_ok()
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
                    Some((session, commands))
                        if commands
                            .send(EngineWorkerCommand::Inspector(Inbound::Message {
                                session,
                                text: payload.to_string(),
                            }))
                            .is_ok() =>
                    {
                        Ok(json!({}))
                    }
                    _ => Err((-32001, "Session with given id not found.".to_string())),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{EngineWorker, EngineWorkerEvent};
    use crate::layout::Size;
    use crate::navigation::{Browser, ResourceBundle};
    use std::time::{Duration, Instant};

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
}
