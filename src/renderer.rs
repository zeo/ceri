// out-of-process sandboxed renderer worker with framed binary/json ipc, crash detection,
// bounded restart, and engine-owned recovery page fallback

use crate::assets::{AssetOrigin, AssetRoute, RequestTarget};
use crate::sandbox::{SandboxedChild, SandboxedCommand};
use ceri_engine::{
    APP_ORIGIN, AccessibilityAction, AccessibilityNode, AppUrl, Browser, Capabilities, CommandCall,
    CommandError, CommandReply, CommandResult, CommandRouter, ENGINE_STACK, EngineHost, Grant,
    HostBridge, HostRuntimeInfo, InputEvent, KeyModifiers, NavigationError, PointerButton,
    Resource, ResourceBundle, ResourceProvider, ScriptDialogs, Size, mime_type_for, png_from_rgba,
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
const HEADER_LEN: usize = 8;
const IPC_PIPE_BUF_SIZE: usize = 256 * 1024;

const MAX_JSON_FRAME: usize = 4 * 1024 * 1024;
const MAX_BINARY_FRAME: usize = 64 * 1024 * 1024;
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

fn frame_size_limit(tag: u8) -> Result<usize, IpcError> {
    match tag {
        FRAME_JSON => Ok(MAX_JSON_FRAME),
        FRAME_RENDER_REQ => Ok(8),
        FRAME_RGBA | FRAME_RESOURCE | FRAME_RGBA_DELTA | FRAME_COMMAND => Ok(MAX_BINARY_FRAME),
        other => Err(IpcError::Protocol(format!("unknown ipc frame tag {other}"))),
    }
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
    buf.resize(len, 0);
    reader.read_exact(buf).map_err(IpcError::from_io)?;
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
            WireInputEvent::Blur => Self::Blur,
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
    match tag {
        FRAME_RENDER_REQ => {
            let bytes: [u8; 8] = rx_buf
                .as_slice()
                .try_into()
                .map_err(|_| format!("invalid render request frame length {}", rx_buf.len()))?;
            Ok(Some(HostMessage::Render {
                request_id: u64::from_le_bytes(bytes),
            }))
        }
        FRAME_JSON => {
            let message = serde_json::from_slice(rx_buf)
                .map_err(|error| format!("invalid host message: {error}"))?;
            Ok(Some(message))
        }
        other => Err(format!("unexpected host frame tag {other}")),
    }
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
    let mut last_sent: Option<(u64, u32, u32)> = None;
    let mut encode_buf: Vec<u8> = Vec::new();
    let mut rx_buf: Vec<u8> = Vec::new();

    while let Some(message) = recv_host_message(&channel, &mut rx_buf)? {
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
                window_label,
                enable_host_bridge,
                enable_script_dialogs,
                grants,
            } => {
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
    pub window_label: String,
    pub focused: bool,
    pub grants: Vec<WireGrant>,
    pub max_restarts: u8,
    pub allow_jit: bool,
    pub block_non_microsoft_binaries: bool,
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
    pub recovered_from_crash: bool,
    pub in_recovery_page: bool,
}

pub struct SandboxedRenderer {
    config: RendererConfig,
    broker: Arc<dyn HostResourceBroker>,
    command_bridge: Option<Arc<dyn HostCommandBridge>>,
    dialog_bridge: Option<Arc<dyn HostDialogBridge>>,
    child: Option<SandboxedChild>,
    reader: Option<BufReader<File>>,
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
        if matches!(event, WireInputEvent::Blur) {
            self.focused = false;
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
        if !focused && was_focused {
            return self.input(WireInputEvent::Blur);
        }
        Ok(InputOutcome {
            handled: false,
            tasks_run: 0,
            frame_requested: false,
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
                    address_space_bytes: None,
                    max_processes: None,
                });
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
        let mut reader = BufReader::with_capacity(IPC_PIPE_BUF_SIZE, read_pipe);
        let mut writer = BufWriter::with_capacity(IPC_PIPE_BUF_SIZE, write_pipe);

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
                window_label: self.config.window_label.clone(),
                enable_host_bridge: self.command_bridge.is_some(),
                enable_script_dialogs: self.dialog_bridge.is_some(),
                grants: self.config.grants.clone(),
            },
        )
        .map_err(|error| error.to_string())?;

        self.child = guard.0.take();
        self.reader = Some(reader);
        self.writer = Some(writer);
        self.worker_sandboxed = sandboxed;
        self.last_frame = None;
        Ok(())
    }

    fn send_and_recv_json(&mut self, msg: &HostMessage) -> Result<WorkerMessage, IpcError> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| IpcError::Disconnected("no active renderer pipe".into()))?;
        write_json(writer, msg)?;
        let mut callbacks = 0usize;
        loop {
            let tag = self.read_next_frame_into_buf()?;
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
                    let reply: WorkerMessage = serde_json::from_slice(&self.rx_buf)
                        .map_err(|error| IpcError::Protocol(error.to_string()))?;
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
        let mut callbacks = 0usize;
        loop {
            let tag = self.read_next_frame_into_buf()?;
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
                    let reply: WorkerMessage = serde_json::from_slice(&self.rx_buf)
                        .map_err(|error| IpcError::Protocol(error.to_string()))?;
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

    fn read_next_frame_into_buf(&mut self) -> Result<u8, IpcError> {
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| IpcError::Disconnected("no active renderer pipe".into()))?;
        read_frame_into(reader, &mut self.rx_buf)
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
        self.writer = None;
        self.reader = None;
        self.last_frame = None;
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
        self.last_frame = None;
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
            })
            .ok()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_else(|| {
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

// coordinates multiple isolated sandboxed renderer windows with per-window crash recovery,
// focus tracking, and cross-window event fan-out
pub struct SandboxedRendererPool {
    windows: BTreeMap<String, SandboxedRenderer>,
    focused: Option<String>,
    max_windows: usize,
}

impl SandboxedRendererPool {
    pub fn new() -> Self {
        Self::with_max_windows(DEFAULT_MAX_WINDOWS)
    }

    pub fn with_max_windows(max_windows: usize) -> Self {
        Self {
            windows: BTreeMap::new(),
            focused: None,
            max_windows: max_windows.max(1),
        }
    }

    pub fn len(&self) -> usize {
        self.windows.len()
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
        if take_focus || self.focused.is_none() {
            self.focused = Some(label);
        }
        Ok(())
    }

    pub fn close_window(&mut self, label: &str) -> bool {
        let Some(mut renderer) = self.windows.remove(label) else {
            return false;
        };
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
        let mut results = BTreeMap::new();
        for (label, window) in &mut self.windows {
            if label != source {
                results.insert(label.clone(), window.emit_event(name, payload));
            }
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

    pub fn check_all_alive(&mut self) -> Vec<(String, CrashReport)> {
        let mut crashed = Vec::new();
        for (label, window) in &mut self.windows {
            if let Some(report) = window.check_alive() {
                crashed.push((label.clone(), report));
            }
        }
        crashed
    }

    pub fn shutdown_all(&mut self) {
        let windows = std::mem::take(&mut self.windows);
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
            window_label: "main".into(),
            focused: true,
            grants: Vec::new(),
            max_restarts: 1,
            allow_jit: true,
            block_non_microsoft_binaries: false,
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
}
