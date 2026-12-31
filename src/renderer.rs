// out-of-process sandboxed renderer worker with framed binary/json ipc, crash detection,
// bounded restart, and engine-owned recovery page fallback

use crate::assets::{AssetOrigin, AssetRoute, RequestTarget};
use crate::sandbox::{SandboxedChild, SandboxedCommand};
#[cfg(feature = "webcodecs")]
use crate::video::DesktopVideo;
use ceri_engine::{
    APP_ORIGIN, AccessibilityAction, AccessibilityNode, AppUrl, Browser, Capabilities, CommandCall,
    CommandError, CommandReply, CommandResult, CommandRouter, ENGINE_STACK, EncodedChunkKind,
    EncodedVideoChunk, EngineHost, GpuAdapterOptions, GpuBindGroupDescriptor, GpuBindGroupEntry,
    GpuBindingResource, GpuBufferDescriptor, GpuBufferUsage, GpuComputePipelineDescriptor,
    GpuShaderSource, Grant, HardwareAcceleration, HostBridge, HostGpu, HostImageDecoder,
    HostRuntimeInfo, ImageDecodeOptions, ImageDecoderConfig, InputEvent, KeyModifiers, MediaBytes,
    NavigationError, PointerButton, PrintOptions, Resource, ResourceBundle, ResourceProvider,
    ScriptDialogs, Size, VideoDecoderConfig, VideoDecoderQueue, mime_type_for, png_from_rgba,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

pub const WORKER_SWITCH: &str = "--ceri-renderer-worker";
pub const SANDBOXED_RENDERER_SWITCH: &str = "ceri-sandboxed-renderer";
pub const DEFAULT_MAX_WINDOWS: usize = 16;

const FRAME_JSON: u8 = 1;
const FRAME_RGBA: u8 = 2;
const FRAME_RESOURCE: u8 = 3;
const FRAME_RGBA_DELTA: u8 = 4;
const FRAME_COMMAND: u8 = 5;
const FRAME_RENDER_REQ: u8 = 6;
const FRAME_SERVICE_REQ: u8 = 7;
const FRAME_SERVICE_RESP: u8 = 8;
const HEADER_LEN: usize = 8;
const IPC_PIPE_BUF_SIZE: usize = 256 * 1024;

const SERVICE_IMAGE_DECODE: u8 = 1;
const SERVICE_GPU_COMPUTE: u8 = 2;
const SERVICE_VIDEO_DECODE: u8 = 3;
const SERVICE_PRINT_PDF: u8 = 4;
const SERVICE_HEADER_LEN: usize = 24;

const MAX_JSON_FRAME: usize = 4 * 1024 * 1024;
const MAX_BINARY_FRAME: usize = 64 * 1024 * 1024;
const MAX_SERVICE_META_BYTES: usize = 1024 * 1024;
const MAX_IMAGE_IPC_BYTES: usize = 16 * 1024 * 1024;
const MAX_GPU_IPC_BYTES: usize = 8 * 1024 * 1024;
const MAX_GPU_WGSL_BYTES: usize = 64 * 1024;
const MAX_VIDEO_IPC_BYTES: usize = 16 * 1024 * 1024;
const MAX_PRINT_IPC_PDF_BYTES: usize = 32 * 1024 * 1024;
const MAX_DIMENSION: u32 = 16_384;
const MAX_DELTA_RECTS: usize = 64;
const MAX_TITLE_BYTES: usize = 64 * 1024;
const MAX_COMMAND_HEADERS: usize = 128;
const MAX_CALLBACKS_PER_REQUEST: usize = 1024;
const MAX_QUEUED_PAGE_EVENTS: usize = 256;
const MIN_STAGING_KEEP_BYTES: usize = 256 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

const RESOURCE_NOT_FOUND: u8 = 0;
const RESOURCE_OK: u8 = 1;
const RESOURCE_ERROR: u8 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IpcError {
    Disconnected(String),
    Protocol(String),
    Timeout(String),
    Io(String),
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disconnected(detail) => write!(f, "renderer ipc disconnected: {detail}"),
            Self::Protocol(detail) => write!(f, "renderer ipc protocol error: {detail}"),
            Self::Timeout(detail) => write!(f, "renderer ipc timeout: {detail}"),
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

fn frame_size_limit(tag: u8) -> Result<usize, IpcError> {
    match tag {
        FRAME_JSON => Ok(MAX_JSON_FRAME),
        FRAME_RENDER_REQ => Ok(8),
        FRAME_RGBA | FRAME_RESOURCE | FRAME_RGBA_DELTA | FRAME_COMMAND | FRAME_SERVICE_REQ
        | FRAME_SERVICE_RESP => Ok(MAX_BINARY_FRAME),
        other => Err(IpcError::Protocol(format!("unknown ipc frame tag {other}"))),
    }
}

fn service_blob_limit(kind: u8, is_response: bool) -> Result<usize, IpcError> {
    match (kind, is_response) {
        (SERVICE_IMAGE_DECODE, false) => Ok(MAX_IMAGE_IPC_BYTES),
        (SERVICE_IMAGE_DECODE, true) => Ok(MAX_BINARY_FRAME - MAX_SERVICE_META_BYTES - 64),
        (SERVICE_GPU_COMPUTE, _) => Ok(MAX_GPU_IPC_BYTES),
        (SERVICE_VIDEO_DECODE, false) => Ok(MAX_VIDEO_IPC_BYTES),
        (SERVICE_VIDEO_DECODE, true) => Ok(MAX_BINARY_FRAME - MAX_SERVICE_META_BYTES - 64),
        (SERVICE_PRINT_PDF, false) => Ok(0),
        (SERVICE_PRINT_PDF, true) => Ok(MAX_PRINT_IPC_PDF_BYTES),
        _ => Err(IpcError::Protocol(format!(
            "unknown ipc service kind {kind}"
        ))),
    }
}

#[derive(Clone, Copy, Debug)]
struct ServiceHeader {
    request_id: u64,
    epoch: u64,
    kind: u8,
    ok: bool,
    is_response: bool,
}

#[derive(Clone, Debug)]
struct ServiceFrame {
    request_id: u64,
    epoch: u64,
    kind: u8,
    ok: bool,
    meta: Vec<u8>,
    blob: Vec<u8>,
}

fn encode_service_header_into(
    header: ServiceHeader,
    meta: &[u8],
    blob_len: usize,
    out: &mut Vec<u8>,
) -> Result<(), IpcError> {
    if meta.len() > MAX_SERVICE_META_BYTES {
        return Err(IpcError::Protocol(format!(
            "service metadata {} exceeds limit {MAX_SERVICE_META_BYTES}",
            meta.len()
        )));
    }
    let blob_limit = service_blob_limit(header.kind, header.is_response)?;
    if blob_len > blob_limit {
        return Err(IpcError::Protocol(format!(
            "service blob {blob_len} exceeds limit {blob_limit} for kind {}",
            header.kind
        )));
    }
    let meta_len = u32::try_from(meta.len())
        .map_err(|_| IpcError::Protocol("service metadata length exceeds u32".into()))?;
    let blob_len_u32 = u32::try_from(blob_len)
        .map_err(|_| IpcError::Protocol("service blob length exceeds u32".into()))?;
    out.clear();
    out.reserve(SERVICE_HEADER_LEN + meta.len() + 4);
    out.extend_from_slice(&header.request_id.to_le_bytes());
    out.extend_from_slice(&header.epoch.to_le_bytes());
    out.push(header.kind);
    out.push(u8::from(header.ok));
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&meta_len.to_le_bytes());
    out.extend_from_slice(meta);
    out.extend_from_slice(&blob_len_u32.to_le_bytes());
    Ok(())
}

fn decode_service_frame(mut data: &[u8], is_response: bool) -> Result<ServiceFrame, IpcError> {
    let head = take_bytes(&mut data, SERVICE_HEADER_LEN, "service header")?;
    let request_id = u64::from_le_bytes(head[0..8].try_into().unwrap());
    let epoch = u64::from_le_bytes(head[8..16].try_into().unwrap());
    let kind = head[16];
    let ok_flag = head[17];
    if ok_flag > 1 {
        return Err(IpcError::Protocol(format!(
            "invalid service ok flag {ok_flag}"
        )));
    }
    if head[18..20] != [0, 0] {
        return Err(IpcError::Protocol(
            "non-zero reserved bytes in service header".into(),
        ));
    }
    let blob_limit = service_blob_limit(kind, is_response)?;
    let meta_len = u32::from_le_bytes(head[20..24].try_into().unwrap()) as usize;
    if meta_len > MAX_SERVICE_META_BYTES {
        return Err(IpcError::Protocol(format!(
            "service metadata {meta_len} exceeds limit {MAX_SERVICE_META_BYTES}"
        )));
    }
    let meta = take_bytes(&mut data, meta_len, "service metadata")?.to_vec();
    let blob_len = u32::from_le_bytes(
        take_bytes(&mut data, 4, "service blob length")?
            .try_into()
            .unwrap(),
    ) as usize;
    if blob_len > blob_limit {
        return Err(IpcError::Protocol(format!(
            "service blob {blob_len} exceeds limit {blob_limit} for kind {kind}"
        )));
    }
    let blob = take_bytes(&mut data, blob_len, "service blob")?.to_vec();
    if !data.is_empty() {
        return Err(IpcError::Protocol(format!(
            "trailing {} bytes in service frame",
            data.len()
        )));
    }
    Ok(ServiceFrame {
        request_id,
        epoch,
        kind,
        ok: ok_flag != 0,
        meta,
        blob,
    })
}

#[derive(Clone, Debug)]
pub struct ImageDecodeIpcRequest {
    pub mime_type: String,
    pub data: Vec<u8>,
    pub frame_index: u32,
    pub complete_frames_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageDecodeIpcReply {
    pub epoch: u64,
    pub width: u32,
    pub height: u32,
    pub frame_count: usize,
    pub duration_us: u64,
    pub animated: bool,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct GpuComputeIpcRequest {
    pub wgsl: String,
    pub entry_point: String,
    pub workgroups: [u32; 3],
    pub input: Vec<u8>,
    pub uniform: Option<Vec<u8>>,
    pub output_bytes: u32,
    pub prefer_software: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuComputeIpcReply {
    pub epoch: u64,
    pub backend: String,
    pub output: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct VideoDecodeIpcRequest {
    pub codec: String,
    pub coded_width: Option<u32>,
    pub coded_height: Option<u32>,
    pub description: Option<Vec<u8>>,
    pub chunk_data: Vec<u8>,
    pub timestamp_us: i64,
    pub duration_us: Option<u64>,
    pub keyframe: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoFrameIpcMeta {
    pub width: u32,
    pub height: u32,
    pub timestamp_us: i64,
    pub duration_us: Option<u64>,
    pub byte_offset: usize,
    pub byte_len: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoDecodeIpcReply {
    pub epoch: u64,
    pub supported: bool,
    pub hardware: bool,
    pub frames: Vec<VideoFrameIpcMeta>,
    pub bgra_blob: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrintPdfIpcReply {
    pub epoch: u64,
    pub page_count: usize,
    pub pdf: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
struct WireImageDecodeReq {
    mime_type: String,
    frame_index: u32,
    complete_frames_only: bool,
}

#[derive(Serialize, Deserialize)]
struct WireImageDecodeResp {
    width: u32,
    height: u32,
    frame_count: usize,
    duration_us: u64,
    animated: bool,
}

#[derive(Serialize, Deserialize)]
struct WireGpuComputeReq {
    wgsl: String,
    entry_point: String,
    workgroups: [u32; 3],
    uniform: Option<Vec<u8>>,
    output_bytes: u32,
    prefer_software: bool,
}

#[derive(Serialize, Deserialize)]
struct WireGpuComputeResp {
    backend: String,
}

#[derive(Serialize, Deserialize)]
struct WireVideoDecodeReq {
    codec: String,
    coded_width: Option<u32>,
    coded_height: Option<u32>,
    description: Option<Vec<u8>>,
    timestamp_us: i64,
    duration_us: Option<u64>,
    keyframe: bool,
}

#[derive(Serialize, Deserialize)]
struct WireVideoDecodeResp {
    supported: bool,
    hardware: bool,
    frames: Vec<VideoFrameIpcMeta>,
}

#[derive(Serialize, Deserialize)]
struct WirePrintPdfReq {
    paper_width_pt: f32,
    paper_height_pt: f32,
    margins_pt: [f32; 4],
    landscape: bool,
    scale: f32,
    dpi: f32,
    print_background: bool,
    max_pages: usize,
}

#[derive(Serialize, Deserialize)]
struct WirePrintPdfResp {
    page_count: usize,
}

#[derive(Serialize, Deserialize)]
struct WireServiceError {
    detail: String,
}

fn write_frame_parts(
    writer: &mut impl Write,
    tag: u8,
    head: &[u8],
    body: &[u8],
) -> Result<(), IpcError> {
    let limit = frame_size_limit(tag)?;
    let total = head
        .len()
        .checked_add(body.len())
        .ok_or_else(|| IpcError::Protocol("frame length overflow".into()))?;
    if total > limit {
        return Err(IpcError::Protocol(format!(
            "frame payload {total} exceeds limit {limit}"
        )));
    }
    let len =
        u32::try_from(total).map_err(|_| IpcError::Protocol("frame length exceeds u32".into()))?;
    let mut header = [0u8; HEADER_LEN];
    header[0] = tag;
    header[4..8].copy_from_slice(&len.to_le_bytes());
    writer.write_all(&header).map_err(IpcError::from_io)?;
    if !head.is_empty() {
        writer.write_all(head).map_err(IpcError::from_io)?;
    }
    if !body.is_empty() {
        writer.write_all(body).map_err(IpcError::from_io)?;
    }
    writer.flush().map_err(IpcError::from_io)
}

fn write_frame(writer: &mut impl Write, tag: u8, payload: &[u8]) -> Result<(), IpcError> {
    write_frame_parts(writer, tag, payload, &[])
}

fn read_frame_into(reader: &mut impl Read, buf: &mut Vec<u8>) -> Result<u8, IpcError> {
    let mut header = [0u8; HEADER_LEN];
    reader.read_exact(&mut header).map_err(IpcError::from_io)?;
    if header[1..4] != [0, 0, 0] {
        return Err(IpcError::Protocol(
            "non-zero reserved bytes in ipc frame header".into(),
        ));
    }
    let tag = header[0];
    let limit = frame_size_limit(tag)?;
    let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if len > limit {
        return Err(IpcError::Protocol(format!(
            "incoming frame length {len} exceeds limit {limit}"
        )));
    }
    buf.clear();
    if len <= IPC_PIPE_BUF_SIZE {
        buf.resize(len, 0);
        reader.read_exact(buf).map_err(IpcError::from_io)?;
        return Ok(tag);
    }
    // read large frames in bounded chunks so truncated headers cannot force an early 64 mib alloc
    let mut filled = 0usize;
    while filled < len {
        let step = (len - filled).min(IPC_PIPE_BUF_SIZE);
        buf.resize(filled + step, 0);
        if let Err(err) = reader.read_exact(&mut buf[filled..filled + step]) {
            buf.clear();
            buf.shrink_to(IPC_PIPE_BUF_SIZE);
            return Err(IpcError::from_io(err));
        }
        filled += step;
    }
    Ok(tag)
}

fn read_frame(reader: &mut impl Read) -> Result<(u8, Vec<u8>), IpcError> {
    let mut payload = Vec::new();
    let tag = read_frame_into(reader, &mut payload)?;
    Ok((tag, payload))
}

fn shrink_buffer_if_oversized(buf: &mut Vec<u8>, baseline_bytes: usize) {
    let keep = baseline_bytes.max(MIN_STAGING_KEEP_BYTES);
    if buf.capacity() > keep.saturating_mul(2) && buf.len() <= keep {
        buf.shrink_to(keep);
    }
}

fn write_json<T: Serialize>(writer: &mut impl Write, value: &T) -> Result<(), IpcError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| IpcError::Protocol(format!("json encode failed: {error}")))?;
    write_frame(writer, FRAME_JSON, &bytes)
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenderedFrame {
    pub sequence: u64,
    pub revision: u64,
    pub base_revision: Option<u64>,
    pub viewport: Size,
    pub scale: f32,
    pub width: u32,
    pub height: u32,
    pub background: [u8; 3],
    pub fullscreen: bool,
    pub title: Option<String>,
    pub rgba: Vec<u8>,
    pub dirty_rects: Vec<[u32; 4]>,
    pub full_frame: bool,
}

impl RenderedFrame {
    pub fn from_engine(frame: &ceri_engine::Frame) -> Self {
        let width = frame.canvas.width();
        let height = frame.canvas.height();
        let (base_revision, dirty_rects, full_frame) = match frame.damage_rects() {
            Some((base, rects)) if !rects.is_empty() => (Some(base), rects, false),
            _ => (None, vec![[0, 0, width, height]], true),
        };
        Self {
            sequence: frame.sequence,
            revision: frame.canvas_revision(),
            base_revision,
            viewport: frame.viewport,
            scale: frame.scale,
            width,
            height,
            background: frame.background,
            fullscreen: frame.fullscreen,
            title: frame.title.clone(),
            rgba: frame.canvas.rgba_pixels().to_vec(),
            dirty_rects,
            full_frame,
        }
    }

    pub fn write_png(&self, path: &Path) -> io::Result<()> {
        let png = png_from_rgba(self.width, self.height, &self.rgba);
        std::fs::write(path, png)
    }
}

struct RgbaFrameHeader<'a> {
    request_id: u64,
    sequence: u64,
    revision: u64,
    viewport: Size,
    scale: f32,
    width: u32,
    height: u32,
    background: [u8; 3],
    fullscreen: bool,
    title: Option<&'a str>,
}

fn encode_rgba_header_into(
    header: RgbaFrameHeader<'_>,
    rgba_len: usize,
    out: &mut Vec<u8>,
) -> Result<(), IpcError> {
    let expected = (header.width as usize)
        .checked_mul(header.height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| IpcError::Protocol("frame dimensions overflow".into()))?;
    if rgba_len != expected {
        return Err(IpcError::Protocol(format!(
            "rgba buffer length {rgba_len} does not match {}x{}x4",
            header.width, header.height
        )));
    }
    let title_bytes = header.title.unwrap_or("").as_bytes();
    let title_len = u32::try_from(title_bytes.len())
        .map_err(|_| IpcError::Protocol("frame title exceeds u32".into()))?;
    let pixel_len = u32::try_from(rgba_len)
        .map_err(|_| IpcError::Protocol("frame rgba length exceeds u32".into()))?;
    let has_title = u8::from(header.title.is_some());
    out.clear();
    out.reserve(56 + title_bytes.len());
    out.extend_from_slice(&header.request_id.to_le_bytes());
    out.extend_from_slice(&header.sequence.to_le_bytes());
    out.extend_from_slice(&header.revision.to_le_bytes());
    out.extend_from_slice(&header.viewport.width.to_le_bytes());
    out.extend_from_slice(&header.viewport.height.to_le_bytes());
    out.extend_from_slice(&header.scale.to_le_bytes());
    out.extend_from_slice(&header.width.to_le_bytes());
    out.extend_from_slice(&header.height.to_le_bytes());
    out.extend_from_slice(&header.background);
    out.push(u8::from(header.fullscreen) | (has_title << 1));
    out.extend_from_slice(&title_len.to_le_bytes());
    out.extend_from_slice(title_bytes);
    out.extend_from_slice(&pixel_len.to_le_bytes());
    Ok(())
}

fn encode_engine_rgba_header_into(
    request_id: u64,
    frame: &ceri_engine::Frame,
    out: &mut Vec<u8>,
) -> Result<(), IpcError> {
    encode_rgba_header_into(
        RgbaFrameHeader {
            request_id,
            sequence: frame.sequence,
            revision: frame.canvas_revision(),
            viewport: frame.viewport,
            scale: frame.scale,
            width: frame.canvas.width(),
            height: frame.canvas.height(),
            background: frame.background,
            fullscreen: frame.fullscreen,
            title: frame.title.as_deref(),
        },
        frame.canvas.rgba_pixels().len(),
        out,
    )
}

#[cfg(test)]
fn encode_rgba_frame(request_id: u64, frame: &RenderedFrame) -> Result<Vec<u8>, IpcError> {
    let mut out = Vec::new();
    encode_rgba_header_into(
        RgbaFrameHeader {
            request_id,
            sequence: frame.sequence,
            revision: frame.revision,
            viewport: frame.viewport,
            scale: frame.scale,
            width: frame.width,
            height: frame.height,
            background: frame.background,
            fullscreen: frame.fullscreen,
            title: frame.title.as_deref(),
        },
        frame.rgba.len(),
        &mut out,
    )?;
    out.extend_from_slice(&frame.rgba);
    Ok(out)
}

fn encode_rgba_delta_into(
    request_id: u64,
    frame: &ceri_engine::Frame,
    base_revision: u64,
    rects: &[[u32; 4]],
    out: &mut Vec<u8>,
) -> Result<(), IpcError> {
    let width = frame.canvas.width();
    let height = frame.canvas.height();
    let rgba = frame.canvas.rgba_pixels();
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| IpcError::Protocol("delta frame dimensions overflow".into()))?;
    if rgba.len() != expected {
        return Err(IpcError::Protocol(format!(
            "rgba buffer length {} does not match {width}x{height}x4",
            rgba.len()
        )));
    }
    let stride = width as usize * 4;
    if rects.is_empty() || rects.len() > MAX_DELTA_RECTS {
        return Err(IpcError::Protocol("invalid delta rect count".into()));
    }
    let mut rect_bytes: usize = 0;
    for &[left, top, right, bottom] in rects {
        if left >= right || top >= bottom || right > width || bottom > height {
            return Err(IpcError::Protocol("delta rect out of canvas bounds".into()));
        }
        let patch_bytes = (right - left) as usize * (bottom - top) as usize * 4;
        rect_bytes = rect_bytes
            .checked_add(16 + patch_bytes)
            .ok_or_else(|| IpcError::Protocol("delta payload size overflow".into()))?;
    }
    let title_bytes = frame.title.as_deref().unwrap_or("").as_bytes();
    let title_len = u32::try_from(title_bytes.len())
        .map_err(|_| IpcError::Protocol("delta title exceeds u32".into()))?;
    let has_title = u8::from(frame.title.is_some());
    out.clear();
    out.reserve(68 + title_bytes.len() + rect_bytes);
    out.extend_from_slice(&request_id.to_le_bytes());
    out.extend_from_slice(&frame.sequence.to_le_bytes());
    out.extend_from_slice(&frame.canvas_revision().to_le_bytes());
    out.extend_from_slice(&base_revision.to_le_bytes());
    out.extend_from_slice(&frame.viewport.width.to_le_bytes());
    out.extend_from_slice(&frame.viewport.height.to_le_bytes());
    out.extend_from_slice(&frame.scale.to_le_bytes());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&frame.background);
    out.push(u8::from(frame.fullscreen) | (has_title << 1));
    out.extend_from_slice(&title_len.to_le_bytes());
    out.extend_from_slice(title_bytes);
    out.extend_from_slice(&(rects.len() as u32).to_le_bytes());
    for &[left, top, right, bottom] in rects {
        out.extend_from_slice(&left.to_le_bytes());
        out.extend_from_slice(&top.to_le_bytes());
        out.extend_from_slice(&right.to_le_bytes());
        out.extend_from_slice(&bottom.to_le_bytes());
        if left == 0 && right == width {
            let start = top as usize * stride;
            let end = bottom as usize * stride;
            out.extend_from_slice(&rgba[start..end]);
        } else {
            let start_col = left as usize * 4;
            let end_col = right as usize * 4;
            for row in top as usize..bottom as usize {
                let line = &rgba[row * stride + start_col..row * stride + end_col];
                out.extend_from_slice(line);
            }
        }
    }
    Ok(())
}

fn take_bytes<'a>(buf: &mut &'a [u8], n: usize, label: &'static str) -> Result<&'a [u8], IpcError> {
    if buf.len() < n {
        return Err(IpcError::Protocol(format!("truncated {label}")));
    }
    let (head, tail) = buf.split_at(n);
    *buf = tail;
    Ok(head)
}

fn decode_rgba_frame_into(
    mut data: &[u8],
    expected_request_id: Option<u64>,
    slot: &mut Option<RenderedFrame>,
) -> Result<u64, IpcError> {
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
    if let Some(expected_id) = expected_request_id
        && request_id != expected_id
    {
        return Err(IpcError::Protocol(format!(
            "render frame id mismatch: expected {expected_id}, got {request_id}"
        )));
    }
    let sequence = read_u64(&mut data)?;
    let revision = read_u64(&mut data)?;
    let viewport_w = read_f32(&mut data)?;
    let viewport_h = read_f32(&mut data)?;
    let scale = read_f32(&mut data)?;
    if !viewport_w.is_finite()
        || !viewport_h.is_finite()
        || viewport_w < 0.0
        || viewport_h < 0.0
        || !scale.is_finite()
        || scale <= 0.0
    {
        return Err(IpcError::Protocol(
            "rgba frame carries non-finite viewport or scale".into(),
        ));
    }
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
    if title_len > MAX_TITLE_BYTES {
        return Err(IpcError::Protocol(format!(
            "frame title length {title_len} exceeds {MAX_TITLE_BYTES}"
        )));
    }
    let title_bytes = take_bytes(&mut data, title_len, "rgba frame")?;
    let title = if has_title {
        Some(
            std::str::from_utf8(title_bytes)
                .map_err(|_| IpcError::Protocol("frame title is not valid utf-8".into()))?,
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
    let pixels = take_bytes(&mut data, pixel_len, "rgba frame")?;
    if !data.is_empty() {
        return Err(IpcError::Protocol("trailing bytes in rgba frame".into()));
    }
    let viewport = Size {
        width: viewport_w,
        height: viewport_h,
    };
    if let Some(existing) = slot.as_mut() {
        existing.sequence = sequence;
        existing.revision = revision;
        existing.base_revision = None;
        existing.viewport = viewport;
        existing.scale = scale;
        existing.width = width;
        existing.height = height;
        existing.background = background;
        existing.fullscreen = fullscreen;
        if existing.title.as_deref() != title {
            existing.title = title.map(str::to_string);
        }
        if existing.rgba.len() == pixels.len() {
            existing.rgba.copy_from_slice(pixels);
        } else {
            existing.rgba.clear();
            existing.rgba.extend_from_slice(pixels);
            shrink_buffer_if_oversized(&mut existing.rgba, pixels.len());
        }
        existing.dirty_rects.clear();
        existing.dirty_rects.push([0, 0, width, height]);
        existing.full_frame = true;
    } else {
        *slot = Some(RenderedFrame {
            sequence,
            revision,
            base_revision: None,
            viewport,
            scale,
            width,
            height,
            background,
            fullscreen,
            title: title.map(str::to_string),
            rgba: pixels.to_vec(),
            dirty_rects: vec![[0, 0, width, height]],
            full_frame: true,
        });
    }
    Ok(request_id)
}

#[cfg(test)]
fn decode_rgba_frame(data: &[u8]) -> Result<(u64, RenderedFrame), IpcError> {
    let mut slot = None;
    let id = decode_rgba_frame_into(data, None, &mut slot)?;
    Ok((id, slot.expect("decoded frame")))
}

// validate all delta headers and patch slices before blitting so malformed payloads never tear base
fn apply_rgba_delta_from_wire(
    base: &mut RenderedFrame,
    expected_request_id: u64,
    mut data: &[u8],
) -> Result<(), IpcError> {
    let read_u64 = |buf: &mut &[u8]| -> Result<u64, IpcError> {
        Ok(u64::from_le_bytes(
            take_bytes(buf, 8, "delta frame")?.try_into().unwrap(),
        ))
    };
    let read_u32 = |buf: &mut &[u8]| -> Result<u32, IpcError> {
        Ok(u32::from_le_bytes(
            take_bytes(buf, 4, "delta frame")?.try_into().unwrap(),
        ))
    };
    let read_f32 = |buf: &mut &[u8]| -> Result<f32, IpcError> {
        Ok(f32::from_le_bytes(
            take_bytes(buf, 4, "delta frame")?.try_into().unwrap(),
        ))
    };

    let request_id = read_u64(&mut data)?;
    if request_id != expected_request_id {
        return Err(IpcError::Protocol(format!(
            "delta frame id mismatch: expected {expected_request_id}, got {request_id}"
        )));
    }
    let sequence = read_u64(&mut data)?;
    let revision = read_u64(&mut data)?;
    let base_revision = read_u64(&mut data)?;
    let viewport_w = read_f32(&mut data)?;
    let viewport_h = read_f32(&mut data)?;
    let scale = read_f32(&mut data)?;
    if !viewport_w.is_finite()
        || !viewport_h.is_finite()
        || viewport_w < 0.0
        || viewport_h < 0.0
        || !scale.is_finite()
        || scale <= 0.0
    {
        return Err(IpcError::Protocol(
            "delta frame carries non-finite viewport or scale".into(),
        ));
    }
    let width = read_u32(&mut data)?;
    let height = read_u32(&mut data)?;
    if width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(IpcError::Protocol(format!(
            "delta dimensions {width}x{height} exceed {MAX_DIMENSION}"
        )));
    }
    if base.revision != base_revision || base.width != width || base.height != height {
        return Err(IpcError::Protocol(format!(
            "delta base mismatch: have rev {} ({}x{}), got base rev {} ({}x{})",
            base.revision, base.width, base.height, base_revision, width, height
        )));
    }
    let expected_rgba = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| IpcError::Protocol("delta frame dimensions overflow".into()))?;
    if base.rgba.len() != expected_rgba {
        return Err(IpcError::Protocol(format!(
            "base rgba length {} does not match {expected_rgba}",
            base.rgba.len()
        )));
    }
    let bg_flags = take_bytes(&mut data, 4, "delta frame")?;
    let background = [bg_flags[0], bg_flags[1], bg_flags[2]];
    let fullscreen = bg_flags[3] & 1 != 0;
    let has_title = bg_flags[3] & 2 != 0;
    let title_len = read_u32(&mut data)? as usize;
    if title_len > MAX_TITLE_BYTES {
        return Err(IpcError::Protocol(format!(
            "delta title length {title_len} exceeds {MAX_TITLE_BYTES}"
        )));
    }
    let title_bytes = take_bytes(&mut data, title_len, "delta frame")?;
    let title = if has_title {
        Some(
            std::str::from_utf8(title_bytes)
                .map_err(|_| IpcError::Protocol("delta frame title is not valid utf-8".into()))?,
        )
    } else {
        None
    };
    let rect_count = read_u32(&mut data)? as usize;
    if rect_count == 0 || rect_count > MAX_DELTA_RECTS {
        return Err(IpcError::Protocol(format!(
            "delta rect count {rect_count} out of range"
        )));
    }
    let mut patches: [([u32; 4], &[u8]); MAX_DELTA_RECTS] = [([0; 4], &[]); MAX_DELTA_RECTS];
    for patch in patches.iter_mut().take(rect_count) {
        let left = read_u32(&mut data)?;
        let top = read_u32(&mut data)?;
        let right = read_u32(&mut data)?;
        let bottom = read_u32(&mut data)?;
        if left >= right || top >= bottom || right > width || bottom > height {
            return Err(IpcError::Protocol(format!(
                "delta rect [{left}, {top}, {right}, {bottom}] exceeds {width}x{height}"
            )));
        }
        let len = (right - left) as usize * (bottom - top) as usize * 4;
        let pixels = take_bytes(&mut data, len, "delta patch")?;
        *patch = ([left, top, right, bottom], pixels);
    }
    if !data.is_empty() {
        return Err(IpcError::Protocol("trailing bytes in delta frame".into()));
    }

    let stride = width as usize * 4;
    base.dirty_rects.clear();
    for &(rect, pixels) in &patches[..rect_count] {
        let [left, top, right, bottom] = rect;
        if left == 0 && right == width {
            let start = top as usize * stride;
            let end = bottom as usize * stride;
            base.rgba[start..end].copy_from_slice(pixels);
        } else {
            let row_bytes = (right - left) as usize * 4;
            let start_col = left as usize * 4;
            for (index, row) in (top as usize..bottom as usize).enumerate() {
                let src = &pixels[index * row_bytes..(index + 1) * row_bytes];
                let dst =
                    &mut base.rgba[row * stride + start_col..row * stride + start_col + row_bytes];
                dst.copy_from_slice(src);
            }
        }
        base.dirty_rects.push(rect);
    }
    base.sequence = sequence;
    base.revision = revision;
    base.base_revision = Some(base_revision);
    base.viewport = Size {
        width: viewport_w,
        height: viewport_h,
    };
    base.scale = scale;
    base.background = background;
    base.fullscreen = fullscreen;
    if base.title.as_deref() != title {
        base.title = title.map(str::to_string);
    }
    base.full_frame = false;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct WireCommandMeta {
    id: u64,
    window: String,
    origin: String,
    command: String,
    payload: String,
    headers: Vec<(String, String)>,
    has_body: bool,
}

fn encode_command_invoke(id: u64, call: &CommandCall) -> Result<Vec<u8>, IpcError> {
    let meta = WireCommandMeta {
        id,
        window: call.window.clone(),
        origin: call.origin.clone(),
        command: call.command.clone(),
        payload: call.payload.clone(),
        headers: call.headers.clone(),
        has_body: call.body.is_some(),
    };
    let meta_bytes = serde_json::to_vec(&meta)
        .map_err(|error| IpcError::Protocol(format!("command meta encode failed: {error}")))?;
    let body = call.body.as_deref().unwrap_or(&[]);
    let mut out = Vec::with_capacity(8 + meta_bytes.len() + body.len());
    out.extend_from_slice(&(meta_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&meta_bytes);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    Ok(out)
}

fn decode_command_invoke(mut data: &[u8]) -> Result<(u64, CommandCall), IpcError> {
    let meta_len = u32::from_le_bytes(
        take_bytes(&mut data, 4, "command invoke")?
            .try_into()
            .unwrap(),
    ) as usize;
    if meta_len > MAX_JSON_FRAME {
        return Err(IpcError::Protocol(format!(
            "command invoke meta length {meta_len} exceeds {MAX_JSON_FRAME}"
        )));
    }
    let meta_bytes = take_bytes(&mut data, meta_len, "command invoke")?;
    let meta: WireCommandMeta = serde_json::from_slice(meta_bytes)
        .map_err(|error| IpcError::Protocol(format!("invalid command invoke meta: {error}")))?;
    if meta.headers.len() > MAX_COMMAND_HEADERS {
        return Err(IpcError::Protocol(format!(
            "command invoke header count {} exceeds {MAX_COMMAND_HEADERS}",
            meta.headers.len()
        )));
    }
    let body_len = u32::from_le_bytes(
        take_bytes(&mut data, 4, "command invoke")?
            .try_into()
            .unwrap(),
    ) as usize;
    let body_bytes = take_bytes(&mut data, body_len, "command invoke")?;
    if !data.is_empty() {
        return Err(IpcError::Protocol(
            "trailing bytes in command invoke".into(),
        ));
    }
    let body = if meta.has_body {
        Some(body_bytes.to_vec())
    } else {
        None
    };
    Ok((
        meta.id,
        CommandCall {
            window: meta.window,
            origin: meta.origin,
            command: meta.command,
            payload: meta.payload,
            body,
            headers: meta.headers,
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
            out.reserve_exact(8 + mime.len() + body.len());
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

fn decode_resource_reply(mut payload: Vec<u8>) -> Result<(u64, ResourceReply), IpcError> {
    let mut data = payload.as_slice();
    let id = u64::from_le_bytes(
        take_bytes(&mut data, 8, "resource reply")?
            .try_into()
            .unwrap(),
    );
    let status = take_bytes(&mut data, 1, "resource reply")?[0];
    let mut body_start = 0;
    let mut reply = match status {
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
            body_start = payload.len() - data.len();
            take_bytes(&mut data, body_len, "resource reply")?;
            ResourceReply::Ok {
                mime_type,
                body: Vec::new(),
            }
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
    // the body is the end of the payload, so it keeps the payload's own allocation
    if let ResourceReply::Ok { body, .. } = &mut reply {
        payload.drain(..body_start);
        *body = payload;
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
    CompositionUpdate {
        text: String,
        cursor: Option<(usize, usize)>,
    },
    CompositionCommit {
        text: String,
    },
    CompositionCancel,
    Blur,
    Focus,
    ModifiersChanged(WireModifiers),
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
            WireInputEvent::CompositionUpdate { text, cursor } => {
                Self::CompositionUpdate { text, cursor }
            }
            WireInputEvent::CompositionCommit { text } => Self::CompositionCommit { text },
            WireInputEvent::CompositionCancel => Self::CompositionCancel,
            WireInputEvent::Blur => Self::Blur,
            WireInputEvent::Focus => Self::Focus,
            WireInputEvent::ModifiersChanged(modifiers) => Self::ModifiersChanged(modifiers.into()),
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

    pub fn find_by_role_and_name(&self, role: &str, name: &str) -> Option<&WireA11yNode> {
        if self.role == role && self.name == name {
            return Some(self);
        }
        self.children
            .iter()
            .find_map(|child| child.find_by_role_and_name(role, name))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireFailure {
    pub url: String,
    pub status: u16,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireGrant {
    pub windows: Vec<String>,
    pub origins: Vec<String>,
    pub commands: Vec<String>,
}

impl From<&Grant> for WireGrant {
    fn from(grant: &Grant) -> Self {
        Self {
            windows: grant.windows.clone(),
            origins: grant.origins.clone(),
            commands: grant.commands.clone(),
        }
    }
}

impl From<WireGrant> for Grant {
    fn from(grant: WireGrant) -> Self {
        Self {
            windows: grant.windows,
            origins: grant.origins,
            commands: grant.commands,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct WireCommandError {
    code: String,
    message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum WireDialogKind {
    Alert {
        title: String,
        message: String,
    },
    Confirm {
        title: String,
        message: String,
    },
    Prompt {
        title: String,
        message: String,
        default: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum HostMessage {
    Init {
        #[serde(default)]
        epoch: u64,
        width: f32,
        height: f32,
        scale: f32,
        see_through: bool,
        content_security_policy: Option<String>,
        locale: Option<String>,
        runtime_name: Option<String>,
        runtime_state: Option<String>,
        runtime_session: Option<String>,
        window_label: String,
        focused: bool,
        enable_host_bridge: bool,
        enable_script_dialogs: bool,
        grants: Vec<WireGrant>,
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
        request_id: u64,
        name: String,
        payload: String,
    },
    CommandReply {
        id: u64,
        ok: Option<String>,
        error: Option<WireCommandError>,
    },
    DialogReply {
        id: u64,
        confirmed: bool,
        text: Option<String>,
    },
    ShowRecovery {
        request_id: u64,
        status: u16,
        detail: String,
    },
    MemoryPressure {
        request_id: u64,
        critical: bool,
    },
    #[serde(skip)]
    Service(Box<ServiceFrame>),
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
    DialogRequest {
        id: u64,
        kind: WireDialogKind,
    },
    PageEvent {
        window: String,
        name: String,
        payload: String,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ime_cursor_area: Option<[i32; 4]>,
        error: Option<String>,
    },
    EventAck {
        request_id: u64,
        dirty: bool,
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
    MemoryPressureAck {
        request_id: u64,
        reclaimed_bytes: usize,
    },
    Error {
        request_id: u64,
        detail: String,
    },
    ShutdownAck,
}

// host-side command and event handler invoked across the sandbox ipc boundary
pub trait HostCommandBridge: Send + Sync {
    fn permits(&self, window: &str, origin: &str, command: &str) -> bool;
    fn invoke(&self, call: CommandCall) -> Result<String, CommandError>;
    fn event(&self, _window: &str, _name: &str, _payload: &str) {}
}

// host-side modal script dialog handler bridged across the sandbox ipc boundary
pub trait HostDialogBridge: Send + Sync {
    fn alert(&self, window: &str, title: &str, message: &str);
    fn confirm(&self, window: &str, title: &str, message: &str) -> bool;
    fn prompt(&self, window: &str, title: &str, message: &str, default: &str) -> Option<String>;
}

pub struct DesktopDialogBridge;

impl HostDialogBridge for DesktopDialogBridge {
    fn alert(&self, _window: &str, title: &str, message: &str) {
        crate::desktop::DesktopDialogs.alert(title, message);
    }

    fn confirm(&self, _window: &str, title: &str, message: &str) -> bool {
        crate::desktop::DesktopDialogs.confirm(title, message)
    }

    fn prompt(&self, _window: &str, title: &str, message: &str, default: &str) -> Option<String> {
        crate::desktop::DesktopDialogs.prompt(title, message, default)
    }
}

#[derive(Clone, Default)]
pub struct RendererBridges {
    pub commands: Option<Arc<dyn HostCommandBridge>>,
    pub dialogs: Option<Arc<dyn HostDialogBridge>>,
}

type EventHook = Arc<dyn Fn(&str, &str, &str) + Send + Sync>;

// adapts any Send+Sync CommandRouter and Capabilities into a sandboxed HostCommandBridge
pub struct CommandBridge {
    router: Arc<dyn CommandRouter + Send + Sync>,
    capabilities: Capabilities,
    on_event: Option<EventHook>,
}

impl CommandBridge {
    pub fn new(router: Arc<dyn CommandRouter + Send + Sync>, capabilities: Capabilities) -> Self {
        Self {
            router,
            capabilities,
            on_event: None,
        }
    }

    pub fn with_event_hook(
        mut self,
        hook: impl Fn(&str, &str, &str) + Send + Sync + 'static,
    ) -> Self {
        self.on_event = Some(Arc::new(hook));
        self
    }
}

impl HostCommandBridge for CommandBridge {
    fn permits(&self, window: &str, origin: &str, command: &str) -> bool {
        self.capabilities.permits(window, origin, command)
    }

    fn invoke(&self, call: CommandCall) -> Result<String, CommandError> {
        let (tx, rx) = mpsc::channel::<CommandResult>();
        let reply = CommandReply::new(1, tx);
        self.router.invoke(call, reply);
        match rx.recv_timeout(COMMAND_TIMEOUT) {
            Ok((_, result)) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(CommandError::failed(
                "host command timed out waiting for reply",
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(CommandError::failed("host command handler did not reply"))
            }
        }
    }

    fn event(&self, window: &str, name: &str, payload: &str) {
        self.router.event(window, name, payload);
        if let Some(hook) = &self.on_event {
            hook(window, name, payload);
        }
    }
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
            worker_loop(
                BufReader::with_capacity(IPC_PIPE_BUF_SIZE, reader),
                BufWriter::with_capacity(IPC_PIPE_BUF_SIZE, writer),
                sandboxed,
            )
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

#[cfg(target_os = "macos")]
fn apply_worker_sandbox(enter: bool) -> Result<bool, String> {
    if enter {
        crate::sandbox::enter_renderer_sandbox().map_err(|error| error.to_string())?;
    }
    Ok(enter)
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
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

    fn send_frame_parts(&self, tag: u8, head: &[u8], body: &[u8]) -> Result<(), IpcError> {
        let mut writer = self.writer.borrow_mut();
        write_frame_parts(&mut *writer, tag, head, body)
    }

    fn recv_frame(&self) -> Result<(u8, Vec<u8>), IpcError> {
        let mut reader = self.reader.borrow_mut();
        read_frame(&mut *reader)
    }

    fn recv_frame_into(&self, buf: &mut Vec<u8>) -> Result<u8, IpcError> {
        let mut reader = self.reader.borrow_mut();
        read_frame_into(&mut *reader, buf)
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
        let (reply_id, reply) = decode_resource_reply(payload)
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

struct IpcCommandRouter {
    channel: Rc<SharedChannel>,
}

impl CommandRouter for IpcCommandRouter {
    #[inline(never)]
    fn invoke(&self, call: CommandCall, reply: CommandReply) {
        let id = self
            .channel
            .next_resource_id
            .fetch_add(1, Ordering::Relaxed);
        let encoded = match encode_command_invoke(id, &call) {
            Ok(bytes) => bytes,
            Err(error) => {
                reply.send(Err(CommandError::failed(error.to_string())));
                return;
            }
        };
        if let Err(error) = self.channel.send_frame(FRAME_COMMAND, &encoded) {
            reply.send(Err(CommandError::failed(error.to_string())));
            return;
        }
        let (tag, payload) = match self.channel.recv_frame() {
            Ok(frame) => frame,
            Err(error) => {
                reply.send(Err(CommandError::failed(error.to_string())));
                return;
            }
        };
        if tag != FRAME_JSON {
            reply.send(Err(CommandError::failed(format!(
                "expected command reply frame, got tag {tag}"
            ))));
            return;
        }
        let message: HostMessage = match serde_json::from_slice(&payload) {
            Ok(msg) => msg,
            Err(error) => {
                reply.send(Err(CommandError::failed(format!(
                    "invalid command reply payload: {error}"
                ))));
                return;
            }
        };
        match message {
            HostMessage::CommandReply {
                id: reply_id,
                ok: Some(value),
                error: None,
            } if reply_id == id => reply.send(Ok(value)),
            HostMessage::CommandReply {
                id: reply_id,
                error: Some(err),
                ..
            } if reply_id == id => reply.send(Err(CommandError::new(err.code, err.message))),
            other => reply.send(Err(CommandError::failed(format!(
                "unexpected command reply: {other:?}"
            )))),
        }
    }

    fn event(&self, window: &str, name: &str, payload: &str) {
        let _ = self.channel.send_json(&WorkerMessage::PageEvent {
            window: window.to_string(),
            name: name.to_string(),
            payload: payload.to_string(),
        });
    }
}

struct IpcScriptDialogs {
    channel: Rc<SharedChannel>,
}

impl IpcScriptDialogs {
    #[inline(never)]
    fn request(&self, kind: WireDialogKind) -> Option<(bool, Option<String>)> {
        let id = self
            .channel
            .next_resource_id
            .fetch_add(1, Ordering::Relaxed);
        self.channel
            .send_json(&WorkerMessage::DialogRequest { id, kind })
            .ok()?;
        let (tag, payload) = self.channel.recv_frame().ok()?;
        if tag != FRAME_JSON {
            return None;
        }
        match serde_json::from_slice::<HostMessage>(&payload).ok()? {
            HostMessage::DialogReply {
                id: reply_id,
                confirmed,
                text,
            } if reply_id == id => Some((confirmed, text)),
            _ => None,
        }
    }
}

impl ScriptDialogs for IpcScriptDialogs {
    fn alert(&self, title: &str, message: &str) {
        let _ = self.request(WireDialogKind::Alert {
            title: title.to_string(),
            message: message.to_string(),
        });
    }

    fn confirm(&self, title: &str, message: &str) -> bool {
        self.request(WireDialogKind::Confirm {
            title: title.to_string(),
            message: message.to_string(),
        })
        .is_some_and(|(confirmed, _)| confirmed)
    }

    fn prompt(&self, title: &str, message: &str, default: &str) -> Option<String> {
        self.request(WireDialogKind::Prompt {
            title: title.to_string(),
            message: message.to_string(),
            default: default.to_string(),
        })
        .and_then(|(_, text)| text)
    }
}

// worker-side capabilities forward all standard and declared namespaces so the trusted host
// performs authoritative enforcement even when opaque Capabilities are installed on the host
fn worker_bridge_capabilities(grants: Vec<WireGrant>) -> Capabilities {
    let mut all: Vec<Grant> = grants.into_iter().map(Grant::from).collect();
    if all.is_empty() {
        all.push(Grant {
            windows: vec!["*".to_string()],
            origins: vec!["*".to_string()],
            commands: vec![
                "*".to_string(),
                "window:*".to_string(),
                "app:*".to_string(),
                "dialog:*".to_string(),
                "opener:*".to_string(),
                "notification:*".to_string(),
                "autostart:*".to_string(),
                "global-shortcut:*".to_string(),
                "deep-link:*".to_string(),
            ],
        });
    }
    Capabilities::new(all)
}

fn decode_host_message(tag: u8, payload: &[u8]) -> Result<HostMessage, IpcError> {
    let limit = frame_size_limit(tag)?;
    if payload.len() > limit {
        return Err(IpcError::Protocol(format!(
            "incoming host frame length {} exceeds limit {limit}",
            payload.len()
        )));
    }
    match tag {
        FRAME_RENDER_REQ => {
            let bytes: [u8; 8] = payload.try_into().map_err(|_| {
                IpcError::Protocol(format!(
                    "invalid render request frame length {}",
                    payload.len()
                ))
            })?;
            Ok(HostMessage::Render {
                request_id: u64::from_le_bytes(bytes),
            })
        }
        FRAME_JSON => {
            let message: HostMessage = serde_json::from_slice(payload)
                .map_err(|error| IpcError::Protocol(format!("invalid host message: {error}")))?;
            if let HostMessage::Init {
                width,
                height,
                scale,
                ..
            } = &message
            {
                let valid_dims = width.is_finite()
                    && height.is_finite()
                    && scale.is_finite()
                    && *width > 0.0
                    && *height > 0.0
                    && *scale > 0.0
                    && *width <= 16384.0
                    && *height <= 16384.0
                    && *scale <= 64.0;
                if !valid_dims {
                    return Err(IpcError::Protocol(format!(
                        "invalid init viewport {width}x{height}@{scale}"
                    )));
                }
            }
            Ok(message)
        }
        FRAME_SERVICE_REQ => {
            decode_service_frame(payload, false).map(|frame| HostMessage::Service(Box::new(frame)))
        }
        other => Err(IpcError::Protocol(format!(
            "unexpected host frame tag {other}"
        ))),
    }
}

fn decode_worker_message(tag: u8, payload: &[u8]) -> Result<WorkerMessage, IpcError> {
    if tag != FRAME_JSON {
        return Err(IpcError::Protocol(format!(
            "unexpected worker json frame tag {tag}"
        )));
    }
    let limit = frame_size_limit(FRAME_JSON)?;
    if payload.len() > limit {
        return Err(IpcError::Protocol(format!(
            "incoming worker frame length {} exceeds limit {limit}",
            payload.len()
        )));
    }
    serde_json::from_slice(payload).map_err(|error| IpcError::Protocol(error.to_string()))
}

#[inline(never)]
fn recv_host_message(
    channel: &SharedChannel,
    rx_buf: &mut Vec<u8>,
) -> Result<Option<HostMessage>, String> {
    let tag = match channel.recv_frame_into(rx_buf) {
        Ok(tag) => tag,
        Err(IpcError::Disconnected(_)) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    decode_host_message(tag, rx_buf)
        .map(Some)
        .map_err(|error| error.to_string())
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

struct WorkerInitArgs {
    width: f32,
    height: f32,
    scale: f32,
    see_through: bool,
    content_security_policy: Option<String>,
    locale: Option<String>,
    runtime_name: Option<String>,
    runtime_state: Option<String>,
    runtime_session: Option<String>,
    window_label: String,
    focused: bool,
    enable_host_bridge: bool,
    enable_script_dialogs: bool,
    grants: Vec<WireGrant>,
}

// keep each by-value Browser builder step in its own frame so debug stack never stacks copies
#[cfg_attr(debug_assertions, inline(never))]
fn worker_new_browser(provider: Rc<IpcResourceProvider>, see_through: bool) -> Box<Browser> {
    let mut browser = Box::new(Browser::with_resource_provider(
        ResourceBundle::default(),
        provider,
    ));
    browser.set_see_through(see_through);
    browser
}

#[cfg_attr(debug_assertions, inline(never))]
fn worker_attach_bridge(
    browser: Box<Browser>,
    channel: &Rc<SharedChannel>,
    grants: Vec<WireGrant>,
    window_label: String,
) -> Box<Browser> {
    let router = Rc::new(IpcCommandRouter {
        channel: channel.clone(),
    });
    let caps = worker_bridge_capabilities(grants);
    Box::new((*browser).with_host_bridge(HostBridge::new(router, caps, window_label)))
}

#[cfg_attr(debug_assertions, inline(never))]
fn worker_attach_dialogs(browser: Box<Browser>, channel: &Rc<SharedChannel>) -> Box<Browser> {
    Box::new((*browser).with_script_dialogs(Rc::new(IpcScriptDialogs {
        channel: channel.clone(),
    })))
}

#[cfg_attr(debug_assertions, inline(never))]
fn worker_attach_csp(browser: Box<Browser>, policy: String) -> Box<Browser> {
    Box::new((*browser).with_content_security_policy(policy))
}

#[cfg_attr(debug_assertions, inline(never))]
fn worker_attach_locale(browser: Box<Browser>, locale: String) -> Box<Browser> {
    Box::new((*browser).with_locale(locale))
}

#[cfg_attr(debug_assertions, inline(never))]
fn worker_attach_runtime(
    browser: Box<Browser>,
    name: String,
    state: String,
    session: String,
) -> Box<Browser> {
    Box::new((*browser).with_host_runtime_info(HostRuntimeInfo::new(name, state, session)))
}

#[cfg_attr(debug_assertions, inline(never))]
fn worker_build_host(
    browser: Box<Browser>,
    width: f32,
    height: f32,
    scale: f32,
) -> Box<EngineHost> {
    Box::new(EngineHost::with_scale(
        *browser,
        Size { width, height },
        scale,
    ))
}

#[inline(never)]
fn worker_handle_init(channel: &Rc<SharedChannel>, args: WorkerInitArgs) -> Box<EngineHost> {
    let provider = Rc::new(IpcResourceProvider {
        channel: channel.clone(),
    });
    let mut browser = worker_new_browser(provider, args.see_through);
    if args.enable_host_bridge {
        browser = worker_attach_bridge(browser, channel, args.grants, args.window_label);
    }
    if args.enable_script_dialogs {
        browser = worker_attach_dialogs(browser, channel);
    }
    if let Some(policy) = args.content_security_policy {
        browser = worker_attach_csp(browser, policy);
    }
    if let Some(locale) = args.locale {
        browser = worker_attach_locale(browser, locale);
    }
    if let (Some(name), Some(state), Some(session)) =
        (args.runtime_name, args.runtime_state, args.runtime_session)
    {
        browser = worker_attach_runtime(browser, name, state, session);
    }
    let _ = browser.set_focused(args.focused);
    worker_build_host(browser, args.width, args.height, args.scale)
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
    last_sent: &mut Option<(u64, u32, u32)>,
    channel: &SharedChannel,
    request_id: u64,
    event: WireInputEvent,
) -> Result<(), String> {
    let Some(engine) = host.as_deref_mut() else {
        return worker_send_not_initialized(channel, request_id);
    };
    if matches!(
        event,
        WireInputEvent::Resize { .. } | WireInputEvent::ScaleChanged(_)
    ) {
        *last_sent = None;
    }
    let reply = match engine.input(event.into()) {
        Ok(result) => WorkerMessage::InputAck {
            request_id,
            handled: result.handled,
            tasks_run: result.tasks_run,
            frame_requested: result.frame_requested,
            ime_cursor_area: result.ime_cursor_area,
            error: None,
        },
        Err(error) => WorkerMessage::InputAck {
            request_id,
            handled: false,
            tasks_run: 0,
            frame_requested: false,
            ime_cursor_area: None,
            error: Some(error.to_string()),
        },
    };
    channel.send_json(&reply).map_err(|error| error.to_string())
}

#[inline(never)]
fn worker_handle_render(
    host: &mut Option<Box<EngineHost>>,
    last_sent: &mut Option<(u64, u32, u32)>,
    encode_buf: &mut Vec<u8>,
    channel: &SharedChannel,
    request_id: u64,
) -> Result<(), String> {
    let Some(engine) = host.as_deref_mut() else {
        return worker_send_not_initialized(channel, request_id);
    };
    match engine.render() {
        Ok(Some(frame)) => {
            let width = frame.canvas.width();
            let height = frame.canvas.height();
            let revision = frame.canvas_revision();
            let full_bytes = (width as usize)
                .saturating_mul(height as usize)
                .saturating_mul(4);
            if let Some((base, raw_rects)) = frame.damage_rects()
                && *last_sent == Some((base, width, height))
            {
                let rects: Vec<[u32; 4]> = raw_rects
                    .into_iter()
                    .filter_map(|[l, t, r, b]| {
                        let l = l.min(width);
                        let t = t.min(height);
                        let r = r.min(width);
                        let b = b.min(height);
                        (l < r && t < b).then_some([l, t, r, b])
                    })
                    .collect();
                let dirty_pixels: u64 = rects
                    .iter()
                    .map(|[l, t, r, b]| u64::from(r - l) * u64::from(b - t))
                    .sum();
                let total_pixels = u64::from(width) * u64::from(height);
                if !rects.is_empty()
                    && rects.len() <= MAX_DELTA_RECTS
                    && dirty_pixels.saturating_mul(2) < total_pixels
                {
                    encode_rgba_delta_into(request_id, &frame, base, &rects, encode_buf)
                        .map_err(|error| error.to_string())?;
                    *last_sent = Some((revision, width, height));
                    let sent = channel
                        .send_frame(FRAME_RGBA_DELTA, encode_buf)
                        .map_err(|error| error.to_string());
                    shrink_buffer_if_oversized(encode_buf, full_bytes);
                    return sent;
                }
            }
            encode_engine_rgba_header_into(request_id, &frame, encode_buf)
                .map_err(|error| error.to_string())?;
            *last_sent = Some((revision, width, height));
            let sent = channel
                .send_frame_parts(FRAME_RGBA, encode_buf, frame.canvas.rgba_pixels())
                .map_err(|error| error.to_string());
            shrink_buffer_if_oversized(encode_buf, full_bytes);
            sent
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
fn worker_handle_emit(
    host: &mut Option<Box<EngineHost>>,
    channel: &SharedChannel,
    request_id: u64,
    name: &str,
    payload: &str,
) -> Result<(), String> {
    let Some(engine) = host.as_deref_mut() else {
        return worker_send_not_initialized(channel, request_id);
    };
    let reply = match engine.emit_event(name, payload) {
        Ok(()) => WorkerMessage::EventAck {
            request_id,
            dirty: engine.is_dirty(),
            error: None,
        },
        Err(error) => WorkerMessage::EventAck {
            request_id,
            dirty: false,
            error: Some(error.to_string()),
        },
    };
    channel.send_json(&reply).map_err(|error| error.to_string())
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
fn worker_send_service_response(
    channel: &SharedChannel,
    encode_buf: &mut Vec<u8>,
    header: ServiceHeader,
    meta: &[u8],
    blob: &[u8],
) -> Result<(), String> {
    encode_service_header_into(header, meta, blob.len(), encode_buf)
        .map_err(|error| error.to_string())?;
    let sent = channel
        .send_frame_parts(FRAME_SERVICE_RESP, encode_buf, blob)
        .map_err(|error| error.to_string());
    shrink_buffer_if_oversized(
        encode_buf,
        meta.len().saturating_add(SERVICE_HEADER_LEN + 4),
    );
    sent
}

#[cfg(feature = "webcodecs")]
#[inline(never)]
fn worker_exec_image_decode(meta: &[u8], blob: Vec<u8>) -> Result<(Vec<u8>, Vec<u8>), String> {
    let req: WireImageDecodeReq =
        serde_json::from_slice(meta).map_err(|e| format!("invalid image decode request: {e}"))?;
    if req.mime_type.len() > 128 {
        return Err("image mime type exceeds 128 bytes".to_string());
    }
    if blob.is_empty() || blob.len() > MAX_IMAGE_IPC_BYTES {
        return Err(format!(
            "image payload {} outside 1..={MAX_IMAGE_IPC_BYTES}",
            blob.len()
        ));
    }
    let mut decoder = HostImageDecoder::new(ImageDecoderConfig {
        mime_type: req.mime_type,
        data: MediaBytes::from(blob),
        prefer_animation: None,
    })?;
    let track = decoder.track().clone();
    let decoded = decoder.decode(ImageDecodeOptions {
        frame_index: req.frame_index,
        complete_frames_only: req.complete_frames_only,
    })?;
    let limit = service_blob_limit(SERVICE_IMAGE_DECODE, true).map_err(|e| e.to_string())?;
    if decoded.rgba.len() > limit {
        return Err(format!(
            "decoded image rgba {} exceeds ipc limit {limit}",
            decoded.rgba.len()
        ));
    }
    let resp = WireImageDecodeResp {
        width: decoded.width,
        height: decoded.height,
        frame_count: track.frame_count as usize,
        duration_us: decoded.duration_us,
        animated: track.animated,
    };
    let resp_meta = serde_json::to_vec(&resp)
        .map_err(|e| format!("image decode response encode failed: {e}"))?;
    Ok((resp_meta, decoded.rgba))
}

#[cfg(feature = "webgpu")]
#[inline(never)]
fn worker_exec_gpu_compute(meta: &[u8], input: Vec<u8>) -> Result<(Vec<u8>, Vec<u8>), String> {
    let req: WireGpuComputeReq =
        serde_json::from_slice(meta).map_err(|e| format!("invalid gpu compute request: {e}"))?;
    if req.wgsl.is_empty() || req.wgsl.len() > MAX_GPU_WGSL_BYTES {
        return Err(format!(
            "gpu wgsl length {} outside 1..={MAX_GPU_WGSL_BYTES}",
            req.wgsl.len()
        ));
    }
    if req.entry_point.is_empty() || req.entry_point.len() > 256 {
        return Err("gpu compute entry point length outside 1..=256".to_string());
    }
    if req.output_bytes == 0
        || req.output_bytes as usize > MAX_GPU_IPC_BYTES
        || !req.output_bytes.is_multiple_of(4)
    {
        return Err(format!(
            "gpu output_bytes {} must be non-zero, 4-byte aligned, and <= {MAX_GPU_IPC_BYTES}",
            req.output_bytes
        ));
    }
    if !input.is_empty() && (input.len() > MAX_GPU_IPC_BYTES || !input.len().is_multiple_of(4)) {
        return Err(format!(
            "gpu input length {} must be 4-byte aligned and <= {MAX_GPU_IPC_BYTES}",
            input.len()
        ));
    }
    if let Some(ref uniform) = req.uniform
        && (uniform.is_empty() || uniform.len() > 64 * 1024 || !uniform.len().is_multiple_of(4))
    {
        return Err(format!(
            "gpu uniform length {} must be 1..=65536 and 4-byte aligned",
            uniform.len()
        ));
    }
    let [wx, wy, wz] = req.workgroups;
    let total_groups = u64::from(wx)
        .saturating_mul(u64::from(wy))
        .saturating_mul(u64::from(wz));
    if wx == 0 || wy == 0 || wz == 0 || total_groups > 65_535 {
        return Err(format!(
            "gpu workgroups [{wx}, {wy}, {wz}] outside ipc dispatch cap (total <= 65535)"
        ));
    }

    let (adapter, (device, queue)) = if req.prefer_software {
        let adapter = HostGpu::request_adapter(&GpuAdapterOptions::software())?;
        let pair = adapter.request_device()?;
        (adapter, pair)
    } else {
        let primary = HostGpu::request_adapter(&GpuAdapterOptions::default())?;
        match primary.request_device() {
            Ok(pair) => (primary, pair),
            Err(_) => {
                let sw = HostGpu::request_adapter(&GpuAdapterOptions::software())?;
                let pair = sw.request_device()?;
                (sw, pair)
            }
        }
    };

    let shader = device.create_shader_module(GpuShaderSource::Wgsl(req.wgsl))?;
    let pipeline = device.create_compute_pipeline(&GpuComputePipelineDescriptor {
        label: Some("ipc-compute".to_string()),
        module: shader,
        entry_point: req.entry_point,
    })?;

    let mut entries = Vec::with_capacity(3);
    let mut binding = 0u32;
    if !input.is_empty() {
        let in_buf = device.create_buffer(&GpuBufferDescriptor {
            label: Some("ipc-in".to_string()),
            size: input.len() as u64,
            usage: GpuBufferUsage::STORAGE | GpuBufferUsage::COPY_DST,
            mapped_at_creation: false,
        })?;
        queue.write_buffer(in_buf, 0, &input)?;
        entries.push(GpuBindGroupEntry {
            binding,
            resource: GpuBindingResource::Buffer {
                buffer: in_buf,
                offset: 0,
                size: None,
            },
        });
        binding += 1;
    }

    let out_buf = device.create_buffer(&GpuBufferDescriptor {
        label: Some("ipc-out".to_string()),
        size: u64::from(req.output_bytes),
        usage: GpuBufferUsage::STORAGE | GpuBufferUsage::COPY_SRC | GpuBufferUsage::COPY_DST,
        mapped_at_creation: false,
    })?;
    entries.push(GpuBindGroupEntry {
        binding,
        resource: GpuBindingResource::Buffer {
            buffer: out_buf,
            offset: 0,
            size: None,
        },
    });
    binding += 1;

    if let Some(ref uniform) = req.uniform {
        let uni_buf = device.create_buffer(&GpuBufferDescriptor {
            label: Some("ipc-uniform".to_string()),
            size: uniform.len() as u64,
            usage: GpuBufferUsage::UNIFORM | GpuBufferUsage::COPY_DST,
            mapped_at_creation: false,
        })?;
        queue.write_buffer(uni_buf, 0, uniform)?;
        entries.push(GpuBindGroupEntry {
            binding,
            resource: GpuBindingResource::Buffer {
                buffer: uni_buf,
                offset: 0,
                size: None,
            },
        });
    }

    let bind_group = device.create_bind_group(&GpuBindGroupDescriptor {
        label: Some("ipc-bg0".to_string()),
        entries,
    })?;

    let mut encoder = device.create_command_encoder();
    {
        let mut pass = encoder.begin_compute_pass();
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, bind_group);
        pass.dispatch_workgroups(wx, wy, wz);
    }
    queue.submit(&[encoder.finish()])?;

    let output = device.read_buffer(out_buf, 0, u64::from(req.output_bytes))?;
    let resp = WireGpuComputeResp {
        backend: format!("{:?}", adapter.info().backend),
    };
    let resp_meta = serde_json::to_vec(&resp)
        .map_err(|e| format!("gpu compute response encode failed: {e}"))?;
    Ok((resp_meta, output))
}

#[cfg(feature = "webcodecs")]
#[inline(never)]
fn worker_exec_video_decode(
    meta: &[u8],
    chunk_data: Vec<u8>,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let req: WireVideoDecodeReq =
        serde_json::from_slice(meta).map_err(|e| format!("invalid video decode request: {e}"))?;
    if req.codec.len() > 128 {
        return Err("video codec string exceeds 128 bytes".to_string());
    }
    if req
        .description
        .as_ref()
        .is_some_and(|d| d.len() > 64 * 1024)
    {
        return Err("video decoder description exceeds 64 KiB".to_string());
    }
    if chunk_data.len() > MAX_VIDEO_IPC_BYTES {
        return Err(format!(
            "video chunk {} exceeds ipc limit {MAX_VIDEO_IPC_BYTES}",
            chunk_data.len()
        ));
    }
    let config = VideoDecoderConfig {
        codec: req.codec,
        coded_width: req.coded_width,
        coded_height: req.coded_height,
        description: req.description.map(MediaBytes::from),
        hardware_acceleration: HardwareAcceleration::NoPreference,
        optimize_for_latency: true,
    };
    let queue = VideoDecoderQueue::new(Arc::new(DesktopVideo), None);
    let support = queue.is_config_supported(&config);
    if !support.supported || chunk_data.is_empty() {
        queue.close();
        let resp = WireVideoDecodeResp {
            supported: support.supported,
            hardware: support.hardware_accelerated,
            frames: Vec::new(),
        };
        let resp_meta = serde_json::to_vec(&resp)
            .map_err(|e| format!("video decode response encode failed: {e}"))?;
        return Ok((resp_meta, Vec::new()));
    }

    let decode_result = (|| -> Result<Vec<ceri_engine::DecodedVideoFrame>, String> {
        queue.configure(config)?;
        queue.decode(EncodedVideoChunk {
            kind: if req.keyframe {
                EncodedChunkKind::Key
            } else {
                EncodedChunkKind::Delta
            },
            timestamp_us: req.timestamp_us,
            duration_us: req.duration_us,
            data: MediaBytes::from(chunk_data),
        })?;
        let token = queue.flush()?;
        queue.wait_flush(token, Duration::from_secs(10))?;
        Ok(queue.drain_frames())
    })();
    queue.close();
    let decoded = decode_result?;

    let limit = service_blob_limit(SERVICE_VIDEO_DECODE, true).map_err(|e| e.to_string())?;
    let mut frames = Vec::with_capacity(decoded.len());
    let mut bgra_blob = Vec::new();
    for item in decoded {
        let len = item.frame.bgra.len();
        let next_total = bgra_blob
            .len()
            .checked_add(len)
            .ok_or_else(|| "video decode output size overflow".to_string())?;
        if next_total > limit {
            return Err(format!(
                "video decode output {next_total} exceeds ipc limit {limit}"
            ));
        }
        let byte_offset = bgra_blob.len();
        bgra_blob.extend_from_slice(&item.frame.bgra);
        frames.push(VideoFrameIpcMeta {
            width: item.frame.width,
            height: item.frame.height,
            timestamp_us: item.timestamp_us,
            duration_us: item.duration_us,
            byte_offset,
            byte_len: len,
        });
    }
    let resp = WireVideoDecodeResp {
        supported: true,
        hardware: support.hardware_accelerated,
        frames,
    };
    let resp_meta = serde_json::to_vec(&resp)
        .map_err(|e| format!("video decode response encode failed: {e}"))?;
    Ok((resp_meta, bgra_blob))
}

#[inline(never)]
fn worker_exec_print_pdf(
    host: &mut Option<Box<EngineHost>>,
    meta: &[u8],
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let Some(engine) = host.as_deref_mut() else {
        return Err("renderer worker is not initialized".to_string());
    };
    let req: WirePrintPdfReq =
        serde_json::from_slice(meta).map_err(|e| format!("invalid print pdf request: {e}"))?;
    let options = PrintOptions {
        paper_width_pt: req.paper_width_pt,
        paper_height_pt: req.paper_height_pt,
        margins_pt: req.margins_pt,
        landscape: req.landscape,
        scale: req.scale,
        dpi: req.dpi,
        print_background: req.print_background,
        max_pages: req.max_pages.min(200),
        ..PrintOptions::default()
    };
    let doc = engine.render_print_pages(options)?;
    let accessibility = engine.accessibility_snapshot();
    let page_count = doc.pages.len();
    let pdf = crate::print::encode_tagged_pdf(
        &doc,
        accessibility.as_ref(),
        &crate::print::PdfUaOptions::default(),
    )?;
    if pdf.len() > MAX_PRINT_IPC_PDF_BYTES {
        return Err(format!(
            "rendered pdf {} exceeds ipc limit {MAX_PRINT_IPC_PDF_BYTES}",
            pdf.len()
        ));
    }
    let resp = WirePrintPdfResp { page_count };
    let resp_meta =
        serde_json::to_vec(&resp).map_err(|e| format!("print pdf response encode failed: {e}"))?;
    Ok((resp_meta, pdf))
}

#[inline(never)]
fn worker_handle_service(
    host: &mut Option<Box<EngineHost>>,
    worker_epoch: u64,
    encode_buf: &mut Vec<u8>,
    channel: &SharedChannel,
    frame: ServiceFrame,
) -> Result<(), String> {
    let request_id = frame.request_id;
    let kind = frame.kind;
    let result = if worker_epoch == 0 || frame.epoch != worker_epoch {
        Err(format!(
            "stale service request epoch {} (worker epoch {worker_epoch})",
            frame.epoch
        ))
    } else {
        match kind {
            #[cfg(feature = "webcodecs")]
            SERVICE_IMAGE_DECODE => worker_exec_image_decode(&frame.meta, frame.blob),
            #[cfg(feature = "webgpu")]
            SERVICE_GPU_COMPUTE => worker_exec_gpu_compute(&frame.meta, frame.blob),
            #[cfg(feature = "webcodecs")]
            SERVICE_VIDEO_DECODE => worker_exec_video_decode(&frame.meta, frame.blob),
            SERVICE_PRINT_PDF => worker_exec_print_pdf(host, &frame.meta),
            other => Err(format!("unknown ipc service kind {other}")),
        }
    };
    match result {
        Ok((resp_meta, resp_blob)) => worker_send_service_response(
            channel,
            encode_buf,
            ServiceHeader {
                request_id,
                epoch: worker_epoch,
                kind,
                ok: true,
                is_response: true,
            },
            &resp_meta,
            &resp_blob,
        ),
        Err(detail) => {
            let err_meta = serde_json::to_vec(&WireServiceError { detail })
                .map_err(|e| format!("service error encode failed: {e}"))?;
            worker_send_service_response(
                channel,
                encode_buf,
                ServiceHeader {
                    request_id,
                    epoch: worker_epoch,
                    kind,
                    ok: false,
                    is_response: true,
                },
                &err_meta,
                &[],
            )
        }
    }
}

#[inline(never)]
fn worker_handle_memory_pressure(
    host: &mut Option<Box<EngineHost>>,
    last_sent: &mut Option<(u64, u32, u32)>,
    encode_buf: &mut Vec<u8>,
    rx_buf: &mut Vec<u8>,
    channel: &SharedChannel,
    request_id: u64,
    critical: bool,
) -> Result<(), String> {
    let before = encode_buf.capacity().saturating_add(rx_buf.capacity());
    *encode_buf = Vec::new();
    *rx_buf = Vec::new();
    if critical {
        *last_sent = None;
    }
    if let Some(engine) = host.as_deref_mut() {
        engine.trim_memory();
    }
    let after = encode_buf.capacity().saturating_add(rx_buf.capacity());
    channel
        .send_json(&WorkerMessage::MemoryPressureAck {
            request_id,
            reclaimed_bytes: before.saturating_sub(after),
        })
        .map_err(|error| error.to_string())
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
    worker_loop_with_initial(channel, None)
}

fn worker_loop_with_initial(
    channel: Rc<SharedChannel>,
    mut pending: Option<HostMessage>,
) -> Result<(), String> {
    let mut host: Option<Box<EngineHost>> = None;
    let mut worker_epoch: u64 = 0;
    let mut last_sent: Option<(u64, u32, u32)> = None;
    let mut encode_buf: Vec<u8> = Vec::new();
    let mut rx_buf: Vec<u8> = Vec::new();

    while let Some(message) = match pending.take() {
        Some(msg) => Some(msg),
        None => recv_host_message(&channel, &mut rx_buf)?,
    } {
        match message {
            HostMessage::Init {
                epoch,
                width,
                height,
                scale,
                see_through,
                content_security_policy,
                locale,
                runtime_name,
                runtime_state,
                runtime_session,
                window_label,
                focused,
                enable_host_bridge,
                enable_script_dialogs,
                grants,
            } => {
                worker_epoch = epoch;
                last_sent = None;
                host = Some(worker_handle_init(
                    &channel,
                    WorkerInitArgs {
                        width,
                        height,
                        scale,
                        see_through,
                        content_security_policy,
                        locale,
                        runtime_name,
                        runtime_state,
                        runtime_session,
                        window_label,
                        focused,
                        enable_host_bridge,
                        enable_script_dialogs,
                        grants,
                    },
                ));
            }
            HostMessage::Navigate { request_id, url } => {
                worker_handle_navigate(&mut host, &channel, request_id, &url)?;
            }
            HostMessage::Input { request_id, event } => {
                worker_handle_input(&mut host, &mut last_sent, &channel, request_id, event)?;
            }
            HostMessage::Render { request_id } => {
                worker_handle_render(
                    &mut host,
                    &mut last_sent,
                    &mut encode_buf,
                    &channel,
                    request_id,
                )?;
            }
            HostMessage::AccessibilityTree { request_id } => {
                worker_handle_a11y_tree(&host, &channel, request_id)?;
            }
            HostMessage::AccessibilityAction { request_id, action } => {
                worker_handle_a11y_action(&mut host, &channel, request_id, action)?;
            }
            HostMessage::EmitEvent {
                request_id,
                name,
                payload,
            } => {
                worker_handle_emit(&mut host, &channel, request_id, &name, &payload)?;
            }
            HostMessage::CommandReply { .. } => {
                return Err("unexpected unsolicited command reply".into());
            }
            HostMessage::DialogReply { .. } => {
                return Err("unexpected unsolicited dialog reply".into());
            }
            HostMessage::ShowRecovery {
                request_id,
                status,
                detail,
            } => {
                last_sent = None;
                worker_handle_recovery(&mut host, &channel, request_id, status, &detail)?;
            }
            HostMessage::MemoryPressure {
                request_id,
                critical,
            } => {
                worker_handle_memory_pressure(
                    &mut host,
                    &mut last_sent,
                    &mut encode_buf,
                    &mut rx_buf,
                    &channel,
                    request_id,
                    critical,
                )?;
            }
            HostMessage::Service(frame) => {
                worker_handle_service(&mut host, worker_epoch, &mut encode_buf, &channel, *frame)?;
            }
            HostMessage::Shutdown => {
                if let Some(Err(error)) =
                    (host.as_mut()).map(|host| host.browser_mut().close_page())
                {
                    eprintln!("ceri: the page's storage was not saved: {error}");
                }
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
    pub window_label: String,
    pub focused: bool,
    pub grants: Vec<WireGrant>,
    pub max_restarts: u8,
    pub allow_jit: bool,
    pub block_non_microsoft_binaries: bool,
    pub request_timeout: Duration,
    pub memory_limit_bytes: Option<usize>,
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
            window_label: "main".to_string(),
            focused: true,
            grants: Vec::new(),
            max_restarts: 1,
            allow_jit: true,
            block_non_microsoft_binaries: false,
            request_timeout: COMMAND_TIMEOUT,
            memory_limit_bytes: None,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameStats {
    pub full_frames: u64,
    pub delta_frames: u64,
    pub total_wire_bytes: u64,
    pub peak_wire_bytes: usize,
    pub last_frame_wire_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventOutcome {
    pub dirty: bool,
    pub error: Option<String>,
    pub recovered_from_crash: bool,
    pub in_recovery_page: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageEvent {
    pub window: String,
    pub name: String,
    pub payload: String,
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
    pub ime_cursor_area: Option<[i32; 4]>,
    pub recovered_from_crash: bool,
    pub in_recovery_page: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryPressureOutcome {
    pub epoch: u64,
    pub reclaimed_bytes: usize,
    pub recovered_from_crash: bool,
    pub in_recovery_page: bool,
}

// reads framed worker responses on a dedicated thread so windows and unix pipes both support
const MAX_CRASH_REPORTS: usize = 64;

// bounded watchdog timeouts without blocking host recovery
struct IpcFrameReader {
    rx: mpsc::Receiver<Result<(u8, Vec<u8>), IpcError>>,
    recycle_tx: mpsc::SyncSender<Vec<u8>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl IpcFrameReader {
    fn spawn(read_pipe: File) -> Result<Self, String> {
        let (frame_tx, frame_rx) = mpsc::sync_channel::<Result<(u8, Vec<u8>), IpcError>>(4);
        let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(1);
        let join = std::thread::Builder::new()
            .name("ceri-ipc-rx".to_string())
            .spawn(move || {
                let mut reader = BufReader::with_capacity(IPC_PIPE_BUF_SIZE, read_pipe);
                loop {
                    let mut buf = recycle_rx.try_recv().unwrap_or_default();
                    match read_frame_into(&mut reader, &mut buf) {
                        Ok(tag) => {
                            if frame_tx.send(Ok((tag, buf))).is_err() {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = frame_tx.send(Err(err));
                            break;
                        }
                    }
                }
            })
            .map_err(|error| format!("could not start ipc reader thread: {error}"))?;
        Ok(Self {
            rx: frame_rx,
            recycle_tx,
            join: Some(join),
        })
    }

    // must be called after the worker child has exited so read_pipe returns eof promptly
    fn close_and_join(mut self) {
        let join = self.join.take();
        drop(self);
        if let Some(handle) = join {
            let _ = handle.join();
        }
    }

    fn recv_into(&self, dst: &mut Vec<u8>, deadline: std::time::Instant) -> Result<u8, IpcError> {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match self.rx.recv_timeout(remaining) {
            Ok(Ok((tag, buf))) => {
                let mut old = std::mem::replace(dst, buf);
                old.clear();
                shrink_buffer_if_oversized(&mut old, MIN_STAGING_KEEP_BYTES);
                if old.capacity() > 0 {
                    let _ = self.recycle_tx.try_send(old);
                }
                Ok(tag)
            }
            Ok(Err(err)) => Err(err),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(IpcError::Timeout(
                "renderer worker did not respond before watchdog deadline".into(),
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(IpcError::Disconnected("renderer ipc reader closed".into()))
            }
        }
    }
}

pub struct SandboxedRenderer {
    config: RendererConfig,
    broker: Arc<dyn HostResourceBroker>,
    command_bridge: Option<Arc<dyn HostCommandBridge>>,
    dialog_bridge: Option<Arc<dyn HostDialogBridge>>,
    child: Option<SandboxedChild>,
    reader: Option<IpcFrameReader>,
    writer: Option<BufWriter<File>>,
    worker_sandboxed: bool,
    focused: bool,
    current_url: Option<String>,
    last_frame: Option<RenderedFrame>,
    frame_stats: FrameStats,
    rx_buf: Vec<u8>,
    page_events: VecDeque<PageEvent>,
    restarts: u8,
    crashes: Vec<CrashReport>,
    recovery: Option<RecoveryState>,
    epoch: u64,
    next_request_id: u64,
}

impl SandboxedRenderer {
    pub fn spawn(
        config: RendererConfig,
        broker: Arc<dyn HostResourceBroker>,
    ) -> Result<Self, String> {
        Self::spawn_with_bridges(config, broker, RendererBridges::default())
    }

    pub fn spawn_with_bridge(
        config: RendererConfig,
        broker: Arc<dyn HostResourceBroker>,
        command_bridge: Arc<dyn HostCommandBridge>,
    ) -> Result<Self, String> {
        Self::spawn_with_bridges(
            config,
            broker,
            RendererBridges {
                commands: Some(command_bridge),
                dialogs: None,
            },
        )
    }

    pub fn spawn_with_bridges(
        config: RendererConfig,
        broker: Arc<dyn HostResourceBroker>,
        bridges: RendererBridges,
    ) -> Result<Self, String> {
        let focused = config.focused;
        let mut renderer = Self {
            config,
            broker,
            command_bridge: bridges.commands,
            dialog_bridge: bridges.dialogs,
            child: None,
            reader: None,
            writer: None,
            worker_sandboxed: false,
            focused,
            current_url: None,
            last_frame: None,
            frame_stats: FrameStats::default(),
            rx_buf: Vec::new(),
            page_events: VecDeque::new(),
            restarts: 0,
            crashes: Vec::new(),
            recovery: None,
            epoch: 0,
            next_request_id: 1,
        };
        renderer.start_worker()?;
        Ok(renderer)
    }

    // falls back directly to the engine recovery page if the worker cannot even launch
    pub fn spawn_or_recover(config: RendererConfig, broker: Arc<dyn HostResourceBroker>) -> Self {
        Self::spawn_or_recover_with_bridges(config, broker, RendererBridges::default())
    }

    pub fn spawn_or_recover_with_bridge(
        config: RendererConfig,
        broker: Arc<dyn HostResourceBroker>,
        command_bridge: Arc<dyn HostCommandBridge>,
    ) -> Self {
        Self::spawn_or_recover_with_bridges(
            config,
            broker,
            RendererBridges {
                commands: Some(command_bridge),
                dialogs: None,
            },
        )
    }

    pub fn spawn_or_recover_with_bridges(
        config: RendererConfig,
        broker: Arc<dyn HostResourceBroker>,
        bridges: RendererBridges,
    ) -> Self {
        let focused = config.focused;
        let mut renderer = Self {
            config,
            broker,
            command_bridge: bridges.commands,
            dialog_bridge: bridges.dialogs,
            child: None,
            reader: None,
            writer: None,
            worker_sandboxed: false,
            focused,
            current_url: None,
            last_frame: None,
            frame_stats: FrameStats::default(),
            rx_buf: Vec::new(),
            page_events: VecDeque::new(),
            restarts: 0,
            crashes: Vec::new(),
            recovery: None,
            epoch: 0,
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

    pub fn window_label(&self) -> &str {
        &self.config.window_label
    }

    pub fn current_url(&self) -> Option<&str> {
        self.current_url.as_deref()
    }

    pub fn current_origin(&self) -> Option<String> {
        self.current_url.as_deref().and_then(origin_of_url)
    }

    // replaces the worker process cleanly when crossing a site-isolation origin boundary
    pub fn recycle_process_for_origin_swap(&mut self) -> Result<u64, String> {
        self.shutdown();
        self.last_frame = None;
        self.rx_buf = Vec::new();
        self.page_events.clear();
        self.recovery = None;
        self.start_worker()?;
        Ok(self.epoch)
    }

    pub fn viewport(&self) -> Size {
        self.config.viewport
    }

    pub fn scale(&self) -> f32 {
        self.config.scale
    }

    pub fn is_focused(&self) -> bool {
        self.focused
    }

    pub fn frame_stats(&self) -> FrameStats {
        self.frame_stats
    }

    pub fn last_frame(&self) -> Option<&RenderedFrame> {
        self.recovery
            .as_ref()
            .map(|r| &r.frame)
            .or(self.last_frame.as_ref())
    }

    pub fn rx_buffer_capacity(&self) -> usize {
        self.rx_buf.capacity()
    }

    pub fn last_frame_wire_bytes(&self) -> usize {
        self.frame_stats.last_frame_wire_bytes
    }

    pub fn take_page_events(&mut self) -> Vec<PageEvent> {
        self.page_events.drain(..).collect()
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

    pub fn epoch(&self) -> u64 {
        self.epoch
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
        let report = self.poll_child_crash()?;
        self.reap_and_handle(report.clone());
        Some(report)
    }

    fn poll_child_crash(&mut self) -> Option<CrashReport> {
        let pid = self.child.as_ref()?.id();
        match self.child.as_mut()?.try_wait() {
            Ok(Some(code)) => {
                // clear child immediately once reaped so we never signal a reused pid
                self.child = None;
                Some(CrashReport {
                    pid,
                    exit_code: Some(code),
                    reason: format!("renderer process {pid} exited unexpectedly (code {code})"),
                })
            }
            Ok(None) => None,
            Err(error) => {
                self.child = None;
                Some(CrashReport {
                    pid,
                    exit_code: None,
                    reason: error.to_string(),
                })
            }
        }
    }

    fn record_crash(&mut self, report: CrashReport) {
        if self.crashes.len() >= MAX_CRASH_REPORTS {
            self.crashes.remove(0);
        }
        self.crashes.push(report);
    }

    fn force_recovery_with_report(&mut self, report: CrashReport) {
        self.teardown_worker(false);
        self.last_frame = None;
        self.rx_buf = Vec::new();
        self.page_events.clear();
        let detail = report.reason.clone();
        self.record_crash(report);
        self.enter_recovery(&detail);
    }

    // kills the live worker process without entering intentional shutdown, used for crash testing
    pub fn terminate_child(&mut self) -> Result<(), crate::sandbox::SandboxError> {
        if let Some(child) = self.child.as_mut() {
            child.kill()?;
            child.wait()?;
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
        if let WireInputEvent::Resize { width, height } = event
            && (self.config.viewport.width != width || self.config.viewport.height != height)
        {
            self.config.viewport = Size { width, height };
            self.last_frame = None;
        }
        if let WireInputEvent::ScaleChanged(scale) = event
            && scale.is_finite()
            && scale > 0.0
            && (self.config.scale - scale).abs() > f32::EPSILON
        {
            self.config.scale = scale;
            self.last_frame = None;
        }
        match event {
            WireInputEvent::Blur => self.focused = false,
            WireInputEvent::Focus => self.focused = true,
            _ => {}
        }
        if self.recovery.is_some() {
            return Ok(InputOutcome {
                handled: false,
                tasks_run: 0,
                frame_requested: false,
                ime_cursor_area: None,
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
                    ime_cursor_area,
                    ..
                }) if reply_id == request_id => {
                    return Ok(InputOutcome {
                        handled,
                        tasks_run,
                        frame_requested,
                        ime_cursor_area,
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
                            ime_cursor_area: None,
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
                            ime_cursor_area: None,
                            recovered_from_crash: false,
                            in_recovery_page: true,
                        });
                    }
                    recovered_from_crash = true;
                }
            }
        }
    }

    pub fn emit_event(&mut self, name: &str, payload: &str) -> Result<EventOutcome, String> {
        if self.recovery.is_some() {
            return Ok(EventOutcome {
                dirty: false,
                error: None,
                recovered_from_crash: false,
                in_recovery_page: true,
            });
        }
        let mut recovered_from_crash = false;
        loop {
            let request_id = self.next_id();
            match self.send_and_recv_json(&HostMessage::EmitEvent {
                request_id,
                name: name.to_string(),
                payload: payload.to_string(),
            }) {
                Ok(WorkerMessage::EventAck {
                    request_id: reply_id,
                    dirty,
                    error,
                }) if reply_id == request_id => {
                    return Ok(EventOutcome {
                        dirty,
                        error,
                        recovered_from_crash,
                        in_recovery_page: false,
                    });
                }
                Ok(other) => {
                    if !self.handle_crash(format!("unexpected event ack: {other:?}")) {
                        return Ok(EventOutcome {
                            dirty: false,
                            error: None,
                            recovered_from_crash: false,
                            in_recovery_page: true,
                        });
                    }
                    recovered_from_crash = true;
                }
                Err(error) => {
                    if !self.handle_crash(error.to_string()) {
                        return Ok(EventOutcome {
                            dirty: false,
                            error: None,
                            recovered_from_crash: false,
                            in_recovery_page: true,
                        });
                    }
                    recovered_from_crash = true;
                }
            }
        }
    }

    pub fn emit_event_json(
        &mut self,
        name: &str,
        payload: &impl Serialize,
    ) -> Result<EventOutcome, String> {
        let json = serde_json::to_string(payload)
            .map_err(|error| format!("event payload is not json: {error}"))?;
        self.emit_event(name, &json)
    }

    pub fn resize(&mut self, width: f32, height: f32, scale: f32) -> Result<InputOutcome, String> {
        if !width.is_finite()
            || !height.is_finite()
            || !scale.is_finite()
            || width <= 0.0
            || height <= 0.0
            || scale <= 0.0
            || width * scale > MAX_DIMENSION as f32
            || height * scale > MAX_DIMENSION as f32
        {
            return Err(format!(
                "invalid renderer resize {width}x{height} at scale {scale}"
            ));
        }
        let scale_changed = (self.config.scale - scale).abs() > f32::EPSILON;
        let mut outcome = self.input(WireInputEvent::Resize { width, height })?;
        if scale_changed && !outcome.in_recovery_page {
            let scaled = self.input(WireInputEvent::ScaleChanged(scale))?;
            outcome.handled |= scaled.handled;
            outcome.tasks_run += scaled.tasks_run;
            outcome.frame_requested |= scaled.frame_requested;
            outcome.recovered_from_crash |= scaled.recovered_from_crash;
            outcome.in_recovery_page |= scaled.in_recovery_page;
        }
        Ok(outcome)
    }

    pub fn set_focused(&mut self, focused: bool) -> Result<InputOutcome, String> {
        let was_focused = self.focused;
        self.focused = focused;
        if focused != was_focused {
            return self.input(if focused {
                WireInputEvent::Focus
            } else {
                WireInputEvent::Blur
            });
        }
        Ok(InputOutcome {
            handled: false,
            tasks_run: 0,
            frame_requested: false,
            ime_cursor_area: None,
            recovered_from_crash: false,
            in_recovery_page: self.recovery.is_some(),
        })
    }

    // renders in place into the host cache so delta frames avoid cloning the full rgba buffer
    pub fn render_cached(&mut self) -> Result<Option<&RenderedFrame>, String> {
        if self.recovery.is_some() {
            return Ok(self.recovery.as_ref().map(|r| &r.frame));
        }
        loop {
            let request_id = self.next_id();
            match self.send_and_recv_render(request_id) {
                Ok(true) => return Ok(self.last_frame.as_ref()),
                Ok(false) => return Ok(None),
                Err(error) => {
                    if !self.handle_crash(error.to_string()) {
                        return Ok(self.recovery.as_ref().map(|r| &r.frame));
                    }
                }
            }
        }
    }

    pub fn render(&mut self) -> Result<Option<RenderedFrame>, String> {
        Ok(self.render_cached()?.cloned())
    }

    pub fn accessibility_tree(&mut self) -> Result<Option<WireA11yNode>, String> {
        self.accessibility_tree_inner(None).map(|(_, tree)| tree)
    }

    pub fn accessibility_tree_at_epoch(
        &mut self,
        expected_epoch: u64,
    ) -> Result<(u64, Option<WireA11yNode>), String> {
        self.accessibility_tree_inner(Some(expected_epoch))
    }

    fn accessibility_tree_inner(
        &mut self,
        expected_epoch: Option<u64>,
    ) -> Result<(u64, Option<WireA11yNode>), String> {
        if let Some(expected) = expected_epoch
            && self.epoch != expected
        {
            return Err(format!(
                "stale renderer epoch {expected}, current epoch is {}",
                self.epoch
            ));
        }
        if let Some(recovery) = &self.recovery {
            return Ok((self.epoch, recovery.accessibility_tree.clone()));
        }
        loop {
            let epoch = self.epoch;
            let request_id = self.next_id();
            match self.send_and_recv_json(&HostMessage::AccessibilityTree { request_id }) {
                Ok(WorkerMessage::AccessibilityTree {
                    request_id: reply_id,
                    tree,
                }) if reply_id == request_id => return Ok((epoch, tree)),
                Ok(other) => {
                    let recovered = self.handle_crash(format!("unexpected a11y reply: {other:?}"));
                    if expected_epoch.is_some() {
                        return Err(format!(
                            "renderer epoch {epoch} fenced after a11y protocol failure"
                        ));
                    }
                    if !recovered {
                        return Ok((
                            self.epoch,
                            self.recovery
                                .as_ref()
                                .and_then(|r| r.accessibility_tree.clone()),
                        ));
                    }
                }
                Err(error) => {
                    let recovered = self.handle_crash(error.to_string());
                    if expected_epoch.is_some() {
                        return Err(format!(
                            "renderer epoch {epoch} fenced after a11y disconnect: {error}"
                        ));
                    }
                    if !recovered {
                        return Ok((
                            self.epoch,
                            self.recovery
                                .as_ref()
                                .and_then(|r| r.accessibility_tree.clone()),
                        ));
                    }
                }
            }
        }
    }

    pub fn perform_accessibility_action(&mut self, action: WireA11yAction) -> Result<bool, String> {
        self.perform_accessibility_action_inner(action, None)
            .map(|(_, handled)| handled)
    }

    pub fn perform_accessibility_action_at_epoch(
        &mut self,
        expected_epoch: u64,
        action: WireA11yAction,
    ) -> Result<(u64, bool), String> {
        self.perform_accessibility_action_inner(action, Some(expected_epoch))
    }

    fn perform_accessibility_action_inner(
        &mut self,
        action: WireA11yAction,
        expected_epoch: Option<u64>,
    ) -> Result<(u64, bool), String> {
        if let Some(expected) = expected_epoch
            && self.epoch != expected
        {
            return Err(format!(
                "stale renderer epoch {expected}, current epoch is {}",
                self.epoch
            ));
        }
        if self.recovery.is_some() {
            return Err("renderer is in recovery mode".to_string());
        }
        loop {
            let epoch = self.epoch;
            let request_id = self.next_id();
            match self.send_and_recv_json(&HostMessage::AccessibilityAction {
                request_id,
                action: action.clone(),
            }) {
                Ok(WorkerMessage::AccessibilityActionAck {
                    request_id: reply_id,
                    handled,
                    error,
                }) if reply_id == request_id => {
                    if let Some(detail) = error {
                        return Err(detail);
                    }
                    return Ok((epoch, handled));
                }
                Ok(other) => {
                    let recovered =
                        self.handle_crash(format!("unexpected a11y action reply: {other:?}"));
                    if expected_epoch.is_some() || !recovered {
                        return Err(format!(
                            "renderer epoch {epoch} fenced after a11y action protocol failure"
                        ));
                    }
                }
                Err(error) => {
                    let recovered = self.handle_crash(error.to_string());
                    if expected_epoch.is_some() || !recovered {
                        return Err(format!(
                            "renderer epoch {epoch} fenced after a11y action disconnect: {error}"
                        ));
                    }
                }
            }
        }
    }

    pub fn decode_image(
        &mut self,
        request: &ImageDecodeIpcRequest,
    ) -> Result<ImageDecodeIpcReply, String> {
        self.decode_image_inner(request, None)
    }

    pub fn decode_image_at_epoch(
        &mut self,
        expected_epoch: u64,
        request: &ImageDecodeIpcRequest,
    ) -> Result<ImageDecodeIpcReply, String> {
        self.decode_image_inner(request, Some(expected_epoch))
    }

    #[inline(never)]
    fn decode_image_inner(
        &mut self,
        request: &ImageDecodeIpcRequest,
        expected_epoch: Option<u64>,
    ) -> Result<ImageDecodeIpcReply, String> {
        if request.mime_type.len() > 128 {
            return Err("image mime type exceeds 128 bytes".to_string());
        }
        if request.data.is_empty() || request.data.len() > MAX_IMAGE_IPC_BYTES {
            return Err(format!(
                "image payload {} outside 1..={MAX_IMAGE_IPC_BYTES}",
                request.data.len()
            ));
        }
        let wire_req = WireImageDecodeReq {
            mime_type: request.mime_type.clone(),
            frame_index: request.frame_index,
            complete_frames_only: request.complete_frames_only,
        };
        let meta = serde_json::to_vec(&wire_req)
            .map_err(|e| format!("image decode request encode failed: {e}"))?;
        let (epoch, resp_meta, rgba) =
            self.send_service_request(SERVICE_IMAGE_DECODE, &meta, &request.data, expected_epoch)?;
        let resp: WireImageDecodeResp = serde_json::from_slice(&resp_meta)
            .map_err(|e| format!("invalid image decode response metadata: {e}"))?;
        let expected_rgba = (resp.width as usize)
            .checked_mul(resp.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "decoded image dimensions overflow".to_string())?;
        if rgba.len() != expected_rgba {
            return Err(format!(
                "decoded image rgba length {} does not match {}x{}x4",
                rgba.len(),
                resp.width,
                resp.height
            ));
        }
        Ok(ImageDecodeIpcReply {
            epoch,
            width: resp.width,
            height: resp.height,
            frame_count: resp.frame_count,
            duration_us: resp.duration_us,
            animated: resp.animated,
            rgba,
        })
    }

    pub fn run_gpu_compute(
        &mut self,
        request: &GpuComputeIpcRequest,
    ) -> Result<GpuComputeIpcReply, String> {
        self.run_gpu_compute_inner(request, None)
    }

    pub fn run_gpu_compute_at_epoch(
        &mut self,
        expected_epoch: u64,
        request: &GpuComputeIpcRequest,
    ) -> Result<GpuComputeIpcReply, String> {
        self.run_gpu_compute_inner(request, Some(expected_epoch))
    }

    #[inline(never)]
    fn run_gpu_compute_inner(
        &mut self,
        request: &GpuComputeIpcRequest,
        expected_epoch: Option<u64>,
    ) -> Result<GpuComputeIpcReply, String> {
        if request.wgsl.is_empty() || request.wgsl.len() > MAX_GPU_WGSL_BYTES {
            return Err(format!(
                "gpu wgsl length {} outside 1..={MAX_GPU_WGSL_BYTES}",
                request.wgsl.len()
            ));
        }
        if request.entry_point.is_empty() || request.entry_point.len() > 256 {
            return Err("gpu compute entry point length outside 1..=256".to_string());
        }
        if request.output_bytes == 0
            || request.output_bytes as usize > MAX_GPU_IPC_BYTES
            || !request.output_bytes.is_multiple_of(4)
        {
            return Err(format!(
                "gpu output_bytes {} must be non-zero, 4-byte aligned, and <= {MAX_GPU_IPC_BYTES}",
                request.output_bytes
            ));
        }
        if !request.input.is_empty()
            && (request.input.len() > MAX_GPU_IPC_BYTES || !request.input.len().is_multiple_of(4))
        {
            return Err(format!(
                "gpu input length {} must be 4-byte aligned and <= {MAX_GPU_IPC_BYTES}",
                request.input.len()
            ));
        }
        if let Some(ref uniform) = request.uniform
            && (uniform.is_empty() || uniform.len() > 64 * 1024 || !uniform.len().is_multiple_of(4))
        {
            return Err(format!(
                "gpu uniform length {} must be 1..=65536 and 4-byte aligned",
                uniform.len()
            ));
        }
        let [wx, wy, wz] = request.workgroups;
        let total_groups = u64::from(wx)
            .saturating_mul(u64::from(wy))
            .saturating_mul(u64::from(wz));
        if wx == 0 || wy == 0 || wz == 0 || total_groups > 65_535 {
            return Err(format!(
                "gpu workgroups [{wx}, {wy}, {wz}] outside ipc dispatch cap (total <= 65535)"
            ));
        }
        let wire_req = WireGpuComputeReq {
            wgsl: request.wgsl.clone(),
            entry_point: request.entry_point.clone(),
            workgroups: request.workgroups,
            uniform: request.uniform.clone(),
            output_bytes: request.output_bytes,
            prefer_software: request.prefer_software,
        };
        let meta = serde_json::to_vec(&wire_req)
            .map_err(|e| format!("gpu compute request encode failed: {e}"))?;
        let (epoch, resp_meta, output) =
            self.send_service_request(SERVICE_GPU_COMPUTE, &meta, &request.input, expected_epoch)?;
        let resp: WireGpuComputeResp = serde_json::from_slice(&resp_meta)
            .map_err(|e| format!("invalid gpu compute response metadata: {e}"))?;
        if output.len() != request.output_bytes as usize {
            return Err(format!(
                "gpu compute output length {} does not match requested {}",
                output.len(),
                request.output_bytes
            ));
        }
        Ok(GpuComputeIpcReply {
            epoch,
            backend: resp.backend,
            output,
        })
    }

    pub fn decode_video_chunk(
        &mut self,
        request: &VideoDecodeIpcRequest,
    ) -> Result<VideoDecodeIpcReply, String> {
        self.decode_video_chunk_inner(request, None)
    }

    pub fn decode_video_chunk_at_epoch(
        &mut self,
        expected_epoch: u64,
        request: &VideoDecodeIpcRequest,
    ) -> Result<VideoDecodeIpcReply, String> {
        self.decode_video_chunk_inner(request, Some(expected_epoch))
    }

    #[inline(never)]
    fn decode_video_chunk_inner(
        &mut self,
        request: &VideoDecodeIpcRequest,
        expected_epoch: Option<u64>,
    ) -> Result<VideoDecodeIpcReply, String> {
        if request.codec.len() > 128 {
            return Err("video codec string exceeds 128 bytes".to_string());
        }
        if request
            .description
            .as_ref()
            .is_some_and(|d| d.len() > 64 * 1024)
        {
            return Err("video decoder description exceeds 64 KiB".to_string());
        }
        if request.chunk_data.len() > MAX_VIDEO_IPC_BYTES {
            return Err(format!(
                "video chunk {} exceeds ipc limit {MAX_VIDEO_IPC_BYTES}",
                request.chunk_data.len()
            ));
        }
        let wire_req = WireVideoDecodeReq {
            codec: request.codec.clone(),
            coded_width: request.coded_width,
            coded_height: request.coded_height,
            description: request.description.clone(),
            timestamp_us: request.timestamp_us,
            duration_us: request.duration_us,
            keyframe: request.keyframe,
        };
        let meta = serde_json::to_vec(&wire_req)
            .map_err(|e| format!("video decode request encode failed: {e}"))?;
        let (epoch, resp_meta, bgra_blob) = self.send_service_request(
            SERVICE_VIDEO_DECODE,
            &meta,
            &request.chunk_data,
            expected_epoch,
        )?;
        let resp: WireVideoDecodeResp = serde_json::from_slice(&resp_meta)
            .map_err(|e| format!("invalid video decode response metadata: {e}"))?;
        for frame in &resp.frames {
            let expected_bytes = (frame.width as usize)
                .checked_mul(frame.height as usize)
                .and_then(|px| px.checked_mul(4))
                .ok_or_else(|| "decoded video frame dimensions overflow".to_string())?;
            let end = frame
                .byte_offset
                .checked_add(frame.byte_len)
                .ok_or_else(|| "decoded video frame range overflow".to_string())?;
            if frame.byte_len != expected_bytes || end > bgra_blob.len() {
                return Err(format!(
                    "decoded video frame slice {}..{} invalid for {}x{} blob of {} bytes",
                    frame.byte_offset,
                    end,
                    frame.width,
                    frame.height,
                    bgra_blob.len()
                ));
            }
        }
        Ok(VideoDecodeIpcReply {
            epoch,
            supported: resp.supported,
            hardware: resp.hardware,
            frames: resp.frames,
            bgra_blob,
        })
    }

    pub fn print_pdf(&mut self, options: PrintOptions) -> Result<PrintPdfIpcReply, String> {
        self.print_pdf_inner(options, None)
    }

    pub fn print_pdf_at_epoch(
        &mut self,
        expected_epoch: u64,
        options: PrintOptions,
    ) -> Result<PrintPdfIpcReply, String> {
        self.print_pdf_inner(options, Some(expected_epoch))
    }

    #[inline(never)]
    fn print_pdf_inner(
        &mut self,
        options: PrintOptions,
        expected_epoch: Option<u64>,
    ) -> Result<PrintPdfIpcReply, String> {
        options.validate()?;
        let wire_req = WirePrintPdfReq {
            paper_width_pt: options.paper_width_pt,
            paper_height_pt: options.paper_height_pt,
            margins_pt: options.margins_pt,
            landscape: options.landscape,
            scale: options.scale,
            dpi: options.dpi,
            print_background: options.print_background,
            max_pages: options.max_pages.min(200),
        };
        let meta = serde_json::to_vec(&wire_req)
            .map_err(|e| format!("print pdf request encode failed: {e}"))?;
        let (epoch, resp_meta, pdf) =
            self.send_service_request(SERVICE_PRINT_PDF, &meta, &[], expected_epoch)?;
        let resp: WirePrintPdfResp = serde_json::from_slice(&resp_meta)
            .map_err(|e| format!("invalid print pdf response metadata: {e}"))?;
        if resp.page_count == 0 || !pdf.starts_with(b"%PDF-") {
            return Err("renderer returned malformed pdf payload".to_string());
        }
        Ok(PrintPdfIpcReply {
            epoch,
            page_count: resp.page_count,
            pdf,
        })
    }

    pub fn notify_memory_pressure(
        &mut self,
        critical: bool,
    ) -> Result<MemoryPressureOutcome, String> {
        let mut host_reclaimed = self.rx_buf.capacity();
        self.rx_buf = Vec::new();
        if critical && let Some(frame) = self.last_frame.take() {
            host_reclaimed = host_reclaimed.saturating_add(frame.rgba.capacity());
        }
        if self.recovery.is_some() {
            return Ok(MemoryPressureOutcome {
                epoch: self.epoch,
                reclaimed_bytes: host_reclaimed,
                recovered_from_crash: false,
                in_recovery_page: true,
            });
        }
        let mut recovered = false;
        loop {
            let request_id = self.next_id();
            match self.send_and_recv_json(&HostMessage::MemoryPressure {
                request_id,
                critical,
            }) {
                Ok(WorkerMessage::MemoryPressureAck {
                    request_id: reply_id,
                    reclaimed_bytes,
                }) if reply_id == request_id => {
                    self.rx_buf = Vec::new();
                    return Ok(MemoryPressureOutcome {
                        epoch: self.epoch,
                        reclaimed_bytes: host_reclaimed.saturating_add(reclaimed_bytes),
                        recovered_from_crash: recovered,
                        in_recovery_page: false,
                    });
                }
                Ok(other) => {
                    let detail = format!("unexpected reply during memory pressure: {other:?}");
                    if self.handle_crash(detail) {
                        recovered = true;
                        continue;
                    }
                    return Ok(MemoryPressureOutcome {
                        epoch: self.epoch,
                        reclaimed_bytes: host_reclaimed,
                        recovered_from_crash: false,
                        in_recovery_page: true,
                    });
                }
                Err(error) => {
                    if self.handle_crash(error.to_string()) {
                        recovered = true;
                        continue;
                    }
                    return Ok(MemoryPressureOutcome {
                        epoch: self.epoch,
                        reclaimed_bytes: host_reclaimed,
                        recovered_from_crash: false,
                        in_recovery_page: true,
                    });
                }
            }
        }
    }

    fn teardown_worker(&mut self, graceful: bool) {
        let already_exited = self
            .child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))));
        if graceful
            && !already_exited
            && let Some(writer) = self.writer.as_mut()
        {
            let _ = write_json(writer, &HostMessage::Shutdown);
        }
        // drop write pipe first so worker sees stdin eof, reap child, then join reader thread
        self.writer = None;
        if let Some(mut child) = self.child.take()
            && !already_exited
        {
            let mut reaped = false;
            if graceful {
                // the page hears that it is closed and saves its storage meanwhile
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
                while std::time::Instant::now() < deadline {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        reaped = true;
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            if !reaped {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if let Some(reader) = self.reader.take() {
            reader.close_and_join();
        }
        self.rx_buf = Vec::new();
    }

    pub fn shutdown(&mut self) {
        self.teardown_worker(true);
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
            let mut job = crate::sandbox::JobLimits::renderer_default();
            if let Some(limit) = self.config.memory_limit_bytes {
                job.process_memory_limit = Some(limit);
                job.job_memory_limit = Some(limit);
            }
            cmd.restricted_token(crate::sandbox::RestrictedTokenConfig::worker_initial_token())
                .job_limits(job)
                .mitigations(crate::sandbox::MitigationPolicy {
                    block_non_microsoft_binaries: self.config.block_non_microsoft_binaries,
                    ..crate::sandbox::MitigationPolicy::renderer_default(self.config.allow_jit)
                });
        }
        #[cfg(target_os = "linux")]
        {
            cmd.namespaces(crate::sandbox::NamespaceConfig::renderer_default())
                .no_new_privs(true)
                .dumpable(false)
                .resource_limits(crate::sandbox::ResourceLimits {
                    core_bytes: Some(0),
                    max_open_files: Some(256),
                    address_space_bytes: self.config.memory_limit_bytes.map(|n| n as u64),
                    max_processes: None,
                });
        }
        // the kernel holds no process to an address space limit, so there is none to set
        #[cfg(target_os = "macos")]
        cmd.resource_limits(crate::sandbox::ResourceLimits {
            core_bytes: Some(0),
            max_open_files: Some(256),
            address_space_bytes: None,
            max_processes: None,
        });
        cmd
    }

    fn start_worker(&mut self) -> Result<(), String> {
        // reaps child and joins reader thread automatically if any early handshake step fails
        struct SpawnGuard {
            child: Option<SandboxedChild>,
            reader: Option<IpcFrameReader>,
        }
        impl Drop for SpawnGuard {
            fn drop(&mut self) {
                #[cfg(test)]
                let reap_start = std::time::Instant::now();
                #[cfg(test)]
                let mut reaped: Option<(u32, Option<i32>)> = None;
                if let Some(mut child) = self.child.take() {
                    #[cfg(test)]
                    let pid = child.id();
                    let status = match child.try_wait() {
                        Ok(Some(code)) => Some(code),
                        _ => {
                            let _ = child.kill();
                            child.wait().ok()
                        }
                    };
                    #[cfg(test)]
                    {
                        reaped = Some((pid, status));
                    }
                    let _ = status;
                }
                if let Some(reader) = self.reader.take() {
                    reader.close_and_join();
                }
                #[cfg(test)]
                if let Some((pid, status)) = reaped {
                    tests::record_spawn_guard_reap(pid, status, reap_start.elapsed());
                }
            }
        }

        let cmd = self.build_command();
        let mut guard = SpawnGuard {
            child: Some(cmd.spawn().map_err(|error| error.to_string())?),
            reader: None,
        };
        let (read_pipe, write_pipe) = guard
            .child
            .as_mut()
            .expect("child present")
            .take_ipc()
            .ok_or_else(|| "sandboxed child did not expose ipc pipes".to_string())?;
        guard.reader = Some(IpcFrameReader::spawn(read_pipe)?);
        let mut writer = BufWriter::with_capacity(IPC_PIPE_BUF_SIZE, write_pipe);

        // allow enough startup headroom for cold process launch even with tight request timeouts
        let handshake_deadline =
            std::time::Instant::now() + self.config.request_timeout.max(Duration::from_secs(5));
        let mut payload = Vec::new();
        let tag = guard
            .reader
            .as_ref()
            .expect("reader present")
            .recv_into(&mut payload, handshake_deadline)
            .map_err(|error| error.to_string())?;
        if tag != FRAME_JSON {
            return Err(format!("expected worker Ready frame, got tag {tag}"));
        }
        let ready: WorkerMessage = serde_json::from_slice(&payload)
            .map_err(|error| format!("invalid worker Ready payload: {error}"))?;
        let WorkerMessage::Ready { sandboxed, .. } = ready else {
            return Err(format!("expected worker Ready message, got {ready:?}"));
        };

        let next_epoch = self.epoch.saturating_add(1);
        write_json(
            &mut writer,
            &HostMessage::Init {
                epoch: next_epoch,
                width: self.config.viewport.width,
                height: self.config.viewport.height,
                scale: self.config.scale,
                see_through: self.config.see_through,
                content_security_policy: self.config.content_security_policy.clone(),
                locale: self.config.locale.clone(),
                runtime_name: self.config.runtime_name.clone(),
                runtime_state: self.config.runtime_state.clone(),
                runtime_session: self.config.runtime_session.clone(),
                window_label: self.config.window_label.clone(),
                focused: self.focused,
                enable_host_bridge: self.command_bridge.is_some(),
                enable_script_dialogs: self.dialog_bridge.is_some(),
                grants: self.config.grants.clone(),
            },
        )
        .map_err(|error| error.to_string())?;

        self.child = guard.child.take();
        self.reader = guard.reader.take();
        self.writer = Some(writer);
        self.worker_sandboxed = sandboxed;
        self.epoch = next_epoch;
        self.last_frame = None;
        Ok(())
    }

    fn send_and_recv_json(&mut self, msg: &HostMessage) -> Result<WorkerMessage, IpcError> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| IpcError::Disconnected("no active renderer pipe".into()))?;
        write_json(writer, msg)?;
        let mut deadline = std::time::Instant::now() + self.config.request_timeout;
        let mut callbacks = 0usize;
        loop {
            let tag = self.read_next_frame_into_buf(deadline)?;
            match tag {
                FRAME_COMMAND => {
                    callbacks += 1;
                    if callbacks > MAX_CALLBACKS_PER_REQUEST {
                        return Err(IpcError::Protocol(
                            "worker exceeded per-request callback limit".into(),
                        ));
                    }
                    let payload = std::mem::take(&mut self.rx_buf);
                    let res = self.answer_command(&payload);
                    self.rx_buf = payload;
                    res?;
                    continue;
                }
                FRAME_JSON => {
                    let reply = decode_worker_message(FRAME_JSON, &self.rx_buf)?;
                    match reply {
                        WorkerMessage::ResourceRequest { id, url } => {
                            callbacks += 1;
                            if callbacks > MAX_CALLBACKS_PER_REQUEST {
                                return Err(IpcError::Protocol(
                                    "worker exceeded per-request callback limit".into(),
                                ));
                            }
                            self.answer_resource(id, &url)?;
                            continue;
                        }
                        WorkerMessage::DialogRequest { id, kind } => {
                            callbacks += 1;
                            if callbacks > MAX_CALLBACKS_PER_REQUEST {
                                return Err(IpcError::Protocol(
                                    "worker exceeded per-request callback limit".into(),
                                ));
                            }
                            self.answer_dialog(id, kind)?;
                            deadline = std::time::Instant::now() + self.config.request_timeout;
                            continue;
                        }
                        WorkerMessage::PageEvent { name, payload, .. } => {
                            callbacks += 1;
                            if callbacks > MAX_CALLBACKS_PER_REQUEST {
                                return Err(IpcError::Protocol(
                                    "worker exceeded per-request callback limit".into(),
                                ));
                            }
                            self.record_page_event(name, payload);
                            continue;
                        }
                        other => return Ok(other),
                    }
                }
                other => {
                    return Err(IpcError::Protocol(format!(
                        "expected json reply frame, got tag {other}"
                    )));
                }
            }
        }
    }

    fn send_and_recv_render(&mut self, request_id: u64) -> Result<bool, IpcError> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| IpcError::Disconnected("no active renderer pipe".into()))?;
        write_frame(writer, FRAME_RENDER_REQ, &request_id.to_le_bytes())?;
        let mut deadline = std::time::Instant::now() + self.config.request_timeout;
        let mut callbacks = 0usize;
        loop {
            let tag = self.read_next_frame_into_buf(deadline)?;
            match tag {
                FRAME_COMMAND => {
                    callbacks += 1;
                    if callbacks > MAX_CALLBACKS_PER_REQUEST {
                        return Err(IpcError::Protocol(
                            "worker exceeded per-request callback limit".into(),
                        ));
                    }
                    let payload = std::mem::take(&mut self.rx_buf);
                    let res = self.answer_command(&payload);
                    self.rx_buf = payload;
                    res?;
                }
                FRAME_RGBA => {
                    let wire_len = self.rx_buf.len();
                    decode_rgba_frame_into(&self.rx_buf, Some(request_id), &mut self.last_frame)?;
                    let frame_bytes = self.last_frame.as_ref().map_or(0, |frame| frame.rgba.len());
                    self.frame_stats.full_frames = self.frame_stats.full_frames.saturating_add(1);
                    self.frame_stats.total_wire_bytes = self
                        .frame_stats
                        .total_wire_bytes
                        .saturating_add(wire_len as u64);
                    self.frame_stats.peak_wire_bytes =
                        self.frame_stats.peak_wire_bytes.max(wire_len);
                    self.frame_stats.last_frame_wire_bytes = wire_len;
                    shrink_buffer_if_oversized(&mut self.rx_buf, frame_bytes);
                    return Ok(true);
                }
                FRAME_RGBA_DELTA => {
                    let wire_len = self.rx_buf.len();
                    let base = self.last_frame.as_mut().ok_or_else(|| {
                        IpcError::Protocol("delta frame arrived without a prior full frame".into())
                    })?;
                    apply_rgba_delta_from_wire(base, request_id, &self.rx_buf)?;
                    let frame_bytes = base.rgba.len();
                    self.frame_stats.delta_frames = self.frame_stats.delta_frames.saturating_add(1);
                    self.frame_stats.total_wire_bytes = self
                        .frame_stats
                        .total_wire_bytes
                        .saturating_add(wire_len as u64);
                    self.frame_stats.peak_wire_bytes =
                        self.frame_stats.peak_wire_bytes.max(wire_len);
                    self.frame_stats.last_frame_wire_bytes = wire_len;
                    shrink_buffer_if_oversized(&mut self.rx_buf, frame_bytes);
                    return Ok(true);
                }
                FRAME_JSON => {
                    let reply = decode_worker_message(FRAME_JSON, &self.rx_buf)?;
                    match reply {
                        WorkerMessage::ResourceRequest { id, url } => {
                            callbacks += 1;
                            if callbacks > MAX_CALLBACKS_PER_REQUEST {
                                return Err(IpcError::Protocol(
                                    "worker exceeded per-request callback limit".into(),
                                ));
                            }
                            self.answer_resource(id, &url)?;
                        }
                        WorkerMessage::DialogRequest { id, kind } => {
                            callbacks += 1;
                            if callbacks > MAX_CALLBACKS_PER_REQUEST {
                                return Err(IpcError::Protocol(
                                    "worker exceeded per-request callback limit".into(),
                                ));
                            }
                            self.answer_dialog(id, kind)?;
                            deadline = std::time::Instant::now() + self.config.request_timeout;
                        }
                        WorkerMessage::PageEvent { name, payload, .. } => {
                            callbacks += 1;
                            if callbacks > MAX_CALLBACKS_PER_REQUEST {
                                return Err(IpcError::Protocol(
                                    "worker exceeded per-request callback limit".into(),
                                ));
                            }
                            self.record_page_event(name, payload);
                        }
                        WorkerMessage::NoFrame {
                            request_id: reply_id,
                        } if reply_id == request_id => return Ok(false),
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

    #[inline(never)]
    fn send_service_request(
        &mut self,
        kind: u8,
        meta_bytes: &[u8],
        blob: &[u8],
        expected_epoch: Option<u64>,
    ) -> Result<(u64, Vec<u8>, Vec<u8>), String> {
        if meta_bytes.len() > MAX_SERVICE_META_BYTES {
            return Err(format!(
                "service metadata {} exceeds limit {MAX_SERVICE_META_BYTES}",
                meta_bytes.len()
            ));
        }
        let blob_limit = service_blob_limit(kind, false).map_err(|e| e.to_string())?;
        if blob.len() > blob_limit {
            return Err(format!(
                "service blob {} exceeds limit {blob_limit} for kind {kind}",
                blob.len()
            ));
        }
        if let Some(expected) = expected_epoch
            && self.epoch != expected
        {
            return Err(format!(
                "stale renderer epoch: expected {expected}, active {}",
                self.epoch
            ));
        }
        if self.recovery.is_some() {
            return Err("sandboxed renderer is in recovery mode".to_string());
        }
        let mut retried = false;
        loop {
            if let Some(expected) = expected_epoch
                && self.epoch != expected
            {
                return Err(format!(
                    "stale renderer epoch: expected {expected}, active {}",
                    self.epoch
                ));
            }
            let active_epoch = self.epoch;
            let request_id = self.next_id();
            let header = ServiceHeader {
                request_id,
                epoch: active_epoch,
                kind,
                ok: true,
                is_response: false,
            };
            match self.send_and_recv_service_once(header, meta_bytes, blob) {
                Ok(resp) => {
                    if !resp.ok {
                        let detail = serde_json::from_slice::<WireServiceError>(&resp.meta)
                            .map(|err| err.detail)
                            .unwrap_or_else(|_| "renderer service request failed".to_string());
                        return Err(detail);
                    }
                    return Ok((resp.epoch, resp.meta, resp.blob));
                }
                Err(error) => {
                    let restarted = self.handle_crash(error.to_string());
                    if let Some(expected) = expected_epoch {
                        return Err(format!(
                            "renderer epoch {expected} fenced after worker crash (active epoch {}): {error}",
                            self.epoch
                        ));
                    }
                    if restarted && !retried {
                        retried = true;
                        continue;
                    }
                    return Err(format!(
                        "sandboxed renderer service request failed after crash: {error}"
                    ));
                }
            }
        }
    }

    #[inline(never)]
    fn send_and_recv_service_once(
        &mut self,
        header: ServiceHeader,
        meta_bytes: &[u8],
        blob: &[u8],
    ) -> Result<ServiceFrame, IpcError> {
        let mut head = Vec::new();
        encode_service_header_into(header, meta_bytes, blob.len(), &mut head)?;
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| IpcError::Disconnected("no active renderer pipe".into()))?;
        write_frame_parts(writer, FRAME_SERVICE_REQ, &head, blob)?;

        let mut deadline = std::time::Instant::now() + self.config.request_timeout;
        let mut callbacks = 0usize;
        loop {
            let tag = self.read_next_frame_into_buf(deadline)?;
            match tag {
                FRAME_SERVICE_RESP => {
                    let resp = decode_service_frame(&self.rx_buf, true)?;
                    shrink_buffer_if_oversized(&mut self.rx_buf, MIN_STAGING_KEEP_BYTES);
                    if resp.request_id != header.request_id {
                        return Err(IpcError::Protocol(format!(
                            "service response id mismatch: expected {}, got {}",
                            header.request_id, resp.request_id
                        )));
                    }
                    if resp.epoch != header.epoch {
                        return Err(IpcError::Protocol(format!(
                            "service response epoch mismatch: expected {}, got {}",
                            header.epoch, resp.epoch
                        )));
                    }
                    if resp.kind != header.kind {
                        return Err(IpcError::Protocol(format!(
                            "service response kind mismatch: expected {}, got {}",
                            header.kind, resp.kind
                        )));
                    }
                    return Ok(resp);
                }
                FRAME_COMMAND => {
                    callbacks += 1;
                    if callbacks > MAX_CALLBACKS_PER_REQUEST {
                        return Err(IpcError::Protocol(
                            "worker exceeded per-request callback limit".into(),
                        ));
                    }
                    let payload = std::mem::take(&mut self.rx_buf);
                    let res = self.answer_command(&payload);
                    self.rx_buf = payload;
                    res?;
                }
                FRAME_JSON => {
                    let reply = decode_worker_message(FRAME_JSON, &self.rx_buf)?;
                    match reply {
                        WorkerMessage::ResourceRequest { id, url } => {
                            callbacks += 1;
                            if callbacks > MAX_CALLBACKS_PER_REQUEST {
                                return Err(IpcError::Protocol(
                                    "worker exceeded per-request callback limit".into(),
                                ));
                            }
                            self.answer_resource(id, &url)?;
                        }
                        WorkerMessage::DialogRequest { id, kind } => {
                            callbacks += 1;
                            if callbacks > MAX_CALLBACKS_PER_REQUEST {
                                return Err(IpcError::Protocol(
                                    "worker exceeded per-request callback limit".into(),
                                ));
                            }
                            self.answer_dialog(id, kind)?;
                            deadline = std::time::Instant::now() + self.config.request_timeout;
                        }
                        WorkerMessage::PageEvent { name, payload, .. } => {
                            callbacks += 1;
                            if callbacks > MAX_CALLBACKS_PER_REQUEST {
                                return Err(IpcError::Protocol(
                                    "worker exceeded per-request callback limit".into(),
                                ));
                            }
                            self.record_page_event(name, payload);
                        }
                        WorkerMessage::Error { detail, .. } => {
                            return Err(IpcError::Protocol(detail));
                        }
                        other => {
                            return Err(IpcError::Protocol(format!(
                                "unexpected reply during service request: {other:?}"
                            )));
                        }
                    }
                }
                other => {
                    return Err(IpcError::Protocol(format!(
                        "unexpected frame tag {other} during service request"
                    )));
                }
            }
        }
    }

    fn read_next_frame_into_buf(&mut self, deadline: std::time::Instant) -> Result<u8, IpcError> {
        let reader = self
            .reader
            .as_ref()
            .ok_or_else(|| IpcError::Disconnected("no active renderer pipe".into()))?;
        reader.recv_into(&mut self.rx_buf, deadline)
    }

    fn answer_dialog(&mut self, id: u64, kind: WireDialogKind) -> Result<(), IpcError> {
        let window = self.config.window_label.clone();
        let (confirmed, text) = match (&self.dialog_bridge, kind) {
            (Some(bridge), WireDialogKind::Alert { title, message }) => {
                bridge.alert(&window, &title, &message);
                (true, None)
            }
            (Some(bridge), WireDialogKind::Confirm { title, message }) => {
                (bridge.confirm(&window, &title, &message), None)
            }
            (
                Some(bridge),
                WireDialogKind::Prompt {
                    title,
                    message,
                    default,
                },
            ) => {
                let text = bridge.prompt(&window, &title, &message, &default);
                (text.is_some(), text)
            }
            (None, WireDialogKind::Alert { .. }) => (true, None),
            (None, WireDialogKind::Confirm { .. } | WireDialogKind::Prompt { .. }) => (false, None),
        };
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| IpcError::Disconnected("no active renderer pipe".into()))?;
        write_json(
            writer,
            &HostMessage::DialogReply {
                id,
                confirmed,
                text,
            },
        )
    }

    fn answer_resource(&mut self, id: u64, url: &str) -> Result<(), IpcError> {
        let reply = self.broker.resolve(url);
        let mut encoded = encode_resource_reply(id, &reply);
        if encoded.len() > MAX_BINARY_FRAME {
            // return a bounded error reply rather than tripping the ipc frame limit
            let fallback = ResourceReply::Error("resource exceeds ipc frame limit".to_string());
            encoded = encode_resource_reply(id, &fallback);
        }
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| IpcError::Disconnected("no active renderer pipe".into()))?;
        write_frame(writer, FRAME_RESOURCE, &encoded)
    }

    fn answer_command(&mut self, payload: &[u8]) -> Result<(), IpcError> {
        let (id, mut call) = decode_command_invoke(payload)?;
        // stamp authoritative host window label and verify origin against host navigation state
        call.window = self.config.window_label.clone();
        let expected_origin = self.current_url.as_deref().and_then(origin_of_url);
        let result = match &self.command_bridge {
            None => Err(CommandError::new(
                "bridge-unavailable",
                "the host bridge is unavailable",
            )),
            Some(bridge) => {
                let origin_matches = match expected_origin.as_deref() {
                    Some(expected) => call.origin.eq_ignore_ascii_case(expected),
                    None => false,
                };
                if !origin_matches {
                    Err(CommandError::new(
                        "denied",
                        format!("{} is not allowed for origin {}", call.command, call.origin),
                    ))
                } else if !bridge.permits(&call.window, &call.origin, &call.command) {
                    Err(CommandError::new(
                        "denied",
                        format!(
                            "{} is not allowed for window {} at {}",
                            call.command, call.window, call.origin
                        ),
                    ))
                } else {
                    bridge.invoke(call)
                }
            }
        };
        let reply = match result {
            Ok(value) => HostMessage::CommandReply {
                id,
                ok: Some(value),
                error: None,
            },
            Err(error) => HostMessage::CommandReply {
                id,
                ok: None,
                error: Some(WireCommandError {
                    code: error.code,
                    message: error.message,
                }),
            },
        };
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| IpcError::Disconnected("no active renderer pipe".into()))?;
        write_json(writer, &reply)
    }

    fn record_page_event(&mut self, name: String, payload: String) {
        let window = self.config.window_label.clone();
        if let Some(bridge) = &self.command_bridge {
            bridge.event(&window, &name, &payload);
        }
        if self.page_events.len() >= MAX_QUEUED_PAGE_EVENTS {
            self.page_events.pop_front();
        }
        self.page_events.push_back(PageEvent {
            window,
            name,
            payload,
        });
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
        self.teardown_worker(false);
        self.last_frame = None;
        self.rx_buf = Vec::new();
        self.page_events.clear();
        let detail = report.reason.clone();
        self.record_crash(report);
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
                        self.record_crash(CrashReport {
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
        self.teardown_worker(false);
        self.last_frame = None;
        self.rx_buf = Vec::new();
        self.page_events.clear();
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
            .spawn(move || recovery_render_page(viewport, scale, see_through, &summary_for_thread))
            .ok()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_else(|| recovery_fallback_frame(viewport, scale));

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrashBackoffPolicy {
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
    pub window_ms: u64,
    pub max_restarts_in_window: u32,
}

impl Default for CrashBackoffPolicy {
    fn default() -> Self {
        Self {
            base_delay_ms: 50,
            max_delay_ms: 2_000,
            window_ms: 30_000,
            max_restarts_in_window: 3,
        }
    }
}

impl CrashBackoffPolicy {
    pub fn delay_ms_for_attempt(&self, attempt: u32) -> u64 {
        if attempt == 0 || self.base_delay_ms == 0 {
            return 0;
        }
        let shift = attempt.saturating_sub(1).min(30);
        let factor = 1u64 << shift;
        self.base_delay_ms
            .saturating_mul(factor)
            .min(self.max_delay_ms)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RendererPoolTelemetry {
    pub total_opens: u64,
    pub total_crashes: u64,
    pub total_recoveries: u64,
    pub backoff_throttles: u64,
    pub crash_loops_tripped: u64,
    pub total_backoff_ms: u64,
    pub site_isolation_swaps: u64,
    pub cross_origin_broadcasts_blocked: u64,
}

// coordinates multiple isolated sandboxed renderer windows with per-origin site isolation,
// crash-loop exponential backoff, focus tracking, and cross-window event fan-out
pub struct SandboxedRendererPool {
    windows: BTreeMap<String, SandboxedRenderer>,
    window_origins: BTreeMap<String, String>,
    crash_history: BTreeMap<String, VecDeque<std::time::Instant>>,
    focused: Option<String>,
    max_windows: usize,
    site_isolation: bool,
    backoff_policy: CrashBackoffPolicy,
    telemetry: RendererPoolTelemetry,
}

impl SandboxedRendererPool {
    pub fn new() -> Self {
        Self::with_max_windows(DEFAULT_MAX_WINDOWS)
    }

    pub fn with_max_windows(max_windows: usize) -> Self {
        Self {
            windows: BTreeMap::new(),
            window_origins: BTreeMap::new(),
            crash_history: BTreeMap::new(),
            focused: None,
            max_windows: max_windows.max(1),
            site_isolation: true,
            backoff_policy: CrashBackoffPolicy::default(),
            telemetry: RendererPoolTelemetry::default(),
        }
    }

    pub fn with_site_isolation(mut self, enabled: bool) -> Self {
        self.site_isolation = enabled;
        self
    }

    pub fn site_isolation(&self) -> bool {
        self.site_isolation
    }

    pub fn with_backoff_policy(mut self, policy: CrashBackoffPolicy) -> Self {
        self.backoff_policy = policy;
        self
    }

    pub fn backoff_policy(&self) -> CrashBackoffPolicy {
        self.backoff_policy
    }

    pub fn telemetry(&self) -> RendererPoolTelemetry {
        self.telemetry
    }

    pub fn window_origin(&self, label: &str) -> Option<String> {
        self.window_origins.get(label).cloned().or_else(|| {
            self.windows
                .get(label)
                .and_then(SandboxedRenderer::current_origin)
        })
    }

    pub fn windows_for_origin(&self, origin: &str) -> Vec<String> {
        let needle = origin.to_ascii_lowercase();
        self.windows
            .keys()
            .filter(|label| {
                self.window_origin(label)
                    .is_some_and(|o| o.eq_ignore_ascii_case(&needle))
            })
            .cloned()
            .collect()
    }

    pub fn reset_window_backoff(&mut self, label: &str) {
        self.crash_history.remove(label);
    }

    // locks a window to an origin; swaps the worker process if site isolation detects an origin change
    pub fn lock_window_origin(&mut self, label: &str, origin: &str) -> Result<bool, String> {
        let normalized =
            origin_of_url(origin).ok_or_else(|| format!("invalid site origin '{origin}'"))?;
        let prev = self.window_origins.get(label).cloned();
        let needs_swap = self.site_isolation && prev.as_ref().is_some_and(|p| p != &normalized);
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        if needs_swap {
            window.recycle_process_for_origin_swap()?;
            self.telemetry.site_isolation_swaps =
                self.telemetry.site_isolation_swaps.saturating_add(1);
        }
        self.window_origins.insert(label.to_string(), normalized);
        Ok(needs_swap)
    }

    // navigates a window while enforcing process-level site isolation across origin changes
    pub fn navigate_window(&mut self, label: &str, url: &str) -> Result<NavigationOutcome, String> {
        let next_origin = origin_of_url(url);
        let prev_origin = self.window_origin(label);
        let needs_swap = self.site_isolation
            && matches!((&prev_origin, &next_origin), (Some(a), Some(b)) if a != b);
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        if needs_swap {
            window.recycle_process_for_origin_swap()?;
            self.telemetry.site_isolation_swaps =
                self.telemetry.site_isolation_swaps.saturating_add(1);
        }
        let outcome = window.navigate(url)?;
        if let Some(origin) = next_origin {
            self.window_origins.insert(label.to_string(), origin);
        }
        Ok(outcome)
    }

    pub fn len(&self) -> usize {
        self.windows.len()
    }

    pub fn active_worker_count(&self) -> usize {
        self.windows
            .values()
            .filter(|window| window.pid().is_some())
            .count()
    }

    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    pub fn labels(&self) -> Vec<String> {
        self.windows.keys().cloned().collect()
    }

    pub fn focused_window(&self) -> Option<&str> {
        self.focused.as_deref()
    }

    pub fn window(&self, label: &str) -> Option<&SandboxedRenderer> {
        self.windows.get(label)
    }

    pub fn window_mut(&mut self, label: &str) -> Option<&mut SandboxedRenderer> {
        self.windows.get_mut(label)
    }

    fn validate_open(&self, label: &str) -> Result<(), String> {
        if label.trim().is_empty() {
            return Err("window label must not be empty".to_string());
        }
        if self.windows.contains_key(label) {
            return Err(format!("window '{label}' already exists in renderer pool"));
        }
        if self.windows.len() >= self.max_windows {
            return Err(format!(
                "renderer pool reached maximum window limit ({})",
                self.max_windows
            ));
        }
        Ok(())
    }

    pub fn open_window(
        &mut self,
        config: RendererConfig,
        broker: Arc<dyn HostResourceBroker>,
        bridges: RendererBridges,
    ) -> Result<(), String> {
        let label = config.window_label.clone();
        let take_focus = config.focused;
        self.validate_open(&label)?;
        let renderer = SandboxedRenderer::spawn_with_bridges(config, broker, bridges)?;
        self.install_window(label, take_focus, renderer)
    }

    pub fn open_window_or_recover(
        &mut self,
        config: RendererConfig,
        broker: Arc<dyn HostResourceBroker>,
        bridges: RendererBridges,
    ) -> Result<(), String> {
        let label = config.window_label.clone();
        let take_focus = config.focused;
        self.validate_open(&label)?;
        let renderer = SandboxedRenderer::spawn_or_recover_with_bridges(config, broker, bridges);
        self.install_window(label, take_focus, renderer)
    }

    fn install_window(
        &mut self,
        label: String,
        take_focus: bool,
        renderer: SandboxedRenderer,
    ) -> Result<(), String> {
        if take_focus
            && let Some(prev) = self.focused.clone()
            && let Some(old) = self.windows.get_mut(&prev)
        {
            let _ = old.set_focused(false);
        }
        self.windows.insert(label.clone(), renderer);
        self.telemetry.total_opens = self.telemetry.total_opens.saturating_add(1);
        if take_focus || self.focused.is_none() {
            self.focused = Some(label);
        }
        Ok(())
    }

    pub fn close_window(&mut self, label: &str) -> bool {
        let Some(mut renderer) = self.windows.remove(label) else {
            return false;
        };
        self.window_origins.remove(label);
        self.crash_history.remove(label);
        renderer.shutdown();
        if self.focused.as_deref() == Some(label) {
            self.focused = self.windows.keys().next().cloned();
            if let Some(next) = self.focused.as_deref()
                && let Some(win) = self.windows.get_mut(next)
            {
                let _ = win.set_focused(true);
            }
        }
        true
    }

    pub fn focus_window(&mut self, label: &str) -> Result<bool, String> {
        if !self.windows.contains_key(label) {
            return Ok(false);
        }
        if self.focused.as_deref() == Some(label) {
            return Ok(true);
        }
        if let Some(prev) = self.focused.clone()
            && let Some(old) = self.windows.get_mut(&prev)
        {
            let _ = old.set_focused(false)?;
        }
        if let Some(target) = self.windows.get_mut(label) {
            let _ = target.set_focused(true)?;
        }
        self.focused = Some(label.to_string());
        Ok(true)
    }

    pub fn emit_to(
        &mut self,
        label: &str,
        name: &str,
        payload: &str,
    ) -> Result<EventOutcome, String> {
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        window.emit_event(name, payload)
    }

    pub fn emit_all(
        &mut self,
        name: &str,
        payload: &str,
    ) -> BTreeMap<String, Result<EventOutcome, String>> {
        let mut results = BTreeMap::new();
        for (label, window) in &mut self.windows {
            results.insert(label.clone(), window.emit_event(name, payload));
        }
        results
    }

    pub fn broadcast_from(
        &mut self,
        source: &str,
        name: &str,
        payload: &str,
    ) -> BTreeMap<String, Result<EventOutcome, String>> {
        let source_origin = if self.site_isolation {
            self.window_origin(source)
        } else {
            None
        };
        let target_origins: BTreeMap<String, Option<String>> = if source_origin.is_some() {
            self.windows
                .keys()
                .filter(|label| label.as_str() != source)
                .map(|label| (label.clone(), self.window_origin(label)))
                .collect()
        } else {
            BTreeMap::new()
        };
        let mut results = BTreeMap::new();
        for (label, window) in &mut self.windows {
            if label == source {
                continue;
            }
            if let Some(ref src_org) = source_origin
                && let Some(Some(dst_org)) = target_origins.get(label)
                && dst_org != src_org
            {
                self.telemetry.cross_origin_broadcasts_blocked = self
                    .telemetry
                    .cross_origin_broadcasts_blocked
                    .saturating_add(1);
                continue;
            }
            results.insert(label.clone(), window.emit_event(name, payload));
        }
        results
    }

    pub fn drain_page_events(&mut self) -> Vec<PageEvent> {
        let mut events = Vec::new();
        for window in self.windows.values_mut() {
            events.extend(window.take_page_events());
        }
        events
    }

    // drains page events across all windows and relays window:broadcast envelopes to sibling windows
    pub fn relay_broadcasts(&mut self) -> Vec<PageEvent> {
        let events = self.drain_page_events();
        for event in &events {
            if event.name == "window:broadcast"
                && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&event.payload)
                && let Some(forwarded_name) = parsed["event"].as_str()
                && !forwarded_name.is_empty()
                && forwarded_name.len() <= 256
                && forwarded_name != "window:broadcast"
                && !forwarded_name
                    .bytes()
                    .any(|byte| byte < 0x20 || byte == 0x7f)
            {
                let forwarded_payload = parsed
                    .get("payload")
                    .map_or_else(|| "null".to_string(), ToString::to_string);
                let _ = self.broadcast_from(&event.window, forwarded_name, &forwarded_payload);
            }
        }
        events
    }

    pub fn window_epoch(&self, label: &str) -> Option<u64> {
        self.windows.get(label).map(SandboxedRenderer::epoch)
    }

    pub fn decode_image(
        &mut self,
        label: &str,
        request: &ImageDecodeIpcRequest,
    ) -> Result<ImageDecodeIpcReply, String> {
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        window.decode_image(request)
    }

    pub fn decode_image_at_epoch(
        &mut self,
        label: &str,
        expected_epoch: u64,
        request: &ImageDecodeIpcRequest,
    ) -> Result<ImageDecodeIpcReply, String> {
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        window.decode_image_at_epoch(expected_epoch, request)
    }

    pub fn run_gpu_compute(
        &mut self,
        label: &str,
        request: &GpuComputeIpcRequest,
    ) -> Result<GpuComputeIpcReply, String> {
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        window.run_gpu_compute(request)
    }

    pub fn run_gpu_compute_at_epoch(
        &mut self,
        label: &str,
        expected_epoch: u64,
        request: &GpuComputeIpcRequest,
    ) -> Result<GpuComputeIpcReply, String> {
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        window.run_gpu_compute_at_epoch(expected_epoch, request)
    }

    pub fn decode_video_chunk(
        &mut self,
        label: &str,
        request: &VideoDecodeIpcRequest,
    ) -> Result<VideoDecodeIpcReply, String> {
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        window.decode_video_chunk(request)
    }

    pub fn decode_video_chunk_at_epoch(
        &mut self,
        label: &str,
        expected_epoch: u64,
        request: &VideoDecodeIpcRequest,
    ) -> Result<VideoDecodeIpcReply, String> {
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        window.decode_video_chunk_at_epoch(expected_epoch, request)
    }

    pub fn print_pdf(
        &mut self,
        label: &str,
        options: PrintOptions,
    ) -> Result<PrintPdfIpcReply, String> {
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        window.print_pdf(options)
    }

    pub fn print_pdf_at_epoch(
        &mut self,
        label: &str,
        expected_epoch: u64,
        options: PrintOptions,
    ) -> Result<PrintPdfIpcReply, String> {
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        window.print_pdf_at_epoch(expected_epoch, options)
    }

    pub fn accessibility_tree(&mut self, label: &str) -> Result<Option<WireA11yNode>, String> {
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        window.accessibility_tree()
    }

    pub fn accessibility_tree_at_epoch(
        &mut self,
        label: &str,
        expected_epoch: u64,
    ) -> Result<(u64, Option<WireA11yNode>), String> {
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        window.accessibility_tree_at_epoch(expected_epoch)
    }

    pub fn perform_accessibility_action(
        &mut self,
        label: &str,
        action: WireA11yAction,
    ) -> Result<bool, String> {
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        window.perform_accessibility_action(action)
    }

    pub fn perform_accessibility_action_at_epoch(
        &mut self,
        label: &str,
        expected_epoch: u64,
        action: WireA11yAction,
    ) -> Result<(u64, bool), String> {
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        window.perform_accessibility_action_at_epoch(expected_epoch, action)
    }

    pub fn notify_memory_pressure(
        &mut self,
        label: &str,
        critical: bool,
    ) -> Result<MemoryPressureOutcome, String> {
        let window = self
            .windows
            .get_mut(label)
            .ok_or_else(|| format!("unknown window '{label}'"))?;
        window.notify_memory_pressure(critical)
    }

    pub fn notify_memory_pressure_all(
        &mut self,
        critical: bool,
    ) -> Vec<(String, Result<MemoryPressureOutcome, String>)> {
        self.windows
            .iter_mut()
            .map(|(label, window)| (label.clone(), window.notify_memory_pressure(critical)))
            .collect()
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn check_all_alive(&mut self) -> Vec<(String, CrashReport)> {
        let mut detected = Vec::new();
        for (label, window) in &mut self.windows {
            if let Some(report) = window.poll_child_crash() {
                detected.push((label.clone(), report));
            }
        }
        let now = std::time::Instant::now();
        let window_dur = std::time::Duration::from_millis(self.backoff_policy.window_ms);
        for (label, report) in &detected {
            self.telemetry.total_crashes = self.telemetry.total_crashes.saturating_add(1);
            let history = self.crash_history.entry(label.clone()).or_default();
            while let Some(&front) = history.front() {
                if now.saturating_duration_since(front) > window_dur {
                    history.pop_front();
                } else {
                    break;
                }
            }
            history.push_back(now);
            let attempt = history.len() as u32;
            let Some(window) = self.windows.get_mut(label) else {
                continue;
            };
            let effective_limit = self
                .backoff_policy
                .max_restarts_in_window
                .min(u32::from(window.config.max_restarts));
            if attempt > effective_limit {
                window.force_recovery_with_report(report.clone());
                self.telemetry.crash_loops_tripped =
                    self.telemetry.crash_loops_tripped.saturating_add(1);
                continue;
            }
            let delay_ms = self.backoff_policy.delay_ms_for_attempt(attempt);
            if delay_ms > 0 {
                self.telemetry.backoff_throttles =
                    self.telemetry.backoff_throttles.saturating_add(1);
                self.telemetry.total_backoff_ms =
                    self.telemetry.total_backoff_ms.saturating_add(delay_ms);
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            if window.reap_and_handle(report.clone()) {
                self.telemetry.total_recoveries = self.telemetry.total_recoveries.saturating_add(1);
            } else {
                self.telemetry.crash_loops_tripped =
                    self.telemetry.crash_loops_tripped.saturating_add(1);
            }
        }
        detected
    }

    pub fn shutdown_all(&mut self) {
        let windows = std::mem::take(&mut self.windows);
        self.window_origins.clear();
        self.crash_history.clear();
        self.focused = None;
        for (_, mut window) in windows {
            window.shutdown();
        }
    }
}

impl Default for SandboxedRendererPool {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SandboxedRendererPool {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn recovery_render_page(
    viewport: Size,
    scale: f32,
    see_through: bool,
    summary: &str,
) -> (RenderedFrame, Option<WireA11yNode>) {
    let _allocator = ceri_engine::enter_engine_allocator();
    let mut browser = Box::new(Browser::new(ResourceBundle::default()));
    browser.set_see_through(see_through);
    browser.show_recovery(500, summary);
    let mut host = Box::new(EngineHost::with_scale(*browser, viewport, scale));
    let frame = host
        .render()
        .ok()
        .flatten()
        .map(|f| RenderedFrame::from_engine(&f))
        .unwrap_or_else(|| {
            let w = (viewport.width * scale).round().max(1.0) as u32;
            let h = (viewport.height * scale).round().max(1.0) as u32;
            RenderedFrame {
                sequence: 1,
                revision: 1,
                base_revision: None,
                viewport,
                scale,
                width: w,
                height: h,
                background: [248, 250, 252],
                fullscreen: false,
                title: Some("Recovery".to_string()),
                rgba: vec![248; w as usize * h as usize * 4],
                dirty_rects: vec![[0, 0, w, h]],
                full_frame: true,
            }
        });
    let tree = host
        .accessibility_tree()
        .map(|node| WireA11yNode::from_engine(&node));
    (frame, tree)
}

#[cfg_attr(debug_assertions, inline(never))]
fn recovery_fallback_frame(viewport: Size, scale: f32) -> (RenderedFrame, Option<WireA11yNode>) {
    (
        RenderedFrame {
            sequence: 1,
            revision: 1,
            base_revision: None,
            viewport,
            scale,
            width: 1,
            height: 1,
            background: [248, 250, 252],
            fullscreen: false,
            title: Some("Recovery".to_string()),
            rgba: vec![248, 250, 252, 255],
            dirty_rects: vec![[0, 0, 1, 1]],
            full_frame: true,
        },
        None,
    )
}

fn origin_of_url(url: &str) -> Option<String> {
    if url
        .bytes()
        .any(|byte| byte <= 0x20 || byte == 0x7f || byte == b'\\')
    {
        return None;
    }
    let (scheme, rest) = url.split_once("://")?;
    let scheme_lower = scheme.to_ascii_lowercase();
    if !matches!(scheme_lower.as_str(), "https" | "http") {
        return None;
    }
    let host_port = rest.split(['/', '?', '#']).next()?;
    if host_port.is_empty() || host_port.contains('@') {
        return None;
    }
    Some(format!(
        "{scheme_lower}://{}",
        host_port.to_ascii_lowercase()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const TEST_WORKER_ENV: &str = "CERI_TEST_RENDERER_WORKER";
    const TEST_WORKER_HANG_ENV: &str = "CERI_TEST_RENDERER_HANG";
    const TEST_WORKER_OOM_EXIT_ENV: &str = "CERI_TEST_RENDERER_OOM_EXIT";
    const TEST_WORKER_BAD_HANDSHAKE_ENV: &str = "CERI_TEST_RENDERER_BAD_HANDSHAKE";
    const TEST_WORKER_BAD_EPOCH_ENV: &str = "CERI_TEST_RENDERER_BAD_EPOCH";

    thread_local! {
        static LAST_SPAWN_GUARD_REAP: std::cell::Cell<Option<(u32, Option<i32>, Duration)>> =
            const { std::cell::Cell::new(None) };
    }

    pub(super) fn record_spawn_guard_reap(pid: u32, status: Option<i32>, elapsed: Duration) {
        LAST_SPAWN_GUARD_REAP.with(|slot| slot.set(Some((pid, status, elapsed))));
    }

    fn take_last_spawn_guard_reap() -> Option<(u32, Option<i32>, Duration)> {
        LAST_SPAWN_GUARD_REAP.with(|slot| slot.take())
    }

    fn oom_exit_code() -> i32 {
        #[cfg(target_os = "windows")]
        {
            0xC000_0017u32 as i32
        }
        #[cfg(not(target_os = "windows"))]
        {
            137
        }
    }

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
            window_label: "main".into(),
            focused: true,
            grants: Vec::new(),
            max_restarts: 1,
            allow_jit: true,
            block_non_microsoft_binaries: false,
            request_timeout: COMMAND_TIMEOUT,
            memory_limit_bytes: None,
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
        if let Some(mode) = std::env::var_os(TEST_WORKER_HANG_ENV) {
            let mut r = BufReader::with_capacity(IPC_PIPE_BUF_SIZE, reader);
            let mut w = BufWriter::with_capacity(IPC_PIPE_BUF_SIZE, writer);
            let _ = write_json(
                &mut w,
                &WorkerMessage::Ready {
                    pid: std::process::id(),
                    sandboxed: true,
                },
            );
            let init_msg = read_frame(&mut r)
                .ok()
                .and_then(|(_, payload)| serde_json::from_slice::<HostMessage>(&payload).ok());
            let should_hang = match (&mode.to_string_lossy()[..], &init_msg) {
                ("epoch1", Some(HostMessage::Init { epoch, .. })) => *epoch == 1,
                _ => true,
            };
            if should_hang {
                std::thread::sleep(std::time::Duration::from_secs(30));
                return;
            }
            let channel = Rc::new(SharedChannel::new(r, w));
            let _ = worker_loop_with_initial(channel, init_msg);
            return;
        }
        if let Some(mode) = std::env::var_os(TEST_WORKER_OOM_EXIT_ENV) {
            let mut r = BufReader::with_capacity(IPC_PIPE_BUF_SIZE, reader);
            let mut w = BufWriter::with_capacity(IPC_PIPE_BUF_SIZE, writer);
            let _ = write_json(
                &mut w,
                &WorkerMessage::Ready {
                    pid: std::process::id(),
                    sandboxed: true,
                },
            );
            let init_msg = read_frame(&mut r)
                .ok()
                .and_then(|(_, payload)| serde_json::from_slice::<HostMessage>(&payload).ok());
            let should_oom = match (&mode.to_string_lossy()[..], &init_msg) {
                ("epoch1", Some(HostMessage::Init { epoch, .. })) => *epoch == 1,
                _ => true,
            };
            if should_oom {
                // wait for the first request then terminate immediately with oom status
                let _ = read_frame(&mut r);
                std::process::exit(oom_exit_code());
            }
            let channel = Rc::new(SharedChannel::new(r, w));
            let _ = worker_loop_with_initial(channel, init_msg);
            return;
        }
        if std::env::var_os(TEST_WORKER_BAD_EPOCH_ENV).is_some() {
            // accept ready + init, then answer the first service request with a spoofed epoch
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
            if let Ok((FRAME_SERVICE_REQ, payload)) = read_frame(&mut r)
                && let Ok(req) = decode_service_frame(&payload, false)
            {
                let mut head = Vec::new();
                let resp_meta = serde_json::to_vec(&WireImageDecodeResp {
                    width: 1,
                    height: 1,
                    frame_count: 1,
                    duration_us: 0,
                    animated: false,
                })
                .expect("encode spoof meta");
                let _ = encode_service_header_into(
                    ServiceHeader {
                        request_id: req.request_id,
                        epoch: req.epoch.wrapping_add(99),
                        kind: req.kind,
                        ok: true,
                        is_response: true,
                    },
                    &resp_meta,
                    4,
                    &mut head,
                );
                let _ = write_frame_parts(&mut w, FRAME_SERVICE_RESP, &head, &[1, 2, 3, 4]);
            }
            return;
        }
        run_worker_on_pipes(reader, writer, true).expect("worker loop should finish cleanly");
    }

    #[test]
    fn framed_json_binary_rgba_and_resource_codecs_roundtrip_and_reject_corrupt_frames() {
        let mut wire = Vec::new();
        let frame = RenderedFrame {
            sequence: 7,
            revision: 11,
            base_revision: None,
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
            dirty_rects: vec![[0, 0, 2, 2]],
            full_frame: true,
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
        let (res_id, decoded_res) = decode_resource_reply(body2).expect("decode resource");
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
        assert!(
            renderer
                .child
                .as_mut()
                .unwrap()
                .try_wait()
                .expect("first worker status")
                .is_some()
        );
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
        let _ = take_last_spawn_guard_reap();
        let total_start = std::time::Instant::now();
        let err = SandboxedRenderer::spawn(config, Arc::new(MapBroker::new()))
            .err()
            .expect("malformed Ready payload must fail spawn");
        let total_elapsed = total_start.elapsed();
        assert!(
            err.contains("invalid worker Ready payload"),
            "unexpected error: {err}"
        );
        let (reaped_pid, reaped_status, reap_elapsed) =
            take_last_spawn_guard_reap().expect("spawn guard must reap child on handshake error");
        assert!(reaped_pid > 0, "expected non-zero reaped child pid");
        assert!(
            reaped_status.is_some(),
            "spawn guard must wait until killed worker exits"
        );
        // isolate kill+wait+reader-join from cold process launch under parallel test contention
        assert!(
            reap_elapsed < std::time::Duration::from_secs(2),
            "handshake failure must kill and reap worker promptly (reap={reap_elapsed:?}, total={total_elapsed:?})"
        );
        // child sleeps 30s after malformed frame, so total must stay well below that even under load
        assert!(
            total_elapsed < std::time::Duration::from_secs(15),
            "handshake failure must not wait for hung child sleep (reap={reap_elapsed:?}, total={total_elapsed:?})"
        );
    }

    #[test]
    fn delta_rgba_and_command_codecs_roundtrip_and_patch_pixels() {
        // command invoke with raw binary body and headers roundtrips exactly
        let call = CommandCall {
            window: "main".into(),
            origin: APP_ORIGIN.into(),
            command: "upload".into(),
            payload: "null".into(),
            body: Some(vec![1, 2, 3, 4, 255]),
            headers: vec![("x-key".into(), "val".into())],
        };
        let encoded_cmd = encode_command_invoke(77, &call).expect("encode command");
        let (decoded_id, decoded_call) = decode_command_invoke(&encoded_cmd).expect("decode cmd");
        assert_eq!(decoded_id, 77);
        assert_eq!(decoded_call, call);

        // delta patch updates only target pixels, reuses buffers, and stays atomic on error
        let build_delta_wire = |request_id: u64,
                                revision: u64,
                                base_revision: u64,
                                title: Option<&str>,
                                patches: &[([u32; 4], Vec<u8>)]| {
            let mut buf = Vec::new();
            let title_bytes = title.unwrap_or("").as_bytes();
            buf.extend_from_slice(&request_id.to_le_bytes());
            buf.extend_from_slice(&2u64.to_le_bytes());
            buf.extend_from_slice(&revision.to_le_bytes());
            buf.extend_from_slice(&base_revision.to_le_bytes());
            buf.extend_from_slice(&4.0f32.to_le_bytes());
            buf.extend_from_slice(&4.0f32.to_le_bytes());
            buf.extend_from_slice(&1.0f32.to_le_bytes());
            buf.extend_from_slice(&4u32.to_le_bytes());
            buf.extend_from_slice(&4u32.to_le_bytes());
            buf.extend_from_slice(&[10, 20, 30]);
            buf.push(u8::from(title.is_some()) << 1);
            buf.extend_from_slice(&(title_bytes.len() as u32).to_le_bytes());
            buf.extend_from_slice(title_bytes);
            buf.extend_from_slice(&(patches.len() as u32).to_le_bytes());
            for ([l, t, r, b], pixels) in patches {
                buf.extend_from_slice(&l.to_le_bytes());
                buf.extend_from_slice(&t.to_le_bytes());
                buf.extend_from_slice(&r.to_le_bytes());
                buf.extend_from_slice(&b.to_le_bytes());
                buf.extend_from_slice(pixels);
            }
            buf
        };

        let mut base = RenderedFrame {
            sequence: 1,
            revision: 10,
            base_revision: None,
            viewport: Size {
                width: 4.0,
                height: 4.0,
            },
            scale: 1.0,
            width: 4,
            height: 4,
            background: [10, 20, 30],
            fullscreen: false,
            title: Some("A".into()),
            rgba: [10, 20, 30, 255].repeat(16),
            dirty_rects: vec![[0, 0, 4, 4]],
            full_frame: true,
        };
        let rgba_ptr = base.rgba.as_ptr();
        let wire = build_delta_wire(
            5,
            11,
            10,
            Some("B"),
            &[
                ([1, 1, 3, 3], [200, 100, 50, 255].repeat(4)),
                ([0, 3, 4, 4], [1, 2, 3, 255].repeat(4)),
            ],
        );
        apply_rgba_delta_from_wire(&mut base, 5, &wire).expect("apply delta");
        assert_eq!(base.rgba.as_ptr(), rgba_ptr, "delta must reuse rgba buffer");
        assert!(!base.full_frame);
        assert_eq!(base.revision, 11);
        assert_eq!(base.base_revision, Some(10));
        assert_eq!(base.dirty_rects, vec![[1, 1, 3, 3], [0, 3, 4, 4]]);
        assert_eq!(&base.rgba[0..4], &[10, 20, 30, 255]);
        let patched_at = (4 + 1) * 4;
        assert_eq!(&base.rgba[patched_at..patched_at + 4], &[200, 100, 50, 255]);
        let bottom_row = 3 * 4 * 4;
        assert_eq!(&base.rgba[bottom_row..bottom_row + 4], &[1, 2, 3, 255]);

        // malformed second patch must fail before mutating base
        let snapshot = base.clone();
        let bad_wire = build_delta_wire(
            6,
            12,
            11,
            Some("C"),
            &[
                ([0, 0, 1, 1], vec![9, 9, 9, 255]),
                ([2, 2, 5, 4], vec![8; 24]),
            ],
        );
        assert!(apply_rgba_delta_from_wire(&mut base, 6, &bad_wire).is_err());
        assert_eq!(base, snapshot);

        // in-place full-frame decode reuses rgba capacity without reallocating
        let mut slot = Some(base.clone());
        let slot_ptr = slot.as_ref().unwrap().rgba.as_ptr();
        let mut next = base;
        next.sequence = 3;
        next.revision = 12;
        next.rgba.fill(77);
        let full_wire = encode_rgba_frame(88, &next).expect("encode full");
        assert!(decode_rgba_frame_into(&full_wire, Some(99), &mut slot).is_err());
        assert_eq!(slot.as_ref().unwrap().revision, 11);
        decode_rgba_frame_into(&full_wire, Some(88), &mut slot).expect("decode full in place");
        let updated = slot.as_ref().unwrap();
        assert_eq!(updated.rgba.as_ptr(), slot_ptr);
        assert_eq!(updated.revision, 12);
        assert!(updated.rgba.iter().all(|&b| b == 77));

        // split header+body streaming produces identical wire bytes to single-buffer encode
        let mut bundle = ResourceBundle::default();
        bundle
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                b"<p>hi</p>".to_vec(),
            )
            .expect("insert");
        let mut browser = Browser::new(bundle);
        browser.navigate(APP_ORIGIN).expect("nav");
        let mut engine = EngineHost::new(
            browser,
            Size {
                width: 32.0,
                height: 24.0,
            },
        );
        let frame = engine.render().expect("render").expect("frame");
        let mut head_buf = Vec::new();
        encode_engine_rgba_header_into(123, &frame, &mut head_buf).expect("encode header");
        let mut split_wire = Vec::new();
        write_frame_parts(
            &mut split_wire,
            FRAME_RGBA,
            &head_buf,
            frame.canvas.rgba_pixels(),
        )
        .expect("write parts");
        let rendered = RenderedFrame::from_engine(&frame);
        let full_payload = encode_rgba_frame(123, &rendered).expect("encode full");
        let mut whole_wire = Vec::new();
        write_frame(&mut whole_wire, FRAME_RGBA, &full_payload).expect("write whole");
        assert_eq!(split_wire, whole_wire);

        // compact binary render request frame roundtrips request id
        let mut req_wire = Vec::new();
        write_frame(&mut req_wire, FRAME_RENDER_REQ, &4242u64.to_le_bytes())
            .expect("write render req");
        let mut req_buf = Vec::new();
        let tag = read_frame_into(&mut Cursor::new(&req_wire), &mut req_buf).expect("read req");
        assert_eq!(tag, FRAME_RENDER_REQ);
        assert_eq!(u64::from_le_bytes(req_buf.try_into().unwrap()), 4242);
    }

    #[test]
    fn sandboxed_renderer_bridges_invoke_listen_emit_capabilities_and_partial_rect_deltas() {
        struct TestRouter {
            seen_events: Arc<std::sync::Mutex<Vec<(String, String, String)>>>,
        }

        impl CommandRouter for TestRouter {
            fn invoke(&self, call: CommandCall, reply: CommandReply) {
                match call.command.as_str() {
                    "echo" => {
                        let token = call.header("x-token").unwrap_or("");
                        let parsed: serde_json::Value =
                            serde_json::from_str(&call.payload).unwrap_or_default();
                        let msg = parsed["msg"].as_str().unwrap_or("");
                        let out = serde_json::json!({
                            "msg": format!("{msg}:{token}:{}", call.window),
                        });
                        reply.send(Ok(out.to_string()));
                    }
                    "binary_sum" => {
                        let sum: u64 = call
                            .body
                            .unwrap_or_default()
                            .into_iter()
                            .map(u64::from)
                            .sum();
                        reply.send(Ok(sum.to_string()));
                    }
                    "async_double" => {
                        let parsed: serde_json::Value =
                            serde_json::from_str(&call.payload).unwrap_or_default();
                        let n = parsed["n"].as_i64().unwrap_or(0);
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(15));
                            reply.send(Ok((n * 2).to_string()));
                        });
                    }
                    other => reply.send(Err(CommandError::unknown(other))),
                }
            }

            fn event(&self, window: &str, name: &str, payload: &str) {
                self.seen_events.lock().expect("events lock").push((
                    window.to_string(),
                    name.to_string(),
                    payload.to_string(),
                ));
            }
        }

        let html = r##"<!doctype html><title>Bridge</title>
            <style>
                body { margin: 0; background: #102030; }
                #dot { position: absolute; left: 16px; top: 16px; width: 24px; height: 24px; background: #204060; }
                #out { position: absolute; left: 60px; top: 16px; color: #ffffff; font-size: 12px; }
            </style>
            <body>
                <div id="dot"></div>
                <p id="out">boot</p>
                <script>
                    const out = document.getElementById("out");
                    const dot = document.getElementById("dot");
                    window.ceri.listen("host-ping", (ev) => {
                        dot.style.background = "#e03020";
                        window.ceri.emit("page-pong", { seen: ev.payload.n });
                        window.ceri.invoke("async_double", { n: ev.payload.n }).then((doubled) => {
                            out.textContent = "ping:" + doubled;
                        });
                    });
                    window.ceri.invoke("echo", { msg: "hi" }, { headers: { "x-token": "t42" } })
                        .then((r) => window.ceri.invoke("binary_sum", new Uint8Array([10, 20, 30, 40]))
                            .then((sum) => window.ceri.invoke("secret:op").then(
                                () => { out.textContent = "unexpected-allow"; },
                                (err) => {
                                    out.textContent = r.msg + "|sum=" + sum + "|denied=" + err.code;
                                }
                            )));
                </script>
            </body>"##;

        let broker = Arc::new(MapBroker::new().insert(
            "/",
            "text/html; charset=utf-8",
            html.as_bytes().to_vec(),
        ));
        let seen_events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let grant = Grant {
            windows: vec!["main".to_string()],
            origins: vec![APP_ORIGIN.to_string()],
            commands: vec![
                "echo".to_string(),
                "binary_sum".to_string(),
                "async_double".to_string(),
            ],
        };
        let bridge = Arc::new(CommandBridge::new(
            Arc::new(TestRouter {
                seen_events: seen_events.clone(),
            }),
            Capabilities::new(vec![grant.clone()]),
        ));

        let mut config = test_worker_config(Size {
            width: 320.0,
            height: 200.0,
        });
        config.grants = vec![WireGrant::from(&grant)];

        let mut renderer = SandboxedRenderer::spawn_with_bridge(config, broker, bridge)
            .expect("sandboxed renderer with bridge should spawn");

        let nav = renderer
            .navigate("https://app.ceri.invalid/")
            .expect("navigate");
        assert!(nav.ok);

        let tree1 = renderer
            .accessibility_tree()
            .expect("a11y tree 1")
            .expect("tree 1 present");
        assert!(
            tree1.contains_text("hi:t42:main|sum=100|denied=denied"),
            "expected invoke/binary/denied output in tree: {tree1:?}"
        );

        let frame1 = renderer.render().expect("render frame 1").expect("frame 1");
        assert!(frame1.full_frame);
        let full_wire_bytes = renderer.last_frame_wire_bytes();
        let dot_at = (24 * 320 + 24) * 4;
        let bg_at = (180 * 320 + 280) * 4;
        assert_eq!(&frame1.rgba[dot_at..dot_at + 3], &[0x20, 0x40, 0x60]);
        assert_eq!(&frame1.rgba[bg_at..bg_at + 3], &[0x10, 0x20, 0x30]);

        // host -> worker emit_event triggers ceri.listen -> ceri.emit + blocking invoke + small DOM repaint
        let ack = renderer
            .emit_event_json("host-ping", &serde_json::json!({ "n": 7 }))
            .expect("emit_event");
        assert!(!ack.in_recovery_page);
        assert!(ack.error.is_none());

        let page_events = renderer.take_page_events();
        assert_eq!(page_events.len(), 1);
        assert_eq!(page_events[0].window, "main");
        assert_eq!(page_events[0].name, "page-pong");
        assert_eq!(page_events[0].payload, "{\"seen\":7}");
        assert_eq!(seen_events.lock().expect("events lock").len(), 1);

        let tree2 = renderer
            .accessibility_tree()
            .expect("a11y tree 2")
            .expect("tree 2 present");
        assert!(
            tree2.contains_text("ping:14"),
            "expected async_double invoke from listener in tree: {tree2:?}"
        );

        let frame2 = renderer.render().expect("render frame 2").expect("frame 2");
        assert!(
            !frame2.full_frame,
            "small dot + text update should transmit as partial-rect delta"
        );
        assert_eq!(frame2.base_revision, Some(frame1.revision));
        assert!(!frame2.dirty_rects.is_empty());
        let delta_wire_bytes = renderer.last_frame_wire_bytes();
        assert!(
            delta_wire_bytes * 4 < full_wire_bytes,
            "delta wire bytes ({delta_wire_bytes}) should be far smaller than full frame ({full_wire_bytes})"
        );
        assert_eq!(&frame2.rgba[dot_at..dot_at + 3], &[0xe0, 0x30, 0x20]);
        assert_eq!(&frame2.rgba[bg_at..bg_at + 3], &[0x10, 0x20, 0x30]);

        #[cfg(target_os = "windows")]
        {
            // feed sandboxed full + delta dirty rects straight into headless D3D11 WARP Present1
            let mut presenter =
                ceri_engine::HeadlessD3d11Presenter::new(frame1.width, frame1.height)
                    .expect("D3D11 WARP presenter");
            presenter
                .present_damage(
                    &frame1.rgba,
                    (frame1.width, frame1.height),
                    (frame1.width, frame1.height),
                    Some(frame1.revision),
                    None,
                    None,
                )
                .expect("present sandboxed frame 1");
            assert_eq!(presenter.last_plan_counts().2, 0);

            presenter
                .present_damage(
                    &frame2.rgba,
                    (frame2.width, frame2.height),
                    (frame2.width, frame2.height),
                    Some(frame2.revision),
                    frame2.base_revision,
                    Some(&frame2.dirty_rects),
                )
                .expect("present sandboxed delta frame 2");
            assert!(
                presenter.last_plan_counts().2 >= 1,
                "frame 2 should use Present1 partial dirty rects"
            );
            let gpu_bgra = presenter
                .readback_frame_bgra()
                .expect("readback D3D11 frame");
            assert_eq!(&gpu_bgra[dot_at..dot_at + 3], &[0x20, 0x30, 0xe0]);
            assert_eq!(&gpu_bgra[bg_at..bg_at + 3], &[0x30, 0x20, 0x10]);
        }

        // after crash + automatic restart, bridge re-attaches and frame resets cleanly to full
        renderer.terminate_child().expect("kill worker");
        let restarted = renderer
            .render()
            .expect("render after crash restart")
            .expect("restarted frame");
        assert_eq!(renderer.restarts(), 1);
        assert!(restarted.full_frame);
        let restarted_tree = renderer
            .accessibility_tree()
            .expect("a11y tree after restart")
            .expect("tree present");
        assert!(restarted_tree.contains_text("hi:t42:main|sum=100|denied=denied"));
    }

    #[test]
    fn host_authoritatively_enforces_opaque_capabilities_even_when_worker_grants_are_open() {
        let html = r#"<!doctype html><title>CapCheck</title>
            <body><p id="res">wait</p><script>
                const res = document.getElementById("res");
                window.ceri.invoke("app:version").then((v) =>
                    window.ceri.invoke("dialog:open").then(
                        () => { res.textContent = "bypassed"; },
                        (err) => { res.textContent = "v=" + v + "|dialog=" + err.code; }
                    )
                );
            </script></body>"#;
        let broker = Arc::new(MapBroker::new().insert(
            "/",
            "text/html; charset=utf-8",
            html.as_bytes().to_vec(),
        ));
        let routes = Arc::new(crate::commands::CommandRoutes {
            commands: Arc::new(crate::commands::Commands::default()),
            control: None,
            version: Some("9.8.7".to_string()),
            notifier: Arc::new(std::sync::OnceLock::new()),
            taskbar: Arc::new(std::sync::OnceLock::new()),
            autostart: crate::autostart::Autostart::new("ceri.test", "Ceri Test"),
            shortcuts: crate::shortcut::GlobalShortcuts::default(),
            opened_urls: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let caps = Capabilities::new(vec![Grant {
            windows: vec!["main".to_string()],
            origins: vec![APP_ORIGIN.to_string()],
            commands: vec!["app:*".to_string()],
        }]);
        let bridge = Arc::new(CommandBridge::new(routes, caps));
        // leave config.grants empty so worker forwards both app:version and dialog:open to host
        let config = test_worker_config(Size {
            width: 240.0,
            height: 120.0,
        });
        let mut renderer = SandboxedRenderer::spawn_with_bridge(config, broker, bridge)
            .expect("spawn with opaque host capabilities");
        let nav = renderer
            .navigate("https://app.ceri.invalid/")
            .expect("navigate");
        assert!(nav.ok);
        let tree = renderer
            .accessibility_tree()
            .expect("a11y tree")
            .expect("tree");
        assert!(
            tree.contains_text("v=9.8.7|dialog=denied"),
            "host must allow app:version and deny dialog:open: {tree:?}"
        );
    }

    #[test]
    fn sandboxed_renderer_bridges_script_dialogs_resize_focus_and_high_throughput_deltas() {
        struct RecordingDialogs {
            log: std::sync::Mutex<Vec<String>>,
        }

        impl HostDialogBridge for RecordingDialogs {
            fn alert(&self, window: &str, title: &str, message: &str) {
                self.log
                    .lock()
                    .expect("dialog log")
                    .push(format!("alert:{window}:{title}:{message}"));
            }

            fn confirm(&self, window: &str, title: &str, message: &str) -> bool {
                self.log
                    .lock()
                    .expect("dialog log")
                    .push(format!("confirm:{window}:{title}:{message}"));
                message == "proceed?"
            }

            fn prompt(
                &self,
                window: &str,
                title: &str,
                message: &str,
                default: &str,
            ) -> Option<String> {
                self.log
                    .lock()
                    .expect("dialog log")
                    .push(format!("prompt:{window}:{title}:{message}:{default}"));
                if message == "name?" {
                    Some(format!("reply-{default}"))
                } else {
                    None
                }
            }
        }

        let html = r##"<!doctype html><title>DialogHost</title>
            <style>
                body { margin: 0; background: #141820; }
                #cell { position: absolute; left: 10px; top: 10px; width: 20px; height: 20px; background: #203040; }
                #out { position: absolute; left: 40px; top: 10px; color: #ffffff; font-size: 12px; }
            </style>
            <body>
                <div id="cell"></div>
                <input id="box" type="text" value="hi">
                <p id="out">boot</p>
                <script>
                    const out = document.getElementById("out");
                    const box = document.getElementById("box");
                    const cell = document.getElementById("cell");
                    alert("hello");
                    const c1 = confirm("proceed?");
                    const c2 = confirm("cancel?");
                    const p1 = prompt("name?", "def");
                    const p2 = prompt("dismiss?", "x");
                    out.textContent = `${c1}|${c2}|${p1}|${p2}`;
                    box.focus();
                    box.addEventListener("blur", () => {
                        out.textContent += "|blurred";
                    });
                    addEventListener("focus", () => {
                        out.textContent += "|refocused";
                    });
                    window.ceri.listen("tick", (ev) => {
                        const v = (ev.payload.i * 10) % 250;
                        cell.style.background = `rgb(${v}, 80, 140)`;
                    });
                </script>
            </body>"##;

        let broker = Arc::new(MapBroker::new().insert(
            "/",
            "text/html; charset=utf-8",
            html.as_bytes().to_vec(),
        ));
        let dialogs = Arc::new(RecordingDialogs {
            log: std::sync::Mutex::new(Vec::new()),
        });
        let noop_router = Arc::new(crate::commands::CommandRoutes {
            commands: Arc::new(crate::commands::Commands::default()),
            control: None,
            version: None,
            notifier: Arc::new(std::sync::OnceLock::new()),
            taskbar: Arc::new(std::sync::OnceLock::new()),
            autostart: crate::autostart::Autostart::new("ceri.test", "Ceri Test"),
            shortcuts: crate::shortcut::GlobalShortcuts::default(),
            opened_urls: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let cmd_bridge = Arc::new(CommandBridge::new(noop_router, Capabilities::default()));

        let mut config = test_worker_config(Size {
            width: 320.0,
            height: 200.0,
        });
        config.window_label = "modal-win".to_string();

        let mut renderer = SandboxedRenderer::spawn_with_bridges(
            config,
            broker,
            RendererBridges {
                commands: Some(cmd_bridge),
                dialogs: Some(dialogs.clone()),
            },
        )
        .expect("spawn with dialog and command bridges");

        let nav = renderer
            .navigate("https://app.ceri.invalid/")
            .expect("navigate");
        assert!(nav.ok);

        let recorded = dialogs.log.lock().expect("dialog log").clone();
        assert_eq!(
            recorded,
            vec![
                "alert:modal-win:DialogHost:hello",
                "confirm:modal-win:DialogHost:proceed?",
                "confirm:modal-win:DialogHost:cancel?",
                "prompt:modal-win:DialogHost:name?:def",
                "prompt:modal-win:DialogHost:dismiss?:x",
            ]
        );
        let tree = renderer
            .accessibility_tree()
            .expect("a11y tree")
            .expect("tree present");
        assert!(tree.contains_text("true|false|reply-def|null"), "{tree:?}");

        // focus -> blur transition must blur active element inside worker
        assert!(renderer.is_focused());
        renderer.set_focused(false).expect("blur window");
        assert!(!renderer.is_focused());
        let after_blur = renderer
            .accessibility_tree()
            .expect("a11y after blur")
            .expect("tree");
        assert!(after_blur.contains_text("|blurred"), "{after_blur:?}");
        renderer.set_focused(true).expect("refocus window");
        assert!(renderer.is_focused());
        let after_focus = renderer
            .accessibility_tree()
            .expect("a11y after focus")
            .expect("tree");
        assert!(after_focus.contains_text("|refocused"), "{after_focus:?}");

        // resize + scale change invalidates delta base and produces clean scaled full frame
        assert!(renderer.resize(0.0, 100.0, 1.0).is_err());
        renderer.resize(200.0, 120.0, 2.0).expect("resize");
        assert_eq!(
            renderer.viewport(),
            Size {
                width: 200.0,
                height: 120.0
            }
        );
        assert!((renderer.scale() - 2.0).abs() < f32::EPSILON);

        let base_full_wire = {
            let full = renderer
                .render_cached()
                .expect("render full after resize")
                .expect("full frame");
            assert!(full.full_frame);
            assert_eq!((full.width, full.height), (400, 240));
            renderer.last_frame_wire_bytes()
        };

        // high-throughput incremental updates use delta frames with bounded staging memory
        let frame_bytes = 400 * 240 * 4;
        for i in 1..=24u32 {
            let ack = renderer
                .emit_event_json("tick", &serde_json::json!({ "i": i }))
                .expect("emit tick");
            assert!(ack.error.is_none());
            let frame = renderer
                .render_cached()
                .expect("render delta")
                .expect("delta frame");
            assert!(!frame.full_frame, "frame {i} should be delta");
            assert_eq!((frame.width, frame.height), (400, 240));
            assert!(
                renderer.last_frame_wire_bytes() * 4 < base_full_wire,
                "delta frame {i} wire bytes ({}) should stay small vs full ({base_full_wire})",
                renderer.last_frame_wire_bytes()
            );
        }
        let stats = renderer.frame_stats();
        assert_eq!(stats.full_frames, 1);
        assert_eq!(stats.delta_frames, 24);
        assert!(
            renderer.rx_buffer_capacity() <= frame_bytes.max(MIN_STAGING_KEEP_BYTES) * 2,
            "rx staging buffer capacity ({}) must remain bounded",
            renderer.rx_buffer_capacity()
        );
    }

    #[test]
    fn sandboxed_renderer_pool_manages_multiple_windows_focus_broadcast_and_isolated_crashes() {
        let editor_html = r#"<!doctype html><title>Editor</title>
            <body>
                <input id="ed" type="text" value="doc">
                <p id="status">ed-init</p>
                <script>
                    const ed = document.getElementById("ed");
                    const status = document.getElementById("status");
                    ed.focus();
                    ed.addEventListener("blur", () => { status.textContent = "ed-blurred"; });
                    window.ceri.listen("trigger-bcast", (ev) => {
                        window.ceri.emit("window:broadcast", {
                            event: "doc-saved",
                            payload: { rev: ev.payload.rev },
                        });
                    });
                </script>
            </body>"#;
        let inspector_html = r#"<!doctype html><title>Inspector</title>
            <body>
                <p id="status">insp-init</p>
                <script>
                    const status = document.getElementById("status");
                    window.ceri.listen("doc-saved", (ev) => {
                        status.textContent = "saw-rev-" + ev.payload.rev;
                    });
                    window.ceri.listen("global-ping", (ev) => {
                        status.textContent += "|" + ev.payload.tag;
                    });
                </script>
            </body>"#;

        let make_bridge = || {
            let routes = Arc::new(crate::commands::CommandRoutes {
                commands: Arc::new(crate::commands::Commands::default()),
                control: None,
                version: None,
                notifier: Arc::new(std::sync::OnceLock::new()),
                taskbar: Arc::new(std::sync::OnceLock::new()),
                autostart: crate::autostart::Autostart::new("ceri.test", "Ceri Test"),
                shortcuts: crate::shortcut::GlobalShortcuts::default(),
                opened_urls: Arc::new(std::sync::Mutex::new(Vec::new())),
            });
            Arc::new(CommandBridge::new(routes, Capabilities::default()))
        };

        let mut pool = SandboxedRendererPool::with_max_windows(2);
        let mut cfg_editor = test_worker_config(Size {
            width: 240.0,
            height: 160.0,
        });
        cfg_editor.window_label = "editor".to_string();
        cfg_editor.max_restarts = 0;

        let mut cfg_inspector = test_worker_config(Size {
            width: 240.0,
            height: 160.0,
        });
        cfg_inspector.window_label = "inspector".to_string();
        cfg_inspector.focused = false;

        let editor_broker = Arc::new(MapBroker::new().insert(
            "/",
            "text/html; charset=utf-8",
            editor_html.as_bytes().to_vec(),
        ));
        let inspector_broker = Arc::new(MapBroker::new().insert(
            "/",
            "text/html; charset=utf-8",
            inspector_html.as_bytes().to_vec(),
        ));

        pool.open_window(
            cfg_editor.clone(),
            editor_broker.clone(),
            RendererBridges {
                commands: Some(make_bridge()),
                dialogs: None,
            },
        )
        .expect("open editor");
        pool.open_window(
            cfg_inspector.clone(),
            inspector_broker.clone(),
            RendererBridges {
                commands: Some(make_bridge()),
                dialogs: None,
            },
        )
        .expect("open inspector");

        assert_eq!(pool.len(), 2);
        assert_eq!(
            pool.labels(),
            vec!["editor".to_string(), "inspector".to_string()]
        );
        assert_eq!(pool.focused_window(), Some("editor"));

        // duplicate label and pool capacity limit are rejected cleanly
        assert!(
            pool.open_window(cfg_editor, editor_broker, RendererBridges::default())
                .is_err()
        );
        let mut cfg_third = cfg_inspector;
        cfg_third.window_label = "third".to_string();
        assert!(
            pool.open_window(cfg_third, inspector_broker, RendererBridges::default())
                .is_err()
        );

        pool.window_mut("editor")
            .unwrap()
            .navigate("https://app.ceri.invalid/")
            .expect("nav editor");
        pool.window_mut("inspector")
            .unwrap()
            .navigate("https://app.ceri.invalid/")
            .expect("nav inspector");

        // switching focus to inspector blurs editor's focused input
        assert!(pool.focus_window("inspector").expect("focus inspector"));
        assert_eq!(pool.focused_window(), Some("inspector"));
        let ed_tree = pool
            .window_mut("editor")
            .unwrap()
            .accessibility_tree()
            .expect("editor tree")
            .expect("tree");
        assert!(ed_tree.contains_text("ed-blurred"), "{ed_tree:?}");

        // cross-window broadcast relay from editor -> inspector
        pool.emit_to("editor", "trigger-bcast", "{\"rev\":42}")
            .expect("trigger broadcast");
        let drained = pool.relay_broadcasts();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].window, "editor");
        assert_eq!(drained[0].name, "window:broadcast");

        let insp_tree = pool
            .window_mut("inspector")
            .unwrap()
            .accessibility_tree()
            .expect("inspector tree")
            .expect("tree");
        assert!(insp_tree.contains_text("saw-rev-42"), "{insp_tree:?}");

        // kill editor worker: isolated crash enters recovery on editor while inspector stays alive
        let inspector_pid = pool
            .window("inspector")
            .unwrap()
            .pid()
            .expect("inspector pid");
        pool.window_mut("editor")
            .unwrap()
            .terminate_child()
            .expect("kill editor");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut saw_editor_crash = false;
        while std::time::Instant::now() < deadline {
            let crashes = pool.check_all_alive();
            if crashes.iter().any(|(label, _)| label == "editor") {
                saw_editor_crash = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_editor_crash, "pool must detect editor crash");
        assert!(pool.window("editor").unwrap().is_in_recovery());
        assert!(!pool.window("inspector").unwrap().is_in_recovery());
        assert_eq!(pool.window("inspector").unwrap().pid(), Some(inspector_pid));

        // emit_all still reaches healthy inspector while crashed editor stays in recovery
        let fanout = pool.emit_all("global-ping", "{\"tag\":\"still-alive\"}");
        assert!(fanout["editor"].as_ref().unwrap().in_recovery_page);
        assert!(!fanout["inspector"].as_ref().unwrap().in_recovery_page);
        let insp_tree2 = pool
            .window_mut("inspector")
            .unwrap()
            .accessibility_tree()
            .expect("inspector tree 2")
            .expect("tree");
        assert!(
            insp_tree2.contains_text("saw-rev-42|still-alive"),
            "{insp_tree2:?}"
        );

        assert!(pool.close_window("editor"));
        assert_eq!(pool.len(), 1);
        pool.shutdown_all();
        assert!(pool.is_empty());
    }

    #[test]
    fn malformed_frame_packets_never_panic_or_corrupt_base_frame() {
        let base_frame = RenderedFrame {
            sequence: 1,
            revision: 10,
            base_revision: None,
            viewport: Size {
                width: 4.0,
                height: 4.0,
            },
            scale: 1.0,
            width: 4,
            height: 4,
            background: [12, 34, 56],
            fullscreen: false,
            title: Some("seed".into()),
            rgba: [12, 34, 56, 255].repeat(16),
            dirty_rects: vec![[0, 0, 4, 4]],
            full_frame: true,
        };

        // oversized frame headers exceeding binary, json, or render request limits
        let mut rx = Vec::new();
        for (tag, bad_len) in [
            (FRAME_RGBA, (MAX_BINARY_FRAME as u32) + 1),
            (FRAME_RGBA_DELTA, u32::MAX),
            (FRAME_JSON, (MAX_JSON_FRAME as u32) + 1),
            (FRAME_RENDER_REQ, 9),
            (FRAME_RENDER_REQ, 16),
            (99u8, 4),
        ] {
            let mut hdr = [0u8; HEADER_LEN];
            hdr[0] = tag;
            hdr[4..8].copy_from_slice(&bad_len.to_le_bytes());
            assert!(
                matches!(
                    read_frame_into(&mut Cursor::new(&hdr), &mut rx),
                    Err(IpcError::Protocol(_))
                ),
                "tag={tag} len={bad_len} must fail protocol validation"
            );
        }

        // every truncation prefix and trailing-byte corruption of a valid full frame fails cleanly
        let valid_full = encode_rgba_frame(7, &base_frame).expect("encode full");
        let mut slot = Some(base_frame.clone());
        for cut in 0..valid_full.len() {
            assert!(decode_rgba_frame_into(&valid_full[..cut], Some(7), &mut slot).is_err());
            assert_eq!(slot.as_ref().unwrap(), &base_frame);
        }
        let mut trailing_full = valid_full.clone();
        trailing_full.push(0xAA);
        assert!(decode_rgba_frame_into(&trailing_full, Some(7), &mut slot).is_err());
        assert_eq!(slot.as_ref().unwrap(), &base_frame);

        // overflow dimensions, oversized sides, and invalid utf-8 title
        for (w, h, pixel_len, title) in [
            (u32::MAX, u32::MAX, 0u32, b"".as_slice()),
            (MAX_DIMENSION + 1, 1, 0u32, b"".as_slice()),
            (4, 4, 12u32, b"".as_slice()),
            (4, 4, 64u32, &[0xFF, 0xFE][..]),
        ] {
            let mut pkt = Vec::new();
            pkt.extend_from_slice(&7u64.to_le_bytes());
            pkt.extend_from_slice(&2u64.to_le_bytes());
            pkt.extend_from_slice(&11u64.to_le_bytes());
            pkt.extend_from_slice(&4.0f32.to_le_bytes());
            pkt.extend_from_slice(&4.0f32.to_le_bytes());
            pkt.extend_from_slice(&1.0f32.to_le_bytes());
            pkt.extend_from_slice(&w.to_le_bytes());
            pkt.extend_from_slice(&h.to_le_bytes());
            pkt.extend_from_slice(&[0, 0, 0, 2]);
            pkt.extend_from_slice(&(title.len() as u32).to_le_bytes());
            pkt.extend_from_slice(title);
            pkt.extend_from_slice(&pixel_len.to_le_bytes());
            pkt.resize(pkt.len() + pixel_len as usize, 0);
            assert!(decode_rgba_frame_into(&pkt, Some(7), &mut slot).is_err());
            assert_eq!(slot.as_ref().unwrap(), &base_frame);
        }

        // build a valid delta wire frame and verify every truncation, zero-rect, oversized count,
        // overflow rect, and inverted rect leaves base untouched
        let make_delta_header = |rect_count: u32| -> Vec<u8> {
            let mut buf = Vec::new();
            buf.extend_from_slice(&9u64.to_le_bytes());
            buf.extend_from_slice(&2u64.to_le_bytes());
            buf.extend_from_slice(&11u64.to_le_bytes());
            buf.extend_from_slice(&10u64.to_le_bytes());
            buf.extend_from_slice(&4.0f32.to_le_bytes());
            buf.extend_from_slice(&4.0f32.to_le_bytes());
            buf.extend_from_slice(&1.0f32.to_le_bytes());
            buf.extend_from_slice(&4u32.to_le_bytes());
            buf.extend_from_slice(&4u32.to_le_bytes());
            buf.extend_from_slice(&[12, 34, 56, 0]);
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&rect_count.to_le_bytes());
            buf
        };
        let mut valid_delta = make_delta_header(1);
        for v in [1u32, 1, 3, 3] {
            valid_delta.extend_from_slice(&v.to_le_bytes());
        }
        valid_delta.extend_from_slice(&[200, 100, 50, 255].repeat(4));

        let mut base = base_frame.clone();
        for cut in 0..valid_delta.len() {
            assert!(apply_rgba_delta_from_wire(&mut base, 9, &valid_delta[..cut]).is_err());
            assert_eq!(base, base_frame);
        }
        let mut trailing_delta = valid_delta.clone();
        trailing_delta.push(0);
        assert!(apply_rgba_delta_from_wire(&mut base, 9, &trailing_delta).is_err());
        assert_eq!(base, base_frame);

        // zero rects and rect count above limit
        assert!(apply_rgba_delta_from_wire(&mut base, 9, &make_delta_header(0)).is_err());
        assert!(
            apply_rgba_delta_from_wire(
                &mut base,
                9,
                &make_delta_header((MAX_DELTA_RECTS + 1) as u32)
            )
            .is_err()
        );
        assert_eq!(base, base_frame);

        // degenerate, inverted, oob, and overflow rects
        for bad_rect in [
            [2u32, 1, 2, 3],
            [3, 1, 1, 3],
            [0, 0, 5, 4],
            [0, 0, 4, 5],
            [0, 0, u32::MAX, u32::MAX],
        ] {
            let mut pkt = make_delta_header(1);
            for v in bad_rect {
                pkt.extend_from_slice(&v.to_le_bytes());
            }
            pkt.extend_from_slice(&[1, 2, 3, 4]);
            assert!(apply_rgba_delta_from_wire(&mut base, 9, &pkt).is_err());
            assert_eq!(base, base_frame);
        }
    }

    #[test]
    fn deterministic_fuzz_mutated_frames_never_panic_or_tear_state() {
        let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_u64 = || -> u64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let seed_frame = RenderedFrame {
            sequence: 1,
            revision: 42,
            base_revision: None,
            viewport: Size {
                width: 8.0,
                height: 6.0,
            },
            scale: 1.0,
            width: 8,
            height: 6,
            background: [1, 2, 3],
            fullscreen: false,
            title: Some("fuzz".into()),
            rgba: [10, 20, 30, 255].repeat(48),
            dirty_rects: vec![[0, 0, 8, 6]],
            full_frame: true,
        };
        let valid_full = encode_rgba_frame(100, &seed_frame).expect("seed full");
        let mut valid_delta = Vec::new();
        valid_delta.extend_from_slice(&101u64.to_le_bytes());
        valid_delta.extend_from_slice(&2u64.to_le_bytes());
        valid_delta.extend_from_slice(&43u64.to_le_bytes());
        valid_delta.extend_from_slice(&42u64.to_le_bytes());
        valid_delta.extend_from_slice(&8.0f32.to_le_bytes());
        valid_delta.extend_from_slice(&6.0f32.to_le_bytes());
        valid_delta.extend_from_slice(&1.0f32.to_le_bytes());
        valid_delta.extend_from_slice(&8u32.to_le_bytes());
        valid_delta.extend_from_slice(&6u32.to_le_bytes());
        valid_delta.extend_from_slice(&[1, 2, 3, 2]);
        valid_delta.extend_from_slice(&4u32.to_le_bytes());
        valid_delta.extend_from_slice(b"fuzz");
        valid_delta.extend_from_slice(&1u32.to_le_bytes());
        for v in [2u32, 1, 6, 4] {
            valid_delta.extend_from_slice(&v.to_le_bytes());
        }
        valid_delta.extend_from_slice(&[99, 88, 77, 255].repeat(12));

        let mut rx = Vec::new();
        for iter in 0..2000usize {
            let mut mutated = match iter % 3 {
                0 => valid_full.clone(),
                1 => valid_delta.clone(),
                _ => {
                    let len = (next_u64() as usize) % 256;
                    (0..len).map(|_| next_u64() as u8).collect()
                }
            };
            if !mutated.is_empty() {
                let flips = 1 + ((next_u64() as usize) % 4);
                for _ in 0..flips {
                    let idx = (next_u64() as usize) % mutated.len();
                    mutated[idx] ^= 1u8 << ((next_u64() % 8) as u8);
                }
                if next_u64() & 3 == 0 {
                    let new_len = (next_u64() as usize) % (mutated.len() + 1);
                    mutated.truncate(new_len);
                }
            }

            let _ = read_frame_into(&mut Cursor::new(&mutated), &mut rx);

            let mut slot = Some(seed_frame.clone());
            if decode_rgba_frame_into(&mutated, Some(100), &mut slot).is_err() {
                assert_eq!(slot.as_ref().unwrap(), &seed_frame);
            }

            let mut base = seed_frame.clone();
            if apply_rgba_delta_from_wire(&mut base, 101, &mutated).is_err() {
                assert_eq!(base, seed_frame);
            }
        }
    }

    #[test]
    fn rejects_ipc_header_smuggling_non_finite_frames_and_bad_origins() {
        // non-zero reserved header bytes must be rejected
        let mut bad_header = [0u8; HEADER_LEN];
        bad_header[0] = FRAME_JSON;
        bad_header[1] = 1;
        let mut rx = Vec::new();
        assert!(read_frame_into(&mut Cursor::new(&bad_header), &mut rx).is_err());

        // non-finite viewport or scale in rgba and delta frames must fail
        let bad_frame = RenderedFrame {
            sequence: 1,
            revision: 1,
            base_revision: None,
            viewport: Size {
                width: f32::NAN,
                height: 10.0,
            },
            scale: 1.0,
            width: 2,
            height: 2,
            background: [0, 0, 0],
            fullscreen: false,
            title: None,
            rgba: vec![0; 16],
            dirty_rects: vec![[0, 0, 2, 2]],
            full_frame: true,
        };
        let encoded_nan = encode_rgba_frame(1, &bad_frame).expect("encode");
        assert!(decode_rgba_frame(&encoded_nan).is_err());

        let zero_scale = RenderedFrame {
            viewport: Size {
                width: 2.0,
                height: 2.0,
            },
            scale: 0.0,
            ..bad_frame.clone()
        };
        let encoded_zero = encode_rgba_frame(1, &zero_scale).expect("encode");
        assert!(decode_rgba_frame(&encoded_zero).is_err());

        // oversized title exceeds max_title_bytes
        let huge_title = RenderedFrame {
            viewport: Size {
                width: 2.0,
                height: 2.0,
            },
            scale: 1.0,
            title: Some("x".repeat(MAX_TITLE_BYTES + 1)),
            ..bad_frame
        };
        let encoded_title = encode_rgba_frame(1, &huge_title).expect("encode");
        assert!(decode_rgba_frame(&encoded_title).is_err());

        // oversized header list in command invoke must fail
        let bad_cmd = CommandCall {
            window: "main".to_string(),
            origin: APP_ORIGIN.to_string(),
            command: "test".to_string(),
            payload: "{}".to_string(),
            body: None,
            headers: (0..=MAX_COMMAND_HEADERS)
                .map(|i| (format!("X-{i}"), "1".to_string()))
                .collect(),
        };
        let encoded_cmd = encode_command_invoke(1, &bad_cmd).expect("encode cmd");
        assert!(decode_command_invoke(&encoded_cmd).is_err());

        // origin_of_url rejects credentials, backslashes, control chars, and non-http schemes
        assert_eq!(
            origin_of_url("HTTPS://App.Ceri.Invalid/path"),
            Some("https://app.ceri.invalid".to_string())
        );
        for bad_url in [
            "https://user@app.ceri.invalid/",
            "https://app.ceri.invalid\\@evil.test/",
            "file:///etc/passwd",
            "javascript://alert(1)",
            "https://app.ceri.invalid/\r\n",
            "https:///no-host",
        ] {
            assert_eq!(origin_of_url(bad_url), None, "{bad_url:?}");
        }
    }

    #[test]
    fn adversarial_service_frame_fuzz_and_strict_limits_never_panic_or_smuggle() {
        let mut head = Vec::new();
        let meta = br#"{"mime_type":"image/png","frame_index":0,"complete_frames_only":true}"#;
        let blob = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4];
        encode_service_header_into(
            ServiceHeader {
                request_id: 77,
                epoch: 3,
                kind: SERVICE_IMAGE_DECODE,
                ok: true,
                is_response: false,
            },
            meta,
            blob.len(),
            &mut head,
        )
        .expect("encode service header");
        let mut valid_req = head.clone();
        valid_req.extend_from_slice(&blob);

        let decoded = decode_service_frame(&valid_req, false).expect("decode valid service frame");
        assert_eq!(decoded.request_id, 77);
        assert_eq!(decoded.epoch, 3);
        assert_eq!(decoded.kind, SERVICE_IMAGE_DECODE);
        assert!(decoded.ok);
        assert_eq!(decoded.meta, meta);
        assert_eq!(decoded.blob, blob);

        // non-zero reserved bytes in service header must fail
        let mut bad_reserved = valid_req.clone();
        bad_reserved[18] = 1;
        assert!(decode_service_frame(&bad_reserved, false).is_err());

        // invalid ok flag outside 0..=1 must fail
        let mut bad_ok = valid_req.clone();
        bad_ok[17] = 2;
        assert!(decode_service_frame(&bad_ok, false).is_err());

        // unknown service kind must fail
        let mut bad_kind = valid_req.clone();
        bad_kind[16] = 99;
        assert!(decode_service_frame(&bad_kind, false).is_err());

        // trailing bytes after blob must fail
        let mut trailing = valid_req.clone();
        trailing.push(0);
        assert!(decode_service_frame(&trailing, false).is_err());

        // print pdf requests disallow any incoming blob payload
        assert!(
            encode_service_header_into(
                ServiceHeader {
                    request_id: 1,
                    epoch: 1,
                    kind: SERVICE_PRINT_PDF,
                    ok: true,
                    is_response: false,
                },
                b"{}",
                1,
                &mut head,
            )
            .is_err()
        );

        // oversized metadata and oversized blobs must be rejected before encoding
        let huge_meta = vec![b'a'; MAX_SERVICE_META_BYTES + 1];
        assert!(
            encode_service_header_into(
                ServiceHeader {
                    request_id: 1,
                    epoch: 1,
                    kind: SERVICE_IMAGE_DECODE,
                    ok: true,
                    is_response: false,
                },
                &huge_meta,
                0,
                &mut head,
            )
            .is_err()
        );
        assert!(
            encode_service_header_into(
                ServiceHeader {
                    request_id: 1,
                    epoch: 1,
                    kind: SERVICE_GPU_COMPUTE,
                    ok: true,
                    is_response: false,
                },
                b"{}",
                MAX_GPU_IPC_BYTES + 1,
                &mut head,
            )
            .is_err()
        );

        let mut valid_wire_req = Vec::new();
        write_frame(&mut valid_wire_req, FRAME_SERVICE_REQ, &valid_req).expect("write wire req");
        let valid_cmd = encode_command_invoke(
            9,
            &CommandCall {
                window: "main".into(),
                origin: APP_ORIGIN.into(),
                command: "ping".into(),
                payload: "{}".into(),
                body: Some(vec![1, 2, 3]),
                headers: vec![("X-Test".into(), "1".into())],
            },
        )
        .expect("encode cmd");
        let valid_res = encode_resource_reply(
            12,
            &ResourceReply::Ok {
                mime_type: "text/plain".into(),
                body: b"hello".to_vec(),
            },
        );

        let mut rng: u64 = 0x517c_c1b7_2722_0a95;
        let mut next_u64 = || -> u64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let mut rx = Vec::new();
        for iter in 0..3000usize {
            let mut mutated = match iter % 5 {
                0 => valid_req.clone(),
                1 => valid_wire_req.clone(),
                2 => valid_cmd.clone(),
                3 => valid_res.clone(),
                _ => {
                    let len = (next_u64() as usize) % 320;
                    (0..len).map(|_| next_u64() as u8).collect()
                }
            };
            if !mutated.is_empty() {
                let flips = 1 + ((next_u64() as usize) % 5);
                for _ in 0..flips {
                    let idx = (next_u64() as usize) % mutated.len();
                    mutated[idx] ^= 1u8 << ((next_u64() % 8) as u8);
                }
                if next_u64() & 3 == 0 {
                    let new_len = (next_u64() as usize) % (mutated.len() + 1);
                    mutated.truncate(new_len);
                }
            }
            let _ = read_frame_into(&mut Cursor::new(&mutated), &mut rx);
            if let Ok(frame) = decode_service_frame(&mutated, false) {
                assert!(frame.meta.len() <= MAX_SERVICE_META_BYTES);
                assert!(frame.blob.len() <= service_blob_limit(frame.kind, false).unwrap());
            }
            if let Ok(frame) = decode_service_frame(&mutated, true) {
                assert!(frame.meta.len() <= MAX_SERVICE_META_BYTES);
                assert!(frame.blob.len() <= service_blob_limit(frame.kind, true).unwrap());
            }
            let _ = decode_command_invoke(&mutated);
            let _ = decode_resource_reply(mutated.clone());
        }
    }

    #[cfg(all(feature = "webgpu", feature = "webcodecs"))]
    #[test]
    fn sandboxed_pool_routes_image_gpu_video_and_print_services_with_epoch_fencing_and_crash_recovery()
     {
        let html = b"<title>Pool Print</title>\
            <style>\
                @page { size: 400pt 300pt; margin: 20pt; }\
                html, body { margin: 0; padding: 0; background: #ffffff; }\
                .p1 { height: 120px; background: #cc2222; }\
                .p2 { break-before: page; height: 120px; background: #2244cc; }\
            </style>\
            <div class='p1'></div><div class='p2'></div>";
        let broker: Arc<dyn HostResourceBroker> = Arc::new(MapBroker::new().insert(
            "/index.html",
            "text/html; charset=utf-8",
            html.to_vec(),
        ));

        let mut alpha_cfg = test_worker_config(Size {
            width: 320.0,
            height: 240.0,
        });
        alpha_cfg.window_label = "alpha".into();
        alpha_cfg.max_restarts = 2;

        let mut beta_cfg = test_worker_config(Size {
            width: 320.0,
            height: 240.0,
        });
        beta_cfg.window_label = "beta".into();
        beta_cfg.focused = false;
        beta_cfg.max_restarts = 1;

        let mut pool = SandboxedRendererPool::new();
        pool.open_window(alpha_cfg, broker.clone(), RendererBridges::default())
            .expect("open alpha");
        pool.open_window(beta_cfg, broker, RendererBridges::default())
            .expect("open beta");
        assert_eq!(pool.window_epoch("alpha"), Some(1));
        assert_eq!(pool.window_epoch("beta"), Some(1));

        let nav_a = pool
            .window_mut("alpha")
            .unwrap()
            .navigate("https://app.ceri.invalid/")
            .expect("navigate alpha");
        assert!(nav_a.ok);
        let nav_b = pool
            .window_mut("beta")
            .unwrap()
            .navigate("https://app.ceri.invalid/")
            .expect("navigate beta");
        assert!(nav_b.ok);

        // image decode service over sandboxed ipc
        let mut raw_rgba = Vec::with_capacity(4 * 4 * 4);
        for y in 0..4u8 {
            for x in 0..4u8 {
                raw_rgba.extend_from_slice(&[x * 60, y * 60, 128, 255]);
            }
        }
        let png_bytes = png_from_rgba(4, 4, &raw_rgba);
        let img_req = ImageDecodeIpcRequest {
            mime_type: "image/png".into(),
            data: png_bytes,
            frame_index: 0,
            complete_frames_only: true,
        };
        let img_reply = pool
            .decode_image_at_epoch("alpha", 1, &img_req)
            .expect("ipc image decode");
        assert_eq!(img_reply.epoch, 1);
        assert_eq!(img_reply.width, 4);
        assert_eq!(img_reply.height, 4);
        assert_eq!(img_reply.frame_count, 1);
        assert!(!img_reply.animated);
        assert_eq!(img_reply.rgba, raw_rgba);

        // malformed image returns a service error without crashing or bumping epoch
        let bad_img = ImageDecodeIpcRequest {
            mime_type: "image/png".into(),
            data: b"not-a-png".to_vec(),
            frame_index: 0,
            complete_frames_only: true,
        };
        assert!(pool.decode_image_at_epoch("alpha", 1, &bad_img).is_err());
        assert_eq!(pool.window_epoch("alpha"), Some(1));
        assert_eq!(pool.window("alpha").unwrap().restarts(), 0);

        // gpu compute service over sandboxed ipc
        let wgsl = r#"
@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<storage, read_write> dst: array<u32>;
@group(0) @binding(2) var<uniform> factor: vec4<u32>;

@compute @workgroup_size(4)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    dst[i] = src[i] * factor.x + 7u;
}
"#;
        let input_u32: [u32; 4] = [3, 5, 11, 20];
        let mut input_bytes = Vec::with_capacity(16);
        for v in input_u32 {
            input_bytes.extend_from_slice(&v.to_le_bytes());
        }
        let mut uniform_bytes = Vec::with_capacity(16);
        for v in [4u32, 0, 0, 0] {
            uniform_bytes.extend_from_slice(&v.to_le_bytes());
        }
        let gpu_req = GpuComputeIpcRequest {
            wgsl: wgsl.to_string(),
            entry_point: "main".into(),
            workgroups: [1, 1, 1],
            input: input_bytes,
            uniform: Some(uniform_bytes),
            output_bytes: 16,
            prefer_software: true,
        };
        let gpu_reply = pool
            .run_gpu_compute_at_epoch("alpha", 1, &gpu_req)
            .expect("ipc gpu compute");
        assert_eq!(gpu_reply.epoch, 1);
        assert_eq!(gpu_reply.backend, "Software");
        let out_u32: Vec<u32> = gpu_reply
            .output
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        assert_eq!(out_u32, vec![19, 27, 51, 87]);

        // invalid wgsl returns a service error without crashing the worker
        let bad_gpu = GpuComputeIpcRequest {
            wgsl: "fn broken(".into(),
            ..gpu_req.clone()
        };
        assert!(pool.run_gpu_compute_at_epoch("alpha", 1, &bad_gpu).is_err());
        assert_eq!(pool.window_epoch("alpha"), Some(1));

        // video decoder queue capability probe over sandboxed ipc
        let unsupported_video = VideoDecodeIpcRequest {
            codec: "unknown.codec.xyz".into(),
            coded_width: Some(64),
            coded_height: Some(64),
            description: None,
            chunk_data: Vec::new(),
            timestamp_us: 0,
            duration_us: None,
            keyframe: true,
        };
        let unsupported_reply = pool
            .decode_video_chunk_at_epoch("alpha", 1, &unsupported_video)
            .expect("unsupported codec probe");
        assert_eq!(unsupported_reply.epoch, 1);
        assert!(!unsupported_reply.supported);
        assert!(unsupported_reply.frames.is_empty());

        let h264_probe = VideoDecodeIpcRequest {
            codec: "avc1.42001E".into(),
            coded_width: Some(64),
            coded_height: Some(64),
            description: None,
            chunk_data: Vec::new(),
            timestamp_us: 0,
            duration_us: None,
            keyframe: true,
        };
        let probe_reply = pool
            .decode_video_chunk_at_epoch("alpha", 1, &h264_probe)
            .expect("h264 capability probe");
        assert_eq!(probe_reply.epoch, 1);
        assert!(probe_reply.frames.is_empty());

        // when platform h264 encode+decode is present, verify real encoded chunk decode over ipc
        if probe_reply.supported {
            let enc = ceri_engine::VideoEncoderHost::new(Arc::new(DesktopVideo), None);
            let enc_cfg = ceri_engine::VideoEncoderConfig::new("avc1.42001E", 64, 64);
            if enc.is_config_supported(&enc_cfg).supported && enc.configure(enc_cfg).is_ok() {
                let frame = ceri_engine::VideoFrame {
                    time: 0.0,
                    width: 64,
                    height: 64,
                    bgra: [40u8, 120, 210, 255].repeat(64 * 64),
                    surface: None,
                };
                if enc
                    .encode(
                        frame,
                        0,
                        Some(33_333),
                        ceri_engine::VideoEncodeOptions { key_frame: true },
                    )
                    .is_ok()
                    && let Ok(tok) = enc.flush()
                    && enc.wait_flush(tok, Duration::from_secs(5)).is_ok()
                    && let Some(pkt) = enc.drain_packets().into_iter().next()
                {
                    let decode_req = VideoDecodeIpcRequest {
                        codec: "avc1.42001E".into(),
                        coded_width: Some(64),
                        coded_height: Some(64),
                        description: pkt
                            .decoder_config
                            .and_then(|c| c.description)
                            .map(|d| d.to_vec()),
                        chunk_data: pkt.chunk.data.to_vec(),
                        timestamp_us: pkt.chunk.timestamp_us,
                        duration_us: pkt.chunk.duration_us,
                        keyframe: pkt.chunk.kind == EncodedChunkKind::Key,
                    };
                    if let Ok(decoded_video) =
                        pool.decode_video_chunk_at_epoch("alpha", 1, &decode_req)
                    {
                        assert_eq!(decoded_video.epoch, 1);
                        assert!(decoded_video.supported);
                        for meta in &decoded_video.frames {
                            assert_eq!(meta.width, 64);
                            assert_eq!(meta.height, 64);
                            assert_eq!(meta.byte_len, 64 * 64 * 4);
                        }
                    }
                }
            }
            enc.close();
        }

        // multi-page pdf print service over sandboxed ipc
        let print_opts = PrintOptions {
            dpi: 96.0,
            ..PrintOptions::a4()
        };
        let pdf_reply = pool
            .print_pdf_at_epoch("alpha", 1, print_opts)
            .expect("ipc print pdf");
        assert_eq!(pdf_reply.epoch, 1);
        assert_eq!(pdf_reply.page_count, 2);
        let summary =
            crate::print::validate_pdf_structure(&pdf_reply.pdf).expect("valid ipc pdf 1.4");
        assert_eq!(summary.page_count, 2);

        // strict payload caps enforced on host without hurting worker epoch
        let oversized_img = ImageDecodeIpcRequest {
            mime_type: "image/png".into(),
            data: vec![0u8; MAX_IMAGE_IPC_BYTES + 1],
            frame_index: 0,
            complete_frames_only: true,
        };
        assert!(pool.decode_image("alpha", &oversized_img).is_err());
        let oversized_wgsl = GpuComputeIpcRequest {
            wgsl: "a".repeat(MAX_GPU_WGSL_BYTES + 1),
            ..gpu_req.clone()
        };
        assert!(pool.run_gpu_compute("alpha", &oversized_wgsl).is_err());
        let oversized_groups = GpuComputeIpcRequest {
            workgroups: [65_536, 1, 1],
            ..gpu_req.clone()
        };
        assert!(pool.run_gpu_compute("alpha", &oversized_groups).is_err());
        let bad_print = PrintOptions {
            dpi: 0.0,
            ..PrintOptions::a4()
        };
        assert!(pool.print_pdf("alpha", bad_print).is_err());
        assert_eq!(pool.window_epoch("alpha"), Some(1));
        assert_eq!(pool.window("alpha").unwrap().restarts(), 0);

        // crash-restart and epoch fencing across sibling windows
        pool.window_mut("alpha")
            .unwrap()
            .terminate_child()
            .expect("kill alpha worker");
        let fenced_err = pool
            .decode_image_at_epoch("alpha", 1, &img_req)
            .expect_err("fenced request must not silently run on restarted epoch");
        assert!(
            fenced_err.contains("fenced") || fenced_err.contains("epoch"),
            "unexpected fenced error: {fenced_err}"
        );
        assert_eq!(pool.window_epoch("alpha"), Some(2));
        assert_eq!(pool.window("alpha").unwrap().restarts(), 1);
        assert_eq!(pool.window_epoch("beta"), Some(1));
        assert_eq!(pool.window("beta").unwrap().restarts(), 0);

        // stale epoch 1 request is rejected immediately without restarting worker again
        let stale_err = pool
            .run_gpu_compute_at_epoch("alpha", 1, &gpu_req)
            .expect_err("stale epoch must fail fast");
        assert!(stale_err.contains("stale renderer epoch"));
        assert_eq!(pool.window_epoch("alpha"), Some(2));
        assert_eq!(pool.window("alpha").unwrap().restarts(), 1);

        // unfenced service request transparently restarts, re-navigates, and retries on new epoch
        pool.window_mut("alpha")
            .unwrap()
            .terminate_child()
            .expect("kill alpha worker second time");
        let recovered_pdf = pool
            .print_pdf("alpha", print_opts)
            .expect("unfenced print recovers across crash");
        assert_eq!(recovered_pdf.epoch, 3);
        assert_eq!(recovered_pdf.page_count, 2);
        assert_eq!(pool.window("alpha").unwrap().restarts(), 2);

        // sibling window beta stayed completely isolated at epoch 1
        let beta_gpu = pool
            .run_gpu_compute_at_epoch("beta", 1, &gpu_req)
            .expect("beta unaffected by alpha crashes");
        assert_eq!(beta_gpu.epoch, 1);
        assert_eq!(beta_gpu.output, gpu_reply.output);

        pool.shutdown_all();
    }

    #[test]
    fn spoofed_service_response_epoch_is_rejected_and_fences_worker() {
        let mut cfg = test_worker_config(Size {
            width: 160.0,
            height: 120.0,
        });
        cfg.max_restarts = 0;
        cfg.envs.push((
            OsString::from(TEST_WORKER_BAD_EPOCH_ENV),
            OsString::from("1"),
        ));
        let broker: Arc<dyn HostResourceBroker> = Arc::new(MapBroker::new());
        let mut renderer = SandboxedRenderer::spawn(cfg, broker).expect("spawn spoof worker");
        assert_eq!(renderer.epoch(), 1);

        let png = png_from_rgba(1, 1, &[10, 20, 30, 255]);
        let err = renderer
            .decode_image_at_epoch(
                1,
                &ImageDecodeIpcRequest {
                    mime_type: "image/png".into(),
                    data: png,
                    frame_index: 0,
                    complete_frames_only: true,
                },
            )
            .expect_err("spoofed epoch response must be rejected");
        assert!(
            err.contains("epoch mismatch") || err.contains("fenced"),
            "unexpected spoof error: {err}"
        );
        assert!(renderer.is_in_recovery());
        assert_eq!(renderer.crashes().len(), 1);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn make_pool_gpu_request(multiplier: u32, bias: u32, inputs: [u32; 4]) -> GpuComputeIpcRequest {
        let wgsl = format!(
            "@group(0) @binding(0) var<storage, read> src: array<u32>;\n\
             @group(0) @binding(1) var<storage, read_write> dst: array<u32>;\n\
             @group(0) @binding(2) var<uniform> cfg: vec4<u32>;\n\
             @compute @workgroup_size(4)\n\
             fn main(@builtin(global_invocation_id) gid: vec3<u32>) {{\n\
                 let i = gid.x;\n\
                 dst[i] = src[i] * cfg.x + {bias}u;\n\
             }}"
        );
        let mut input = Vec::with_capacity(16);
        for v in inputs {
            input.extend_from_slice(&v.to_le_bytes());
        }
        let mut uniform = Vec::with_capacity(16);
        for v in [multiplier, 0, 0, 0] {
            uniform.extend_from_slice(&v.to_le_bytes());
        }
        GpuComputeIpcRequest {
            wgsl,
            entry_point: "main".into(),
            workgroups: [1, 1, 1],
            input,
            uniform: Some(uniform),
            output_bytes: 16,
            prefer_software: true,
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn decode_u32_words(bytes: &[u8]) -> Vec<u32> {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| u32::from_le_bytes(*chunk))
            .collect()
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_pool_a11y_actions_isolated(pool: &mut SandboxedRendererPool) {
        let (ep_a, tree_a) = pool
            .accessibility_tree_at_epoch("a11y", 1)
            .expect("a11y tree");
        assert_eq!(ep_a, 1);
        let root_a = tree_a.expect("a11y root");
        assert!(root_a.contains_text("A11Y-READY"));
        assert!(!root_a.contains_text("GPU-WIN"));
        assert!(!root_a.contains_text("VIDEO-WIN"));

        let btn = root_a
            .find_by_role_and_name("button", "Trigger Alert")
            .expect("a11y button");
        let input = root_a
            .find_by_role_and_name("textbox", "Status Note")
            .expect("a11y textbox");

        let (ep_act, handled) = pool
            .perform_accessibility_action_at_epoch("a11y", 1, WireA11yAction::Invoke(btn.raw_id))
            .expect("invoke a11y button");
        assert_eq!(ep_act, 1);
        assert!(handled);

        let (_, set_ok) = pool
            .perform_accessibility_action_at_epoch(
                "a11y",
                1,
                WireA11yAction::SetValue(input.raw_id, "isolated-note".to_string()),
            )
            .expect("set textbox value");
        assert!(set_ok);

        let (_, updated) = pool
            .accessibility_tree_at_epoch("a11y", 1)
            .expect("updated a11y tree");
        let updated = updated.expect("updated root");
        assert!(updated.contains_text("ALERT-FIRED-1"));
        assert!(updated.contains_text("NOTE:isolated-note"));

        // sibling windows must not see a11y mutations
        let (_, video_tree) = pool
            .accessibility_tree_at_epoch("video", 1)
            .expect("video a11y tree");
        let video_root = video_tree.expect("video root");
        assert!(video_root.contains_text("VIDEO-WIN"));
        assert!(!video_root.contains_text("ALERT-FIRED-1"));
        assert!(!video_root.contains_text("NOTE:isolated-note"));
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_pool_video_and_gpu_interleaved(pool: &mut SandboxedRendererPool) {
        let req_gpu = make_pool_gpu_request(3, 5, [2, 4, 6, 8]);
        let req_video = make_pool_gpu_request(10, 1, [1, 2, 3, 4]);
        let req_a11y = make_pool_gpu_request(2, 9, [5, 6, 7, 8]);

        for round in 0..3u32 {
            let r_gpu = pool
                .run_gpu_compute_at_epoch("gpu", 1, &req_gpu)
                .expect("gpu compute");
            let r_vid = pool
                .run_gpu_compute_at_epoch("video", 1, &req_video)
                .expect("video win gpu compute");
            let r_a11y = pool
                .run_gpu_compute_at_epoch("a11y", 1, &req_a11y)
                .expect("a11y win gpu compute");
            assert_eq!(decode_u32_words(&r_gpu.output), vec![11, 17, 23, 29]);
            assert_eq!(decode_u32_words(&r_vid.output), vec![11, 21, 31, 41]);
            assert_eq!(decode_u32_words(&r_a11y.output), vec![19, 21, 23, 25]);

            let probe = VideoDecodeIpcRequest {
                codec: if round % 2 == 0 {
                    "avc1.42001E".into()
                } else {
                    "unknown.stress.codec".into()
                },
                coded_width: Some(64),
                coded_height: Some(64),
                description: None,
                chunk_data: Vec::new(),
                timestamp_us: i64::from(round) * 33_333,
                duration_us: Some(33_333),
                keyframe: true,
            };
            let reply = pool
                .decode_video_chunk_at_epoch("video", 1, &probe)
                .expect("video probe");
            assert_eq!(reply.epoch, 1);
            if round % 2 == 1 {
                assert!(!reply.supported);
            }
        }
    }

    #[cfg(all(feature = "webgpu", feature = "webcodecs"))]
    #[test]
    fn sandboxed_pool_multi_window_video_webgpu_a11y_isolation_stress() {
        let gpu_broker: Arc<dyn HostResourceBroker> = Arc::new(MapBroker::new().insert(
            "/index.html",
            "text/html; charset=utf-8",
            b"<title>GPU-WIN</title><h1>GPU-WIN</h1>".to_vec(),
        ));
        let video_broker: Arc<dyn HostResourceBroker> = Arc::new(MapBroker::new().insert(
            "/index.html",
            "text/html; charset=utf-8",
            b"<title>VIDEO-WIN</title><h1>VIDEO-WIN</h1>".to_vec(),
        ));
        let a11y_broker: Arc<dyn HostResourceBroker> = Arc::new(
            MapBroker::new().insert(
                "/index.html",
                "text/html; charset=utf-8",
                br#"<title>A11Y-WIN</title>
            <p id="status" role="status" aria-live="polite">A11Y-READY</p>
            <p id="mirror"></p>
            <button id="go">Trigger Alert</button>
            <input id="note" type="text" aria-label="Status Note" value="">
            <script>
                let count = 0;
                document.getElementById("go").addEventListener("click", () => {
                    count += 1;
                    document.getElementById("status").textContent = "ALERT-FIRED-" + count;
                });
                document.getElementById("note").addEventListener("input", (e) => {
                    document.getElementById("mirror").textContent = "NOTE:" + e.target.value;
                });
            </script>"#
                    .to_vec(),
            ),
        );

        let mut pool = SandboxedRendererPool::with_max_windows(3);
        for (label, max_restarts, focused, broker) in [
            ("gpu", 1u8, true, gpu_broker),
            ("video", 1u8, false, video_broker),
            ("a11y", 1u8, false, a11y_broker),
        ] {
            let mut cfg = test_worker_config(Size {
                width: 240.0,
                height: 160.0,
            });
            cfg.window_label = label.into();
            cfg.max_restarts = max_restarts;
            cfg.focused = focused;
            pool.open_window(cfg, broker, RendererBridges::default())
                .expect("open window");
            assert!(
                pool.window_mut(label)
                    .unwrap()
                    .navigate("https://app.ceri.invalid/")
                    .expect("navigate")
                    .ok
            );
        }

        assert_pool_video_and_gpu_interleaved(&mut pool);
        assert_pool_a11y_actions_isolated(&mut pool);

        // crash gpu window mid-flight: fenced a11y and gpu calls fail cleanly, siblings stay at epoch 1
        pool.window_mut("gpu")
            .unwrap()
            .terminate_child()
            .expect("kill gpu worker");
        let fenced_a11y = pool
            .accessibility_tree_at_epoch("gpu", 1)
            .expect_err("fenced a11y must detect crash");
        assert!(fenced_a11y.contains("fenced"));
        assert_eq!(pool.window_epoch("gpu"), Some(2));
        assert_eq!(pool.window_epoch("video"), Some(1));
        assert_eq!(pool.window_epoch("a11y"), Some(1));

        // unfenced gpu compute recovers on epoch 2 while a11y and video keep original dom state
        let recovered_gpu = pool
            .run_gpu_compute("gpu", &make_pool_gpu_request(5, 2, [1, 2, 3, 4]))
            .expect("gpu recovers on epoch 2");
        assert_eq!(recovered_gpu.epoch, 2);
        assert_eq!(decode_u32_words(&recovered_gpu.output), vec![7, 12, 17, 22]);

        // exhausting max_restarts puts only gpu into engine-owned recovery page; siblings unaffected
        pool.window_mut("gpu")
            .unwrap()
            .terminate_child()
            .expect("kill gpu worker second time");
        let recovery_tree = pool
            .accessibility_tree("gpu")
            .expect("recovery a11y tree")
            .expect("recovery root");
        assert!(pool.window("gpu").unwrap().is_in_recovery());
        assert!(recovery_tree.contains_text("2 crash(es)"));

        // sibling a11y window still holds its live dom mutations at epoch 1
        let (ep_after, a11y_after) = pool
            .accessibility_tree_at_epoch("a11y", 1)
            .expect("sibling a11y intact");
        assert_eq!(ep_after, 1);
        let a11y_after = a11y_after.expect("sibling a11y root");
        assert!(a11y_after.contains_text("ALERT-FIRED-1"));
        assert!(a11y_after.contains_text("NOTE:isolated-note"));

        // sibling video window still handles epoch-1 video probes cleanly
        let video_after = pool
            .decode_video_chunk_at_epoch(
                "video",
                1,
                &VideoDecodeIpcRequest {
                    codec: "avc1.42001E".into(),
                    coded_width: Some(64),
                    coded_height: Some(64),
                    description: None,
                    chunk_data: Vec::new(),
                    timestamp_us: 0,
                    duration_us: None,
                    keyframe: true,
                },
            )
            .expect("sibling video intact");
        assert_eq!(video_after.epoch, 1);

        pool.shutdown_all();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_watchdog_persistent_hang_enters_recovery() {
        let broker: Arc<dyn HostResourceBroker> = Arc::new(MapBroker::new().insert(
            "/index.html",
            "text/html; charset=utf-8",
            b"<title>Stuck</title><h1>Stuck</h1>".to_vec(),
        ));
        let mut cfg = test_worker_config(Size {
            width: 200.0,
            height: 120.0,
        });
        cfg.window_label = "stuck".into();
        cfg.max_restarts = 0;
        cfg.request_timeout = Duration::from_millis(350);
        cfg.envs
            .push((OsString::from(TEST_WORKER_HANG_ENV), OsString::from("1")));
        let mut renderer = SandboxedRenderer::spawn(cfg, broker).expect("spawn stuck");
        let start = std::time::Instant::now();
        let nav = renderer
            .navigate("https://app.ceri.invalid/")
            .expect("watchdog must resolve to recovery page");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "watchdog took too long: {:?}",
            start.elapsed()
        );
        assert!(nav.in_recovery_page);
        assert!(renderer.is_in_recovery());
        assert_eq!(renderer.crashes().len(), 1);
        assert!(
            renderer.crashes()[0].reason.contains("timeout"),
            "expected timeout crash reason, got {:?}",
            renderer.crashes()[0]
        );
        renderer.shutdown();
    }

    #[test]
    fn sandboxed_renderer_pool_watchdog_kills_hung_worker_and_recovers_without_affecting_siblings()
    {
        let healthy_broker: Arc<dyn HostResourceBroker> = Arc::new(MapBroker::new().insert(
            "/index.html",
            "text/html; charset=utf-8",
            b"<title>Healthy</title><h1>Healthy</h1>".to_vec(),
        ));
        let hung_broker: Arc<dyn HostResourceBroker> = Arc::new(MapBroker::new().insert(
            "/index.html",
            "text/html; charset=utf-8",
            b"<title>Recovered</title><h1>Recovered</h1>".to_vec(),
        ));

        let mut pool = SandboxedRendererPool::with_max_windows(2);

        let mut healthy_cfg = test_worker_config(Size {
            width: 200.0,
            height: 120.0,
        });
        healthy_cfg.window_label = "healthy".into();
        pool.open_window(healthy_cfg, healthy_broker, RendererBridges::default())
            .expect("open healthy");
        assert!(
            pool.window_mut("healthy")
                .unwrap()
                .navigate("https://app.ceri.invalid/")
                .expect("nav healthy")
                .ok
        );

        let mut hung_cfg = test_worker_config(Size {
            width: 200.0,
            height: 120.0,
        });
        hung_cfg.window_label = "hung".into();
        hung_cfg.max_restarts = 1;
        hung_cfg.request_timeout = Duration::from_millis(350);
        hung_cfg.envs.push((
            OsString::from(TEST_WORKER_HANG_ENV),
            OsString::from("epoch1"),
        ));
        pool.open_window(hung_cfg, hung_broker, RendererBridges::default())
            .expect("open hung");

        let start = std::time::Instant::now();
        let nav = pool
            .window_mut("hung")
            .unwrap()
            .navigate("https://app.ceri.invalid/")
            .expect("hung window recovers via watchdog restart");
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "watchdog recovery exceeded bound: {:?}",
            start.elapsed()
        );
        assert!(nav.ok);
        assert!(nav.recovered_from_crash);
        assert!(!nav.in_recovery_page);
        assert_eq!(nav.title.as_deref(), Some("Recovered"));
        assert_eq!(pool.window_epoch("hung"), Some(2));
        assert_eq!(pool.window_epoch("healthy"), Some(1));
        assert!(
            pool.window("hung").unwrap().crashes()[0]
                .reason
                .contains("timeout")
        );

        // sibling window stays alive at epoch 1 and still renders cleanly
        let healthy_frame = pool
            .window_mut("healthy")
            .unwrap()
            .render()
            .expect("render healthy")
            .expect("healthy frame");
        assert_eq!(healthy_frame.title.as_deref(), Some("Healthy"));
        assert_eq!(pool.window_epoch("healthy"), Some(1));

        pool.shutdown_all();
        assert_watchdog_persistent_hang_enters_recovery();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_memory_limit_config_spawns_live_worker() {
        let broker: Arc<dyn HostResourceBroker> = Arc::new(MapBroker::new().insert(
            "/index.html",
            "text/html; charset=utf-8",
            b"<title>Capped</title><h1>Capped</h1>".to_vec(),
        ));
        let mut cfg = test_worker_config(Size {
            width: 160.0,
            height: 100.0,
        });
        cfg.window_label = "capped".into();
        // generous cap so test binaries fit while verifying os memory limit wiring
        #[cfg(target_os = "windows")]
        let cap = 1024 * 1024 * 1024usize;
        #[cfg(not(target_os = "windows"))]
        let cap = 4usize * 1024 * 1024 * 1024;
        cfg.memory_limit_bytes = Some(cap);
        let mut renderer = SandboxedRenderer::spawn(cfg, broker).expect("spawn capped");
        #[cfg(target_os = "windows")]
        {
            let limits = renderer
                .child()
                .expect("child")
                .job()
                .expect("job")
                .query_limits()
                .expect("query limits");
            assert_eq!(limits.process_memory_limit, Some(cap));
            assert_eq!(limits.job_memory_limit, Some(cap));
        }
        let nav = renderer
            .navigate("https://app.ceri.invalid/")
            .expect("nav capped");
        assert!(nav.ok);
        assert_eq!(nav.title.as_deref(), Some("Capped"));
        renderer.shutdown();
    }

    #[test]
    fn sandboxed_renderer_pool_handles_oom_exit_and_memory_pressure_trimming() {
        let stable_broker: Arc<dyn HostResourceBroker> = Arc::new(
            MapBroker::new().insert(
                "/index.html",
                "text/html; charset=utf-8",
                b"<title>Stable</title><body style='background:#224466'><h1>Stable</h1></body>"
                    .to_vec(),
            ),
        );
        let oom_broker: Arc<dyn HostResourceBroker> = Arc::new(MapBroker::new().insert(
            "/index.html",
            "text/html; charset=utf-8",
            b"<title>OomRecovered</title><h1>OomRecovered</h1>".to_vec(),
        ));

        let mut pool = SandboxedRendererPool::with_max_windows(2);

        let mut stable_cfg = test_worker_config(Size {
            width: 320.0,
            height: 200.0,
        });
        stable_cfg.window_label = "stable".into();
        pool.open_window(stable_cfg, stable_broker, RendererBridges::default())
            .expect("open stable");
        assert!(
            pool.window_mut("stable")
                .unwrap()
                .navigate("https://app.ceri.invalid/")
                .expect("nav stable")
                .ok
        );
        let first_frame = pool
            .window_mut("stable")
            .unwrap()
            .render()
            .expect("render stable")
            .expect("stable frame");
        assert_eq!((first_frame.width, first_frame.height), (320, 200));

        // open a second window whose epoch-1 worker simulates sudden oom termination on navigate
        let mut oom_cfg = test_worker_config(Size {
            width: 200.0,
            height: 120.0,
        });
        oom_cfg.window_label = "oom".into();
        oom_cfg.max_restarts = 1;
        oom_cfg.envs.push((
            OsString::from(TEST_WORKER_OOM_EXIT_ENV),
            OsString::from("epoch1"),
        ));
        pool.open_window(oom_cfg, oom_broker, RendererBridges::default())
            .expect("open oom");

        let oom_nav = pool
            .window_mut("oom")
            .unwrap()
            .navigate("https://app.ceri.invalid/")
            .expect("oom window recovers on epoch 2");
        assert!(oom_nav.ok);
        assert!(oom_nav.recovered_from_crash);
        assert!(!oom_nav.in_recovery_page);
        assert_eq!(oom_nav.title.as_deref(), Some("OomRecovered"));
        assert_eq!(pool.window_epoch("oom"), Some(2));
        assert_eq!(pool.window_epoch("stable"), Some(1));
        assert_eq!(
            pool.window("oom").unwrap().crashes()[0].exit_code,
            Some(oom_exit_code())
        );

        // broadcast moderate then critical memory pressure across the entire pool
        let moderate = pool.notify_memory_pressure_all(false);
        assert_eq!(moderate.len(), 2);
        for (label, res) in moderate {
            let outcome = res.unwrap_or_else(|e| panic!("moderate pressure {label}: {e}"));
            assert!(!outcome.in_recovery_page);
        }

        let critical = pool.notify_memory_pressure_all(true);
        assert_eq!(critical.len(), 2);
        for (label, res) in critical {
            let outcome = res.unwrap_or_else(|e| panic!("critical pressure {label}: {e}"));
            assert!(!outcome.in_recovery_page);
            if label == "stable" {
                assert!(
                    outcome.reclaimed_bytes >= 320 * 200 * 4,
                    "critical pressure should drop cached frame on host, got {}",
                    outcome.reclaimed_bytes
                );
            }
        }
        assert_eq!(pool.window("stable").unwrap().rx_buffer_capacity(), 0);
        assert!(pool.window("stable").unwrap().last_frame().is_none());

        // rendering after critical pressure produces a clean full frame without crash
        assert!(
            pool.window_mut("stable")
                .unwrap()
                .navigate("https://app.ceri.invalid/")
                .expect("renav stable")
                .ok
        );
        let refreshed = pool
            .window_mut("stable")
            .unwrap()
            .render()
            .expect("render after pressure")
            .expect("refreshed frame");
        assert!(refreshed.full_frame);
        assert_eq!(pool.window_epoch("stable"), Some(1));

        pool.shutdown_all();
        assert_memory_limit_config_spawns_live_worker();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_ipc_wire_decoder_fuzz_corpus() {
        let mut base = RenderedFrame {
            sequence: 1,
            revision: 1,
            base_revision: None,
            viewport: Size {
                width: 4.0,
                height: 4.0,
            },
            scale: 1.0,
            width: 4,
            height: 4,
            background: [0, 0, 0],
            fullscreen: false,
            title: None,
            rgba: vec![0u8; 64],
            dirty_rects: vec![[0, 0, 4, 4]],
            full_frame: true,
        };
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for case in 0..96usize {
            let len = (case * 17) % 140;
            let mut payload = vec![0u8; len];
            for b in &mut payload {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                *b = (seed >> 56) as u8;
            }
            let _ = decode_rgba_frame(&payload);
            let _ = decode_resource_reply(payload.clone());
            let _ = decode_service_frame(&payload, false);
            let _ = decode_service_frame(&payload, true);
            let _ = decode_command_invoke(&payload);
            let _ = apply_rgba_delta_from_wire(&mut base, 1, &payload);
        }
        // explicit boundary violations fail deterministically
        let mut bad_service = vec![0u8; SERVICE_HEADER_LEN + 4];
        bad_service[16] = SERVICE_IMAGE_DECODE;
        bad_service[17] = 2;
        assert!(matches!(
            decode_service_frame(&bad_service, false),
            Err(IpcError::Protocol(_))
        ));
        bad_service[17] = 1;
        bad_service[18] = 1;
        assert!(matches!(
            decode_service_frame(&bad_service, false),
            Err(IpcError::Protocol(_))
        ));
    }

    #[cfg(all(feature = "webgpu", feature = "webcodecs"))]
    #[test]
    fn sandboxed_renderer_pool_ipc_backpressure_slow_consumer_and_frame_fuzzing() {
        assert_ipc_wire_decoder_fuzz_corpus();

        let burst_broker: Arc<dyn HostResourceBroker> = Arc::new(
            MapBroker::new().insert(
                "/index.html",
                "text/html; charset=utf-8",
                br#"<title>Burst</title><p id="cnt">0</p><script>
                let n = 0;
                window.ceri.listen("flood", (ev) => {
                    for (let i = 0; i < ev.payload.count; i++) {
                        window.ceri.emit("flood-item", { seq: i });
                    }
                });
                window.ceri.listen("step", (ev) => {
                    n = ev.payload.n;
                    document.getElementById("cnt").textContent = "STEP-" + n;
                });
            </script>"#
                    .to_vec(),
            ),
        );
        let ime_broker: Arc<dyn HostResourceBroker> = Arc::new(MapBroker::new().insert(
            "/index.html",
            "text/html; charset=utf-8",
            br#"<title>ImeWin</title>
            <input id="ed" style="display:block;width:160px;height:30px" value="a">
            <p id="out">idle</p><script>
                const ed = document.getElementById("ed");
                const out = document.getElementById("out");
                ed.addEventListener("compositionend", (e) => { out.textContent = "IME:" + ed.value + ":" + e.data; });
            </script>"#
                .to_vec(),
        ));

        let mut pool = SandboxedRendererPool::with_max_windows(2);
        let mut burst_cfg = test_worker_config(Size {
            width: 240.0,
            height: 160.0,
        });
        burst_cfg.window_label = "burst".into();
        let mut ime_cfg = test_worker_config(Size {
            width: 240.0,
            height: 160.0,
        });
        ime_cfg.window_label = "ime".into();

        struct NoopBridge;
        impl HostCommandBridge for NoopBridge {
            fn permits(&self, _w: &str, _o: &str, _c: &str) -> bool {
                true
            }
            fn invoke(&self, _call: CommandCall) -> Result<String, CommandError> {
                Ok("null".into())
            }
        }
        let bridges = RendererBridges {
            commands: Some(Arc::new(NoopBridge)),
            dialogs: None,
        };
        pool.open_window(burst_cfg, burst_broker, bridges)
            .expect("open burst");
        pool.open_window(ime_cfg, ime_broker, RendererBridges::default())
            .expect("open ime");
        assert!(
            pool.window_mut("burst")
                .unwrap()
                .navigate("https://app.ceri.invalid/")
                .expect("nav burst")
                .ok
        );
        assert!(
            pool.window_mut("ime")
                .unwrap()
                .navigate("https://app.ceri.invalid/")
                .expect("nav ime")
                .ok
        );

        // 300 page events in one burst hit max_queued_page_events backpressure without stalling
        let flood_ack = pool
            .window_mut("burst")
            .unwrap()
            .emit_event_json("flood", &serde_json::json!({ "count": 300 }))
            .expect("flood burst");
        assert!(flood_ack.error.is_none());
        let drained = pool.window_mut("burst").unwrap().take_page_events();
        assert_eq!(drained.len(), MAX_QUEUED_PAGE_EVENTS);
        assert!(drained.last().unwrap().payload.contains("299"));

        // ime composition across ipc clamps mid-utf8-char offsets, reports candidate rect, and commits cleanly
        let ime_win = pool.window_mut("ime").unwrap();
        let focus_ack = ime_win
            .input(WireInputEvent::PointerDown {
                x: 40.0,
                y: 15.0,
                button: WirePointerButton::Primary,
            })
            .expect("focus ime input");
        assert!(focus_ack.ime_cursor_area.is_some());
        let preedit_ack = ime_win
            .input(WireInputEvent::CompositionUpdate {
                text: "安😀".into(),
                cursor: Some((5, 1)),
            })
            .expect("ime preedit");
        assert!(preedit_ack.handled);
        let preedit_area = preedit_ack
            .ime_cursor_area
            .expect("ime preedit ack carries candidate rect");
        assert!(preedit_area[2] > 0 && preedit_area[3] > 0);
        let commit_ack = ime_win
            .input(WireInputEvent::CompositionCommit {
                text: "安😀".into(),
            })
            .expect("ime commit");
        assert!(commit_ack.handled);
        assert!(commit_ack.ime_cursor_area.is_some());
        let blur_ack = ime_win.input(WireInputEvent::Blur).expect("ime blur");
        assert_eq!(blur_ack.ime_cursor_area, None);
        let ime_tree = pool
            .accessibility_tree("ime")
            .expect("ime a11y")
            .expect("ime root");
        assert!(ime_tree.contains_text("IME:a安😀:安😀"));

        // interleaved rapid burst of events, renders, and gpu compute stays bounded at epoch 1
        for i in 1..=24u32 {
            let ack = pool
                .window_mut("burst")
                .unwrap()
                .emit_event_json("step", &serde_json::json!({ "n": i }))
                .expect("step event");
            assert!(ack.error.is_none());
            let frame = pool
                .window_mut("burst")
                .unwrap()
                .render_cached()
                .expect("burst render")
                .expect("burst frame");
            assert_eq!((frame.width, frame.height), (240, 160));
            if i % 6 == 0 {
                let gpu = pool
                    .run_gpu_compute_at_epoch(
                        "burst",
                        1,
                        &make_pool_gpu_request(2, i, [1, 2, 3, 4]),
                    )
                    .expect("burst gpu");
                assert_eq!(
                    decode_u32_words(&gpu.output),
                    vec![2 + i, 4 + i, 6 + i, 8 + i]
                );
            }
        }
        assert_eq!(pool.window_epoch("burst"), Some(1));
        assert_eq!(pool.window_epoch("ime"), Some(1));
        assert!(
            pool.window("burst").unwrap().rx_buffer_capacity() <= MIN_STAGING_KEEP_BYTES * 2,
            "burst rx staging capacity remained oversized: {}",
            pool.window("burst").unwrap().rx_buffer_capacity()
        );
        pool.shutdown_all();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_pool_site_isolation_boundaries() {
        let html = r#"<!doctype html><html><body><p id="out">init</p><script>
            const out = document.getElementById("out");
            const log = [];
            window.ceri.listen("send-msg", (ev) => {
                window.ceri.emit("window:broadcast", { event: "sync", payload: ev.payload });
            });
            window.ceri.listen("sync", (ev) => {
                log.push("got:" + ev.payload.tag);
                out.textContent = log.join("|");
            });
        </script></body></html>"#;

        struct OriginBroker {
            html: Vec<u8>,
        }
        impl HostResourceBroker for OriginBroker {
            fn resolve(&self, url: &str) -> ResourceReply {
                if url.starts_with("https://app.ceri.invalid/")
                    || url.starts_with("https://files.ceri.invalid/")
                {
                    ResourceReply::Ok {
                        mime_type: "text/html; charset=utf-8".into(),
                        body: self.html.clone(),
                    }
                } else {
                    ResourceReply::NotFound
                }
            }
        }

        struct NoopBridge;
        impl HostCommandBridge for NoopBridge {
            fn permits(&self, _w: &str, _o: &str, _c: &str) -> bool {
                true
            }
            fn invoke(&self, _call: CommandCall) -> Result<String, CommandError> {
                Ok("null".into())
            }
        }

        let broker: Arc<dyn HostResourceBroker> = Arc::new(OriginBroker {
            html: html.as_bytes().to_vec(),
        });
        let mut pool = SandboxedRendererPool::with_max_windows(4).with_site_isolation(true);
        assert!(pool.site_isolation());
        for label in ["a1", "a2", "b1"] {
            let mut cfg = test_worker_config(Size {
                width: 240.0,
                height: 160.0,
            });
            cfg.window_label = label.into();
            cfg.focused = label == "a1";
            cfg.max_restarts = 0;
            pool.open_window(
                cfg,
                broker.clone(),
                RendererBridges {
                    commands: Some(Arc::new(NoopBridge)),
                    dialogs: None,
                },
            )
            .expect("open site window");
        }
        assert_eq!(pool.telemetry().total_opens, 3);

        assert!(
            pool.navigate_window("a1", "https://app.ceri.invalid/")
                .expect("nav a1")
                .ok
        );
        assert!(
            pool.navigate_window("a2", "https://app.ceri.invalid/")
                .expect("nav a2")
                .ok
        );
        // load b1's listener page, then lock b1 into a separate site-isolation origin partition
        assert!(
            pool.window_mut("b1")
                .unwrap()
                .navigate("https://app.ceri.invalid/")
                .expect("nav b1")
                .ok
        );
        assert!(
            !pool
                .lock_window_origin("b1", "https://tenant-b.ceri.invalid")
                .expect("lock b1 origin")
        );
        assert_eq!(
            pool.windows_for_origin("https://app.ceri.invalid"),
            vec!["a1".to_string(), "a2".to_string()]
        );
        assert_eq!(
            pool.windows_for_origin("https://tenant-b.ceri.invalid"),
            vec!["b1".to_string()]
        );

        // same-origin broadcast from a1 reaches a2 while cross-origin b1 is blocked
        pool.emit_to("a1", "send-msg", "{\"tag\":\"alpha-only\"}")
            .expect("emit broadcast");
        let relayed = pool.relay_broadcasts();
        assert_eq!(relayed.len(), 1);
        assert_eq!(pool.telemetry().cross_origin_broadcasts_blocked, 1);
        let a2_tree = pool.accessibility_tree("a2").expect("a2 a11y").unwrap();
        let b1_tree = pool.accessibility_tree("b1").expect("b1 a11y").unwrap();
        assert!(a2_tree.contains_text("got:alpha-only"), "{a2_tree:?}");
        assert!(!b1_tree.contains_text("got:alpha-only"), "{b1_tree:?}");

        // cross-origin navigation on a1 swaps to a fresh worker process (new pid + epoch bump)
        let pid_before = pool.window("a1").unwrap().pid().expect("a1 pid before");
        let epoch_before = pool.window_epoch("a1").expect("a1 epoch before");
        let _ = pool
            .navigate_window("a1", "https://external.ceri.invalid/start")
            .expect("cross-origin nav");
        let pid_after = pool.window("a1").unwrap().pid().expect("a1 pid after");
        let epoch_after = pool.window_epoch("a1").expect("a1 epoch after");
        assert_ne!(pid_before, pid_after, "cross-origin nav must swap process");
        assert_eq!(epoch_after, epoch_before + 1);
        assert_eq!(pool.telemetry().site_isolation_swaps, 1);
        assert_eq!(
            pool.window_origin("a1").as_deref(),
            Some("https://external.ceri.invalid")
        );

        // returning to app.ceri.invalid swaps again, then same-origin navigation keeps the process
        assert!(
            pool.navigate_window("a1", "https://app.ceri.invalid/")
                .expect("return to app origin")
                .ok
        );
        let pid_app = pool.window("a1").unwrap().pid().expect("a1 pid app");
        let epoch_app = pool.window_epoch("a1").expect("a1 epoch app");
        assert_ne!(pid_after, pid_app);
        assert_eq!(epoch_app, epoch_after + 1);
        assert_eq!(pool.telemetry().site_isolation_swaps, 2);

        assert!(
            pool.navigate_window("a1", "https://app.ceri.invalid/next")
                .expect("same-origin nav")
                .ok
        );
        assert_eq!(pool.window("a1").unwrap().pid(), Some(pid_app));
        assert_eq!(pool.window_epoch("a1"), Some(epoch_app));
        assert_eq!(pool.telemetry().site_isolation_swaps, 2);

        // lock_window_origin across origins also enforces a fresh process swap
        assert!(
            pool.lock_window_origin("b1", "https://tenant-c.ceri.invalid")
                .expect("re-lock b1")
        );
        assert_eq!(pool.telemetry().site_isolation_swaps, 3);
        assert!(pool.lock_window_origin("b1", "not a url").is_err());

        pool.shutdown_all();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_pool_crash_loop_backoff_and_telemetry() {
        let policy = CrashBackoffPolicy {
            base_delay_ms: 10,
            max_delay_ms: 30,
            window_ms: 15_000,
            max_restarts_in_window: 2,
        };
        assert_eq!(policy.delay_ms_for_attempt(0), 0);
        assert_eq!(policy.delay_ms_for_attempt(1), 10);
        assert_eq!(policy.delay_ms_for_attempt(2), 20);
        assert_eq!(policy.delay_ms_for_attempt(3), 30);
        assert_eq!(policy.delay_ms_for_attempt(16), 30);

        let broker: Arc<dyn HostResourceBroker> = Arc::new(MapBroker::new().insert(
            "/",
            "text/html; charset=utf-8",
            b"<!doctype html><html><body><p>backoff-ok</p></body></html>".to_vec(),
        ));
        let mut pool = SandboxedRendererPool::with_max_windows(2).with_backoff_policy(policy);
        assert_eq!(pool.backoff_policy(), policy);
        let mut cfg = test_worker_config(Size {
            width: 240.0,
            height: 160.0,
        });
        cfg.window_label = "loop".into();
        cfg.max_restarts = 5;
        pool.open_window(cfg, broker, RendererBridges::default())
            .expect("open loop window");
        assert!(
            pool.navigate_window("loop", "https://app.ceri.invalid/")
                .expect("nav loop")
                .ok
        );

        let wait_crash = |pool: &mut SandboxedRendererPool| {
            pool.window_mut("loop")
                .unwrap()
                .terminate_child()
                .expect("terminate loop child");
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while std::time::Instant::now() < deadline {
                let crashed = pool.check_all_alive();
                if crashed.iter().any(|(label, _)| label == "loop") {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("timed out waiting for loop worker crash");
        };

        // crash 1 -> exponential backoff 10ms + clean recovery
        let pid0 = pool.window("loop").unwrap().pid().expect("pid0");
        wait_crash(&mut pool);
        let pid1 = pool.window("loop").unwrap().pid().expect("pid1");
        assert_ne!(pid0, pid1);
        assert!(!pool.window("loop").unwrap().is_in_recovery());
        assert_eq!(pool.telemetry().total_crashes, 1);
        assert_eq!(pool.telemetry().total_recoveries, 1);
        assert_eq!(pool.telemetry().backoff_throttles, 1);
        assert_eq!(pool.telemetry().total_backoff_ms, 10);
        assert_eq!(pool.telemetry().crash_loops_tripped, 0);

        // crash 2 -> exponential backoff 20ms + clean recovery
        wait_crash(&mut pool);
        let pid2 = pool.window("loop").unwrap().pid().expect("pid2");
        assert_ne!(pid1, pid2);
        assert!(!pool.window("loop").unwrap().is_in_recovery());
        assert_eq!(pool.telemetry().total_crashes, 2);
        assert_eq!(pool.telemetry().total_recoveries, 2);
        assert_eq!(pool.telemetry().backoff_throttles, 2);
        assert_eq!(pool.telemetry().total_backoff_ms, 30);
        assert_eq!(pool.telemetry().crash_loops_tripped, 0);

        // crash 3 inside window exceeds max_restarts_in_window=2 -> trips circuit breaker into recovery
        wait_crash(&mut pool);
        assert!(pool.window("loop").unwrap().is_in_recovery());
        assert_eq!(pool.telemetry().total_crashes, 3);
        assert_eq!(pool.telemetry().total_recoveries, 2);
        assert_eq!(pool.telemetry().crash_loops_tripped, 1);
        assert_eq!(pool.telemetry().total_backoff_ms, 30);

        pool.reset_window_backoff("loop");
        pool.shutdown_all();
    }

    #[test]
    fn sandboxed_renderer_pool_enforces_site_isolation_and_crash_loop_backoff() {
        assert_pool_site_isolation_boundaries();
        assert_pool_crash_loop_backoff_and_telemetry();
    }

    fn current_process_handle_or_fd_count() -> Option<usize> {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_dir("/proc/self/fd").ok().map(|it| it.count())
        }
        #[cfg(target_os = "macos")]
        {
            std::fs::read_dir("/dev/fd").ok().map(|it| it.count())
        }
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
            let mut count = 0u32;
            // safety: queries current process handle count into stack u32
            unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count).ok()? };
            Some(count as usize)
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            None
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_pool_50_cycle_swap_and_crash_storm_leak_bounds() {
        let policy = CrashBackoffPolicy {
            base_delay_ms: 0,
            max_delay_ms: 0,
            window_ms: 60_000,
            max_restarts_in_window: 100,
        };
        struct StormBroker;
        impl HostResourceBroker for StormBroker {
            fn resolve(&self, url: &str) -> ResourceReply {
                if url.ends_with("/steady") {
                    ResourceReply::Ok {
                        mime_type: "text/html; charset=utf-8".into(),
                        body: b"<!doctype html><html><head><title>steady</title></head><body><p>isolated</p></body></html>".to_vec(),
                    }
                } else if url.starts_with("https://app.ceri.invalid/")
                    || url.starts_with("https://files.ceri.invalid/")
                {
                    ResourceReply::Ok {
                        mime_type: "text/html; charset=utf-8".into(),
                        body: b"<!doctype html><html><head><title>storm</title></head><body><p>cycle</p></body></html>".to_vec(),
                    }
                } else {
                    ResourceReply::NotFound
                }
            }
        }
        let broker: Arc<dyn HostResourceBroker> = Arc::new(StormBroker);
        let mut pool = SandboxedRendererPool::with_max_windows(3)
            .with_site_isolation(true)
            .with_backoff_policy(policy);
        let mut storm_cfg = test_worker_config(Size {
            width: 128.0,
            height: 96.0,
        });
        storm_cfg.window_label = "storm".into();
        storm_cfg.max_restarts = 200;
        let mut steady_cfg = test_worker_config(Size {
            width: 128.0,
            height: 96.0,
        });
        steady_cfg.window_label = "steady".into();
        steady_cfg.focused = false;
        pool.open_window(storm_cfg, broker.clone(), RendererBridges::default())
            .expect("open storm");
        pool.open_window(steady_cfg, broker, RendererBridges::default())
            .expect("open steady");
        assert!(
            pool.navigate_window("steady", "https://app.ceri.invalid/steady")
                .expect("nav steady")
                .ok
        );
        assert!(
            pool.navigate_window("storm", "https://app.ceri.invalid/warmup0")
                .expect("nav warmup 0")
                .ok
        );
        // warmup cross-origin swap before sampling handle/fd baseline
        let warmup_pid = pool.window("storm").unwrap().pid().expect("warmup pid");
        let _ = pool
            .navigate_window("storm", "https://files.ceri.invalid/warmup1")
            .expect("nav warmup 1");
        assert_ne!(
            pool.window("storm").unwrap().pid(),
            Some(warmup_pid),
            "warmup cross-origin nav must swap process"
        );
        assert_eq!(
            pool.window_origin("storm").as_deref(),
            Some("https://files.ceri.invalid")
        );
        let steady_pid = pool.window("steady").unwrap().pid().expect("steady pid");
        let steady_epoch = pool.window_epoch("steady").expect("steady epoch");
        let baseline_handles = current_process_handle_or_fd_count();
        let initial_swaps = pool.telemetry().site_isolation_swaps;
        assert_eq!(initial_swaps, 1);

        let mut prev_epoch = pool.window_epoch("storm").expect("storm epoch");
        let mut injected_crashes = 0u64;
        for cycle in 0..50u32 {
            let is_app_origin = cycle % 2 == 0;
            let origin = if is_app_origin {
                "https://app.ceri.invalid"
            } else {
                "https://files.ceri.invalid"
            };
            let pre_swap_pid = pool.window("storm").unwrap().pid().expect("pre swap pid");
            let url = format!("{origin}/cycle-{cycle}");
            let nav = pool
                .navigate_window("storm", &url)
                .expect("cross-origin cycle nav");
            if is_app_origin {
                assert!(nav.ok, "cycle {cycle} app-origin navigation failed");
            } else {
                assert!(
                    !nav.ok,
                    "cycle {cycle} non-app origin must still enforce origin guard after swap"
                );
            }
            assert_eq!(pool.window_origin("storm").as_deref(), Some(origin));
            assert_ne!(
                pool.window("storm").unwrap().pid(),
                Some(pre_swap_pid),
                "cycle {cycle} cross-origin nav must spawn fresh worker"
            );
            let cur_epoch = pool.window_epoch("storm").expect("cycle epoch");
            assert!(cur_epoch > prev_epoch, "cycle {cycle} must advance epoch");
            prev_epoch = cur_epoch;

            if (cycle + 1) % 5 == 0 {
                let pre_crash_pid = pool.window("storm").unwrap().pid().expect("pre crash pid");
                pool.window_mut("storm")
                    .unwrap()
                    .terminate_child()
                    .expect("inject crash storm");
                let deadline = std::time::Instant::now() + Duration::from_secs(4);
                let mut recovered = false;
                while std::time::Instant::now() < deadline {
                    let crashed = pool.check_all_alive();
                    if crashed.iter().any(|(label, _)| label == "storm") {
                        recovered = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(recovered, "crash storm recovery timed out on cycle {cycle}");
                let post_crash_pid = pool.window("storm").unwrap().pid().expect("post crash pid");
                assert_ne!(pre_crash_pid, post_crash_pid);
                assert!(!pool.window("storm").unwrap().is_in_recovery());
                prev_epoch = pool.window_epoch("storm").expect("post crash epoch");
                injected_crashes += 1;
            }

            assert_eq!(pool.len(), 2);
            assert_eq!(pool.active_worker_count(), 2);
            assert_eq!(pool.window("steady").unwrap().pid(), Some(steady_pid));
            assert_eq!(pool.window_epoch("steady"), Some(steady_epoch));
            let storm = pool.window("storm").unwrap();
            assert!(
                storm.rx_buffer_capacity() <= 512 * 1024,
                "rx buffer grew unbounded on cycle {cycle}: {}",
                storm.rx_buffer_capacity()
            );
            assert!(storm.crashes().len() <= MAX_CRASH_REPORTS);
        }

        let tel = pool.telemetry();
        assert_eq!(tel.site_isolation_swaps, initial_swaps + 50);
        assert_eq!(tel.total_crashes, injected_crashes);
        assert_eq!(tel.total_recoveries, injected_crashes);
        assert_eq!(tel.crash_loops_tripped, 0);

        // live render recovery check on both windows after 50 swaps and 10 crashes
        assert!(
            pool.navigate_window("storm", "https://app.ceri.invalid/final")
                .expect("nav storm final")
                .ok
        );
        let storm_frame = pool
            .window_mut("storm")
            .unwrap()
            .render()
            .expect("render storm")
            .expect("storm frame");
        assert_eq!(storm_frame.title.as_deref(), Some("storm"));
        let steady_frame = pool
            .window_mut("steady")
            .unwrap()
            .render()
            .expect("render steady")
            .expect("steady frame");
        assert_eq!(steady_frame.title.as_deref(), Some("steady"));

        // verify handles/fds stayed bounded while both windows are still alive after 60+ respawns
        if let (Some(before), Some(during)) =
            (baseline_handles, current_process_handle_or_fd_count())
        {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            assert!(
                during <= before + 4,
                "fd leak across 50 swaps + 10 crashes: before={before} during={during}"
            );
            #[cfg(target_os = "windows")]
            assert!(
                during <= before + 16,
                "windows handle leak across 50 swaps + 10 crashes: before={before} during={during}"
            );
        }

        pool.shutdown_all();
        assert_eq!(pool.active_worker_count(), 0);
        assert!(pool.is_empty());
        if let (Some(before), Some(after)) =
            (baseline_handles, current_process_handle_or_fd_count())
        {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            assert!(
                after <= before + 4,
                "fd leak after shutdown: before={before} after={after}"
            );
            #[cfg(target_os = "windows")]
            assert!(
                after <= before + 16,
                "windows handle leak after shutdown: before={before} after={after}"
            );
        }
    }

    #[test]
    fn sandboxed_renderer_pool_50_cycle_swap_and_crash_storm_bounds_handles_and_memory() {
        // run inside a dedicated single-thread subprocess so sibling tests do not perturb
        // process-wide fd and handle counts while enforcing tight leak bounds
        if std::env::var_os("CERI_STORM_ISOLATED").as_deref() == Some(std::ffi::OsStr::new("1")) {
            assert_pool_50_cycle_swap_and_crash_storm_leak_bounds();
            return;
        }
        let exe = std::env::current_exe().expect("test executable");
        let output = crate::sandbox::run_isolated_command_output(
            exe.as_os_str(),
            &[
                std::ffi::OsStr::new("--exact"),
                std::ffi::OsStr::new("renderer::tests::sandboxed_renderer_pool_50_cycle_swap_and_crash_storm_bounds_handles_and_memory"),
                std::ffi::OsStr::new("--test-threads=1"),
                std::ffi::OsStr::new("--nocapture"),
            ],
            &[(
                std::ffi::OsStr::new("CERI_STORM_ISOLATED"),
                std::ffi::OsStr::new("1"),
            )],
        )
        .expect("spawn isolated 50-cycle storm test");
        assert!(
            output.status.success(),
            "isolated 50-cycle storm test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_ipc_control_and_frame_fuzz_corpus() {
        let mut rx = Vec::new();
        let mut base = RenderedFrame {
            sequence: 1,
            revision: 1,
            base_revision: None,
            viewport: Size {
                width: 4.0,
                height: 2.0,
            },
            scale: 1.0,
            width: 4,
            height: 2,
            background: [12, 34, 56],
            fullscreen: false,
            title: Some("seed".into()),
            rgba: vec![0xAAu8; 32],
            dirty_rects: Vec::new(),
            full_frame: true,
        };

        // verify valid control frames decode and reject non-zero reserved header bytes
        let valid_init = HostMessage::Init {
            epoch: 1,
            width: 240.0,
            height: 160.0,
            scale: 1.5,
            see_through: false,
            content_security_policy: None,
            locale: None,
            runtime_name: Some("ceri".into()),
            runtime_state: Some("ok".into()),
            runtime_session: Some("s1".into()),
            window_label: "win0".into(),
            focused: true,
            enable_host_bridge: false,
            enable_script_dialogs: false,
            grants: Vec::new(),
        };
        let init_json = serde_json::to_vec(&valid_init).expect("serialize init");
        assert!(matches!(
            decode_host_message(FRAME_JSON, &init_json),
            Ok(HostMessage::Init { epoch: 1, .. })
        ));
        let ready_json = serde_json::to_vec(&WorkerMessage::Ready {
            pid: 42,
            sandboxed: true,
        })
        .expect("serialize ready");
        assert!(matches!(
            decode_worker_message(FRAME_JSON, &ready_json),
            Ok(WorkerMessage::Ready { pid: 42, .. })
        ));
        assert!(decode_worker_message(FRAME_RGBA, &ready_json).is_err());

        for (w, h, s) in [
            (0.0, 100.0, 1.0),
            (-1.0, 100.0, 1.0),
            (20_000.0, 100.0, 1.0),
            (f32::NAN, 100.0, 1.0),
            (100.0, 0.0, 1.0),
            (100.0, f32::INFINITY, 1.0),
            (100.0, 100.0, 0.0),
            (100.0, 100.0, -2.0),
            (100.0, 100.0, 128.0),
        ] {
            let bad = serde_json::to_vec(&HostMessage::Init {
                epoch: 1,
                width: w,
                height: h,
                scale: s,
                see_through: false,
                content_security_policy: None,
                locale: None,
                runtime_name: None,
                runtime_state: None,
                runtime_session: None,
                window_label: "w".into(),
                focused: true,
                enable_host_bridge: false,
                enable_script_dialogs: false,
                grants: Vec::new(),
            })
            .expect("serialize bad init");
            assert!(decode_host_message(FRAME_JSON, &bad).is_err());
        }

        // truncated streams with lying multi-megabyte headers must not pre-allocate full size
        for claimed in [IPC_PIPE_BUF_SIZE + 1, 16 * 1024 * 1024, MAX_BINARY_FRAME] {
            for body_len in [0usize, 19, 512] {
                let mut pkt = Vec::with_capacity(HEADER_LEN + body_len);
                pkt.push(FRAME_RGBA);
                pkt.extend_from_slice(&[0, 0, 0]);
                pkt.extend_from_slice(&(claimed as u32).to_le_bytes());
                pkt.resize(HEADER_LEN + body_len, 0x5Au8);
                rx.clear();
                rx.shrink_to(1024);
                let err = read_frame_into(&mut Cursor::new(&pkt), &mut rx);
                assert!(err.is_err());
                assert!(rx.is_empty());
                assert!(
                    rx.capacity() <= IPC_PIPE_BUF_SIZE,
                    "lying length {claimed} leaked capacity {}",
                    rx.capacity()
                );
            }
        }

        for tag in 0..=255u8 {
            let mut hdr = [tag, 1, 0, 0, 8, 0, 0, 0];
            assert!(read_frame_into(&mut Cursor::new(&hdr), &mut rx).is_err());
            hdr[1] = 0;
            hdr[2] = 2;
            assert!(read_frame_into(&mut Cursor::new(&hdr), &mut rx).is_err());
        }
        for len in 0..=16usize {
            if len != 8 {
                let payload = vec![0u8; len];
                assert!(decode_host_message(FRAME_RENDER_REQ, &payload).is_err());
            }
        }

        let valid_rgba = encode_rgba_frame(5, &base).expect("encode rgba");
        let valid_cmd = encode_command_invoke(
            9,
            &CommandCall {
                window: "win0".into(),
                origin: APP_ORIGIN.into(),
                command: "ping".into(),
                payload: "{}".into(),
                body: Some(vec![1, 2, 3, 4]),
                headers: vec![("x-k".into(), "v".into())],
            },
        )
        .expect("encode cmd");
        let valid_res = encode_resource_reply(
            11,
            &ResourceReply::Ok {
                mime_type: "text/plain".into(),
                body: b"hello".to_vec(),
            },
        );
        let mut valid_srv_head = Vec::new();
        let meta = br#"{"mime_type":"image/png","frame_index":0,"complete_frames_only":true}"#;
        let blob = [0x89u8, b'P', b'N', b'G'];
        encode_service_header_into(
            ServiceHeader {
                request_id: 3,
                epoch: 1,
                kind: SERVICE_IMAGE_DECODE,
                ok: true,
                is_response: false,
            },
            meta,
            blob.len(),
            &mut valid_srv_head,
        )
        .expect("encode service hdr");
        let mut valid_srv = valid_srv_head;
        valid_srv.extend_from_slice(&blob);

        let mut trailing_cmd = valid_cmd.clone();
        trailing_cmd.push(0x99);
        assert!(decode_command_invoke(&trailing_cmd).is_err());
        let mut trailing_res = valid_res.clone();
        trailing_res.push(0x99);
        assert!(decode_resource_reply(trailing_res).is_err());

        let seeds: &[&[u8]] = &[
            &init_json,
            &ready_json,
            &valid_rgba,
            &valid_cmd,
            &valid_res,
            &valid_srv,
        ];
        let mut rng = 0x517c_c1b7_2722_0a95u64;
        let mut next_u64 = || -> u64 {
            rng ^= rng >> 12;
            rng ^= rng << 25;
            rng ^= rng >> 27;
            rng.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };

        let mut wire = Vec::new();
        let mut mutated = Vec::new();
        for iter in 0..1500usize {
            let base_seed = seeds[iter % seeds.len()];
            mutated.clear();
            mutated.extend_from_slice(base_seed);
            let mode = next_u64() % 5;
            if mode == 0 && !mutated.is_empty() {
                let cut = (next_u64() as usize) % mutated.len();
                mutated.truncate(cut);
            } else if mode == 1 {
                for _ in 0..1 + (next_u64() as usize % 6) {
                    if !mutated.is_empty() {
                        let pos = (next_u64() as usize) % mutated.len();
                        mutated[pos] ^= (next_u64() as u8).max(1);
                    }
                }
            } else if mode == 2 {
                let extra = 1 + (next_u64() as usize % 32);
                for _ in 0..extra {
                    mutated.push(next_u64() as u8);
                }
            } else if mode == 3 {
                mutated.clear();
                let len = (next_u64() as usize) % 64;
                for _ in 0..len {
                    mutated.push(next_u64() as u8);
                }
            } else if mutated.len() >= 8 {
                let pos = (next_u64() as usize) % (mutated.len() - 4);
                mutated[pos..pos + 4].copy_from_slice(&(u32::MAX - 3).to_le_bytes());
            }

            wire.clear();
            wire.push(
                [
                    FRAME_JSON,
                    FRAME_RGBA,
                    FRAME_RGBA_DELTA,
                    FRAME_COMMAND,
                    FRAME_RESOURCE,
                    FRAME_RENDER_REQ,
                    FRAME_SERVICE_REQ,
                    FRAME_SERVICE_RESP,
                    250,
                ][iter % 9],
            );
            wire.extend_from_slice(&[if iter % 17 == 0 { 1 } else { 0 }, 0, 0]);
            let wire_len = if iter % 11 == 0 {
                (MAX_BINARY_FRAME as u32).saturating_add((next_u64() as u32) & 0xff)
            } else {
                mutated.len() as u32
            };
            wire.extend_from_slice(&wire_len.to_le_bytes());
            wire.extend_from_slice(&mutated);

            let _ = read_frame_into(&mut Cursor::new(&wire), &mut rx);
            let tag = wire[0];
            let _ = decode_host_message(tag, &mutated);
            let _ = decode_worker_message(tag, &mutated);
            let _ = decode_service_frame(&mutated, iter % 2 == 0);
            let _ = decode_command_invoke(&mutated);
            let _ = decode_resource_reply(mutated.clone());
            let _ = apply_rgba_delta_from_wire(&mut base, 1, &mutated);
            let mut slot = None;
            let _ = decode_rgba_frame_into(&mutated, Some(1), &mut slot);
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_multi_window_backpressure_and_recovery_isolated() {
        let baseline_handles = current_process_handle_or_fd_count();
        let make_broker = |idx: u32| -> Arc<dyn HostResourceBroker> {
            let html = format!(
                r#"<title>WIN-{idx}</title>
                <h1 id="hdr">READY-{idx}</h1>
                <script>
                    window.ceri.listen("flood", (ev) => {{
                        for (let i = 0; i < 320; i++) {{
                            window.ceri.emit("flood-item", {{ win: {idx}, seq: i }});
                        }}
                        document.getElementById("hdr").textContent = "FLOODED-{idx}-" + ev.payload.round;
                    }});
                </script>"#
            );
            Arc::new(MapBroker::new().insert(
                "/index.html",
                "text/html; charset=utf-8",
                html.into_bytes(),
            ))
        };

        struct MultiWindowBridge;
        impl HostCommandBridge for MultiWindowBridge {
            fn permits(&self, _w: &str, _o: &str, _c: &str) -> bool {
                true
            }
            fn invoke(&self, _call: CommandCall) -> Result<String, CommandError> {
                Ok("null".into())
            }
        }
        let bridge: Arc<dyn HostCommandBridge> = Arc::new(MultiWindowBridge);

        let mut pool = SandboxedRendererPool::with_max_windows(3);
        let labels = ["win0", "win1", "win2"];
        for (idx, label) in labels.iter().enumerate() {
            let mut cfg = test_worker_config(Size {
                width: 240.0,
                height: 160.0,
            });
            cfg.window_label = (*label).to_string();
            cfg.max_restarts = 1;
            cfg.focused = idx == 0;
            let bridges = RendererBridges {
                commands: Some(bridge.clone()),
                dialogs: None,
            };
            pool.open_window(cfg, make_broker(idx as u32), bridges)
                .expect("open multi window");
            assert!(
                pool.window_mut(label)
                    .unwrap()
                    .navigate("https://app.ceri.invalid/")
                    .expect("navigate")
                    .ok
            );
            assert_eq!(pool.window_epoch(label), Some(1));
        }

        // saturate every window page-event queue beyond MAX_QUEUED_PAGE_EVENTS before draining
        for (idx, label) in labels.iter().enumerate() {
            let outcome = pool
                .emit_to(label, "flood", &format!(r#"{{"round":1,"win":{idx}}}"#))
                .expect("emit flood");
            assert!(
                outcome.error.is_none(),
                "unexpected flood error on {label}: {:?}",
                outcome.error
            );
        }

        let png = png_from_rgba(
            2,
            2,
            &[
                255, 40, 80, 255, 10, 200, 30, 255, 40, 80, 255, 255, 0, 0, 0, 255,
            ],
        );
        let img_req = ImageDecodeIpcRequest {
            mime_type: "image/png".into(),
            data: png,
            frame_index: 0,
            complete_frames_only: true,
        };

        for (idx, label) in labels.iter().enumerate() {
            let mult = (idx as u32) + 2;
            let bias = (idx as u32) + 1;
            let gpu_res = pool
                .run_gpu_compute_at_epoch(
                    label,
                    1,
                    &make_pool_gpu_request(mult, bias, [1, 2, 3, 4]),
                )
                .expect("gpu compute under queued backpressure");
            assert_eq!(gpu_res.epoch, 1);
            assert_eq!(
                decode_u32_words(&gpu_res.output),
                vec![
                    mult + bias,
                    2 * mult + bias,
                    3 * mult + bias,
                    4 * mult + bias
                ]
            );

            let decoded = pool
                .decode_image_at_epoch(label, 1, &img_req)
                .expect("image decode under queued backpressure");
            assert_eq!(decoded.epoch, 1);
            assert_eq!((decoded.width, decoded.height), (2, 2));
            assert_eq!(&decoded.rgba[0..4], &[255, 40, 80, 255]);

            let frame = pool
                .window_mut(label)
                .unwrap()
                .render()
                .expect("render under queued backpressure")
                .expect("frame present");
            assert_eq!((frame.width, frame.height), (240, 160));
        }

        // bounded queue drops oldest 64 events per window, keeping latest 256 per window
        let drained = pool.drain_page_events();
        assert_eq!(drained.len(), labels.len() * MAX_QUEUED_PAGE_EVENTS);
        let mut counts = [0usize; 3];
        let mut min_seqs = [u64::MAX; 3];
        let mut max_seqs = [0u64; 3];
        for ev in &drained {
            assert_eq!(ev.name, "flood-item");
            let v: serde_json::Value = serde_json::from_str(&ev.payload).expect("json payload");
            let w = v["win"].as_u64().expect("win") as usize;
            let seq = v["seq"].as_u64().expect("seq");
            counts[w] += 1;
            min_seqs[w] = min_seqs[w].min(seq);
            max_seqs[w] = max_seqs[w].max(seq);
        }
        assert_eq!(counts, [MAX_QUEUED_PAGE_EVENTS; 3]);
        assert_eq!(min_seqs, [64, 64, 64]);
        assert_eq!(max_seqs, [319, 319, 319]);

        // terminate win0 mid-flight and verify win0 recovers on epoch 2 while siblings stay at epoch 1
        pool.window_mut("win0")
            .unwrap()
            .terminate_child()
            .expect("kill win0");
        let fenced = pool
            .run_gpu_compute_at_epoch("win0", 1, &make_pool_gpu_request(2, 1, [1, 2, 3, 4]))
            .expect_err("fenced win0 gpu call must fail across crash");
        assert!(fenced.contains("fenced"), "unexpected error: {fenced}");
        assert_eq!(pool.window_epoch("win0"), Some(2));
        assert_eq!(pool.window_epoch("win1"), Some(1));
        assert_eq!(pool.window_epoch("win2"), Some(1));

        let recovered_gpu = pool
            .run_gpu_compute("win0", &make_pool_gpu_request(2, 1, [1, 2, 3, 4]))
            .expect("win0 recovers on epoch 2");
        assert_eq!(recovered_gpu.epoch, 2);
        assert_eq!(decode_u32_words(&recovered_gpu.output), vec![3, 5, 7, 9]);

        let win1_gpu = pool
            .run_gpu_compute_at_epoch("win1", 1, &make_pool_gpu_request(3, 2, [1, 2, 3, 4]))
            .expect("win1 stays alive at epoch 1");
        assert_eq!(decode_u32_words(&win1_gpu.output), vec![5, 8, 11, 14]);
        let win2_img = pool
            .decode_image_at_epoch("win2", 1, &img_req)
            .expect("win2 stays alive at epoch 1");
        assert_eq!((win2_img.width, win2_img.height), (2, 2));

        pool.window_mut("win0").unwrap().shutdown();
        assert_eq!(pool.window("win0").unwrap().rx_buffer_capacity(), 0);

        pool.shutdown_all();
        assert!(pool.is_empty());
        assert_eq!(pool.active_worker_count(), 0);

        if let (Some(before), Some(after)) =
            (baseline_handles, current_process_handle_or_fd_count())
        {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            assert!(
                after <= before + 4,
                "fd leak after multi-window backpressure recovery: before={before} after={after}"
            );
            #[cfg(target_os = "windows")]
            assert!(
                after <= before + 16,
                "windows handle leak after multi-window backpressure recovery: before={before} after={after}"
            );
        }
    }

    #[cfg(all(feature = "webgpu", feature = "webcodecs"))]
    #[test]
    fn sandboxed_renderer_pool_ipc_fuzzing_and_multi_window_backpressure_recovery() {
        if std::env::var_os("CERI_MULTI_BP_ISOLATED").as_deref() == Some(std::ffi::OsStr::new("1"))
        {
            assert_multi_window_backpressure_and_recovery_isolated();
            return;
        }
        assert_ipc_control_and_frame_fuzz_corpus();
        let exe = std::env::current_exe().expect("test executable");
        let output = crate::sandbox::run_isolated_command_output(
            exe.as_os_str(),
            &[
                std::ffi::OsStr::new("--exact"),
                std::ffi::OsStr::new("renderer::tests::sandboxed_renderer_pool_ipc_fuzzing_and_multi_window_backpressure_recovery"),
                std::ffi::OsStr::new("--test-threads=1"),
                std::ffi::OsStr::new("--nocapture"),
            ],
            &[(
                std::ffi::OsStr::new("CERI_MULTI_BP_ISOLATED"),
                std::ffi::OsStr::new("1"),
            )],
        )
        .expect("spawn isolated multi-window backpressure test");
        assert!(
            output.status.success(),
            "isolated multi-window backpressure test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
