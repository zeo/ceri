// webcodecs-aligned host image decoder seam over ceri-engine's png, jpeg, bmp, webp, and gif codecs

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
            } => {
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
                    let frame = &frames[step_idx];
                    let patch = frame.rgba();
                    *area = [frame.left, frame.top, frame.width, frame.height];
                    blit_patch(
                        canvas,
                        width,
                        height,
                        frame.left,
                        frame.top,
                        frame.width,
                        frame.height,
                        &patch,
                        step.blend,
                    );
                    *cursor = Some(step_idx);
                }
                let timing = &timings[idx];
                Ok(DecodedImageFrame {
                    width,
                    height,
                    rgba: canvas.clone(),
                    timestamp_us: timing.timestamp_us,
                    duration_us: timing.duration_us,
                    frame_index: options.frame_index,
                })
            }
            DecoderBackend::Webp {
                frames,
                timings,
                canvas,
                area,
                cursor,
            } => {
                if cursor.is_some_and(|c| idx < c) {
                    canvas.fill(0);
                    *area = [0; 4];
                    *cursor = None;
                }
                let start = cursor.map_or(0, |c| c + 1);
                for step_idx in start..=idx {
                    if let Some(prev) = *cursor {
                        let mut no_save = None;
                        apply_dispose(
                            canvas,
                            &mut no_save,
                            width,
                            height,
                            *area,
                            timings[prev].dispose,
                        );
                    }
                    let step = &timings[step_idx];
                    let frame = &frames[step_idx];
                    let (fw, fh, patch) = frame
                        .rgba()
                        .ok_or_else(|| format!("webp frame {step_idx} failed to decode"))?;
                    *area = [frame.left, frame.top, fw, fh];
                    blit_patch(
                        canvas, width, height, frame.left, frame.top, fw, fh, &patch, step.blend,
                    );
                    *cursor = Some(step_idx);
                }
                let timing = &timings[idx];
                Ok(DecodedImageFrame {
                    width,
                    height,
                    rgba: canvas.clone(),
                    timestamp_us: timing.timestamp_us,
                    duration_us: timing.duration_us,
                    frame_index: options.frame_index,
                })
            }
        }
    }
}

fn normalize_mime(mime_type: &str) -> Option<&'static str> {
    let essence = mime_type.split(';').next().unwrap_or_default().trim();
    match essence.to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/bmp" | "image/x-ms-bmp" => Some("image/bmp"),
        "image/webp" => Some("image/webp"),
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
        assert!(!HostImageDecoder::is_type_supported("image/avif"));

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
}
