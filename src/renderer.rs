// out-of-process sandboxed renderer worker with framed binary/json ipc, crash detection,
// bounded restart, and engine-owned recovery page fallback

use crate::assets::{AssetOrigin, AssetRoute, RequestTarget};
use crate::sandbox::{SandboxedChild, SandboxedCommand};
use ceri_engine::{
    APP_ORIGIN, AccessibilityAction, AccessibilityNode, AppUrl, Browser, ENGINE_STACK, EngineHost,
    HostRuntimeInfo, InputEvent, KeyModifiers, NavigationError, PointerButton, Resource,
    ResourceBundle, ResourceProvider, Size, mime_type_for, png_from_rgba,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub const WORKER_SWITCH: &str = "--ceri-renderer-worker";
pub const SANDBOXED_RENDERER_SWITCH: &str = "ceri-sandboxed-renderer";

const FRAME_JSON: u8 = 1;
const FRAME_RGBA: u8 = 2;
const FRAME_RESOURCE: u8 = 3;
const HEADER_LEN: usize = 8;

const MAX_JSON_FRAME: usize = 4 * 1024 * 1024;
const MAX_BINARY_FRAME: usize = 64 * 1024 * 1024;
const MAX_DIMENSION: u32 = 16_384;

const RESOURCE_NOT_FOUND: u8 = 0;
const RESOURCE_OK: u8 = 1;
const RESOURCE_ERROR: u8 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IpcError {
    Disconnected(String),
    Protocol(String),
    Io(String),
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disconnected(detail) => write!(f, "renderer ipc disconnected: {detail}"),
            Self::Protocol(detail) => write!(f, "renderer ipc protocol error: {detail}"),
            Self::Io(detail) => write!(f, "renderer ipc io error: {detail}"),
        }
    }
}

impl std::error::Error for IpcError {}

impl IpcError {
    fn from_io(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted => Self::Disconnected(error.to_string()),
            _ => Self::Io(error.to_string()),
        }
    }
}

fn write_frame(writer: &mut impl Write, tag: u8, payload: &[u8]) -> Result<(), IpcError> {
    let limit = if tag == FRAME_JSON {
        MAX_JSON_FRAME
    } else {
        MAX_BINARY_FRAME
    };
    if payload.len() > limit {
        return Err(IpcError::Protocol(format!(
            "frame payload {} exceeds limit {limit}",
            payload.len()
        )));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| IpcError::Protocol("frame length exceeds u32".into()))?;
    let mut header = [0u8; HEADER_LEN];
    header[0] = tag;
    header[4..8].copy_from_slice(&len.to_le_bytes());
    writer.write_all(&header).map_err(IpcError::from_io)?;
    writer.write_all(payload).map_err(IpcError::from_io)?;
    writer.flush().map_err(IpcError::from_io)
}

fn read_frame(reader: &mut impl Read) -> Result<(u8, Vec<u8>), IpcError> {
    let mut header = [0u8; HEADER_LEN];
    reader.read_exact(&mut header).map_err(IpcError::from_io)?;
    let tag = header[0];
    let limit = match tag {
        FRAME_JSON => MAX_JSON_FRAME,
        FRAME_RGBA | FRAME_RESOURCE => MAX_BINARY_FRAME,
        other => {
            return Err(IpcError::Protocol(format!("unknown ipc frame tag {other}")));
        }
    };
    let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if len > limit {
        return Err(IpcError::Protocol(format!(
            "incoming frame length {len} exceeds limit {limit}"
        )));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).map_err(IpcError::from_io)?;
    Ok((tag, payload))
}

fn write_json<T: Serialize>(writer: &mut impl Write, value: &T) -> Result<(), IpcError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| IpcError::Protocol(format!("json encode failed: {error}")))?;
    write_frame(writer, FRAME_JSON, &bytes)
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenderedFrame {
    pub sequence: u64,
    pub viewport: Size,
    pub scale: f32,
    pub width: u32,
    pub height: u32,
    pub background: [u8; 3],
    pub fullscreen: bool,
    pub title: Option<String>,
    pub rgba: Vec<u8>,
}

impl RenderedFrame {
    pub fn from_engine(frame: &ceri_engine::Frame) -> Self {
        Self {
            sequence: frame.sequence,
            viewport: frame.viewport,
            scale: frame.scale,
            width: frame.canvas.width(),
            height: frame.canvas.height(),
            background: frame.background,
            fullscreen: frame.fullscreen,
            title: frame.title.clone(),
            rgba: frame.canvas.rgba_pixels().to_vec(),
        }
    }

    pub fn write_png(&self, path: &Path) -> io::Result<()> {
        let png = png_from_rgba(self.width, self.height, &self.rgba);
        std::fs::write(path, png)
    }
}

fn encode_rgba_frame(request_id: u64, frame: &RenderedFrame) -> Result<Vec<u8>, IpcError> {
    let expected = (frame.width as usize)
        .checked_mul(frame.height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| IpcError::Protocol("frame dimensions overflow".into()))?;
    if frame.rgba.len() != expected {
        return Err(IpcError::Protocol(format!(
            "rgba buffer length {} does not match {}x{}x4",
            frame.rgba.len(),
            frame.width,
            frame.height
        )));
    }
    let title_bytes = frame.title.as_deref().unwrap_or("").as_bytes();
    let has_title = u8::from(frame.title.is_some());
    let mut out = Vec::with_capacity(48 + title_bytes.len() + frame.rgba.len());
    out.extend_from_slice(&request_id.to_le_bytes());
    out.extend_from_slice(&frame.sequence.to_le_bytes());
    out.extend_from_slice(&frame.viewport.width.to_le_bytes());
    out.extend_from_slice(&frame.viewport.height.to_le_bytes());
    out.extend_from_slice(&frame.scale.to_le_bytes());
    out.extend_from_slice(&frame.width.to_le_bytes());
    out.extend_from_slice(&frame.height.to_le_bytes());
    out.extend_from_slice(&frame.background);
    out.push(u8::from(frame.fullscreen) | (has_title << 1));
    out.extend_from_slice(&(title_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(title_bytes);
    out.extend_from_slice(&(frame.rgba.len() as u32).to_le_bytes());
    out.extend_from_slice(&frame.rgba);
    Ok(out)
}

fn take_bytes<'a>(buf: &mut &'a [u8], n: usize, label: &'static str) -> Result<&'a [u8], IpcError> {
    if buf.len() < n {
        return Err(IpcError::Protocol(format!("truncated {label}")));
    }
    let (head, tail) = buf.split_at(n);
    *buf = tail;
    Ok(head)
}

fn decode_rgba_frame(mut data: &[u8]) -> Result<(u64, RenderedFrame), IpcError> {
    let read_u64 = |buf: &mut &[u8]| -> Result<u64, IpcError> {
        Ok(u64::from_le_bytes(
            take_bytes(buf, 8, "rgba frame")?.try_into().unwrap(),
        ))
    };
    let read_u32 = |buf: &mut &[u8]| -> Result<u32, IpcError> {
        Ok(u32::from_le_bytes(
            take_bytes(buf, 4, "rgba frame")?.try_into().unwrap(),
        ))
    };
    let read_f32 = |buf: &mut &[u8]| -> Result<f32, IpcError> {
        Ok(f32::from_le_bytes(
            take_bytes(buf, 4, "rgba frame")?.try_into().unwrap(),
        ))
    };

    let request_id = read_u64(&mut data)?;
    let sequence = read_u64(&mut data)?;
    let viewport_w = read_f32(&mut data)?;
    let viewport_h = read_f32(&mut data)?;
    let scale = read_f32(&mut data)?;
    let width = read_u32(&mut data)?;
    let height = read_u32(&mut data)?;
    if width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(IpcError::Protocol(format!(
            "frame dimensions {width}x{height} exceed {MAX_DIMENSION}"
        )));
    }
    let bg_flags = take_bytes(&mut data, 4, "rgba frame")?;
    let background = [bg_flags[0], bg_flags[1], bg_flags[2]];
    let fullscreen = bg_flags[3] & 1 != 0;
    let has_title = bg_flags[3] & 2 != 0;
    let title_len = read_u32(&mut data)? as usize;
    let title_bytes = take_bytes(&mut data, title_len, "rgba frame")?;
    let title = if has_title {
        Some(
            std::str::from_utf8(title_bytes)
                .map_err(|_| IpcError::Protocol("frame title is not valid utf-8".into()))?
                .to_string(),
        )
    } else {
        None
    };
    let pixel_len = read_u32(&mut data)? as usize;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| IpcError::Protocol("frame dimensions overflow".into()))?;
    if pixel_len != expected {
        return Err(IpcError::Protocol(format!(
            "pixel length {pixel_len} does not match {expected}"
        )));
    }
    let rgba = take_bytes(&mut data, pixel_len, "rgba frame")?.to_vec();
    if !data.is_empty() {
        return Err(IpcError::Protocol("trailing bytes in rgba frame".into()));
    }
    Ok((
        request_id,
        RenderedFrame {
            sequence,
            viewport: Size {
                width: viewport_w,
                height: viewport_h,
            },
            scale,
            width,
            height,
            background,
            fullscreen,
            title,
            rgba,
        },
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResourceReply {
    NotFound,
    Ok { mime_type: String, body: Vec<u8> },
    Error(String),
}

fn encode_resource_reply(id: u64, reply: &ResourceReply) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&id.to_le_bytes());
    match reply {
        ResourceReply::NotFound => out.push(RESOURCE_NOT_FOUND),
        ResourceReply::Ok { mime_type, body } => {
            out.push(RESOURCE_OK);
            let mime = mime_type.as_bytes();
            out.extend_from_slice(&(mime.len() as u32).to_le_bytes());
            out.extend_from_slice(mime);
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(body);
        }
        ResourceReply::Error(message) => {
            out.push(RESOURCE_ERROR);
            let bytes = message.as_bytes();
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(bytes);
        }
    }
    out
}

fn decode_resource_reply(mut data: &[u8]) -> Result<(u64, ResourceReply), IpcError> {
    let id = u64::from_le_bytes(
        take_bytes(&mut data, 8, "resource reply")?
            .try_into()
            .unwrap(),
    );
    let status = take_bytes(&mut data, 1, "resource reply")?[0];
    let reply = match status {
        RESOURCE_NOT_FOUND => ResourceReply::NotFound,
        RESOURCE_OK => {
            let mime_len = u32::from_le_bytes(
                take_bytes(&mut data, 4, "resource reply")?
                    .try_into()
                    .unwrap(),
            ) as usize;
            let mime_type = std::str::from_utf8(take_bytes(&mut data, mime_len, "resource reply")?)
                .map_err(|_| IpcError::Protocol("resource mime type is not utf-8".into()))?
                .to_string();
            let body_len = u32::from_le_bytes(
                take_bytes(&mut data, 4, "resource reply")?
                    .try_into()
                    .unwrap(),
            ) as usize;
            let body = take_bytes(&mut data, body_len, "resource reply")?.to_vec();
            ResourceReply::Ok { mime_type, body }
        }
        RESOURCE_ERROR => {
            let msg_len = u32::from_le_bytes(
                take_bytes(&mut data, 4, "resource reply")?
                    .try_into()
                    .unwrap(),
            ) as usize;
            let message = std::str::from_utf8(take_bytes(&mut data, msg_len, "resource reply")?)
                .map_err(|_| IpcError::Protocol("resource error is not utf-8".into()))?
                .to_string();
            ResourceReply::Error(message)
        }
        other => {
            return Err(IpcError::Protocol(format!(
                "unknown resource reply status {other}"
            )));
        }
    };
    if !data.is_empty() {
        return Err(IpcError::Protocol(
            "trailing bytes in resource reply".into(),
        ));
    }
    Ok((id, reply))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WirePointerButton {
    Primary,
    Secondary,
    Auxiliary,
}

impl From<WirePointerButton> for PointerButton {
    fn from(button: WirePointerButton) -> Self {
        match button {
            WirePointerButton::Primary => Self::Primary,
            WirePointerButton::Secondary => Self::Secondary,
            WirePointerButton::Auxiliary => Self::Auxiliary,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireModifiers {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub meta: bool,
}

impl From<WireModifiers> for KeyModifiers {
    fn from(mods: WireModifiers) -> Self {
        Self {
            shift: mods.shift,
            control: mods.control,
            alt: mods.alt,
            meta: mods.meta,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum WireInputEvent {
    Resize {
        width: f32,
        height: f32,
    },
    ScaleChanged(f32),
    Visible(bool),
    PointerMove {
        x: f32,
        y: f32,
    },
    PointerDown {
        x: f32,
        y: f32,
        button: WirePointerButton,
    },
    PointerUp {
        x: f32,
        y: f32,
        button: WirePointerButton,
    },
    Click {
        x: f32,
        y: f32,
    },
    Scroll {
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
    },
    KeyDown {
        key: String,
    },
    Key {
        key: String,
        code: String,
        modifiers: WireModifiers,
        repeat: bool,
        pressed: bool,
    },
    TextInput {
        text: String,
    },
    Blur,
    AdvanceTime(u64),
}

impl From<WireInputEvent> for InputEvent {
    fn from(event: WireInputEvent) -> Self {
        match event {
            WireInputEvent::Resize { width, height } => Self::Resize(Size { width, height }),
            WireInputEvent::ScaleChanged(scale) => Self::ScaleChanged(scale),
            WireInputEvent::Visible(visible) => Self::Visible(visible),
            WireInputEvent::PointerMove { x, y } => Self::PointerMove { x, y },
            WireInputEvent::PointerDown { x, y, button } => Self::PointerDown {
                x,
                y,
                button: button.into(),
            },
            WireInputEvent::PointerUp { x, y, button } => Self::PointerUp {
                x,
                y,
                button: button.into(),
            },
            WireInputEvent::Click { x, y } => Self::Click { x, y },
            WireInputEvent::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => Self::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            },
            WireInputEvent::KeyDown { key } => Self::KeyDown { key },
            WireInputEvent::Key {
                key,
                code,
                modifiers,
                repeat,
                pressed,
            } => Self::Key {
                key,
                code,
                modifiers: modifiers.into(),
                repeat,
                pressed,
            },
            WireInputEvent::TextInput { text } => Self::TextInput { text },
            WireInputEvent::Blur => Self::Blur,
            WireInputEvent::AdvanceTime(ms) => Self::AdvanceTime(ms),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireA11yAction {
    Focus(u64),
    Invoke(u64),
    Toggle(u64),
    SetValue(u64, String),
}

impl From<WireA11yAction> for AccessibilityAction {
    fn from(action: WireA11yAction) -> Self {
        match action {
            WireA11yAction::Focus(id) => Self::Focus(id),
            WireA11yAction::Invoke(id) => Self::Invoke(id),
            WireA11yAction::Toggle(id) => Self::Toggle(id),
            WireA11yAction::SetValue(id, value) => Self::SetValue(id, value),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireA11yNode {
    pub raw_id: u64,
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    pub disabled: bool,
    pub focusable: bool,
    pub children: Vec<WireA11yNode>,
}

impl WireA11yNode {
    pub fn from_engine(node: &AccessibilityNode) -> Self {
        Self {
            raw_id: node.node.raw(),
            role: node.role.clone(),
            name: node.name.clone(),
            value: node.value.clone(),
            disabled: node.disabled,
            focusable: node.focusable,
            children: node.children.iter().map(Self::from_engine).collect(),
        }
    }

    pub fn contains_text(&self, needle: &str) -> bool {
        if self.name.contains(needle) || self.value.as_deref().is_some_and(|v| v.contains(needle)) {
            return true;
        }
        self.children
            .iter()
            .any(|child| child.contains_text(needle))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireFailure {
    pub url: String,
    pub status: u16,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum HostMessage {
    Init {
        width: f32,
        height: f32,
        scale: f32,
        see_through: bool,
        content_security_policy: Option<String>,
        locale: Option<String>,
        runtime_name: Option<String>,
        runtime_state: Option<String>,
        runtime_session: Option<String>,
    },
    Navigate {
        request_id: u64,
        url: String,
    },
    Input {
        request_id: u64,
        event: WireInputEvent,
    },
    Render {
        request_id: u64,
    },
    AccessibilityTree {
        request_id: u64,
    },
    AccessibilityAction {
        request_id: u64,
        action: WireA11yAction,
    },
    EmitEvent {
        name: String,
        payload: String,
    },
    ShowRecovery {
        request_id: u64,
        status: u16,
        detail: String,
    },
    Shutdown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum WorkerMessage {
    Ready {
        pid: u32,
        sandboxed: bool,
    },
    ResourceRequest {
        id: u64,
        url: String,
    },
    Navigated {
        request_id: u64,
        ok: bool,
        status_text: String,
        title: Option<String>,
        url: Option<String>,
        error: Option<String>,
        failure: Option<WireFailure>,
    },
    InputAck {
        request_id: u64,
        handled: bool,
        tasks_run: usize,
        frame_requested: bool,
        error: Option<String>,
    },
    NoFrame {
        request_id: u64,
    },
    AccessibilityTree {
        request_id: u64,
        tree: Option<WireA11yNode>,
    },
    AccessibilityActionAck {
        request_id: u64,
        handled: bool,
        error: Option<String>,
    },
    Recovered {
        request_id: u64,
        status: u16,
        title: Option<String>,
    },
    Error {
        request_id: u64,
        detail: String,
    },
    ShutdownAck,
}

// host-side resource broker invoked whenever the sandboxed renderer fetches an app resource
pub trait HostResourceBroker: Send + Sync {
    fn resolve(&self, url: &str) -> ResourceReply;
}

pub struct MapBroker {
    resources: BTreeMap<String, (String, Vec<u8>)>,
}

impl MapBroker {
    pub fn new() -> Self {
        Self {
            resources: BTreeMap::new(),
        }
    }

    pub fn insert(
        mut self,
        path: impl Into<String>,
        mime_type: impl Into<String>,
        body: impl Into<Vec<u8>>,
    ) -> Self {
        self.resources
            .insert(path.into(), (mime_type.into(), body.into()));
        self
    }
}

impl Default for MapBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl HostResourceBroker for MapBroker {
    fn resolve(&self, url: &str) -> ResourceReply {
        let Ok(parsed) = AppUrl::parse(url) else {
            return ResourceReply::Error(format!("invalid app url {url}"));
        };
        match self.resources.get(parsed.path()) {
            Some((mime_type, body)) => ResourceReply::Ok {
                mime_type: mime_type.clone(),
                body: body.clone(),
            },
            None => ResourceReply::NotFound,
        }
    }
}

pub struct AssetBroker {
    assets: Arc<AssetOrigin>,
}

impl AssetBroker {
    pub fn new(assets: Arc<AssetOrigin>) -> Self {
        Self { assets }
    }
}

impl HostResourceBroker for AssetBroker {
    fn resolve(&self, url: &str) -> ResourceReply {
        let Ok(parsed) = AppUrl::parse(url) else {
            return ResourceReply::Error(format!("invalid app url {url}"));
        };
        let path = parsed.path();
        let last = path.rsplit('/').next().unwrap_or_default();
        let target = if !last.contains('.') || last.ends_with(".html") || last.ends_with(".htm") {
            RequestTarget::TopLevelNavigation
        } else {
            RequestTarget::Subresource
        };
        let route = match self.assets.route(url, target) {
            Ok(route) => route,
            Err(error) => return ResourceReply::Error(error.to_string()),
        };
        match route {
            AssetRoute::File(asset) | AssetRoute::AppShell(asset) => match asset.read() {
                Ok(body) => ResourceReply::Ok {
                    mime_type: mime_type_for(&asset.path).to_string(),
                    body,
                },
                Err(error) => ResourceReply::Error(format!("could not read {path}: {error}")),
            },
            AssetRoute::NotFound => ResourceReply::NotFound,
            AssetRoute::Rejected(reason) => {
                ResourceReply::Error(format!("{path} was rejected: {reason:?}"))
            }
        }
    }
}

// runs inside the sandboxed child process when launched with --ceri-renderer-worker
pub fn maybe_run_worker() -> Result<bool, String> {
    if !std::env::args_os().any(|arg| arg == WORKER_SWITCH) {
        return Ok(false);
    }
    let (reader, writer) =
        crate::sandbox::open_inherited_ipc().map_err(|error| error.to_string())?;
    run_worker_on_pipes(reader, writer, true)?;
    Ok(true)
}

pub fn run_worker_on_pipes(
    reader: File,
    writer: File,
    apply_linux_seccomp: bool,
) -> Result<(), String> {
    // apply second-stage seccomp filter after exec and ipc fd open, before any untrusted page runs
    let sandboxed = apply_worker_sandbox(apply_linux_seccomp)?;

    let worker = std::thread::Builder::new()
        .name("ceri-sandboxed-engine".to_string())
        .stack_size(ENGINE_STACK)
        .spawn(move || {
            let _allocator = ceri_engine::enter_engine_allocator();
            worker_loop(BufReader::new(reader), BufWriter::new(writer), sandboxed)
        })
        .map_err(|error| format!("could not start renderer worker thread: {error}"))?;
    worker
        .join()
        .map_err(|_| "renderer worker thread panicked".to_string())?
}

#[cfg(target_os = "linux")]
fn apply_worker_sandbox(enable_seccomp: bool) -> Result<bool, String> {
    // linux resets PR_SET_DUMPABLE to 1 on execve of non-setuid binaries so re-apply post-exec
    crate::sandbox::set_dumpable(false).map_err(|error| error.to_string())?;
    if crate::sandbox::is_dumpable().map_err(|error| error.to_string())? {
        return Err("renderer worker remained dumpable after PR_SET_DUMPABLE(0)".into());
    }
    if !enable_seccomp {
        return Ok(crate::sandbox::no_new_privs().unwrap_or(false));
    }
    crate::sandbox::renderer_seccomp_filter()
        .and_then(|filter| filter.install_all_threads())
        .map_err(|error| error.to_string())?;
    Ok(true)
}

#[cfg(target_os = "windows")]
fn apply_worker_sandbox(_enable_seccomp: bool) -> Result<bool, String> {
    // drop primary token to low integrity post-init before handling any untrusted page
    crate::sandbox::lower_current_process_integrity_to_low().map_err(|error| error.to_string())?;
    Ok(crate::sandbox::query_process_mitigations()
        .map(|status| status.no_child_process_creation && status.strict_handle_checks)
        .unwrap_or(false))
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn apply_worker_sandbox(_enable_seccomp: bool) -> Result<bool, String> {
    Ok(false)
}

struct SharedChannel {
    reader: std::cell::RefCell<BufReader<File>>,
    writer: std::cell::RefCell<BufWriter<File>>,
    next_resource_id: AtomicU64,
}

impl SharedChannel {
    fn new(reader: BufReader<File>, writer: BufWriter<File>) -> Self {
        Self {
            reader: std::cell::RefCell::new(reader),
            writer: std::cell::RefCell::new(writer),
            next_resource_id: AtomicU64::new(1),
        }
    }

    fn send_json<T: Serialize>(&self, value: &T) -> Result<(), IpcError> {
        let mut writer = self.writer.borrow_mut();
        write_json(&mut *writer, value)
    }

    fn send_frame(&self, tag: u8, payload: &[u8]) -> Result<(), IpcError> {
        let mut writer = self.writer.borrow_mut();
        write_frame(&mut *writer, tag, payload)
    }

    fn recv_frame(&self) -> Result<(u8, Vec<u8>), IpcError> {
        let mut reader = self.reader.borrow_mut();
        read_frame(&mut *reader)
    }
}

struct IpcResourceProvider {
    channel: Rc<SharedChannel>,
}

impl ResourceProvider for IpcResourceProvider {
    fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
        let id = self
            .channel
            .next_resource_id
            .fetch_add(1, Ordering::Relaxed);
        self.channel
            .send_json(&WorkerMessage::ResourceRequest {
                id,
                url: url.to_string(),
            })
            .map_err(|error| NavigationError::ResourceProvider(error.to_string()))?;
        let (tag, payload) = self
            .channel
            .recv_frame()
            .map_err(|error| NavigationError::ResourceProvider(error.to_string()))?;
        if tag != FRAME_RESOURCE {
            return Err(NavigationError::ResourceProvider(format!(
                "expected resource reply frame, got tag {tag}"
            )));
        }
        let (reply_id, reply) = decode_resource_reply(&payload)
            .map_err(|error| NavigationError::ResourceProvider(error.to_string()))?;
        if reply_id != id {
            return Err(NavigationError::ResourceProvider(format!(
                "resource reply id mismatch: expected {id}, got {reply_id}"
            )));
        }
        match reply {
            ResourceReply::NotFound => Ok(None),
            ResourceReply::Ok { mime_type, body } => Ok(Some(Resource::new(mime_type, body))),
            ResourceReply::Error(message) => Err(NavigationError::ResourceProvider(message)),
        }
    }
}

#[inline(never)]
fn recv_host_message(channel: &SharedChannel) -> Result<Option<HostMessage>, String> {
    let (tag, payload) = match channel.recv_frame() {
        Ok(frame) => frame,
        Err(IpcError::Disconnected(_)) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    if tag != FRAME_JSON {
        return Err(format!("unexpected host frame tag {tag}"));
    }
    let message = serde_json::from_slice(&payload)
        .map_err(|error| format!("invalid host message: {error}"))?;
    Ok(Some(message))
}

#[inline(never)]
fn worker_send_not_initialized(channel: &SharedChannel, request_id: u64) -> Result<(), String> {
    channel
        .send_json(&WorkerMessage::Error {
            request_id,
            detail: "renderer worker is not initialized".into(),
        })
        .map_err(|error| error.to_string())
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn worker_handle_init(
    channel: &Rc<SharedChannel>,
    width: f32,
    height: f32,
    scale: f32,
    see_through: bool,
    content_security_policy: Option<String>,
    locale: Option<String>,
    runtime_name: Option<String>,
    runtime_state: Option<String>,
    runtime_session: Option<String>,
) -> Box<EngineHost> {
    let provider = Rc::new(IpcResourceProvider {
        channel: channel.clone(),
    });
    let mut browser = Browser::with_resource_provider(ResourceBundle::default(), provider);
    browser.set_see_through(see_through);
    if let Some(policy) = content_security_policy {
        browser = browser.with_content_security_policy(policy);
    }
    if let Some(locale) = locale {
        browser = browser.with_locale(locale);
    }
    if let (Some(name), Some(state), Some(session)) = (runtime_name, runtime_state, runtime_session)
    {
        browser = browser.with_host_runtime_info(HostRuntimeInfo::new(name, state, session));
    }
    Box::new(EngineHost::with_scale(
        browser,
        Size { width, height },
        scale,
    ))
}

#[inline(never)]
fn worker_handle_navigate(
    host: &mut Option<Box<EngineHost>>,
    channel: &SharedChannel,
    request_id: u64,
    url: &str,
) -> Result<(), String> {
    let Some(engine) = host.as_deref_mut() else {
        return worker_send_not_initialized(channel, request_id);
    };
    let reply = match engine.navigate(url) {
        Ok(status) => WorkerMessage::Navigated {
            request_id,
            ok: true,
            status_text: status.to_string(),
            title: engine.title(),
            url: engine.browser().current_url().map(ToString::to_string),
            error: None,
            failure: engine.last_navigation_failure().map(|f| WireFailure {
                url: f.url.to_string(),
                status: f.status,
                detail: f.detail.clone(),
            }),
        },
        Err(error) => WorkerMessage::Navigated {
            request_id,
            ok: false,
            status_text: String::new(),
            title: engine.title(),
            url: engine.browser().current_url().map(ToString::to_string),
            error: Some(error.to_string()),
            failure: engine.last_navigation_failure().map(|f| WireFailure {
                url: f.url.to_string(),
                status: f.status,
                detail: f.detail.clone(),
            }),
        },
    };
    channel.send_json(&reply).map_err(|error| error.to_string())
}

#[inline(never)]
fn worker_handle_input(
    host: &mut Option<Box<EngineHost>>,
    channel: &SharedChannel,
    request_id: u64,
    event: WireInputEvent,
) -> Result<(), String> {
    let Some(engine) = host.as_deref_mut() else {
        return worker_send_not_initialized(channel, request_id);
    };
    let reply = match engine.input(event.into()) {
        Ok(result) => WorkerMessage::InputAck {
            request_id,
            handled: result.handled,
            tasks_run: result.tasks_run,
            frame_requested: result.frame_requested,
            error: None,
        },
        Err(error) => WorkerMessage::InputAck {
            request_id,
            handled: false,
            tasks_run: 0,
            frame_requested: false,
            error: Some(error.to_string()),
        },
    };
    channel.send_json(&reply).map_err(|error| error.to_string())
}

#[inline(never)]
fn worker_handle_render(
    host: &mut Option<Box<EngineHost>>,
    channel: &SharedChannel,
    request_id: u64,
) -> Result<(), String> {
    let Some(engine) = host.as_deref_mut() else {
        return worker_send_not_initialized(channel, request_id);
    };
    match engine.render() {
        Ok(Some(frame)) => {
            let rendered = RenderedFrame::from_engine(&frame);
            let encoded =
                encode_rgba_frame(request_id, &rendered).map_err(|error| error.to_string())?;
            channel
                .send_frame(FRAME_RGBA, &encoded)
                .map_err(|error| error.to_string())
        }
        Ok(None) => channel
            .send_json(&WorkerMessage::NoFrame { request_id })
            .map_err(|error| error.to_string()),
        Err(error) => channel
            .send_json(&WorkerMessage::Error {
                request_id,
                detail: error.to_string(),
            })
            .map_err(|error| error.to_string()),
    }
}

#[inline(never)]
fn worker_handle_a11y_tree(
    host: &Option<Box<EngineHost>>,
    channel: &SharedChannel,
    request_id: u64,
) -> Result<(), String> {
    let tree = host
        .as_deref()
        .and_then(|engine| engine.accessibility_tree())
        .map(|node| WireA11yNode::from_engine(&node));
    channel
        .send_json(&WorkerMessage::AccessibilityTree { request_id, tree })
        .map_err(|error| error.to_string())
}

#[inline(never)]
fn worker_handle_a11y_action(
    host: &mut Option<Box<EngineHost>>,
    channel: &SharedChannel,
    request_id: u64,
    action: WireA11yAction,
) -> Result<(), String> {
    let Some(engine) = host.as_deref_mut() else {
        return worker_send_not_initialized(channel, request_id);
    };
    let reply = match engine.perform_accessibility_action(action.into()) {
        Ok(handled) => WorkerMessage::AccessibilityActionAck {
            request_id,
            handled,
            error: None,
        },
        Err(error) => WorkerMessage::AccessibilityActionAck {
            request_id,
            handled: false,
            error: Some(error.to_string()),
        },
    };
    channel.send_json(&reply).map_err(|error| error.to_string())
}

#[inline(never)]
fn worker_handle_recovery(
    host: &mut Option<Box<EngineHost>>,
    channel: &SharedChannel,
    request_id: u64,
    status: u16,
    detail: &str,
) -> Result<(), String> {
    if let Some(engine) = host.as_deref_mut() {
        engine.browser_mut().show_recovery(status, detail);
        channel
            .send_json(&WorkerMessage::Recovered {
                request_id,
                status,
                title: engine.title(),
            })
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

// box EngineHost and outline command handlers so debug builds keep worker_loop's stack frame small
fn worker_loop(
    reader: BufReader<File>,
    writer: BufWriter<File>,
    sandboxed: bool,
) -> Result<(), String> {
    let channel = Rc::new(SharedChannel::new(reader, writer));
    channel
        .send_json(&WorkerMessage::Ready {
            pid: std::process::id(),
            sandboxed,
        })
        .map_err(|error| error.to_string())?;

    let mut host: Option<Box<EngineHost>> = None;

    while let Some(message) = recv_host_message(&channel)? {
        match message {
            HostMessage::Init {
                width,
                height,
                scale,
                see_through,
                content_security_policy,
                locale,
                runtime_name,
                runtime_state,
                runtime_session,
            } => {
                host = Some(worker_handle_init(
                    &channel,
                    width,
                    height,
                    scale,
                    see_through,
                    content_security_policy,
                    locale,
                    runtime_name,
                    runtime_state,
                    runtime_session,
                ));
            }
            HostMessage::Navigate { request_id, url } => {
                worker_handle_navigate(&mut host, &channel, request_id, &url)?;
            }
            HostMessage::Input { request_id, event } => {
                worker_handle_input(&mut host, &channel, request_id, event)?;
            }
            HostMessage::Render { request_id } => {
                worker_handle_render(&mut host, &channel, request_id)?;
            }
            HostMessage::AccessibilityTree { request_id } => {
                worker_handle_a11y_tree(&host, &channel, request_id)?;
            }
            HostMessage::AccessibilityAction { request_id, action } => {
                worker_handle_a11y_action(&mut host, &channel, request_id, action)?;
            }
            HostMessage::EmitEvent { name, payload } => {
                if let Some(engine) = host.as_mut() {
                    let _ = engine.emit_event(&name, &payload);
                }
            }
            HostMessage::ShowRecovery {
                request_id,
                status,
                detail,
            } => {
                worker_handle_recovery(&mut host, &channel, request_id, status, &detail)?;
            }
            HostMessage::Shutdown => {
                let _ = channel.send_json(&WorkerMessage::ShutdownAck);
                return Ok(());
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct RendererConfig {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub envs: Vec<(OsString, OsString)>,
    pub viewport: Size,
    pub scale: f32,
    pub see_through: bool,
    pub content_security_policy: Option<String>,
    pub locale: Option<String>,
    pub runtime_name: Option<String>,
    pub runtime_state: Option<String>,
    pub runtime_session: Option<String>,
    pub max_restarts: u8,
    pub allow_jit: bool,
}

impl RendererConfig {
    pub fn for_current_exe(viewport: Size) -> Result<Self, String> {
        let exe = std::env::current_exe()
            .map_err(|error| format!("could not resolve current executable: {error}"))?;
        Ok(Self {
            program: exe.into_os_string(),
            args: vec![OsString::from(WORKER_SWITCH)],
            envs: Vec::new(),
            viewport,
            scale: 1.0,
            see_through: false,
            content_security_policy: None,
            locale: None,
            runtime_name: Some(format!("Ceri {}", env!("CARGO_PKG_VERSION"))),
            runtime_state: Some("ready".to_string()),
            runtime_session: Some(format!("worker-{}", std::process::id())),
            max_restarts: 1,
            allow_jit: true,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrashReport {
    pub pid: u32,
    pub exit_code: Option<i32>,
    pub reason: String,
}

#[derive(Clone, Debug)]
pub struct RecoveryState {
    pub status: u16,
    pub url: String,
    pub detail: String,
    pub crashes: Vec<CrashReport>,
    pub frame: RenderedFrame,
    pub accessibility_tree: Option<WireA11yNode>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavigationOutcome {
    pub ok: bool,
    pub status_text: String,
    pub title: Option<String>,
    pub url: Option<String>,
    pub failure: Option<WireFailure>,
    pub recovered_from_crash: bool,
    pub in_recovery_page: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputOutcome {
    pub handled: bool,
    pub tasks_run: usize,
    pub frame_requested: bool,
    pub recovered_from_crash: bool,
    pub in_recovery_page: bool,
}

pub struct SandboxedRenderer {
    config: RendererConfig,
    broker: Arc<dyn HostResourceBroker>,
    child: Option<SandboxedChild>,
    reader: Option<BufReader<File>>,
    writer: Option<BufWriter<File>>,
    worker_sandboxed: bool,
    current_url: Option<String>,
    restarts: u8,
    crashes: Vec<CrashReport>,
    recovery: Option<RecoveryState>,
    next_request_id: u64,
}

impl SandboxedRenderer {
    pub fn spawn(
        config: RendererConfig,
        broker: Arc<dyn HostResourceBroker>,
    ) -> Result<Self, String> {
        let mut renderer = Self {
            config,
            broker,
            child: None,
            reader: None,
            writer: None,
            worker_sandboxed: false,
            current_url: None,
            restarts: 0,
            crashes: Vec::new(),
            recovery: None,
            next_request_id: 1,
        };
        renderer.start_worker()?;
        Ok(renderer)
    }

    // falls back directly to the engine recovery page if the worker cannot even launch
    pub fn spawn_or_recover(config: RendererConfig, broker: Arc<dyn HostResourceBroker>) -> Self {
        let mut renderer = Self {
            config,
            broker,
            child: None,
            reader: None,
            writer: None,
            worker_sandboxed: false,
            current_url: None,
            restarts: 0,
            crashes: Vec::new(),
            recovery: None,
            next_request_id: 1,
        };
        if let Err(error) = renderer.start_worker() {
            renderer.crashes.push(CrashReport {
                pid: 0,
                exit_code: None,
                reason: error.clone(),
            });
            renderer.enter_recovery(&error);
        }
        renderer
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(SandboxedChild::id)
    }

    pub fn child(&self) -> Option<&SandboxedChild> {
        self.child.as_ref()
    }

    pub fn worker_sandboxed(&self) -> bool {
        self.worker_sandboxed
    }

    pub fn restarts(&self) -> u8 {
        self.restarts
    }

    pub fn crashes(&self) -> &[CrashReport] {
        &self.crashes
    }

    pub fn is_in_recovery(&self) -> bool {
        self.recovery.is_some()
    }

    pub fn recovery(&self) -> Option<&RecoveryState> {
        self.recovery.as_ref()
    }

    // non-blocking process health check; transitions to restart or recovery if the worker died
    pub fn check_alive(&mut self) -> Option<CrashReport> {
        let pid = self.child.as_ref()?.id();
        match self.child.as_mut()?.try_wait() {
            Ok(Some(code)) => {
                // clear child immediately once reaped so we never signal a reused pid
                self.child = None;
                let report = CrashReport {
                    pid,
                    exit_code: Some(code),
                    reason: format!("renderer process {pid} exited unexpectedly (code {code})"),
                };
                self.reap_and_handle(report.clone());
                Some(report)
            }
            Ok(None) => None,
            Err(error) => {
                let report = CrashReport {
                    pid,
                    exit_code: None,
                    reason: error.to_string(),
                };
                self.reap_and_handle(report.clone());
                Some(report)
            }
        }
    }

    // kills the live worker process without entering intentional shutdown, used for crash testing
    pub fn terminate_child(&mut self) -> Result<(), crate::sandbox::SandboxError> {
        if let Some(child) = self.child.as_mut() {
            child.kill()?;
        }
        Ok(())
    }

    pub fn navigate(&mut self, url: &str) -> Result<NavigationOutcome, String> {
        self.current_url = Some(url.to_string());
        if let Some(recovery) = &self.recovery {
            return Ok(NavigationOutcome {
                ok: false,
                status_text: format!("{} recovery", recovery.status),
                title: recovery.frame.title.clone(),
                url: Some(recovery.url.clone()),
                failure: Some(WireFailure {
                    url: recovery.url.clone(),
                    status: recovery.status,
                    detail: recovery.detail.clone(),
                }),
                recovered_from_crash: false,
                in_recovery_page: true,
            });
        }
        let mut recovered_from_crash = false;
        loop {
            let request_id = self.next_id();
            match self.send_and_recv_json(&HostMessage::Navigate {
                request_id,
                url: url.to_string(),
            }) {
                Ok(WorkerMessage::Navigated {
                    request_id: reply_id,
                    ok,
                    status_text,
                    title,
                    url: final_url,
                    failure,
                    ..
                }) if reply_id == request_id => {
                    return Ok(NavigationOutcome {
                        ok,
                        status_text,
                        title,
                        url: final_url,
                        failure,
                        recovered_from_crash,
                        in_recovery_page: false,
                    });
                }
                Ok(other) => {
                    if !self.handle_crash(format!("unexpected navigate reply: {other:?}")) {
                        return Ok(self.recovery_navigation_outcome());
                    }
                    recovered_from_crash = true;
                }
                Err(error) => {
                    if !self.handle_crash(error.to_string()) {
                        return Ok(self.recovery_navigation_outcome());
                    }
                    recovered_from_crash = true;
                }
            }
        }
    }

    pub fn input(&mut self, event: WireInputEvent) -> Result<InputOutcome, String> {
        if let WireInputEvent::Resize { width, height } = event {
            self.config.viewport = Size { width, height };
        }
        if let WireInputEvent::ScaleChanged(scale) = event {
            self.config.scale = scale;
        }
        if self.recovery.is_some() {
            return Ok(InputOutcome {
                handled: false,
                tasks_run: 0,
                frame_requested: false,
                recovered_from_crash: false,
                in_recovery_page: true,
            });
        }
        let mut recovered_from_crash = false;
        loop {
            let request_id = self.next_id();
            match self.send_and_recv_json(&HostMessage::Input {
                request_id,
                event: event.clone(),
            }) {
                Ok(WorkerMessage::InputAck {
                    request_id: reply_id,
                    handled,
                    tasks_run,
                    frame_requested,
                    ..
                }) if reply_id == request_id => {
                    return Ok(InputOutcome {
                        handled,
                        tasks_run,
                        frame_requested,
                        recovered_from_crash,
                        in_recovery_page: false,
                    });
                }
                Ok(other) => {
                    if !self.handle_crash(format!("unexpected input reply: {other:?}")) {
                        return Ok(InputOutcome {
                            handled: false,
                            tasks_run: 0,
                            frame_requested: true,
                            recovered_from_crash: false,
                            in_recovery_page: true,
                        });
                    }
                    recovered_from_crash = true;
                }
                Err(error) => {
                    if !self.handle_crash(error.to_string()) {
                        return Ok(InputOutcome {
                            handled: false,
                            tasks_run: 0,
                            frame_requested: true,
                            recovered_from_crash: false,
                            in_recovery_page: true,
                        });
                    }
                    recovered_from_crash = true;
                }
            }
        }
    }

    pub fn render(&mut self) -> Result<Option<RenderedFrame>, String> {
        if let Some(recovery) = &self.recovery {
            return Ok(Some(recovery.frame.clone()));
        }
        loop {
            let request_id = self.next_id();
            match self.send_and_recv_render(request_id) {
                Ok(frame) => return Ok(frame),
                Err(error) => {
                    if !self.handle_crash(error.to_string()) {
                        return Ok(self.recovery.as_ref().map(|r| r.frame.clone()));
                    }
                }
            }
        }
    }

    pub fn accessibility_tree(&mut self) -> Result<Option<WireA11yNode>, String> {
        if let Some(recovery) = &self.recovery {
            return Ok(recovery.accessibility_tree.clone());
        }
        loop {
            let request_id = self.next_id();
            match self.send_and_recv_json(&HostMessage::AccessibilityTree { request_id }) {
                Ok(WorkerMessage::AccessibilityTree {
                    request_id: reply_id,
                    tree,
                }) if reply_id == request_id => return Ok(tree),
                Ok(other) => {
                    if !self.handle_crash(format!("unexpected a11y reply: {other:?}")) {
                        return Ok(self
                            .recovery
                            .as_ref()
                            .and_then(|r| r.accessibility_tree.clone()));
                    }
                }
                Err(error) => {
                    if !self.handle_crash(error.to_string()) {
                        return Ok(self
                            .recovery
                            .as_ref()
                            .and_then(|r| r.accessibility_tree.clone()));
                    }
                }
            }
        }
    }

    pub fn shutdown(&mut self) {
        let already_exited = self
            .child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))));
        if !already_exited && let Some(writer) = self.writer.as_mut() {
            let _ = write_json(writer, &HostMessage::Shutdown);
        }
        // drop pipes immediately so a hung worker never blocks host shutdown or Drop
        self.writer = None;
        self.reader = None;
        if let Some(mut child) = self.child.take() {
            if already_exited {
                return;
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(150);
            while std::time::Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        id
    }

    fn build_command(&self) -> SandboxedCommand {
        let mut cmd = SandboxedCommand::new(&self.config.program);
        cmd.args(&self.config.args);
        cmd.clear_env(true);
        cmd.envs(self.config.envs.iter().cloned());
        cmd.ipc_pipes(true);
        #[cfg(target_os = "windows")]
        {
            cmd.restricted_token(crate::sandbox::RestrictedTokenConfig::worker_initial_token())
                .job_limits(crate::sandbox::JobLimits::renderer_default())
                .mitigations(crate::sandbox::MitigationPolicy::renderer_default(
                    self.config.allow_jit,
                ));
        }
        #[cfg(target_os = "linux")]
        {
            cmd.no_new_privs(true).dumpable(false).resource_limits(
                crate::sandbox::ResourceLimits {
                    core_bytes: Some(0),
                    max_open_files: Some(256),
                    address_space_bytes: None,
                    max_processes: None,
                },
            );
        }
        cmd
    }

    fn start_worker(&mut self) -> Result<(), String> {
        // reaps child automatically if any early handshake step returns an error
        struct ChildGuard(Option<SandboxedChild>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take()
                    && !matches!(child.try_wait(), Ok(Some(_)))
                {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        let cmd = self.build_command();
        let mut guard = ChildGuard(Some(cmd.spawn().map_err(|error| error.to_string())?));
        let (read_pipe, write_pipe) = guard
            .0
            .as_mut()
            .expect("child present")
            .take_ipc()
            .ok_or_else(|| "sandboxed child did not expose ipc pipes".to_string())?;
        let mut reader = BufReader::new(read_pipe);
        let mut writer = BufWriter::new(write_pipe);

        let (tag, payload) = read_frame(&mut reader).map_err(|error| error.to_string())?;
        if tag != FRAME_JSON {
            return Err(format!("expected worker Ready frame, got tag {tag}"));
        }
        let ready: WorkerMessage = serde_json::from_slice(&payload)
            .map_err(|error| format!("invalid worker Ready payload: {error}"))?;
        let WorkerMessage::Ready { sandboxed, .. } = ready else {
            return Err(format!("expected worker Ready message, got {ready:?}"));
        };

        write_json(
            &mut writer,
            &HostMessage::Init {
                width: self.config.viewport.width,
                height: self.config.viewport.height,
                scale: self.config.scale,
                see_through: self.config.see_through,
                content_security_policy: self.config.content_security_policy.clone(),
                locale: self.config.locale.clone(),
                runtime_name: self.config.runtime_name.clone(),
                runtime_state: self.config.runtime_state.clone(),
                runtime_session: self.config.runtime_session.clone(),
            },
        )
        .map_err(|error| error.to_string())?;

        self.child = guard.0.take();
        self.reader = Some(reader);
        self.writer = Some(writer);
        self.worker_sandboxed = sandboxed;
        Ok(())
    }

    fn send_and_recv_json(&mut self, msg: &HostMessage) -> Result<WorkerMessage, IpcError> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| IpcError::Disconnected("no active renderer pipe".into()))?;
        write_json(writer, msg)?;
        loop {
            let (tag, payload) = self.read_next_frame()?;
            if tag != FRAME_JSON {
                return Err(IpcError::Protocol(format!(
                    "expected json reply frame, got tag {tag}"
                )));
            }
            let reply: WorkerMessage = serde_json::from_slice(&payload)
                .map_err(|error| IpcError::Protocol(error.to_string()))?;
            if let WorkerMessage::ResourceRequest { id, url } = reply {
                self.answer_resource(id, &url)?;
                continue;
            }
            return Ok(reply);
        }
    }

    fn send_and_recv_render(&mut self, request_id: u64) -> Result<Option<RenderedFrame>, IpcError> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| IpcError::Disconnected("no active renderer pipe".into()))?;
        write_json(writer, &HostMessage::Render { request_id })?;
        loop {
            let (tag, payload) = self.read_next_frame()?;
            match tag {
                FRAME_RGBA => {
                    let (reply_id, frame) = decode_rgba_frame(&payload)?;
                    if reply_id != request_id {
                        return Err(IpcError::Protocol(format!(
                            "render frame id mismatch: expected {request_id}, got {reply_id}"
                        )));
                    }
                    return Ok(Some(frame));
                }
                FRAME_JSON => {
                    let reply: WorkerMessage = serde_json::from_slice(&payload)
                        .map_err(|error| IpcError::Protocol(error.to_string()))?;
                    match reply {
                        WorkerMessage::ResourceRequest { id, url } => {
                            self.answer_resource(id, &url)?;
                        }
                        WorkerMessage::NoFrame {
                            request_id: reply_id,
                        } if reply_id == request_id => return Ok(None),
                        WorkerMessage::Error { detail, .. } => {
                            return Err(IpcError::Protocol(detail));
                        }
                        other => {
                            return Err(IpcError::Protocol(format!(
                                "unexpected reply during render: {other:?}"
                            )));
                        }
                    }
                }
                other => {
                    return Err(IpcError::Protocol(format!(
                        "unexpected frame tag {other} during render"
                    )));
                }
            }
        }
    }

    fn read_next_frame(&mut self) -> Result<(u8, Vec<u8>), IpcError> {
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| IpcError::Disconnected("no active renderer pipe".into()))?;
        read_frame(reader)
    }

    fn answer_resource(&mut self, id: u64, url: &str) -> Result<(), IpcError> {
        let reply = self.broker.resolve(url);
        let encoded = encode_resource_reply(id, &reply);
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| IpcError::Disconnected("no active renderer pipe".into()))?;
        write_frame(writer, FRAME_RESOURCE, &encoded)
    }

    // returns true if the worker was cleanly restarted, false when transitioned to recovery page
    fn handle_crash(&mut self, reason: String) -> bool {
        let (pid, exit_code) = if let Some(mut child) = self.child.take() {
            let pid = child.id();
            let code = match child.try_wait() {
                Ok(Some(code)) => Some(code),
                _ => {
                    let _ = child.kill();
                    child.wait().ok()
                }
            };
            (pid, code)
        } else {
            (0, None)
        };
        let report = CrashReport {
            pid,
            exit_code,
            reason,
        };
        self.reap_and_handle(report)
    }

    fn reap_and_handle(&mut self, report: CrashReport) -> bool {
        self.writer = None;
        self.reader = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let detail = report.reason.clone();
        self.crashes.push(report);
        if self.restarts < self.config.max_restarts {
            self.restarts = self.restarts.saturating_add(1);
            if self.start_worker().is_ok() {
                if let Some(url) = self.current_url.clone() {
                    let req = self.next_id();
                    if let Err(nav_err) = self.send_and_recv_json(&HostMessage::Navigate {
                        request_id: req,
                        url,
                    }) {
                        let nav_reason = nav_err.to_string();
                        let (restarted_pid, restarted_code) =
                            if let Some(mut child) = self.child.take() {
                                let pid = child.id();
                                let code = match child.try_wait() {
                                    Ok(Some(code)) => Some(code),
                                    _ => {
                                        let _ = child.kill();
                                        child.wait().ok()
                                    }
                                };
                                (pid, code)
                            } else {
                                (0, None)
                            };
                        self.crashes.push(CrashReport {
                            pid: restarted_pid,
                            exit_code: restarted_code,
                            reason: nav_reason.clone(),
                        });
                        self.enter_recovery(&nav_reason);
                        return false;
                    }
                }
                return true;
            }
        }
        self.enter_recovery(&detail);
        false
    }

    fn enter_recovery(&mut self, detail: &str) {
        self.writer = None;
        self.reader = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let url = self
            .current_url
            .clone()
            .unwrap_or_else(|| format!("{APP_ORIGIN}/"));
        let summary = format!(
            "sandboxed renderer stopped after {} crash(es): {detail}",
            self.crashes.len().max(1)
        );
        let viewport = self.config.viewport;
        let scale = self.config.scale;
        let see_through = self.config.see_through;
        let summary_for_thread = summary.clone();
        let (frame, tree) = std::thread::Builder::new()
            .name("ceri-recovery".to_string())
            .stack_size(ENGINE_STACK)
            .spawn(move || {
                let _allocator = ceri_engine::enter_engine_allocator();
                let mut browser = Browser::new(ResourceBundle::default());
                browser.set_see_through(see_through);
                browser.show_recovery(500, &summary_for_thread);
                let mut host = EngineHost::with_scale(browser, viewport, scale);
                let frame = host
                    .render()
                    .ok()
                    .flatten()
                    .map(|f| RenderedFrame::from_engine(&f))
                    .unwrap_or_else(|| RenderedFrame {
                        sequence: 1,
                        viewport,
                        scale,
                        width: (viewport.width * scale).round().max(1.0) as u32,
                        height: (viewport.height * scale).round().max(1.0) as u32,
                        background: [248, 250, 252],
                        fullscreen: false,
                        title: Some("Recovery".to_string()),
                        rgba: vec![
                            248;
                            (viewport.width * scale).round().max(1.0) as usize
                                * (viewport.height * scale).round().max(1.0) as usize
                                * 4
                        ],
                    });
                let tree = host
                    .accessibility_tree()
                    .map(|node| WireA11yNode::from_engine(&node));
                (frame, tree)
            })
            .ok()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_else(|| {
                (
                    RenderedFrame {
                        sequence: 1,
                        viewport,
                        scale,
                        width: 1,
                        height: 1,
                        background: [248, 250, 252],
                        fullscreen: false,
                        title: Some("Recovery".to_string()),
                        rgba: vec![248, 250, 252, 255],
                    },
                    None,
                )
            });

        self.recovery = Some(RecoveryState {
            status: 500,
            url,
            detail: summary,
            crashes: self.crashes.clone(),
            frame,
            accessibility_tree: tree,
        });
    }

    fn recovery_navigation_outcome(&self) -> NavigationOutcome {
        let recovery = self.recovery.as_ref().expect("recovery state installed");
        NavigationOutcome {
            ok: false,
            status_text: format!("{} recovery", recovery.status),
            title: recovery.frame.title.clone(),
            url: Some(recovery.url.clone()),
            failure: Some(WireFailure {
                url: recovery.url.clone(),
                status: recovery.status,
                detail: recovery.detail.clone(),
            }),
            recovered_from_crash: false,
            in_recovery_page: true,
        }
    }
}

impl Drop for SandboxedRenderer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const TEST_WORKER_ENV: &str = "CERI_TEST_RENDERER_WORKER";
    const TEST_WORKER_HANG_ENV: &str = "CERI_TEST_RENDERER_HANG";
    const TEST_WORKER_BAD_HANDSHAKE_ENV: &str = "CERI_TEST_RENDERER_BAD_HANDSHAKE";

    fn test_worker_config(viewport: Size) -> RendererConfig {
        let exe = std::env::current_exe().expect("test executable");
        RendererConfig {
            program: exe.into_os_string(),
            args: vec![
                OsString::from("--exact"),
                OsString::from("renderer::tests::sandboxed_worker_child_entry"),
                OsString::from("--ignored"),
                OsString::from("--nocapture"),
            ],
            envs: vec![(OsString::from(TEST_WORKER_ENV), OsString::from("1"))],
            viewport,
            scale: 1.0,
            see_through: false,
            content_security_policy: None,
            locale: None,
            runtime_name: Some("Ceri Test".into()),
            runtime_state: Some("ready".into()),
            runtime_session: Some("test-session".into()),
            max_restarts: 1,
            allow_jit: true,
        }
    }

    // invoked only as the sandboxed child process by integration tests below
    #[test]
    #[ignore]
    fn sandboxed_worker_child_entry() {
        if std::env::var_os(TEST_WORKER_ENV).is_none() {
            return;
        }
        let (reader, writer) =
            crate::sandbox::open_inherited_ipc().expect("child must inherit ipc pipes");
        if std::env::var_os(TEST_WORKER_BAD_HANDSHAKE_ENV).is_some() {
            // write garbage json payload after valid tag then sleep so parent must reap on error
            let mut w = BufWriter::new(writer);
            let _ = write_frame(&mut w, FRAME_JSON, b"{not-json");
            std::thread::sleep(std::time::Duration::from_secs(30));
            return;
        }
        if std::env::var_os(TEST_WORKER_HANG_ENV).is_some() {
            // complete Ready + Init handshake, then ignore Shutdown to simulate a hung page loop
            let mut r = BufReader::new(reader);
            let mut w = BufWriter::new(writer);
            let _ = write_json(
                &mut w,
                &WorkerMessage::Ready {
                    pid: std::process::id(),
                    sandboxed: true,
                },
            );
            let _ = read_frame(&mut r);
            std::thread::sleep(std::time::Duration::from_secs(30));
            return;
        }
        run_worker_on_pipes(reader, writer, true).expect("worker loop should finish cleanly");
    }

    #[test]
    fn framed_json_binary_rgba_and_resource_codecs_roundtrip_and_reject_corrupt_frames() {
        let mut wire = Vec::new();
        let frame = RenderedFrame {
            sequence: 7,
            viewport: Size {
                width: 4.0,
                height: 2.0,
            },
            scale: 1.5,
            width: 2,
            height: 2,
            background: [12, 34, 56],
            fullscreen: true,
            title: Some("Sandboxed".into()),
            rgba: vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ],
        };
        let encoded = encode_rgba_frame(99, &frame).expect("encode rgba");
        write_frame(&mut wire, FRAME_RGBA, &encoded).expect("write rgba frame");

        let reply = ResourceReply::Ok {
            mime_type: "text/css".into(),
            body: b"body{color:red}".to_vec(),
        };
        let encoded_res = encode_resource_reply(42, &reply);
        write_frame(&mut wire, FRAME_RESOURCE, &encoded_res).expect("write resource frame");

        let mut cursor = Cursor::new(wire);
        let (tag1, body1) = read_frame(&mut cursor).expect("read rgba frame");
        assert_eq!(tag1, FRAME_RGBA);
        let (req_id, decoded) = decode_rgba_frame(&body1).expect("decode rgba");
        assert_eq!(req_id, 99);
        assert_eq!(decoded, frame);

        let (tag2, body2) = read_frame(&mut cursor).expect("read resource frame");
        assert_eq!(tag2, FRAME_RESOURCE);
        let (res_id, decoded_res) = decode_resource_reply(&body2).expect("decode resource");
        assert_eq!(res_id, 42);
        assert_eq!(decoded_res, reply);

        // reject unknown tag, oversized frame, and truncated payload
        let bad_tag = [99u8, 0, 0, 0, 0, 0, 0, 0];
        assert!(matches!(
            read_frame(&mut Cursor::new(bad_tag)),
            Err(IpcError::Protocol(_))
        ));
        let huge = [FRAME_JSON, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0x7F];
        assert!(matches!(
            read_frame(&mut Cursor::new(huge)),
            Err(IpcError::Protocol(_))
        ));
        let truncated = [FRAME_JSON, 0, 0, 0, 10, 0, 0, 0, b'{', b'}'];
        assert!(matches!(
            read_frame(&mut Cursor::new(truncated)),
            Err(IpcError::Disconnected(_))
        ));
    }

    #[test]
    fn sandboxed_renderer_renders_handles_input_restarts_once_and_falls_back_to_recovery() {
        let html = r#"<!doctype html><title>Isolated</title>
            <link rel="stylesheet" href="/style.css">
            <body>
                <button id="go">Flip</button>
                <p id="status">initial</p>
                <script src="/app.js"></script>
            </body>"#;
        let css = "body { margin: 0; background: #102030; } #go { display: block; width: 120px; height: 40px; }";
        let js = "document.getElementById('go').onclick = () => { \
                  document.body.style.background = '#e03020'; \
                  document.getElementById('status').textContent = 'flipped'; \
                  document.title = 'Flipped'; };";

        let broker = Arc::new(
            MapBroker::new()
                .insert("/", "text/html; charset=utf-8", html.as_bytes().to_vec())
                .insert(
                    "/style.css",
                    "text/css; charset=utf-8",
                    css.as_bytes().to_vec(),
                )
                .insert(
                    "/app.js",
                    "text/javascript; charset=utf-8",
                    js.as_bytes().to_vec(),
                ),
        );

        let config = test_worker_config(Size {
            width: 320.0,
            height: 200.0,
        });
        let mut renderer =
            SandboxedRenderer::spawn(config, broker).expect("sandboxed renderer should spawn");
        let first_pid = renderer.pid().expect("live worker pid");
        assert!(first_pid > 0);
        assert!(
            renderer.worker_sandboxed(),
            "worker must run inside sandbox"
        );

        // verify platform sandbox enforcement on the live worker process
        #[cfg(target_os = "windows")]
        {
            let child = renderer.child().expect("child handle");
            let limits = child
                .job()
                .expect("job handle")
                .query_limits()
                .expect("query job limits");
            assert_eq!(limits, crate::sandbox::JobLimits::renderer_default());
            let mit = child.query_mitigations().expect("query mitigations");
            assert!(mit.no_child_process_creation);
            assert!(mit.strict_handle_checks);
            assert!(mit.disable_extension_points);
            assert_eq!(
                child.integrity_rid().expect("query worker integrity rid"),
                crate::sandbox::SECURITY_MANDATORY_LOW_RID
            );
        }
        #[cfg(target_os = "linux")]
        {
            let status = std::fs::read_to_string(format!("/proc/{first_pid}/status"))
                .expect("read worker /proc status");
            assert!(
                status.contains("NoNewPrivs:\t1"),
                "expected NoNewPrivs=1 in:\n{status}"
            );
            assert!(
                status.contains("Seccomp:\t2"),
                "expected Seccomp=2 (filter mode) in:\n{status}"
            );
            // non-dumpable process hides /proc/<pid>/mem from same-uid non-root processes
            unsafe extern "C" {
                fn geteuid() -> u32;
            }
            if unsafe { geteuid() } != 0 {
                let err = std::fs::File::open(format!("/proc/{first_pid}/mem"))
                    .expect_err("non-dumpable worker /proc/<pid>/mem must deny same-uid open");
                assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
            }
        }

        // navigate through ipc-brokered resources and render initial binary rgba frame
        let nav = renderer
            .navigate("https://app.ceri.invalid/")
            .expect("navigate");
        assert!(nav.ok);
        assert_eq!(nav.title.as_deref(), Some("Isolated"));
        assert!(!nav.in_recovery_page);

        let frame1 = renderer
            .render()
            .expect("render initial")
            .expect("initial frame");
        assert_eq!((frame1.width, frame1.height), (320, 200));
        // bottom-right corner reflects initial #102030 body background
        let corner = ((190 * 320) + 300) * 4;
        assert_eq!(&frame1.rgba[corner..corner + 3], &[0x10, 0x20, 0x30]);

        // click the button over ipc -> script mutates background and title
        let _ = renderer
            .input(WireInputEvent::PointerDown {
                x: 40.0,
                y: 20.0,
                button: WirePointerButton::Primary,
            })
            .expect("pointer down");
        let _ = renderer
            .input(WireInputEvent::PointerUp {
                x: 40.0,
                y: 20.0,
                button: WirePointerButton::Primary,
            })
            .expect("pointer up");
        let click = renderer
            .input(WireInputEvent::Click { x: 40.0, y: 20.0 })
            .expect("click");
        assert!(click.handled);

        let frame2 = renderer
            .render()
            .expect("render after click")
            .expect("updated frame");
        assert_eq!(frame2.title.as_deref(), Some("Flipped"));
        assert_eq!(&frame2.rgba[corner..corner + 3], &[0xe0, 0x30, 0x20]);

        let tree = renderer
            .accessibility_tree()
            .expect("a11y tree")
            .expect("tree present");
        assert!(tree.contains_text("flipped"));

        // crash #1: terminate the live worker and verify automatic crash detection + restart
        renderer.terminate_child().expect("kill first worker");
        let after_restart = renderer
            .render()
            .expect("render across crash")
            .expect("frame from restarted worker");
        assert_eq!(renderer.restarts(), 1);
        assert_eq!(renderer.crashes().len(), 1);
        assert_eq!(renderer.crashes()[0].pid, first_pid);
        assert!(!renderer.is_in_recovery());
        let second_pid = renderer.pid().expect("restarted worker pid");
        assert_ne!(second_pid, first_pid);
        assert_eq!(after_restart.title.as_deref(), Some("Isolated"));
        assert_eq!(&after_restart.rgba[corner..corner + 3], &[0x10, 0x20, 0x30]);

        // crash #2: kill the restarted worker -> must stop restarting and show recovery page
        renderer.terminate_child().expect("kill second worker");
        let recovery_frame = renderer
            .render()
            .expect("render recovery fallback")
            .expect("recovery frame");
        assert!(renderer.is_in_recovery());
        assert_eq!(renderer.restarts(), 1);
        assert_eq!(renderer.crashes().len(), 2);
        assert_eq!(renderer.crashes()[1].pid, second_pid);
        assert!(renderer.pid().is_none());

        let recovery = renderer.recovery().expect("recovery state");
        assert_eq!(recovery.status, 500);
        assert!(recovery.detail.contains("2 crash(es)"));
        assert_eq!((recovery_frame.width, recovery_frame.height), (320, 200));
        assert!(
            recovery
                .accessibility_tree
                .as_ref()
                .is_some_and(|t| t.contains_text("2 crash(es)")),
            "recovery page accessibility tree should surface crash diagnostic"
        );
    }

    #[test]
    fn spawn_failure_falls_back_immediately_to_recovery_page() {
        let mut config = test_worker_config(Size {
            width: 240.0,
            height: 160.0,
        });
        config.program = OsString::from("/nonexistent-ceri-worker-binary-xyz");
        let mut renderer = SandboxedRenderer::spawn_or_recover(config, Arc::new(MapBroker::new()));
        assert!(renderer.is_in_recovery());
        assert_eq!(renderer.crashes().len(), 1);
        let nav = renderer
            .navigate("https://app.ceri.invalid/")
            .expect("recovery nav");
        assert!(nav.in_recovery_page);
        let frame = renderer
            .render()
            .expect("recovery render")
            .expect("recovery frame");
        assert_eq!((frame.width, frame.height), (240, 160));
    }

    #[test]
    fn shutdown_kills_hung_worker_within_bounded_timeout() {
        let mut config = test_worker_config(Size {
            width: 120.0,
            height: 80.0,
        });
        config
            .envs
            .push((OsString::from(TEST_WORKER_HANG_ENV), OsString::from("1")));
        let mut renderer = SandboxedRenderer::spawn(config, Arc::new(MapBroker::new()))
            .expect("hung test worker should finish Ready handshake");
        let start = std::time::Instant::now();
        renderer.shutdown();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "shutdown must bound wait and kill hung worker instead of blocking (elapsed={:?})",
            start.elapsed()
        );
        assert!(renderer.pid().is_none());
    }

    #[test]
    fn early_handshake_failure_reaps_child_without_blocking() {
        let mut config = test_worker_config(Size {
            width: 120.0,
            height: 80.0,
        });
        config.envs.push((
            OsString::from(TEST_WORKER_BAD_HANDSHAKE_ENV),
            OsString::from("1"),
        ));
        let start = std::time::Instant::now();
        let err = SandboxedRenderer::spawn(config, Arc::new(MapBroker::new()))
            .err()
            .expect("malformed Ready payload must fail spawn");
        assert!(
            err.contains("invalid worker Ready payload"),
            "unexpected error: {err}"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "handshake failure must kill and reap worker promptly"
        );
    }
}
