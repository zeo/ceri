// webcodecs-aligned host image decoder seam over ceri-engine's png, jpeg, bmp, webp, avif, and gif codecs

use crate::gif::GifFrame;
use crate::image::check_dimensions;
use crate::video::MediaBytes;
use crate::webp::WebpFrame;

#[derive(Clone, Debug)]
pub struct ImageDecoderConfig {
    pub mime_type: String,
    pub data: MediaBytes,
    pub prefer_animation: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageTrackInfo {
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub frame_count: u32,
    pub animated: bool,
    pub repetition_count: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageDecodeOptions {
    pub frame_index: u32,
    pub complete_frames_only: bool,
}

impl Default for ImageDecodeOptions {
    fn default() -> Self {
        Self {
            frame_index: 0,
            complete_frames_only: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedImageFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub timestamp_us: i64,
    pub duration_us: u64,
    pub frame_index: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DisposeOp {
    Keep,
    Clear,
    Restore,
}

struct FrameTiming {
    timestamp_us: i64,
    duration_us: u64,
    dispose: DisposeOp,
    blend: bool,
}

struct ApngFrame {
    left: u32,
    top: u32,
    width: u32,
    height: u32,
    png_bytes: Vec<u8>,
    decoded: Option<Vec<u8>>,
}

impl ApngFrame {
    fn rgba(&self) -> Result<Vec<u8>, String> {
        if let Some(cached) = &self.decoded {
            return Ok(cached.clone());
        }
        let img = crate::png::decode_png(&self.png_bytes).map_err(|e| e.to_string())?;
        if img.width != self.width || img.height != self.height {
            return Err(format!(
                "apng subframe decoded dimensions {}x{} do not match fcTL {}x{}",
                img.width, img.height, self.width, self.height
            ));
        }
        Ok(image_to_rgba(&img))
    }
}

enum DecoderBackend {
    Static {
        rgba: Vec<u8>,
    },
    Gif {
        frames: Vec<GifFrame>,
        timings: Vec<FrameTiming>,
        canvas: Vec<u8>,
        saved: Option<Vec<u8>>,
        area: [u32; 4],
        cursor: Option<usize>,
    },
    Apng {
        frames: Vec<ApngFrame>,
        timings: Vec<FrameTiming>,
        canvas: Vec<u8>,
        saved: Option<Vec<u8>>,
        area: [u32; 4],
        cursor: Option<usize>,
    },
    Webp {
        frames: Vec<WebpFrame>,
        timings: Vec<FrameTiming>,
        canvas: Vec<u8>,
        area: [u32; 4],
        cursor: Option<usize>,
    },
}

pub struct HostImageDecoder {
    track: ImageTrackInfo,
    backend: Option<DecoderBackend>,
}

impl HostImageDecoder {
    pub fn is_type_supported(mime_type: &str) -> bool {
        normalize_mime(mime_type).is_some()
    }

    pub fn new(config: ImageDecoderConfig) -> Result<Self, String> {
        let canonical = normalize_mime(&config.mime_type)
            .ok_or_else(|| format!("unsupported image mime type '{}'", config.mime_type))?;
        let bytes = config.data.as_ref();
        if bytes.is_empty() {
            return Err("image decoder input is empty".to_string());
        }
        let allow_animation = config.prefer_animation.unwrap_or(true);
        match canonical {
            "image/png" => {
                if !crate::png::is_png(bytes) {
                    return Err("input bytes do not match image/png signature".to_string());
                }
                if let Some(apng) = parse_apng(bytes)? {
                    if !allow_animation {
                        let img = crate::png::decode_png(bytes).map_err(|e| e.to_string())?;
                        return Ok(Self::from_static(
                            canonical,
                            img.width,
                            img.height,
                            image_to_rgba(&img),
                        ));
                    }
                    let frame_count = u32::try_from(apng.frames.len())
                        .map_err(|_| "apng frame count overflows u32".to_string())?;
                    let animated = frame_count > 1;
                    let plays = (apng.num_plays > 0).then_some(apng.num_plays);
                    let canvas_len = (apng.width as usize)
                        .checked_mul(apng.height as usize)
                        .and_then(|px| px.checked_mul(4))
                        .ok_or_else(|| "apng canvas byte size overflow".to_string())?;
                    return Ok(Self {
                        track: ImageTrackInfo {
                            mime_type: canonical.to_string(),
                            width: apng.width,
                            height: apng.height,
                            frame_count,
                            animated,
                            repetition_count: animated.then_some(plays).flatten(),
                        },
                        backend: Some(DecoderBackend::Apng {
                            frames: apng.frames,
                            timings: apng.timings,
                            canvas: vec![0u8; canvas_len],
                            saved: None,
                            area: [0; 4],
                            cursor: None,
                        }),
                    });
                }
                let img = crate::png::decode_png(bytes).map_err(|e| e.to_string())?;
                Ok(Self::from_static(
                    canonical,
                    img.width,
                    img.height,
                    image_to_rgba(&img),
                ))
            }
            "image/jpeg" => {
                if !crate::jpeg::is_jpeg(bytes) {
                    return Err("input bytes do not match image/jpeg signature".to_string());
                }
                let img = crate::jpeg::decode_jpeg(bytes).map_err(|e| e.to_string())?;
                Ok(Self::from_static(
                    canonical,
                    img.width,
                    img.height,
                    image_to_rgba(&img),
                ))
            }
            "image/bmp" => {
                if !is_bmp(bytes) {
                    return Err("input bytes do not match image/bmp signature".to_string());
                }
                let (width, height, rgba) = decode_bmp(bytes)?;
                Ok(Self::from_static(canonical, width, height, rgba))
            }
            "image/gif" => {
                if !crate::gif::is_gif(bytes) {
                    return Err("input bytes do not match image/gif signature".to_string());
                }
                let (width, height, mut frames, plays) =
                    crate::gif::gif_frames(bytes).map_err(|e| e.to_string())?;
                check_dimensions(width, height).map_err(|e| e.to_string())?;
                for f in &frames {
                    check_dimensions(f.width, f.height).map_err(|e| e.to_string())?;
                    if f.left.checked_add(f.width).is_none_or(|r| r > width)
                        || f.top.checked_add(f.height).is_none_or(|b| b > height)
                    {
                        return Err("gif subframe exceeds canvas bounds".to_string());
                    }
                }
                if !allow_animation && frames.len() > 1 {
                    frames.truncate(1);
                }
                let frame_count = u32::try_from(frames.len())
                    .map_err(|_| "gif frame count overflows u32".to_string())?;
                let animated = frame_count > 1;
                let mut ts = 0i64;
                let timings = frames
                    .iter()
                    .map(|f| {
                        let dur = u64::from(f.delay).saturating_mul(1_000);
                        let timing = FrameTiming {
                            timestamp_us: ts,
                            duration_us: dur,
                            dispose: match f.disposal {
                                2 => DisposeOp::Clear,
                                3 => DisposeOp::Restore,
                                _ => DisposeOp::Keep,
                            },
                            blend: true,
                        };
                        ts = ts.saturating_add(dur.min(i64::MAX as u64) as i64);
                        timing
                    })
                    .collect();
                let canvas_len = (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|px| px.checked_mul(4))
                    .ok_or_else(|| "gif canvas byte size overflow".to_string())?;
                Ok(Self {
                    track: ImageTrackInfo {
                        mime_type: canonical.to_string(),
                        width,
                        height,
                        frame_count,
                        animated,
                        repetition_count: animated.then_some(plays).flatten(),
                    },
                    backend: Some(DecoderBackend::Gif {
                        frames,
                        timings,
                        canvas: vec![0u8; canvas_len],
                        saved: None,
                        area: [0; 4],
                        cursor: None,
                    }),
                })
            }
            "image/webp" => {
                if !crate::webp::is_webp(bytes) {
                    return Err("input bytes do not match image/webp signature".to_string());
                }
                if let Some((width, height, mut frames, plays)) = crate::webp::webp_frames(bytes)
                    && !frames.is_empty()
                {
                    check_dimensions(width, height).map_err(|e| e.to_string())?;
                    if !allow_animation && frames.len() > 1 {
                        frames.truncate(1);
                    }
                    let frame_count = u32::try_from(frames.len())
                        .map_err(|_| "webp frame count overflows u32".to_string())?;
                    let animated = frame_count > 1;
                    let mut ts = 0i64;
                    let timings = frames
                        .iter()
                        .map(|f| {
                            let dur = u64::from(f.duration).saturating_mul(1_000);
                            let timing = FrameTiming {
                                timestamp_us: ts,
                                duration_us: dur,
                                dispose: if f.dispose {
                                    DisposeOp::Clear
                                } else {
                                    DisposeOp::Keep
                                },
                                blend: f.blend,
                            };
                            ts = ts.saturating_add(dur.min(i64::MAX as u64) as i64);
                            timing
                        })
                        .collect();
                    let canvas_len = (width as usize)
                        .checked_mul(height as usize)
                        .and_then(|px| px.checked_mul(4))
                        .ok_or_else(|| "webp canvas byte size overflow".to_string())?;
                    return Ok(Self {
                        track: ImageTrackInfo {
                            mime_type: canonical.to_string(),
                            width,
                            height,
                            frame_count,
                            animated,
                            repetition_count: animated.then_some(plays).flatten(),
                        },
                        backend: Some(DecoderBackend::Webp {
                            frames,
                            timings,
                            canvas: vec![0u8; canvas_len],
                            area: [0; 4],
                            cursor: None,
                        }),
                    });
                }
                let img = crate::webp::decode_webp(bytes).map_err(|e| e.to_string())?;
                Ok(Self::from_static(
                    canonical,
                    img.width,
                    img.height,
                    image_to_rgba(&img),
                ))
            }
            "image/avif" => {
                if !crate::avif::is_avif(bytes) {
                    return Err("input bytes do not match image/avif signature".to_string());
                }
                let img = crate::avif::decode_avif(bytes).map_err(|e| e.to_string())?;
                Ok(Self::from_static(
                    canonical,
                    img.width,
                    img.height,
                    image_to_rgba(&img),
                ))
            }
            _ => Err(format!("unsupported image mime type '{canonical}'")),
        }
    }

    fn from_static(mime_type: &str, width: u32, height: u32, rgba: Vec<u8>) -> Self {
        Self {
            track: ImageTrackInfo {
                mime_type: mime_type.to_string(),
                width,
                height,
                frame_count: 1,
                animated: false,
                repetition_count: Some(0),
            },
            backend: Some(DecoderBackend::Static { rgba }),
        }
    }

    pub fn track(&self) -> &ImageTrackInfo {
        &self.track
    }

    pub fn is_closed(&self) -> bool {
        self.backend.is_none()
    }

    pub fn reset(&mut self) {
        if let Some(backend) = &mut self.backend {
            match backend {
                DecoderBackend::Static { .. } => {}
                DecoderBackend::Gif {
                    canvas,
                    saved,
                    area,
                    cursor,
                    ..
                }
                | DecoderBackend::Apng {
                    canvas,
                    saved,
                    area,
                    cursor,
                    ..
                } => {
                    canvas.fill(0);
                    *saved = None;
                    *area = [0; 4];
                    *cursor = None;
                }
                DecoderBackend::Webp {
                    canvas,
                    area,
                    cursor,
                    ..
                } => {
                    canvas.fill(0);
                    *area = [0; 4];
                    *cursor = None;
                }
            }
        }
    }

    pub fn close(&mut self) {
        self.backend = None;
    }

    pub fn decode(&mut self, options: ImageDecodeOptions) -> Result<DecodedImageFrame, String> {
        let _ = options.complete_frames_only;
        let idx = options.frame_index as usize;
        if options.frame_index >= self.track.frame_count {
            return Err(format!(
                "image frame index {} out of range (frame_count={})",
                options.frame_index, self.track.frame_count
            ));
        }
        let width = self.track.width;
        let height = self.track.height;
        let backend = self
            .backend
            .as_mut()
            .ok_or_else(|| "image decoder is closed".to_string())?;
        match backend {
            DecoderBackend::Static { rgba } => Ok(DecodedImageFrame {
                width,
                height,
                rgba: rgba.clone(),
                timestamp_us: 0,
                duration_us: 0,
                frame_index: 0,
            }),
            DecoderBackend::Gif {
                frames,
                timings,
                canvas,
                saved,
                area,
                cursor,
            } => step_animated_frames(
                options.frame_index,
                idx,
                width,
                height,
                timings,
                canvas,
                saved,
                area,
                cursor,
                |step_idx| {
                    let f = &frames[step_idx];
                    Ok((f.left, f.top, f.width, f.height, f.rgba()))
                },
            ),
            DecoderBackend::Apng {
                frames,
                timings,
                canvas,
                saved,
                area,
                cursor,
            } => step_animated_frames(
                options.frame_index,
                idx,
                width,
                height,
                timings,
                canvas,
                saved,
                area,
                cursor,
                |step_idx| {
                    let f = &frames[step_idx];
                    Ok((f.left, f.top, f.width, f.height, f.rgba()?))
                },
            ),
            DecoderBackend::Webp {
                frames,
                timings,
                canvas,
                area,
                cursor,
            } => {
                let mut no_save = None;
                step_animated_frames(
                    options.frame_index,
                    idx,
                    width,
                    height,
                    timings,
                    canvas,
                    &mut no_save,
                    area,
                    cursor,
                    |step_idx| {
                        let f = &frames[step_idx];
                        let (fw, fh, patch) = f
                            .rgba()
                            .ok_or_else(|| format!("webp frame {step_idx} failed to decode"))?;
                        Ok((f.left, f.top, fw, fh, patch))
                    },
                )
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn step_animated_frames(
    frame_index: u32,
    idx: usize,
    width: u32,
    height: u32,
    timings: &[FrameTiming],
    canvas: &mut Vec<u8>,
    saved: &mut Option<Vec<u8>>,
    area: &mut [u32; 4],
    cursor: &mut Option<usize>,
    mut patch_at: impl FnMut(usize) -> Result<(u32, u32, u32, u32, Vec<u8>), String>,
) -> Result<DecodedImageFrame, String> {
    if cursor.is_some_and(|c| idx < c) {
        canvas.fill(0);
        *saved = None;
        *area = [0; 4];
        *cursor = None;
    }
    let start = cursor.map_or(0, |c| c + 1);
    for step_idx in start..=idx {
        if let Some(prev) = *cursor {
            apply_dispose(canvas, saved, width, height, *area, timings[prev].dispose);
        }
        let step = &timings[step_idx];
        *saved = (step.dispose == DisposeOp::Restore).then(|| canvas.clone());
        let (left, top, fw, fh, patch) = patch_at(step_idx)?;
        *area = [left, top, fw, fh];
        blit_patch(canvas, width, height, left, top, fw, fh, &patch, step.blend);
        *cursor = Some(step_idx);
    }
    let timing = &timings[idx];
    Ok(DecodedImageFrame {
        width,
        height,
        rgba: canvas.clone(),
        timestamp_us: timing.timestamp_us,
        duration_us: timing.duration_us,
        frame_index,
    })
}

struct ParsedApng {
    width: u32,
    height: u32,
    num_plays: u32,
    frames: Vec<ApngFrame>,
    timings: Vec<FrameTiming>,
}

struct PendingApngFrame {
    left: u32,
    top: u32,
    width: u32,
    height: u32,
    duration_us: u64,
    dispose: DisposeOp,
    blend: bool,
    from_idat: bool,
    compressed: Vec<u8>,
}

fn push_png_chunk(out: &mut Vec<u8>, ctype: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(ctype);
    out.extend_from_slice(data);
    let crc = crate::png::crc32(&out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_apng(bytes: &[u8]) -> Result<Option<ParsedApng>, String> {
    const MAX_APNG_FRAMES: u32 = 4096;
    const MAX_EAGER_APNG_PIXELS: usize = 8_000_000;
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

    if bytes.len() < PNG_SIG.len() || &bytes[..PNG_SIG.len()] != PNG_SIG {
        return Err("input bytes do not match image/png signature".to_string());
    }

    let mut pos = PNG_SIG.len();
    let mut ihdr: Option<[u8; 13]> = None;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut ancillary: Vec<([u8; 4], Vec<u8>)> = Vec::new();
    let mut actl: Option<(u32, u32)> = None;
    let mut frames: Vec<PendingApngFrame> = Vec::new();
    let mut expected_seq = 0u32;
    let mut saw_idat = false;
    let mut saw_fdat = false;
    let mut saw_iend = false;
    let mut total_compressed = 0usize;

    while pos < bytes.len() {
        let len_bytes = bytes
            .get(pos..pos + 4)
            .ok_or_else(|| "truncated png chunk length".to_string())?;
        let chunk_len = u32::from_be_bytes(len_bytes.try_into().unwrap()) as usize;
        let type_start = pos + 4;
        let data_start = pos + 8;
        let data_end = data_start
            .checked_add(chunk_len)
            .ok_or_else(|| "png chunk length overflow".to_string())?;
        let crc_end = data_end
            .checked_add(4)
            .ok_or_else(|| "png chunk crc overflow".to_string())?;
        let data = bytes
            .get(data_start..data_end)
            .ok_or_else(|| "truncated png chunk payload".to_string())?;
        let crc_slice = bytes
            .get(data_end..crc_end)
            .ok_or_else(|| "truncated png chunk crc".to_string())?;
        let ctype: [u8; 4] = bytes[type_start..data_start].try_into().unwrap();
        let stored_crc = u32::from_be_bytes(crc_slice.try_into().unwrap());
        if crate::png::crc32(&bytes[type_start..data_end]) != stored_crc {
            return Err("corrupt png chunk crc".to_string());
        }
        pos = crc_end;

        if ihdr.is_none() {
            if &ctype != b"IHDR" || data.len() != 13 {
                return Err("png must start with valid 13-byte IHDR chunk".to_string());
            }
            width = u32::from_be_bytes(data[0..4].try_into().unwrap());
            height = u32::from_be_bytes(data[4..8].try_into().unwrap());
            check_dimensions(width, height).map_err(|e| e.to_string())?;
            ihdr = Some(data.try_into().unwrap());
            continue;
        }

        match &ctype {
            b"acTL" => {
                if saw_idat {
                    return Ok(None);
                }
                if actl.is_some() {
                    return Err("duplicate acTL chunk in apng".to_string());
                }
                if data.len() != 8 {
                    return Err("apng acTL chunk must be 8 bytes".to_string());
                }
                let num_frames = u32::from_be_bytes(data[0..4].try_into().unwrap());
                let num_plays = u32::from_be_bytes(data[4..8].try_into().unwrap());
                if num_frames == 0 || num_frames > MAX_APNG_FRAMES {
                    return Err(format!(
                        "apng acTL num_frames {num_frames} outside 1..={MAX_APNG_FRAMES}"
                    ));
                }
                actl = Some((num_frames, num_plays));
            }
            b"PLTE" | b"tRNS" if !saw_idat => {
                ancillary.push((ctype, data.to_vec()));
            }
            b"IDAT" => {
                if actl.is_none() {
                    return Ok(None);
                }
                if saw_fdat {
                    return Err("apng IDAT chunk cannot appear after fdAT".to_string());
                }
                saw_idat = true;
                if frames.len() == 1 {
                    let frame0 = &mut frames[0];
                    if frame0.left != 0
                        || frame0.top != 0
                        || frame0.width != width
                        || frame0.height != height
                    {
                        return Err(
                            "apng IDAT frame fcTL must match IHDR dimensions at origin (0, 0)"
                                .to_string(),
                        );
                    }
                    frame0.from_idat = true;
                    total_compressed = total_compressed
                        .checked_add(data.len())
                        .ok_or_else(|| "apng compressed payload overflow".to_string())?;
                    if total_compressed > bytes.len() {
                        return Err("apng compressed payload exceeds input size".to_string());
                    }
                    frame0.compressed.extend_from_slice(data);
                }
            }
            b"fcTL" => {
                let Some((num_frames, _)) = actl else {
                    if !saw_idat {
                        return Err("apng fcTL chunk before acTL".to_string());
                    }
                    return Ok(None);
                };
                if data.len() != 26 {
                    return Err("apng fcTL chunk must be 26 bytes".to_string());
                }
                if let Some(prev) = frames.last()
                    && prev.compressed.is_empty()
                {
                    return Err("apng fcTL missing pixel data before next fcTL".to_string());
                }
                if frames.len() >= num_frames as usize {
                    return Err("apng fcTL count exceeds acTL num_frames".to_string());
                }
                let seq = u32::from_be_bytes(data[0..4].try_into().unwrap());
                if seq != expected_seq {
                    return Err(format!(
                        "apng fcTL sequence_number {seq} does not match expected {expected_seq}"
                    ));
                }
                expected_seq = expected_seq
                    .checked_add(1)
                    .ok_or_else(|| "apng sequence number overflow".to_string())?;
                let fw = u32::from_be_bytes(data[4..8].try_into().unwrap());
                let fh = u32::from_be_bytes(data[8..12].try_into().unwrap());
                let x_off = u32::from_be_bytes(data[12..16].try_into().unwrap());
                let y_off = u32::from_be_bytes(data[16..20].try_into().unwrap());
                check_dimensions(fw, fh).map_err(|e| e.to_string())?;
                if x_off.checked_add(fw).is_none_or(|r| r > width)
                    || y_off.checked_add(fh).is_none_or(|b| b > height)
                {
                    return Err("apng subframe exceeds canvas bounds".to_string());
                }
                let delay_num = u16::from_be_bytes(data[20..22].try_into().unwrap());
                let delay_den = u16::from_be_bytes(data[22..24].try_into().unwrap());
                let den = if delay_den == 0 {
                    100u64
                } else {
                    u64::from(delay_den)
                };
                let duration_us = (u64::from(delay_num) * 1_000_000) / den;
                let dispose = match data[24] {
                    0 => DisposeOp::Keep,
                    1 => DisposeOp::Clear,
                    2 => DisposeOp::Restore,
                    other => return Err(format!("invalid apng dispose_op {other}")),
                };
                let blend = match data[25] {
                    0 => false,
                    1 => true,
                    other => return Err(format!("invalid apng blend_op {other}")),
                };
                frames.push(PendingApngFrame {
                    left: x_off,
                    top: y_off,
                    width: fw,
                    height: fh,
                    duration_us,
                    dispose,
                    blend,
                    from_idat: false,
                    compressed: Vec::new(),
                });
            }
            b"fdAT" => {
                if actl.is_none() {
                    if !saw_idat {
                        return Err("apng fdAT chunk before acTL".to_string());
                    }
                    return Ok(None);
                }
                if !saw_idat {
                    return Err("apng fdAT chunk before IDAT".to_string());
                }
                if data.len() < 4 {
                    return Err("apng fdAT chunk shorter than 4 bytes".to_string());
                }
                let seq = u32::from_be_bytes(data[0..4].try_into().unwrap());
                if seq != expected_seq {
                    return Err(format!(
                        "apng fdAT sequence_number {seq} does not match expected {expected_seq}"
                    ));
                }
                expected_seq = expected_seq
                    .checked_add(1)
                    .ok_or_else(|| "apng sequence number overflow".to_string())?;
                let frame = frames
                    .last_mut()
                    .ok_or_else(|| "apng fdAT without preceding fcTL".to_string())?;
                if frame.from_idat {
                    return Err("apng fdAT cannot append to IDAT frame".to_string());
                }
                saw_fdat = true;
                let payload = &data[4..];
                total_compressed = total_compressed
                    .checked_add(payload.len())
                    .ok_or_else(|| "apng compressed payload overflow".to_string())?;
                if total_compressed > bytes.len() {
                    return Err("apng compressed payload exceeds input size".to_string());
                }
                frame.compressed.extend_from_slice(payload);
            }
            b"IEND" => {
                if !data.is_empty() {
                    return Err("png IEND chunk must be empty".to_string());
                }
                saw_iend = true;
                break;
            }
            _ => {}
        }
    }

    let Some((num_frames, num_plays)) = actl else {
        return Ok(None);
    };
    let ihdr_bytes = ihdr.ok_or_else(|| "png missing IHDR".to_string())?;
    if !saw_idat || !saw_iend {
        return Err("truncated apng stream missing IDAT or IEND".to_string());
    }
    if frames.len() != num_frames as usize {
        return Err(format!(
            "apng fcTL frame count {} does not match acTL num_frames {num_frames}",
            frames.len()
        ));
    }
    if frames.iter().any(|f| f.compressed.is_empty()) {
        return Err("apng frame contains empty compressed image data".to_string());
    }

    let mut total_pixels = 0usize;
    for f in &frames {
        total_pixels =
            total_pixels.saturating_add((f.width as usize).saturating_mul(f.height as usize));
    }
    let decode_eager = total_pixels <= MAX_EAGER_APNG_PIXELS;

    let mut ts = 0i64;
    let mut out_frames = Vec::with_capacity(frames.len());
    let mut timings = Vec::with_capacity(frames.len());
    for f in frames {
        let mut syn = Vec::with_capacity(PNG_SIG.len() + 64 + f.compressed.len());
        syn.extend_from_slice(PNG_SIG);
        let mut frame_ihdr = ihdr_bytes;
        frame_ihdr[0..4].copy_from_slice(&f.width.to_be_bytes());
        frame_ihdr[4..8].copy_from_slice(&f.height.to_be_bytes());
        push_png_chunk(&mut syn, b"IHDR", &frame_ihdr);
        for (ctype, adata) in &ancillary {
            push_png_chunk(&mut syn, ctype, adata);
        }
        push_png_chunk(&mut syn, b"IDAT", &f.compressed);
        push_png_chunk(&mut syn, b"IEND", &[]);
        let decoded = if decode_eager {
            let img = crate::png::decode_png(&syn).map_err(|e| e.to_string())?;
            if img.width != f.width || img.height != f.height {
                return Err("apng frame dimensions mismatch after decode".to_string());
            }
            Some(image_to_rgba(&img))
        } else {
            None
        };
        out_frames.push(ApngFrame {
            left: f.left,
            top: f.top,
            width: f.width,
            height: f.height,
            png_bytes: syn,
            decoded,
        });
        timings.push(FrameTiming {
            timestamp_us: ts,
            duration_us: f.duration_us,
            dispose: f.dispose,
            blend: f.blend,
        });
        ts = ts.saturating_add(f.duration_us.min(i64::MAX as u64) as i64);
    }

    Ok(Some(ParsedApng {
        width,
        height,
        num_plays,
        frames: out_frames,
        timings,
    }))
}

fn normalize_mime(mime_type: &str) -> Option<&'static str> {
    let essence = mime_type.split(';').next().unwrap_or_default().trim();
    match essence.to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/bmp" | "image/x-ms-bmp" => Some("image/bmp"),
        "image/webp" => Some("image/webp"),
        "image/avif" => Some("image/avif"),
        "image/gif" => Some("image/gif"),
        _ => None,
    }
}

fn image_to_rgba(image: &crate::image::Image) -> Vec<u8> {
    let mut out = Vec::with_capacity(image.pixels.len() * 4);
    for px in &image.pixels {
        out.extend_from_slice(&[px.red, px.green, px.blue, px.alpha]);
    }
    out
}

fn apply_dispose(
    canvas: &mut Vec<u8>,
    saved: &mut Option<Vec<u8>>,
    width: u32,
    height: u32,
    area: [u32; 4],
    dispose: DisposeOp,
) {
    match dispose {
        DisposeOp::Keep => {}
        DisposeOp::Clear => {
            let [x0, y0, w, h] = area;
            let stride = width as usize * 4;
            let y_end = y0.saturating_add(h).min(height);
            let x_end = x0.saturating_add(w).min(width);
            for y in y0..y_end {
                let row = y as usize * stride;
                for x in x0..x_end {
                    let at = row + x as usize * 4;
                    if at + 4 <= canvas.len() {
                        canvas[at..at + 4].fill(0);
                    }
                }
            }
        }
        DisposeOp::Restore => {
            if let Some(prev) = saved.take() {
                *canvas = prev;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_patch(
    canvas: &mut [u8],
    canvas_w: u32,
    canvas_h: u32,
    left: u32,
    top: u32,
    patch_w: u32,
    patch_h: u32,
    patch: &[u8],
    blend: bool,
) {
    let stride = canvas_w as usize * 4;
    for y in 0..patch_h {
        let cy = top.saturating_add(y);
        if cy >= canvas_h {
            break;
        }
        for x in 0..patch_w {
            let cx = left.saturating_add(x);
            if cx >= canvas_w {
                break;
            }
            let src_at = ((y as usize) * (patch_w as usize) + (x as usize)) * 4;
            let Some(src) = patch.get(src_at..src_at + 4) else {
                continue;
            };
            let dst_at = cy as usize * stride + cx as usize * 4;
            let Some(dst) = canvas.get_mut(dst_at..dst_at + 4) else {
                continue;
            };
            if !blend {
                dst.copy_from_slice(src);
                continue;
            }
            let sa = u32::from(src[3]);
            if sa == 0 {
                continue;
            }
            if sa == 255 {
                dst.copy_from_slice(src);
                continue;
            }
            let df = (u32::from(dst[3]) * (256 - sa)) >> 8;
            let out_a = sa + df;
            if out_a == 0 {
                dst.fill(0);
                continue;
            }
            let scale = (1u32 << 24) / out_a;
            for ch in 0..3 {
                dst[ch] =
                    (((u32::from(src[ch]) * sa + u32::from(dst[ch]) * df) * scale) >> 24) as u8;
            }
            dst[3] = out_a.min(255) as u8;
        }
    }
}

fn is_bmp(bytes: &[u8]) -> bool {
    bytes.len() >= 54 && bytes[0] == b'B' && bytes[1] == b'M'
}

fn decode_bmp(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if !is_bmp(bytes) {
        return Err("invalid bmp header".to_string());
    }
    let u16_le = |off: usize| u16::from_le_bytes(bytes[off..off + 2].try_into().unwrap());
    let u32_le = |off: usize| u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
    let i32_le = |off: usize| i32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());

    let pixel_offset = u32_le(10) as usize;
    let dib_size = u32_le(14);
    if dib_size < 40 {
        return Err(format!("unsupported bmp dib header size {dib_size}"));
    }
    let raw_w = i32_le(18);
    let raw_h = i32_le(22);
    if raw_w <= 0 || raw_h == 0 {
        return Err("bmp has invalid dimensions".to_string());
    }
    let width = raw_w as u32;
    let top_down = raw_h < 0;
    let height = raw_h.unsigned_abs();
    check_dimensions(width, height).map_err(|e| e.to_string())?;

    let planes = u16_le(26);
    let bpp = u16_le(28);
    let compression = u32_le(30);
    if planes != 1 {
        return Err(format!("unsupported bmp color planes {planes}"));
    }
    if !matches!(bpp, 24 | 32) {
        return Err(format!("unsupported bmp bit depth {bpp}"));
    }
    // accept uncompressed rgb (0) and 32-bit bitfields (3) with standard bgra channel layout
    if compression != 0 && !(compression == 3 && bpp == 32) {
        return Err(format!("unsupported bmp compression {compression}"));
    }
    let bytes_per_pixel = usize::from(bpp / 8);
    let row_unpadded = (width as usize)
        .checked_mul(bytes_per_pixel)
        .ok_or_else(|| "bmp row size overflow".to_string())?;
    let row_stride = row_unpadded
        .checked_add(3)
        .map(|n| n & !3)
        .ok_or_else(|| "bmp row stride overflow".to_string())?;
    let data_len = row_stride
        .checked_mul(height as usize)
        .ok_or_else(|| "bmp pixel payload overflow".to_string())?;
    let data_end = pixel_offset
        .checked_add(data_len)
        .ok_or_else(|| "bmp pixel offset overflow".to_string())?;
    if data_end > bytes.len() {
        return Err(format!(
            "bmp pixel data {pixel_offset}..{data_end} exceeds buffer length {}",
            bytes.len()
        ));
    }

    let out_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "bmp output rgba size overflow".to_string())?;
    let mut rgba = vec![0u8; out_len];
    for row in 0..height as usize {
        let src_row = if top_down {
            row
        } else {
            (height as usize - 1) - row
        };
        let src_base = pixel_offset + src_row * row_stride;
        let dst_base = row * width as usize * 4;
        for col in 0..width as usize {
            let s = src_base + col * bytes_per_pixel;
            let d = dst_base + col * 4;
            rgba[d] = bytes[s + 2];
            rgba[d + 1] = bytes[s + 1];
            rgba[d + 2] = bytes[s];
            rgba[d + 3] = if bpp == 32 { bytes[s + 3] } else { 255 };
        }
    }
    Ok((width, height, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_test_bmp(width: u32, height: u32, bpp: u16, top_down: bool, rgba: &[u8]) -> Vec<u8> {
        let bytes_pp = usize::from(bpp / 8);
        let stride = (width as usize * bytes_pp + 3) & !3;
        let img_bytes = stride * height as usize;
        let file_size = 54 + img_bytes;
        let mut out = vec![0u8; file_size];
        out[0] = b'B';
        out[1] = b'M';
        out[2..6].copy_from_slice(&(file_size as u32).to_le_bytes());
        out[10..14].copy_from_slice(&54u32.to_le_bytes());
        out[14..18].copy_from_slice(&40u32.to_le_bytes());
        out[18..22].copy_from_slice(&(width as i32).to_le_bytes());
        let h_signed = if top_down {
            -(height as i32)
        } else {
            height as i32
        };
        out[22..26].copy_from_slice(&h_signed.to_le_bytes());
        out[26..28].copy_from_slice(&1u16.to_le_bytes());
        out[28..30].copy_from_slice(&bpp.to_le_bytes());
        for row in 0..height as usize {
            let dst_row = if top_down {
                row
            } else {
                (height as usize - 1) - row
            };
            let dst_base = 54 + dst_row * stride;
            for col in 0..width as usize {
                let s = (row * width as usize + col) * 4;
                let d = dst_base + col * bytes_pp;
                out[d] = rgba[s + 2];
                out[d + 1] = rgba[s + 1];
                out[d + 2] = rgba[s];
                if bpp == 32 {
                    out[d + 3] = rgba[s + 3];
                }
            }
        }
        out
    }

    // minimal 2-frame 2x1 animated gif89a: frame 0 solid red (100ms, clear), frame 1 solid blue (200ms)
    fn encode_two_frame_gif() -> Vec<u8> {
        let mut g = Vec::new();
        g.extend_from_slice(b"GIF89a");
        g.extend_from_slice(&2u16.to_le_bytes()); // width = 2
        g.extend_from_slice(&1u16.to_le_bytes()); // height = 1
        g.push(0x80); // global color table of 2 entries
        g.push(0); // bg index
        g.push(0); // aspect
        g.extend_from_slice(&[255, 0, 0, 0, 0, 255]); // palette: 0=red, 1=blue
        // netscape 2.0 loop extension (3 plays)
        g.extend_from_slice(&[0x21, 0xFF, 0x0B]);
        g.extend_from_slice(b"NETSCAPE2.0");
        g.extend_from_slice(&[0x03, 0x01, 0x03, 0x00, 0x00]);
        // frame 0: gce disposal=2 (clear), delay=10 (100ms)
        g.extend_from_slice(&[0x21, 0xF9, 0x04, 0x08, 10, 0, 0, 0]);
        g.extend_from_slice(&[0x2C, 0, 0, 0, 0, 2, 0, 1, 0, 0x00]);
        // min lzw code size = 2: clear(4), idx 0, idx 0, end(5) -> bits 000_101_000_000_100 = 0x1404
        g.extend_from_slice(&[2, 2, 0x04, 0x14, 0x00]);
        // frame 1: gce disposal=1 (keep), delay=20 (200ms)
        g.extend_from_slice(&[0x21, 0xF9, 0x04, 0x04, 20, 0, 0, 0]);
        g.extend_from_slice(&[0x2C, 0, 0, 0, 0, 2, 0, 1, 0, 0x00]);
        // min lzw code size = 2: clear(4), idx 1, idx 1, end(5) -> bits 101_001_001_100 = 0x144C
        g.extend_from_slice(&[2, 2, 0x4C, 0x14, 0x00]);
        g.push(0x3B);
        g
    }

    #[test]
    fn host_image_decoder_probes_and_decodes_png_jpeg_bmp_webp_and_animated_gif() {
        assert!(HostImageDecoder::is_type_supported("image/png"));
        assert!(HostImageDecoder::is_type_supported(
            "IMAGE/JPEG; charset=binary"
        ));
        assert!(HostImageDecoder::is_type_supported("image/bmp"));
        assert!(HostImageDecoder::is_type_supported("image/webp"));
        assert!(HostImageDecoder::is_type_supported("image/gif"));
        assert!(HostImageDecoder::is_type_supported("image/avif"));
        assert!(!HostImageDecoder::is_type_supported("image/tiff"));

        let rgba = vec![
            220, 40, 20, 255, 20, 200, 60, 255, 30, 80, 230, 255, 240, 220, 10, 255,
        ];

        // png round-trip
        let png_bytes = crate::png::encode_png(2, 2, 4, &rgba);
        let mut png_dec = HostImageDecoder::new(ImageDecoderConfig {
            mime_type: "image/png".to_string(),
            data: MediaBytes::from(png_bytes),
            prefer_animation: None,
        })
        .expect("png decoder");
        assert_eq!(png_dec.track().width, 2);
        assert_eq!(png_dec.track().height, 2);
        assert_eq!(png_dec.track().frame_count, 1);
        assert!(!png_dec.track().animated);
        let png_frame = png_dec
            .decode(ImageDecodeOptions::default())
            .expect("png frame");
        assert_eq!(png_frame.rgba, rgba);

        // jpeg round-trip
        let rgb: Vec<u8> = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|px| [px[0], px[1], px[2]])
            .collect();
        let jpeg_bytes = crate::jpeg::encode_jpeg(2, 2, &rgb, 95).expect("encode jpeg");
        let mut jpg_dec = HostImageDecoder::new(ImageDecoderConfig {
            mime_type: "image/jpeg".to_string(),
            data: MediaBytes::from(jpeg_bytes),
            prefer_animation: None,
        })
        .expect("jpeg decoder");
        let jpg_frame = jpg_dec
            .decode(ImageDecodeOptions::default())
            .expect("jpeg frame");
        assert_eq!((jpg_frame.width, jpg_frame.height), (2, 2));
        assert_eq!(jpg_frame.rgba.len(), 16);

        // bmp 24-bit bottom-up and 32-bit top-down round-trip
        for (bpp, top_down) in [(24u16, false), (32u16, true)] {
            let bmp_bytes = encode_test_bmp(2, 2, bpp, top_down, &rgba);
            let mut bmp_dec = HostImageDecoder::new(ImageDecoderConfig {
                mime_type: "image/bmp".to_string(),
                data: MediaBytes::from(bmp_bytes),
                prefer_animation: None,
            })
            .expect("bmp decoder");
            let bmp_frame = bmp_dec
                .decode(ImageDecodeOptions::default())
                .expect("bmp frame");
            assert_eq!(bmp_frame.rgba, rgba, "bmp {bpp}-bit top_down={top_down}");
        }

        // webp round-trip
        let webp_bytes = crate::webp::encode_webp(2, 2, &rgba).expect("encode webp");
        let mut webp_dec = HostImageDecoder::new(ImageDecoderConfig {
            mime_type: "image/webp".to_string(),
            data: MediaBytes::from(webp_bytes),
            prefer_animation: None,
        })
        .expect("webp decoder");
        let webp_frame = webp_dec
            .decode(ImageDecodeOptions::default())
            .expect("webp frame");
        assert_eq!((webp_frame.width, webp_frame.height), (2, 2));
        assert_eq!(webp_frame.rgba, rgba);

        // animated gif multi-frame probing, sequential decode, rewind, reset, and close
        let gif_bytes = encode_two_frame_gif();
        let mut gif_dec = HostImageDecoder::new(ImageDecoderConfig {
            mime_type: "image/gif".to_string(),
            data: MediaBytes::from(gif_bytes),
            prefer_animation: Some(true),
        })
        .expect("gif decoder");
        assert_eq!(gif_dec.track().width, 2);
        assert_eq!(gif_dec.track().height, 1);
        assert_eq!(gif_dec.track().frame_count, 2);
        assert!(gif_dec.track().animated);
        // netscape loop count 3 means 1 initial play plus 3 repeats (4 total plays)
        assert_eq!(gif_dec.track().repetition_count, Some(4));

        let f0 = gif_dec
            .decode(ImageDecodeOptions {
                frame_index: 0,
                complete_frames_only: true,
            })
            .expect("gif frame 0");
        assert_eq!(f0.timestamp_us, 0);
        assert_eq!(f0.duration_us, 100_000);
        assert_eq!(f0.rgba, vec![255, 0, 0, 255, 255, 0, 0, 255]);

        let f1 = gif_dec
            .decode(ImageDecodeOptions {
                frame_index: 1,
                complete_frames_only: true,
            })
            .expect("gif frame 1");
        assert_eq!(f1.timestamp_us, 100_000);
        assert_eq!(f1.duration_us, 200_000);
        assert_eq!(f1.rgba, vec![0, 0, 255, 255, 0, 0, 255, 255]);

        // rewind back to frame 0 and reject out-of-range frame index
        let f0_again = gif_dec
            .decode(ImageDecodeOptions::default())
            .expect("rewind");
        assert_eq!(f0_again.rgba, f0.rgba);
        assert!(
            gif_dec
                .decode(ImageDecodeOptions {
                    frame_index: 2,
                    complete_frames_only: true,
                })
                .is_err()
        );

        gif_dec.reset();
        assert_eq!(
            gif_dec
                .decode(ImageDecodeOptions::default())
                .expect("post reset")
                .rgba,
            f0.rgba
        );
        gif_dec.close();
        assert!(gif_dec.is_closed());
        assert!(gif_dec.decode(ImageDecodeOptions::default()).is_err());

        // reject oversized bmp dimensions before allocation
        let mut bogus_bmp = encode_test_bmp(1, 1, 24, false, &[0, 0, 0, 255]);
        bogus_bmp[18..22].copy_from_slice(&100_000i32.to_le_bytes());
        assert!(
            HostImageDecoder::new(ImageDecoderConfig {
                mime_type: "image/bmp".to_string(),
                data: MediaBytes::from(bogus_bmp),
                prefer_animation: None,
            })
            .is_err()
        );
    }

    struct TestApngFrame<'a> {
        left: u32,
        top: u32,
        width: u32,
        height: u32,
        delay_num: u16,
        delay_den: u16,
        dispose_op: u8,
        blend_op: u8,
        rgba: &'a [u8],
    }

    fn extract_png_idat(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        let encoded = crate::png::encode_png(width, height, 4, rgba);
        let mut pos = 8usize;
        let mut out = Vec::new();
        while pos + 12 <= encoded.len() {
            let len = u32::from_be_bytes(encoded[pos..pos + 4].try_into().unwrap()) as usize;
            let ctype = &encoded[pos + 4..pos + 8];
            if ctype == b"IDAT" {
                out.extend_from_slice(&encoded[pos + 8..pos + 8 + len]);
            }
            pos += 12 + len;
        }
        out
    }

    fn encode_test_apng(
        width: u32,
        height: u32,
        num_plays: u32,
        static_fallback_rgba: Option<&[u8]>,
        frames: &[TestApngFrame<'_>],
    ) -> Vec<u8> {
        let mut out = Vec::from(*b"\x89PNG\r\n\x1a\n");
        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&width.to_be_bytes());
        ihdr[4..8].copy_from_slice(&height.to_be_bytes());
        ihdr[8] = 8; // bit depth
        ihdr[9] = 6; // rgba
        push_png_chunk(&mut out, b"IHDR", &ihdr);

        let mut actl = [0u8; 8];
        actl[0..4].copy_from_slice(&(frames.len() as u32).to_be_bytes());
        actl[4..8].copy_from_slice(&num_plays.to_be_bytes());
        push_png_chunk(&mut out, b"acTL", &actl);

        let mut seq = 0u32;
        if let Some(fallback) = static_fallback_rgba {
            let idat = extract_png_idat(width, height, fallback);
            push_png_chunk(&mut out, b"IDAT", &idat);
        }
        for (idx, f) in frames.iter().enumerate() {
            let mut fctl = [0u8; 26];
            fctl[0..4].copy_from_slice(&seq.to_be_bytes());
            seq += 1;
            fctl[4..8].copy_from_slice(&f.width.to_be_bytes());
            fctl[8..12].copy_from_slice(&f.height.to_be_bytes());
            fctl[12..16].copy_from_slice(&f.left.to_be_bytes());
            fctl[16..20].copy_from_slice(&f.top.to_be_bytes());
            fctl[20..22].copy_from_slice(&f.delay_num.to_be_bytes());
            fctl[22..24].copy_from_slice(&f.delay_den.to_be_bytes());
            fctl[24] = f.dispose_op;
            fctl[25] = f.blend_op;
            push_png_chunk(&mut out, b"fcTL", &fctl);

            let compressed = extract_png_idat(f.width, f.height, f.rgba);
            if idx == 0 && static_fallback_rgba.is_none() {
                push_png_chunk(&mut out, b"IDAT", &compressed);
            } else {
                let mut fdat = Vec::with_capacity(4 + compressed.len());
                fdat.extend_from_slice(&seq.to_be_bytes());
                seq += 1;
                fdat.extend_from_slice(&compressed);
                push_png_chunk(&mut out, b"fdAT", &fdat);
            }
        }
        push_png_chunk(&mut out, b"IEND", &[]);
        out
    }

    fn px_at(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let at = (y as usize * width as usize + x as usize) * 4;
        rgba[at..at + 4].try_into().unwrap()
    }

    #[test]
    fn host_image_decoder_decodes_apng_disposal_blend_loops_and_subframes() {
        let mut red_4x4 = Vec::with_capacity(64);
        for _ in 0..16 {
            red_4x4.extend_from_slice(&[255, 0, 0, 255]);
        }
        let semi_blue_2x2 = [0, 0, 255, 128].repeat(4);
        let semi_green_2x2 = [0, 255, 0, 128].repeat(4);
        let white_2x2 = [255, 255, 255, 255].repeat(4);
        let yellow_2x2 = [255, 255, 0, 255].repeat(4);

        let apng_bytes = encode_test_apng(
            4,
            4,
            3,
            None,
            &[
                // frame 0: solid red canvas, NONE disposal
                TestApngFrame {
                    left: 0,
                    top: 0,
                    width: 4,
                    height: 4,
                    delay_num: 10,
                    delay_den: 0, // defaults to 100 -> 100_000 us
                    dispose_op: 0,
                    blend_op: 0,
                    rgba: &red_4x4,
                },
                // frame 1: OVER semi-blue patch at (1,1), PREVIOUS disposal (saves red canvas)
                TestApngFrame {
                    left: 1,
                    top: 1,
                    width: 2,
                    height: 2,
                    delay_num: 1,
                    delay_den: 4, // 250_000 us
                    dispose_op: 2,
                    blend_op: 1,
                    rgba: &semi_blue_2x2,
                },
                // frame 2: starts with frame 1 PREVIOUS restore (back to red), then SOURCE overwrites (1,1) including alpha=128, BACKGROUND disposal
                TestApngFrame {
                    left: 1,
                    top: 1,
                    width: 2,
                    height: 2,
                    delay_num: 5,
                    delay_den: 100, // 50_000 us
                    dispose_op: 1,
                    blend_op: 0,
                    rgba: &semi_green_2x2,
                },
                // frame 3: frame 2 BACKGROUND cleared (1,1)..(3,3) to transparent black; blit white at (2,2) OVER
                TestApngFrame {
                    left: 2,
                    top: 2,
                    width: 2,
                    height: 2,
                    delay_num: 20,
                    delay_den: 100,
                    dispose_op: 0,
                    blend_op: 1,
                    rgba: &white_2x2,
                },
            ],
        );

        let mut dec = HostImageDecoder::new(ImageDecoderConfig {
            mime_type: "image/png".to_string(),
            data: MediaBytes::from(apng_bytes.clone()),
            prefer_animation: Some(true),
        })
        .expect("apng decoder");
        assert_eq!(dec.track().width, 4);
        assert_eq!(dec.track().height, 4);
        assert_eq!(dec.track().frame_count, 4);
        assert!(dec.track().animated);
        assert_eq!(dec.track().repetition_count, Some(3));

        let f0 = dec
            .decode(ImageDecodeOptions {
                frame_index: 0,
                complete_frames_only: true,
            })
            .expect("apng f0");
        assert_eq!(f0.timestamp_us, 0);
        assert_eq!(f0.duration_us, 100_000);
        assert_eq!(px_at(&f0.rgba, 4, 1, 1), [255, 0, 0, 255]);

        let f1 = dec
            .decode(ImageDecodeOptions {
                frame_index: 1,
                complete_frames_only: true,
            })
            .expect("apng f1");
        assert_eq!(f1.timestamp_us, 100_000);
        assert_eq!(f1.duration_us, 250_000);
        let blended = px_at(&f1.rgba, 4, 1, 1);
        assert!(
            blended[0] > 100 && blended[1] == 0 && blended[2] > 100 && blended[3] == 255,
            "OVER blend over red should yield purple, got {blended:?}"
        );
        assert_eq!(px_at(&f1.rgba, 4, 0, 0), [255, 0, 0, 255]);

        let f2 = dec
            .decode(ImageDecodeOptions {
                frame_index: 2,
                complete_frames_only: true,
            })
            .expect("apng f2");
        assert_eq!(f2.timestamp_us, 350_000);
        assert_eq!(f2.duration_us, 50_000);
        assert_eq!(px_at(&f2.rgba, 4, 1, 1), [0, 255, 0, 128]);
        assert_eq!(px_at(&f2.rgba, 4, 0, 0), [255, 0, 0, 255]);

        let f3 = dec
            .decode(ImageDecodeOptions {
                frame_index: 3,
                complete_frames_only: true,
            })
            .expect("apng f3");
        // (1,1) was inside frame 2 BACKGROUND rect and NOT touched by frame 3 (2,2)..(4,4) -> cleared to transparent black
        assert_eq!(px_at(&f3.rgba, 4, 1, 1), [0, 0, 0, 0]);
        assert_eq!(px_at(&f3.rgba, 4, 2, 2), [255, 255, 255, 255]);
        assert_eq!(px_at(&f3.rgba, 4, 0, 0), [255, 0, 0, 255]);

        // rewind, reset, and close behavior
        let f1_rewind = dec
            .decode(ImageDecodeOptions {
                frame_index: 1,
                complete_frames_only: true,
            })
            .expect("apng rewind f1");
        assert_eq!(f1_rewind.rgba, f1.rgba);
        dec.reset();
        assert_eq!(
            dec.decode(ImageDecodeOptions::default())
                .expect("post reset f0")
                .rgba,
            f0.rgba
        );
        dec.close();
        assert!(dec.is_closed());
        assert!(dec.decode(ImageDecodeOptions::default()).is_err());

        // static default IDAT skipped during animation + num_plays=0 -> None + prefer_animation=false shows fallback IDAT
        let fallback_apng = encode_test_apng(
            4,
            4,
            0,
            Some(&red_4x4),
            &[
                TestApngFrame {
                    left: 0,
                    top: 0,
                    width: 2,
                    height: 2,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: 0,
                    blend_op: 0,
                    rgba: &white_2x2,
                },
                TestApngFrame {
                    left: 2,
                    top: 2,
                    width: 2,
                    height: 2,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: 0,
                    blend_op: 0,
                    rgba: &yellow_2x2,
                },
            ],
        );
        let mut anim_fallback = HostImageDecoder::new(ImageDecoderConfig {
            mime_type: "image/png".to_string(),
            data: MediaBytes::from(fallback_apng.clone()),
            prefer_animation: Some(true),
        })
        .expect("fallback apng anim");
        assert_eq!(anim_fallback.track().frame_count, 2);
        assert_eq!(anim_fallback.track().repetition_count, None);
        let af0 = anim_fallback
            .decode(ImageDecodeOptions::default())
            .expect("af0");
        assert_eq!(px_at(&af0.rgba, 4, 0, 0), [255, 255, 255, 255]);
        assert_eq!(px_at(&af0.rgba, 4, 2, 2), [0, 0, 0, 0]);

        let mut static_fallback = HostImageDecoder::new(ImageDecoderConfig {
            mime_type: "image/png".to_string(),
            data: MediaBytes::from(fallback_apng),
            prefer_animation: Some(false),
        })
        .expect("fallback apng static");
        assert_eq!(static_fallback.track().frame_count, 1);
        assert!(!static_fallback.track().animated);
        let sf0 = static_fallback
            .decode(ImageDecodeOptions::default())
            .expect("sf0");
        assert_eq!(sf0.rgba, red_4x4);
    }

    fn push_gif_gce(out: &mut Vec<u8>, disposal: u8, delay_cs: u16, transparent_idx: Option<u8>) {
        out.extend_from_slice(&[0x21, 0xf9, 0x04]);
        let mut packed = (disposal & 0x07) << 2;
        if transparent_idx.is_some() {
            packed |= 0x01;
        }
        out.push(packed);
        out.extend_from_slice(&delay_cs.to_le_bytes());
        out.push(transparent_idx.unwrap_or(0));
        out.push(0x00);
    }

    fn push_gif_subframe(
        out: &mut Vec<u8>,
        left: u16,
        top: u16,
        width: u16,
        height: u16,
        indices: &[u8],
    ) {
        out.push(0x2c);
        out.extend_from_slice(&left.to_le_bytes());
        out.extend_from_slice(&top.to_le_bytes());
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.push(0x00);
        out.push(0x02); // lzw minimum code size = 2 (3-bit codes: clear = 4, eoi = 5)
        let mut packed = Vec::new();
        let mut acc: u32 = 0;
        let mut bits: u32 = 0;
        let mut push_code = |code: u8| {
            acc |= u32::from(code) << bits;
            bits += 3;
            while bits >= 8 {
                packed.push((acc & 0xff) as u8);
                acc >>= 8;
                bits -= 8;
            }
        };
        for &idx in indices {
            push_code(4);
            push_code(idx);
        }
        push_code(5);
        if bits > 0 {
            packed.push((acc & 0xff) as u8);
        }
        out.push(packed.len() as u8);
        out.extend_from_slice(&packed);
        out.push(0x00);
    }

    #[test]
    fn host_image_decoder_gif_disposal_and_oom_subframe_guards() {
        // 4x2 animated gif: global palette 0=red, 1=green, 2=blue, 3=transparent
        let mut gif = Vec::new();
        gif.extend_from_slice(b"GIF89a");
        gif.extend_from_slice(&4u16.to_le_bytes());
        gif.extend_from_slice(&2u16.to_le_bytes());
        gif.extend_from_slice(&[0x91, 0x00, 0x00]); // gct 4 colors
        gif.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]);
        // frame 0 (4x2 red, dispose=1 Keep)
        push_gif_gce(&mut gif, 1, 5, None);
        push_gif_subframe(&mut gif, 0, 0, 4, 2, &[0; 8]);
        // frame 1 (2x1 green at (1,0), dispose=3 Restore/Previous)
        push_gif_gce(&mut gif, 3, 5, None);
        push_gif_subframe(&mut gif, 1, 0, 2, 1, &[1, 1]);
        // frame 2 (restored to red, then 2x1 blue at (2,0), dispose=2 Clear/Background)
        push_gif_gce(&mut gif, 2, 5, None);
        push_gif_subframe(&mut gif, 2, 0, 2, 1, &[2, 2]);
        // frame 3 (blue at (2,0)..(4,1) cleared to transparent black; blit 1x1 green at (0,0))
        push_gif_gce(&mut gif, 1, 5, Some(3));
        push_gif_subframe(&mut gif, 0, 0, 1, 1, &[1]);
        gif.push(0x3b);

        let mut dec = HostImageDecoder::new(ImageDecoderConfig {
            mime_type: "image/gif".to_string(),
            data: MediaBytes::from(gif),
            prefer_animation: Some(true),
        })
        .expect("4-frame gif");
        let f1 = dec
            .decode(ImageDecodeOptions {
                frame_index: 1,
                complete_frames_only: true,
            })
            .expect("gif f1");
        assert_eq!(px_at(&f1.rgba, 4, 1, 0), [0, 255, 0, 255]);
        let f2 = dec
            .decode(ImageDecodeOptions {
                frame_index: 2,
                complete_frames_only: true,
            })
            .expect("gif f2");
        assert_eq!(px_at(&f2.rgba, 4, 1, 0), [255, 0, 0, 255]);
        assert_eq!(px_at(&f2.rgba, 4, 2, 0), [0, 0, 255, 255]);
        let f3 = dec
            .decode(ImageDecodeOptions {
                frame_index: 3,
                complete_frames_only: true,
            })
            .expect("gif f3");
        assert_eq!(px_at(&f3.rgba, 4, 0, 0), [0, 255, 0, 255]);
        assert_eq!(px_at(&f3.rgba, 4, 2, 0), [0, 0, 0, 0]);
        assert_eq!(px_at(&f3.rgba, 4, 1, 0), [255, 0, 0, 255]);

        // malicious 2x2 gif with 65535x65535 subframe must be rejected before allocation
        let mut oom_gif = Vec::new();
        oom_gif.extend_from_slice(b"GIF89a");
        oom_gif.extend_from_slice(&2u16.to_le_bytes());
        oom_gif.extend_from_slice(&2u16.to_le_bytes());
        oom_gif.extend_from_slice(&[0x91, 0x00, 0x00]);
        oom_gif.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]);
        push_gif_subframe(&mut oom_gif, 0, 0, u16::MAX, u16::MAX, &[0]);
        oom_gif.push(0x3b);
        assert!(
            HostImageDecoder::new(ImageDecoderConfig {
                mime_type: "image/gif".to_string(),
                data: MediaBytes::from(oom_gif),
                prefer_animation: None,
            })
            .is_err()
        );
    }

    #[test]
    fn host_image_decoder_fuzzes_corrupt_headers_and_truncated_frames() {
        let valid_png = crate::png::encode_png(2, 2, 4, &[255u8; 16]);
        let valid_apng = encode_test_apng(
            2,
            2,
            1,
            None,
            &[
                TestApngFrame {
                    left: 0,
                    top: 0,
                    width: 2,
                    height: 2,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: 0,
                    blend_op: 0,
                    rgba: &[255u8; 16],
                },
                TestApngFrame {
                    left: 0,
                    top: 0,
                    width: 1,
                    height: 1,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: 1,
                    blend_op: 1,
                    rgba: &[0, 255, 0, 255],
                },
            ],
        );
        let valid_gif = encode_two_frame_gif();
        let valid_webp = crate::webp::encode_webp(2, 2, &[200u8; 16]).expect("webp");
        let valid_bmp = encode_test_bmp(2, 2, 32, true, &[100u8; 16]);
        let seeds: [(&str, &[u8]); 5] = [
            ("image/png", &valid_png),
            ("image/png", &valid_apng),
            ("image/gif", &valid_gif),
            ("image/webp", &valid_webp),
            ("image/bmp", &valid_bmp),
        ];

        let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next_u64 = || -> u64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        for iter in 0..320usize {
            let (mime, base) = seeds[iter % seeds.len()];
            let mut mutated = base.to_vec();
            if iter % 4 == 0 {
                // pure prefix truncation
                let keep = (next_u64() as usize) % mutated.len().max(1);
                mutated.truncate(keep);
            } else if iter % 4 == 1 {
                // bit flips inside headers / chunk payloads
                let flips = 1 + (next_u64() as usize % 6);
                for _ in 0..flips {
                    let pos = (next_u64() as usize) % mutated.len();
                    mutated[pos] ^= 1u8 << ((next_u64() % 8) as u8);
                }
            } else if iter % 4 == 2 {
                // garbage bytes after magic signature
                let sig_len = 8.min(mutated.len());
                mutated.truncate(sig_len);
                let tail = (next_u64() as usize) % 64;
                for _ in 0..tail {
                    mutated.push(next_u64() as u8);
                }
            } else {
                // random payload
                let len = (next_u64() as usize) % 128;
                mutated = (0..len).map(|_| next_u64() as u8).collect();
            }
            if let Ok(mut dec) = HostImageDecoder::new(ImageDecoderConfig {
                mime_type: mime.to_string(),
                data: MediaBytes::from(mutated),
                prefer_animation: Some(iter % 2 == 0),
            }) {
                let count = dec.track().frame_count.min(4);
                for fi in 0..count {
                    let _ = dec.decode(ImageDecodeOptions {
                        frame_index: fi,
                        complete_frames_only: true,
                    });
                }
            }
        }

        // explicit malformed APNG structural violations must error deterministically
        let mut bad_crc = valid_apng.clone();
        bad_crc[36] ^= 0xff;
        assert!(
            HostImageDecoder::new(ImageDecoderConfig {
                mime_type: "image/png".to_string(),
                data: MediaBytes::from(bad_crc),
                prefer_animation: None,
            })
            .is_err()
        );

        let mut oob_fctl = Vec::from(*b"\x89PNG\r\n\x1a\n");
        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&2u32.to_be_bytes());
        ihdr[4..8].copy_from_slice(&2u32.to_be_bytes());
        ihdr[8] = 8;
        ihdr[9] = 6;
        push_png_chunk(&mut oob_fctl, b"IHDR", &ihdr);
        push_png_chunk(&mut oob_fctl, b"acTL", &[0, 0, 0, 1, 0, 0, 0, 0]);
        let mut fctl = [0u8; 26];
        fctl[4..8].copy_from_slice(&4u32.to_be_bytes()); // exceeds 2px canvas width
        fctl[8..12].copy_from_slice(&2u32.to_be_bytes());
        push_png_chunk(&mut oob_fctl, b"fcTL", &fctl);
        push_png_chunk(&mut oob_fctl, b"IDAT", &extract_png_idat(2, 2, &[1u8; 16]));
        push_png_chunk(&mut oob_fctl, b"IEND", &[]);
        assert!(
            HostImageDecoder::new(ImageDecoderConfig {
                mime_type: "image/png".to_string(),
                data: MediaBytes::from(oob_fctl),
                prefer_animation: None,
            })
            .is_err()
        );

        // huge acTL num_frames rejection without OOM allocation
        let mut huge_actl = Vec::from(*b"\x89PNG\r\n\x1a\n");
        push_png_chunk(&mut huge_actl, b"IHDR", &ihdr);
        push_png_chunk(
            &mut huge_actl,
            b"acTL",
            &[0x7f, 0xff, 0xff, 0xff, 0, 0, 0, 0],
        );
        push_png_chunk(&mut huge_actl, b"IDAT", &extract_png_idat(2, 2, &[1u8; 16]));
        push_png_chunk(&mut huge_actl, b"IEND", &[]);
        assert!(
            HostImageDecoder::new(ImageDecoderConfig {
                mime_type: "image/png".to_string(),
                data: MediaBytes::from(huge_actl),
                prefer_animation: None,
            })
            .is_err()
        );
    }
}
