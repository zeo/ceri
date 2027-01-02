// a media element's decoding, on a thread of its own: the decoder an embedder supplies opens
// the source and reads frames a little ahead of the playback clock, so script never waits on
// a codec and a long video is never held whole

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

use crate::bridge::Waker;
use crate::css::Color;
use crate::image::Image;
use crate::sound::{AudioChunk, AudioReader};

#[cfg_attr(not(feature = "media"), allow(dead_code))]
pub(crate) mod remote;
#[cfg(feature = "media")]
pub(crate) mod segments;

pub use remote::RemoteBody;

#[derive(Clone)]
pub enum MediaSource {
    // a file the decoder reads in place
    File(PathBuf),
    Bytes {
        body: MediaBytes,
        mime_type: String,
    },
    // a file on a server, of which a read waits for the part it needs
    Remote {
        body: Arc<RemoteBody>,
        mime_type: String,
    },
}

impl MediaSource {
    // the source for a decoder that takes a file or bytes only, once all of it has come
    pub fn settled(&self) -> Result<Self, String> {
        Ok(match self {
            Self::Remote { body, mime_type } => Self::Bytes {
                body: body.read_all().map_err(|error| error.to_string())?.into(),
                mime_type: mime_type.clone(),
            },
            held => held.clone(),
        })
    }
}

// media held in memory, which every reader of it shares: a fetched body, or a file compiled into
// the app
#[derive(Clone)]
pub enum MediaBytes {
    Shared(Arc<[u8]>),
    Static(&'static [u8]),
    // a file the embedder mapped into memory, which stays mapped while a reader holds it
    Mapped(Arc<dyn AsRef<[u8]> + Send + Sync>),
}

impl std::ops::Deref for MediaBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Shared(body) => body,
            Self::Static(body) => body,
            Self::Mapped(body) => (**body).as_ref(),
        }
    }
}

impl AsRef<[u8]> for MediaBytes {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl From<Vec<u8>> for MediaBytes {
    fn from(body: Vec<u8>) -> Self {
        Self::Shared(body.into())
    }
}

impl std::fmt::Debug for MediaBytes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("MediaBytes")
            .field(&self.len())
            .finish()
    }
}

impl PartialEq for MediaBytes {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Eq for MediaBytes {}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MediaInfo {
    // seconds, NaN when the stream does not say
    pub duration: f64,
    // zero for a source without pictures
    pub width: u32,
    pub height: u32,
}

pub struct VideoFrame {
    // presentation time in seconds
    pub time: f64,
    pub width: u32,
    pub height: u32,
    // rows top to bottom, four bytes per pixel in blue, green, red, unused order; empty when
    // the frame comes as a surface
    pub bgra: Vec<u8>,
    pub surface: Option<Arc<dyn VideoSurface>>,
}

// what a video in a window of its own shows, for the host that owns the window
#[derive(Clone, Default)]
pub struct PictureInPictureFrame {
    // the video's own size, zero when this only moves the playback state along
    pub video: (u32, u32),
    pub width: u32,
    pub height: u32,
    // opaque rows top to bottom, empty when the last picture stands
    pub rgba: Arc<[u8]>,
    pub playing: bool,
    pub muted: bool,
    // seconds; a live stream's duration is infinite or grows
    pub position: f64,
    pub duration: f64,
}

impl std::fmt::Debug for PictureInPictureFrame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PictureInPictureFrame")
            .field("video", &self.video)
            .field("size", &(self.width, self.height))
            .field("playing", &self.playing)
            .field("position", &self.position)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PictureInPictureAction {
    // opens the window on the video under a point in the viewport, else on the one that plays,
    // or closes the one that is open
    Toggle { at: Option<(f32, f32)> },
    // the window put the last frame up and can take another
    Shown,
    Resize { css: (u32, u32), device: (u32, u32) },
    Close { pause: bool },
    TogglePlay,
    ToggleMute,
    SeekBy(f64),
    // a share of the duration
    SeekTo(f64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoColorSpace {
    Bt601Limited,
    Bt601Full,
    Bt709Limited,
    Bt709Full,
    Bt2020Limited,
    Bt2020Full,
    Bt2020PqLimited,
    Bt2020PqFull,
    Bt2020HlgLimited,
    Bt2020HlgFull,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nv12SurfaceInfo {
    pub coded: (u32, u32),
    // [left, top, width, height] visible aperture inside coded dimensions
    pub crop: [u32; 4],
    pub color_space: VideoColorSpace,
}

// a frame left in gpu memory, which a presenter shows without its pixels crossing the cpu
pub trait VideoSurface: Send + Sync {
    // an nt handle to the frame as a texture behind a keyed mutex that key 0 takes, in
    // b8g8r8a8, nv12 when nv12_info() returns metadata, or r10g10b10a2 when hdr10()
    fn shared_handle(&self) -> isize;
    // the frame's rows as in VideoFrame::bgra, for when something paints it
    fn read(&self) -> Result<Vec<u8>, String>;
    fn hdr10(&self) -> bool {
        false
    }
    // present when the shared texture is nv12 for direct presenter hlsl unpack
    fn nv12_info(&self) -> Option<Nv12SurfaceInfo> {
        None
    }
    // the presenter says whether the display the video shows on is in hdr, so a decoder with
    // an hdr source can hand its next frames over in hdr10
    fn show_hdr(&self, _display: bool) {}
}

impl std::fmt::Debug for dyn VideoSurface {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("VideoSurface")
    }
}

// a frame as paint and the presenter take it; a surface shown as a plane is read back only
// when something paints it, and until then its image has a size and no pixels
pub(crate) struct Picture {
    image: Arc<Image>,
    surface: Option<Arc<dyn VideoSurface>>,
    read: OnceLock<Arc<Image>>,
}

impl Picture {
    pub(crate) fn from_image(image: Arc<Image>) -> Self {
        Self {
            image,
            surface: None,
            read: OnceLock::new(),
        }
    }

    // the pixels at hand, none for a surface nothing has painted yet
    pub(crate) fn image(&self) -> Arc<Image> {
        self.read.get().unwrap_or(&self.image).clone()
    }

    pub(crate) fn pixels(&self) -> Arc<Image> {
        let Some(surface) = self
            .surface
            .as_ref()
            .filter(|_| self.image.pixels.is_empty())
        else {
            return self.image.clone();
        };
        if let Some(read) = self.read.get() {
            return read.clone();
        }
        let (width, height) = (self.image.width, self.image.height);
        // a read that fails is tried again by the next paint, where keeping its blank would
        // leave a paused video black until another frame came
        match surface
            .read()
            .ok()
            .and_then(|bgra| to_image(width, height, &bgra))
        {
            Some(image) => self.read.get_or_init(|| Arc::new(image)).clone(),
            None => Arc::new(Image::new(width, height)),
        }
    }

    pub(crate) fn surface(&self) -> Option<Arc<dyn VideoSurface>> {
        self.surface.clone()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MediaCodec {
    H264,
    Hevc,
    Vp9,
    Av1,
    Opus,
    Aac,
    Vp8,
    Vorbis,
}

impl MediaCodec {
    // maps rfc 6381 codec strings (e.g. avc1.42e01e, hvc1.1.6.l93.b0, vp09.00.10.08, av01.0.04m.08)
    pub fn from_rfc6381(token: &str) -> Option<Self> {
        let trimmed = token.trim().trim_matches('"').trim_matches('\'').trim();
        if trimmed.is_empty()
            || trimmed
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        let valid_dotted = |prefix: &str| {
            lower == prefix
                || lower.strip_prefix(prefix).is_some_and(|rest| {
                    rest.starts_with('.') && rest.len() > 1 && !rest.ends_with('.')
                })
        };
        if valid_dotted("avc1") || valid_dotted("avc3") || lower == "h264" || lower == "h.264" {
            Some(Self::H264)
        } else if valid_dotted("hvc1")
            || valid_dotted("hev1")
            || lower == "hevc"
            || lower == "h265"
            || lower == "h.265"
        {
            Some(Self::Hevc)
        } else if lower == "vp8" || lower == "vp8.0" {
            Some(Self::Vp8)
        } else if lower == "vp9" || valid_dotted("vp09") {
            Some(Self::Vp9)
        } else if lower == "av1" || valid_dotted("av01") {
            Some(Self::Av1)
        } else if lower == "vorbis" {
            Some(Self::Vorbis)
        } else if lower == "opus" {
            Some(Self::Opus)
        } else if lower == "aac" || valid_dotted("mp4a.40") {
            Some(Self::Aac)
        } else {
            None
        }
    }

    pub const fn is_video(self) -> bool {
        matches!(
            self,
            Self::H264 | Self::Hevc | Self::Vp8 | Self::Vp9 | Self::Av1
        )
    }

    pub const fn is_audio(self) -> bool {
        matches!(self, Self::Opus | Self::Aac | Self::Vorbis)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HardwareAcceleration {
    #[default]
    NoPreference,
    PreferHardware,
    PreferSoftware,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CodecCapabilityDetail {
    pub software: bool,
    pub hardware: bool,
}

impl CodecCapabilityDetail {
    pub const fn available(self) -> bool {
        self.software || self.hardware
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CodecCapabilityMatrix {
    pub h264: CodecCapabilityDetail,
    pub hevc: CodecCapabilityDetail,
    pub vp8: CodecCapabilityDetail,
    pub vorbis: CodecCapabilityDetail,
    pub vp9: CodecCapabilityDetail,
    pub av1: CodecCapabilityDetail,
    pub opus: CodecCapabilityDetail,
    pub aac: CodecCapabilityDetail,
}

impl CodecCapabilityMatrix {
    pub const fn detail(self, codec: MediaCodec) -> CodecCapabilityDetail {
        match codec {
            MediaCodec::H264 => self.h264,
            MediaCodec::Hevc => self.hevc,
            MediaCodec::Vp8 => self.vp8,
            MediaCodec::Vorbis => self.vorbis,
            MediaCodec::Vp9 => self.vp9,
            MediaCodec::Av1 => self.av1,
            MediaCodec::Opus => self.opus,
            MediaCodec::Aac => self.aac,
        }
    }

    pub const fn summary(self) -> CodecCapabilities {
        CodecCapabilities {
            h264: self.h264.available(),
            hevc: self.hevc.available(),
            vp8: self.vp8.available(),
            vorbis: self.vorbis.available(),
            vp9: self.vp9.available(),
            av1: self.av1.available(),
            opus: self.opus.available(),
            aac: self.aac.available(),
        }
    }

    pub const fn from_software(caps: CodecCapabilities) -> Self {
        Self {
            h264: CodecCapabilityDetail {
                software: caps.h264,
                hardware: false,
            },
            hevc: CodecCapabilityDetail {
                software: caps.hevc,
                hardware: false,
            },
            vp8: CodecCapabilityDetail {
                software: caps.vp8,
                hardware: false,
            },
            vorbis: CodecCapabilityDetail {
                software: caps.vorbis,
                hardware: false,
            },
            vp9: CodecCapabilityDetail {
                software: caps.vp9,
                hardware: false,
            },
            av1: CodecCapabilityDetail {
                software: caps.av1,
                hardware: false,
            },
            opus: CodecCapabilityDetail {
                software: caps.opus,
                hardware: false,
            },
            aac: CodecCapabilityDetail {
                software: caps.aac,
                hardware: false,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodedChunkKind {
    Key,
    Delta,
}

#[derive(Clone)]
pub struct EncodedVideoChunk {
    pub kind: EncodedChunkKind,
    // presentation timestamp in microseconds per webcodecs
    pub timestamp_us: i64,
    pub duration_us: Option<u64>,
    pub data: MediaBytes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoDecoderConfig {
    pub codec: String,
    pub coded_width: Option<u32>,
    pub coded_height: Option<u32>,
    pub description: Option<MediaBytes>,
    pub hardware_acceleration: HardwareAcceleration,
    pub optimize_for_latency: bool,
}

impl VideoDecoderConfig {
    pub fn new(codec: impl Into<String>) -> Self {
        Self {
            codec: codec.into(),
            coded_width: None,
            coded_height: None,
            description: None,
            hardware_acceleration: HardwareAcceleration::NoPreference,
            optimize_for_latency: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoDecoderSupport {
    pub supported: bool,
    pub codec: Option<MediaCodec>,
    pub hardware_accelerated: bool,
    pub config: VideoDecoderConfig,
}

const MAX_WEBCODECS_DIM: u32 = 16_384;
const MAX_WEBCODECS_PIXELS: u64 = 64 * 1024 * 1024;
const MAX_WEBCODECS_CHUNK_BYTES: usize = 32 * 1024 * 1024;
const MAX_WEBCODECS_DESCRIPTION_BYTES: usize = 1024 * 1024;
const MAX_WEBCODECS_QUEUE_DEPTH: usize = 64;
const MIN_WEBCODECS_AUDIO_RATE: u32 = 3_000;
const MAX_WEBCODECS_AUDIO_RATE: u32 = 768_000;
const MAX_WEBCODECS_AUDIO_CHANNELS: u32 = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioSampleFormat {
    #[default]
    F32,
    F32Planar,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDecoderConfig {
    pub codec: String,
    pub sample_rate: u32,
    pub number_of_channels: u32,
    pub description: Option<MediaBytes>,
}

impl AudioDecoderConfig {
    pub fn new(codec: impl Into<String>, sample_rate: u32, number_of_channels: u32) -> Self {
        Self {
            codec: codec.into(),
            sample_rate,
            number_of_channels,
            description: None,
        }
    }

    // xiph lacing stores lengths for the first two headers, the third takes the rest
    pub fn vorbis_headers(&self) -> Option<[&[u8]; 3]> {
        let desc = self.description.as_deref()?;
        if desc.len() > MAX_WEBCODECS_DESCRIPTION_BYTES {
            return None;
        }
        let mut data = desc.strip_prefix(&[2])?;
        let mut sizes = [0usize; 2];
        for size in &mut sizes {
            loop {
                let (&n, rest) = data.split_first()?;
                data = rest;
                *size += n as usize;
                if n != 255 {
                    break;
                }
            }
        }
        let (id, rest) = data.split_at_checked(sizes[0])?;
        let (comments, setup) = rest.split_at_checked(sizes[1])?;
        if id.len() != 30
            || !id.starts_with(b"\x01vorbis\0\0\0\0")
            || u32::from(id[11]) != self.number_of_channels
            || u32::from_le_bytes(id[12..16].try_into().ok()?) != self.sample_rate
            || self.sample_rate == 0
            || self.number_of_channels == 0
            || !(6..=13).contains(&(id[28] >> 4))
            || !(6..=(id[28] >> 4)).contains(&(id[28] & 15))
            || id[29] & 1 == 0
            || comments.len() < 16
            || !comments.starts_with(b"\x03vorbis")
            || setup.len() < 8
            || !setup.starts_with(b"\x05vorbis")
        {
            return None;
        }
        Some([id, comments, setup])
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDecoderSupport {
    pub supported: bool,
    pub codec: Option<MediaCodec>,
    pub config: AudioDecoderConfig,
}

#[derive(Clone)]
pub struct EncodedAudioChunk {
    pub kind: EncodedChunkKind,
    // presentation timestamp in microseconds per webcodecs
    pub timestamp_us: i64,
    pub duration_us: Option<u64>,
    pub data: MediaBytes,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecodedAudioData {
    pub timestamp_us: i64,
    pub duration_us: u64,
    pub sample_rate: u32,
    pub number_of_channels: u32,
    pub number_of_frames: u32,
    pub format: AudioSampleFormat,
    // interleaved f32 pcm samples when format is f32, or channel-major when planar
    pub samples: Vec<f32>,
}

impl DecodedAudioData {
    pub fn from_interleaved(
        timestamp_us: i64,
        sample_rate: u32,
        number_of_channels: u32,
        samples: Vec<f32>,
    ) -> Self {
        let channels = number_of_channels.max(1);
        let frames = (samples.len() / channels as usize) as u32;
        let duration_us = if sample_rate > 0 {
            (u64::from(frames) * 1_000_000) / u64::from(sample_rate)
        } else {
            0
        };
        Self {
            timestamp_us,
            duration_us,
            sample_rate,
            number_of_channels: channels,
            number_of_frames: frames,
            format: AudioSampleFormat::F32,
            samples,
        }
    }

    pub fn allocation_size(&self) -> usize {
        self.samples
            .len()
            .saturating_mul(std::mem::size_of::<f32>())
    }

    // copies one deinterleaved channel into dst per webcodecs audio data copy rules
    pub fn copy_to_channel(&self, channel: usize, dst: &mut [f32]) -> Result<usize, String> {
        let channels = self.number_of_channels as usize;
        let frames = self.number_of_frames as usize;
        if channel >= channels {
            return Err(format!(
                "audio channel index {channel} out of bounds for {channels} channels"
            ));
        }
        if dst.len() < frames {
            return Err(format!(
                "audio copy destination length {} is smaller than {frames} frames",
                dst.len()
            ));
        }
        match self.format {
            AudioSampleFormat::F32 => {
                for (frame_idx, slot) in dst.iter_mut().take(frames).enumerate() {
                    let src_idx = frame_idx * channels + channel;
                    *slot = self.samples.get(src_idx).copied().unwrap_or(0.0);
                }
            }
            AudioSampleFormat::F32Planar => {
                let start = channel * frames;
                let end = (start + frames).min(self.samples.len());
                let count = end.saturating_sub(start);
                dst[..count].copy_from_slice(&self.samples[start..end]);
                if count < frames {
                    dst[count..frames].fill(0.0);
                }
            }
        }
        Ok(frames)
    }

    pub fn to_audio_chunk(&self) -> AudioChunk {
        let channels = self.number_of_channels.max(1) as usize;
        let frames = self.number_of_frames as usize;
        let samples = match self.format {
            AudioSampleFormat::F32 => self.samples.clone(),
            AudioSampleFormat::F32Planar => {
                let mut interleaved = vec![0.0f32; frames * channels];
                for ch in 0..channels {
                    let base = ch * frames;
                    for frame in 0..frames {
                        interleaved[frame * channels + ch] =
                            self.samples.get(base + frame).copied().unwrap_or(0.0);
                    }
                }
                interleaved
            }
        };
        AudioChunk {
            time: self.timestamp_us as f64 / 1_000_000.0,
            samples,
        }
    }
}

pub trait AudioPacketDecoder: Send {
    fn decode(&mut self, chunk: &EncodedAudioChunk) -> Result<Vec<DecodedAudioData>, String>;
    fn flush(&mut self) -> Result<Vec<DecodedAudioData>, String>;
    fn reset(&mut self) -> Result<(), String>;
}

// evaluates a webcodecs audio decoder config against probed codec capabilities
pub fn check_audio_decoder_support(
    config: &AudioDecoderConfig,
    matrix: CodecCapabilityMatrix,
) -> AudioDecoderSupport {
    let trimmed = config.codec.trim().to_string();
    let normalized = AudioDecoderConfig {
        codec: trimmed.clone(),
        sample_rate: config.sample_rate,
        number_of_channels: config.number_of_channels,
        description: config.description.clone(),
    };
    let rate_ok =
        (MIN_WEBCODECS_AUDIO_RATE..=MAX_WEBCODECS_AUDIO_RATE).contains(&normalized.sample_rate);
    let channels_ok = (1..=MAX_WEBCODECS_AUDIO_CHANNELS).contains(&normalized.number_of_channels);
    let desc_ok = normalized
        .description
        .as_ref()
        .is_none_or(|d| d.len() <= MAX_WEBCODECS_DESCRIPTION_BYTES);
    let codec = MediaCodec::from_rfc6381(&trimmed).filter(|codec| codec.is_audio());
    let Some(codec) = codec.filter(|&c| {
        rate_ok
            && channels_ok
            && desc_ok
            && (c != MediaCodec::Vorbis || normalized.vorbis_headers().is_some())
    }) else {
        return AudioDecoderSupport {
            supported: false,
            codec: None,
            config: normalized,
        };
    };
    let supported = matrix.detail(codec).available();
    AudioDecoderSupport {
        supported,
        codec: Some(codec),
        config: normalized,
    }
}

// evaluates a webcodecs video decoder config against probed sw/hw codec capabilities
pub fn check_video_decoder_support(
    config: &VideoDecoderConfig,
    matrix: CodecCapabilityMatrix,
) -> VideoDecoderSupport {
    let trimmed = config.codec.trim().to_string();
    let normalized = VideoDecoderConfig {
        codec: trimmed.clone(),
        coded_width: config.coded_width,
        coded_height: config.coded_height,
        description: config.description.clone(),
        hardware_acceleration: config.hardware_acceleration,
        optimize_for_latency: config.optimize_for_latency,
    };
    let dims_ok = normalized
        .coded_width
        .is_none_or(|w| (1..=MAX_WEBCODECS_DIM).contains(&w))
        && normalized
            .coded_height
            .is_none_or(|h| (1..=MAX_WEBCODECS_DIM).contains(&h))
        && match (normalized.coded_width, normalized.coded_height) {
            (Some(w), Some(h)) => u64::from(w) * u64::from(h) <= MAX_WEBCODECS_PIXELS,
            _ => true,
        };
    let desc_ok = normalized
        .description
        .as_ref()
        .is_none_or(|d| d.len() <= MAX_WEBCODECS_DESCRIPTION_BYTES);
    let codec = MediaCodec::from_rfc6381(&trimmed).filter(|codec| codec.is_video());
    let Some(codec) = codec.filter(|_| dims_ok && desc_ok) else {
        return VideoDecoderSupport {
            supported: false,
            codec: None,
            hardware_accelerated: false,
            config: normalized,
        };
    };
    let detail = matrix.detail(codec);
    let supported = detail.available();
    let hardware_accelerated = if !supported {
        false
    } else {
        match normalized.hardware_acceleration {
            HardwareAcceleration::PreferSoftware => !detail.software && detail.hardware,
            HardwareAcceleration::PreferHardware | HardwareAcceleration::NoPreference => {
                detail.hardware
            }
        }
    };
    VideoDecoderSupport {
        supported,
        codec: Some(codec),
        hardware_accelerated,
        config: normalized,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecoderQueueState {
    Unconfigured,
    Configured,
    Closed,
}

pub struct DecodedVideoFrame {
    pub timestamp_us: i64,
    pub duration_us: Option<u64>,
    pub frame: VideoFrame,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecoderQueueMetrics {
    pub decode_queue_size: usize,
    pub output_queue_size: usize,
    pub decoded_frames: u64,
    pub dropped_on_reset: u64,
    pub hardware_accelerated: bool,
}

pub trait VideoPacketDecoder: Send {
    fn decode(&mut self, chunk: &EncodedVideoChunk) -> Result<Vec<DecodedVideoFrame>, String>;
    fn flush(&mut self) -> Result<Vec<DecodedVideoFrame>, String>;
    fn reset(&mut self) -> Result<(), String>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CodecCapabilities {
    pub h264: bool,
    pub hevc: bool,
    pub vp8: bool,
    pub vorbis: bool,
    pub vp9: bool,
    pub av1: bool,
    pub opus: bool,
    pub aac: bool,
}

impl CodecCapabilities {
    pub fn supports(self, codec: MediaCodec) -> bool {
        match codec {
            MediaCodec::H264 => self.h264,
            MediaCodec::Hevc => self.hevc,
            MediaCodec::Vp8 => self.vp8,
            MediaCodec::Vorbis => self.vorbis,
            MediaCodec::Vp9 => self.vp9,
            MediaCodec::Av1 => self.av1,
            MediaCodec::Opus => self.opus,
            MediaCodec::Aac => self.aac,
        }
    }
}

fn codec_allowed_in_container(essence: &str, codec: MediaCodec) -> bool {
    let lower = essence.to_ascii_lowercase();
    match lower.as_str() {
        "video/mp4" => !matches!(codec, MediaCodec::Vp8 | MediaCodec::Vorbis),
        "video/x-matroska" => true,
        "audio/mp4" | "audio/x-m4a" => matches!(codec, MediaCodec::Aac | MediaCodec::Opus),
        "video/webm" => matches!(
            codec,
            MediaCodec::Vp8
                | MediaCodec::Vp9
                | MediaCodec::Av1
                | MediaCodec::Opus
                | MediaCodec::Vorbis
        ),
        "audio/webm" => matches!(codec, MediaCodec::Opus | MediaCodec::Vorbis),
        "video/ogg" | "audio/ogg" | "application/ogg" => {
            matches!(codec, MediaCodec::Opus | MediaCodec::Vorbis)
        }
        "audio/aac" => matches!(codec, MediaCodec::Aac),
        _ => false,
    }
}

// answers html can-play-type using container support plus probed codec capabilities
pub fn can_play_mime(
    mime_type: &str,
    containers: &[&str],
    caps: CodecCapabilities,
) -> &'static str {
    can_play_mime_with(mime_type, containers, |codec| caps.supports(codec))
}

pub fn can_play_mime_with(
    mime_type: &str,
    containers: &[&str],
    supports: impl Fn(MediaCodec) -> bool,
) -> &'static str {
    let essence = mime_type.split(';').next().unwrap_or_default().trim();
    if !containers
        .iter()
        .any(|known| known.eq_ignore_ascii_case(essence))
    {
        return "";
    }
    let Some(unquoted) = mime_codecs(mime_type) else {
        return "maybe";
    };
    if unquoted.is_empty() {
        return "";
    }
    // every host reads mp3 files, and only here does a type name the codec beside them
    let mp3 = ["audio/mpeg", "audio/mp3", "audio/x-mp3"]
        .iter()
        .any(|known| known.eq_ignore_ascii_case(essence));
    for token in unquoted.split(',') {
        if mp3
            && ["mp3", "mp4a.69", "mp4a.6b"]
                .iter()
                .any(|known| known.eq_ignore_ascii_case(token.trim()))
        {
            continue;
        }
        let Some(codec) = MediaCodec::from_rfc6381(token) else {
            return "";
        };
        if !codec_allowed_in_container(essence, codec) || !supports(codec) {
            return "";
        }
    }
    "probably"
}

pub(crate) fn mime_codecs(mime_type: &str) -> Option<&str> {
    let value = mime_type.split(';').skip(1).find_map(|param| {
        let (key, value) = param.split_once('=')?;
        key.trim()
            .eq_ignore_ascii_case("codecs")
            .then(|| value.trim())
    })?;
    Some(
        value
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(value)
            .trim(),
    )
}

pub trait MediaDecoder: Send + Sync {
    fn open(&self, source: &MediaSource) -> Result<Box<dyn VideoReader>, String>;

    // the source's sound; a WAVE file of PCM or a FLAC file never reaches here, the engine reads it itself
    fn open_audio(&self, _source: &MediaSource) -> Result<Box<dyn AudioReader>, String> {
        Err("the decoder plays no sound".to_string())
    }

    // probed decoder availability for standard modern web audio and video codecs
    fn codec_capabilities(&self) -> CodecCapabilities {
        CodecCapabilities::default()
    }

    // probed software and hardware decoder matrix for webcodecs capability queries
    fn codec_capability_matrix(&self) -> CodecCapabilityMatrix {
        CodecCapabilityMatrix::from_software(self.codec_capabilities())
    }

    // evaluates a webcodecs video decoder config without mutating any active decoder
    fn is_video_config_supported(&self, config: &VideoDecoderConfig) -> VideoDecoderSupport {
        check_video_decoder_support(config, self.codec_capability_matrix())
    }

    // opens a packet-level video decoder for webcodecs-style chunk submission
    fn open_video_decoder(
        &self,
        _config: &VideoDecoderConfig,
    ) -> Result<Box<dyn VideoPacketDecoder>, String> {
        Err("packet video decoding is not supported by this decoder".to_string())
    }

    // opens one for frames that are only shown, which may stay on the gpu as surfaces
    fn open_playback_decoder(
        &self,
        config: &VideoDecoderConfig,
    ) -> Result<Box<dyn VideoPacketDecoder>, String> {
        self.open_video_decoder(config)
    }

    // evaluates a webcodecs audio decoder config without mutating any active decoder
    fn is_audio_config_supported(&self, config: &AudioDecoderConfig) -> AudioDecoderSupport {
        check_audio_decoder_support(config, self.codec_capability_matrix())
    }

    // opens a packet-level audio decoder for webcodecs-style chunk submission
    fn open_audio_decoder(
        &self,
        _config: &AudioDecoderConfig,
    ) -> Result<Box<dyn AudioPacketDecoder>, String> {
        Err("packet audio decoding is not supported by this decoder".to_string())
    }

    // "probably", "maybe" or "", as canPlayType answers for a MIME type
    fn can_play(&self, _mime_type: &str) -> &'static str {
        ""
    }
}

enum DecoderCommand {
    Configure {
        epoch: u64,
        config: VideoDecoderConfig,
    },
    Decode {
        epoch: u64,
        chunk: EncodedVideoChunk,
    },
    Flush {
        epoch: u64,
        token: u64,
    },
    Reset,
}

struct QueueInner {
    state: DecoderQueueState,
    epoch: u64,
    requires_keyframe: bool,
    hardware_accelerated: bool,
    commands: VecDeque<DecoderCommand>,
    pending_decodes: usize,
    outputs: VecDeque<DecodedVideoFrame>,
    next_flush_token: u64,
    completed_flush: u64,
    decoded_frames: u64,
    dropped_on_reset: u64,
    error: Option<String>,
    closed: bool,
}

impl Default for QueueInner {
    fn default() -> Self {
        Self {
            state: DecoderQueueState::Unconfigured,
            epoch: 0,
            requires_keyframe: true,
            hardware_accelerated: false,
            commands: VecDeque::new(),
            pending_decodes: 0,
            outputs: VecDeque::new(),
            next_flush_token: 1,
            completed_flush: 0,
            decoded_frames: 0,
            dropped_on_reset: 0,
            error: None,
            closed: false,
        }
    }
}

struct QueueShared {
    inner: Mutex<QueueInner>,
    changed: Condvar,
}

impl QueueShared {
    fn lock(&self) -> MutexGuard<'_, QueueInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

// webcodecs-ready asynchronous host frame-decoder queue with w3c codec state machine
pub struct VideoDecoderQueue {
    decoder: Arc<dyn MediaDecoder>,
    shared: Arc<QueueShared>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl VideoDecoderQueue {
    pub fn new(decoder: Arc<dyn MediaDecoder>, waker: Option<Waker>) -> Self {
        let shared = Arc::new(QueueShared {
            inner: Mutex::default(),
            changed: Condvar::new(),
        });
        let worker_decoder = decoder.clone();
        let worker_shared = shared.clone();
        let handle = match std::thread::Builder::new()
            .name("ceri-webcodecs".into())
            .spawn(move || run_video_decoder_worker(&*worker_decoder, &worker_shared, &waker))
        {
            Ok(handle) => Some(handle),
            Err(error) => {
                let mut inner = shared.lock();
                inner.state = DecoderQueueState::Closed;
                inner.closed = true;
                inner.error = Some(error.to_string());
                None
            }
        };
        Self {
            decoder,
            shared,
            worker: Mutex::new(handle),
        }
    }

    pub fn is_config_supported(&self, config: &VideoDecoderConfig) -> VideoDecoderSupport {
        self.decoder.is_video_config_supported(config)
    }

    pub fn state(&self) -> DecoderQueueState {
        self.shared.lock().state
    }

    pub fn decode_queue_size(&self) -> usize {
        self.shared.lock().pending_decodes
    }

    pub fn metrics(&self) -> DecoderQueueMetrics {
        let inner = self.shared.lock();
        DecoderQueueMetrics {
            decode_queue_size: inner.pending_decodes,
            output_queue_size: inner.outputs.len(),
            decoded_frames: inner.decoded_frames,
            dropped_on_reset: inner.dropped_on_reset,
            hardware_accelerated: inner.hardware_accelerated,
        }
    }

    pub fn configure(&self, config: VideoDecoderConfig) -> Result<(), String> {
        let support = self.decoder.is_video_config_supported(&config);
        let mut inner = self.shared.lock();
        if inner.state == DecoderQueueState::Closed {
            return Err("video decoder is closed".to_string());
        }
        if !support.supported {
            return Err(format!(
                "unsupported video decoder config: {}",
                config.codec
            ));
        }
        inner.state = DecoderQueueState::Configured;
        inner.requires_keyframe = true;
        inner.hardware_accelerated = support.hardware_accelerated;
        let epoch = inner.epoch;
        inner.commands.push_back(DecoderCommand::Configure {
            epoch,
            config: support.config,
        });
        self.shared.changed.notify_all();
        Ok(())
    }

    pub fn decode(&self, chunk: EncodedVideoChunk) -> Result<(), String> {
        if chunk.data.is_empty() {
            return Err("encoded video chunk data must not be empty".to_string());
        }
        if chunk.data.len() > MAX_WEBCODECS_CHUNK_BYTES {
            return Err(format!(
                "encoded video chunk size {} exceeds {} byte limit",
                chunk.data.len(),
                MAX_WEBCODECS_CHUNK_BYTES
            ));
        }
        let mut inner = self.shared.lock();
        if inner.state != DecoderQueueState::Configured {
            return Err("video decoder must be configured before decode".to_string());
        }
        if inner.requires_keyframe {
            if chunk.kind != EncodedChunkKind::Key {
                return Err(
                    "first encoded chunk after configure, reset, or flush must be a keyframe"
                        .to_string(),
                );
            }
            inner.requires_keyframe = false;
        }
        if inner.pending_decodes >= MAX_WEBCODECS_QUEUE_DEPTH {
            return Err("video decoder queue is full".to_string());
        }
        let epoch = inner.epoch;
        inner.pending_decodes += 1;
        inner
            .commands
            .push_back(DecoderCommand::Decode { epoch, chunk });
        self.shared.changed.notify_all();
        Ok(())
    }

    pub fn flush(&self) -> Result<u64, String> {
        let mut inner = self.shared.lock();
        if inner.state != DecoderQueueState::Configured {
            return Err("video decoder must be configured before flush".to_string());
        }
        let token = inner.next_flush_token;
        inner.next_flush_token = inner.next_flush_token.saturating_add(1);
        inner.requires_keyframe = true;
        let epoch = inner.epoch;
        inner
            .commands
            .push_back(DecoderCommand::Flush { epoch, token });
        self.shared.changed.notify_all();
        Ok(token)
    }

    pub fn wait_flush(&self, token: u64, timeout: std::time::Duration) -> Result<(), String> {
        let deadline = std::time::Instant::now() + timeout;
        let mut inner = self.shared.lock();
        let start_epoch = inner.epoch;
        loop {
            if let Some(error) = &inner.error {
                return Err(error.clone());
            }
            if inner.completed_flush >= token {
                return Ok(());
            }
            if inner.state == DecoderQueueState::Closed {
                return Err("video decoder closed during flush".to_string());
            }
            if inner.epoch != start_epoch {
                return Err("video decoder was reset during flush".to_string());
            }
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return Err("video decoder flush timed out".to_string());
            };
            let (guard, timed_out) = self
                .shared
                .changed
                .wait_timeout(inner, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            inner = guard;
            if timed_out.timed_out() && inner.completed_flush < token {
                if let Some(error) = &inner.error {
                    return Err(error.clone());
                }
                return Err("video decoder flush timed out".to_string());
            }
        }
    }

    pub fn reset(&self) -> Result<(), String> {
        let mut inner = self.shared.lock();
        if inner.state == DecoderQueueState::Closed {
            return Err("video decoder is closed".to_string());
        }
        inner.epoch = inner.epoch.wrapping_add(1);
        inner.state = DecoderQueueState::Unconfigured;
        inner.requires_keyframe = true;
        inner.dropped_on_reset = inner
            .dropped_on_reset
            .saturating_add((inner.pending_decodes + inner.outputs.len()) as u64);
        inner.pending_decodes = 0;
        inner.outputs.clear();
        inner.commands.clear();
        inner.commands.push_back(DecoderCommand::Reset);
        self.shared.changed.notify_all();
        Ok(())
    }

    pub fn close(&self) {
        let mut inner = self.shared.lock();
        inner.epoch = inner.epoch.wrapping_add(1);
        inner.state = DecoderQueueState::Closed;
        inner.closed = true;
        inner.pending_decodes = 0;
        inner.outputs.clear();
        inner.commands.clear();
        self.shared.changed.notify_all();
    }

    pub fn take_frame(&self) -> Option<DecodedVideoFrame> {
        self.shared.lock().outputs.pop_front()
    }

    pub fn drain_frames(&self) -> Vec<DecodedVideoFrame> {
        self.shared.lock().outputs.drain(..).collect()
    }

    pub fn take_error(&self) -> Option<String> {
        self.shared.lock().error.take()
    }
}

impl Drop for VideoDecoderQueue {
    fn drop(&mut self) {
        self.close();
        if let Some(handle) = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

fn run_video_decoder_worker(
    decoder: &dyn MediaDecoder,
    shared: &QueueShared,
    waker: &Option<Waker>,
) {
    let wake = || {
        if let Some(waker) = waker {
            waker();
        }
    };
    let mut active: Option<Box<dyn VideoPacketDecoder>> = None;
    loop {
        let command = {
            let mut inner = shared.lock();
            while !inner.closed && inner.commands.is_empty() {
                inner = shared
                    .changed
                    .wait(inner)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if inner.closed {
                return;
            }
            inner.commands.pop_front()
        };
        let Some(command) = command else {
            continue;
        };
        match command {
            DecoderCommand::Configure { epoch, config } => {
                if shared.lock().epoch != epoch {
                    continue;
                }
                let opened = decoder.open_video_decoder(&config);
                let mut inner = shared.lock();
                if inner.closed {
                    return;
                }
                if inner.epoch != epoch {
                    continue;
                }
                match opened {
                    Ok(packet_decoder) => active = Some(packet_decoder),
                    Err(error) => {
                        fail_decoder_queue(&mut inner, error);
                        drop(inner);
                        wake();
                        shared.changed.notify_all();
                        return;
                    }
                }
            }
            DecoderCommand::Decode { epoch, chunk } => {
                if shared.lock().epoch != epoch {
                    continue;
                }
                let decoded = match active.as_mut() {
                    Some(packet_decoder) => packet_decoder.decode(&chunk),
                    None => Err("video decoder is not configured".to_string()),
                };
                let mut inner = shared.lock();
                if inner.closed {
                    return;
                }
                if inner.epoch != epoch {
                    if let Ok(frames) = decoded {
                        inner.dropped_on_reset =
                            inner.dropped_on_reset.saturating_add(frames.len() as u64);
                    }
                    continue;
                }
                inner.pending_decodes = inner.pending_decodes.saturating_sub(1);
                match decoded {
                    Ok(frames) => {
                        let produced = frames.len() as u64;
                        inner.decoded_frames = inner.decoded_frames.saturating_add(produced);
                        inner.outputs.extend(frames);
                        drop(inner);
                        if produced > 0 {
                            wake();
                        }
                        shared.changed.notify_all();
                    }
                    Err(error) => {
                        fail_decoder_queue(&mut inner, error);
                        drop(inner);
                        wake();
                        shared.changed.notify_all();
                        return;
                    }
                }
            }
            DecoderCommand::Flush { epoch, token } => {
                if shared.lock().epoch != epoch {
                    continue;
                }
                let flushed = match active.as_mut() {
                    Some(packet_decoder) => packet_decoder.flush(),
                    None => Ok(Vec::new()),
                };
                let mut inner = shared.lock();
                if inner.closed {
                    return;
                }
                if inner.epoch != epoch {
                    if let Ok(frames) = flushed {
                        inner.dropped_on_reset =
                            inner.dropped_on_reset.saturating_add(frames.len() as u64);
                    }
                    continue;
                }
                match flushed {
                    Ok(frames) => {
                        inner.decoded_frames =
                            inner.decoded_frames.saturating_add(frames.len() as u64);
                        inner.outputs.extend(frames);
                        drop(inner);
                        // run waker before publishing completed_flush so wait_flush callers see prior wakes
                        wake();
                        let mut inner = shared.lock();
                        if inner.closed {
                            return;
                        }
                        if inner.epoch == epoch {
                            inner.completed_flush = inner.completed_flush.max(token);
                            shared.changed.notify_all();
                        }
                    }
                    Err(error) => {
                        fail_decoder_queue(&mut inner, error);
                        drop(inner);
                        wake();
                        shared.changed.notify_all();
                        return;
                    }
                }
            }
            DecoderCommand::Reset => {
                if let Some(packet_decoder) = active.as_mut() {
                    let _ = packet_decoder.reset();
                }
                active = None;
            }
        }
    }
}

fn fail_decoder_queue(inner: &mut QueueInner, error: String) {
    inner.error = Some(error);
    inner.state = DecoderQueueState::Closed;
    inner.closed = true;
    inner.pending_decodes = 0;
    inner.commands.clear();
}

enum AudioDecoderCommand {
    Configure {
        epoch: u64,
        config: AudioDecoderConfig,
    },
    Decode {
        epoch: u64,
        chunk: EncodedAudioChunk,
    },
    Flush {
        epoch: u64,
        token: u64,
    },
    Reset,
}

struct AudioQueueInner {
    state: DecoderQueueState,
    epoch: u64,
    requires_keyframe: bool,
    commands: VecDeque<AudioDecoderCommand>,
    pending_decodes: usize,
    outputs: VecDeque<DecodedAudioData>,
    next_flush_token: u64,
    completed_flush: u64,
    decoded_frames: u64,
    dropped_on_reset: u64,
    error: Option<String>,
    closed: bool,
}

impl Default for AudioQueueInner {
    fn default() -> Self {
        Self {
            state: DecoderQueueState::Unconfigured,
            epoch: 0,
            requires_keyframe: true,
            commands: VecDeque::new(),
            pending_decodes: 0,
            outputs: VecDeque::new(),
            next_flush_token: 1,
            completed_flush: 0,
            decoded_frames: 0,
            dropped_on_reset: 0,
            error: None,
            closed: false,
        }
    }
}

struct AudioQueueShared {
    inner: Mutex<AudioQueueInner>,
    changed: Condvar,
}

impl AudioQueueShared {
    fn lock(&self) -> MutexGuard<'_, AudioQueueInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

// webcodecs-ready asynchronous host audio-decoder queue with w3c codec state machine
pub struct AudioDecoderQueue {
    decoder: Arc<dyn MediaDecoder>,
    shared: Arc<AudioQueueShared>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl AudioDecoderQueue {
    pub fn new(decoder: Arc<dyn MediaDecoder>, waker: Option<Waker>) -> Self {
        let shared = Arc::new(AudioQueueShared {
            inner: Mutex::default(),
            changed: Condvar::new(),
        });
        let worker_decoder = decoder.clone();
        let worker_shared = shared.clone();
        let handle = match std::thread::Builder::new()
            .name("ceri-webcodecs-audio".into())
            .spawn(move || run_audio_decoder_worker(&*worker_decoder, &worker_shared, &waker))
        {
            Ok(handle) => Some(handle),
            Err(error) => {
                let mut inner = shared.lock();
                inner.state = DecoderQueueState::Closed;
                inner.closed = true;
                inner.error = Some(error.to_string());
                None
            }
        };
        Self {
            decoder,
            shared,
            worker: Mutex::new(handle),
        }
    }

    pub fn is_config_supported(&self, config: &AudioDecoderConfig) -> AudioDecoderSupport {
        self.decoder.is_audio_config_supported(config)
    }

    pub fn state(&self) -> DecoderQueueState {
        self.shared.lock().state
    }

    pub fn decode_queue_size(&self) -> usize {
        self.shared.lock().pending_decodes
    }

    pub fn metrics(&self) -> DecoderQueueMetrics {
        let inner = self.shared.lock();
        DecoderQueueMetrics {
            decode_queue_size: inner.pending_decodes,
            output_queue_size: inner.outputs.len(),
            decoded_frames: inner.decoded_frames,
            dropped_on_reset: inner.dropped_on_reset,
            hardware_accelerated: false,
        }
    }

    pub fn configure(&self, config: AudioDecoderConfig) -> Result<(), String> {
        let support = self.decoder.is_audio_config_supported(&config);
        let mut inner = self.shared.lock();
        if inner.state == DecoderQueueState::Closed {
            return Err("audio decoder is closed".to_string());
        }
        if !support.supported {
            return Err(format!(
                "unsupported audio decoder config: {}",
                config.codec
            ));
        }
        inner.state = DecoderQueueState::Configured;
        inner.requires_keyframe = true;
        let epoch = inner.epoch;
        inner.commands.push_back(AudioDecoderCommand::Configure {
            epoch,
            config: support.config,
        });
        self.shared.changed.notify_all();
        Ok(())
    }

    pub fn decode(&self, chunk: EncodedAudioChunk) -> Result<(), String> {
        if chunk.data.is_empty() {
            return Err("encoded audio chunk data must not be empty".to_string());
        }
        if chunk.data.len() > MAX_WEBCODECS_CHUNK_BYTES {
            return Err(format!(
                "encoded audio chunk size {} exceeds {} byte limit",
                chunk.data.len(),
                MAX_WEBCODECS_CHUNK_BYTES
            ));
        }
        let mut inner = self.shared.lock();
        if inner.state != DecoderQueueState::Configured {
            return Err("audio decoder must be configured before decode".to_string());
        }
        if inner.requires_keyframe {
            if chunk.kind != EncodedChunkKind::Key {
                return Err(
                    "first encoded audio chunk after configure, reset, or flush must be a keyframe"
                        .to_string(),
                );
            }
            inner.requires_keyframe = false;
        }
        if inner.pending_decodes >= MAX_WEBCODECS_QUEUE_DEPTH {
            return Err("audio decoder queue is full".to_string());
        }
        let epoch = inner.epoch;
        inner.pending_decodes += 1;
        inner
            .commands
            .push_back(AudioDecoderCommand::Decode { epoch, chunk });
        self.shared.changed.notify_all();
        Ok(())
    }

    pub fn flush(&self) -> Result<u64, String> {
        let mut inner = self.shared.lock();
        if inner.state != DecoderQueueState::Configured {
            return Err("audio decoder must be configured before flush".to_string());
        }
        let token = inner.next_flush_token;
        inner.next_flush_token = inner.next_flush_token.saturating_add(1);
        inner.requires_keyframe = true;
        let epoch = inner.epoch;
        inner
            .commands
            .push_back(AudioDecoderCommand::Flush { epoch, token });
        self.shared.changed.notify_all();
        Ok(token)
    }

    pub fn wait_flush(&self, token: u64, timeout: std::time::Duration) -> Result<(), String> {
        let deadline = std::time::Instant::now() + timeout;
        let mut inner = self.shared.lock();
        let start_epoch = inner.epoch;
        loop {
            if let Some(error) = &inner.error {
                return Err(error.clone());
            }
            if inner.completed_flush >= token {
                return Ok(());
            }
            if inner.state == DecoderQueueState::Closed {
                return Err("audio decoder closed during flush".to_string());
            }
            if inner.epoch != start_epoch {
                return Err("audio decoder was reset during flush".to_string());
            }
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return Err("audio decoder flush timed out".to_string());
            };
            let (guard, timed_out) = self
                .shared
                .changed
                .wait_timeout(inner, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            inner = guard;
            if timed_out.timed_out() && inner.completed_flush < token {
                if let Some(error) = &inner.error {
                    return Err(error.clone());
                }
                return Err("audio decoder flush timed out".to_string());
            }
        }
    }

    pub fn reset(&self) -> Result<(), String> {
        let mut inner = self.shared.lock();
        if inner.state == DecoderQueueState::Closed {
            return Err("audio decoder is closed".to_string());
        }
        inner.epoch = inner.epoch.wrapping_add(1);
        inner.state = DecoderQueueState::Unconfigured;
        inner.requires_keyframe = true;
        inner.dropped_on_reset = inner
            .dropped_on_reset
            .saturating_add((inner.pending_decodes + inner.outputs.len()) as u64);
        inner.pending_decodes = 0;
        inner.outputs.clear();
        inner.commands.clear();
        inner.commands.push_back(AudioDecoderCommand::Reset);
        self.shared.changed.notify_all();
        Ok(())
    }

    pub fn close(&self) {
        let mut inner = self.shared.lock();
        inner.epoch = inner.epoch.wrapping_add(1);
        inner.state = DecoderQueueState::Closed;
        inner.closed = true;
        inner.pending_decodes = 0;
        inner.outputs.clear();
        inner.commands.clear();
        self.shared.changed.notify_all();
    }

    pub fn take_data(&self) -> Option<DecodedAudioData> {
        self.shared.lock().outputs.pop_front()
    }

    pub fn drain_data(&self) -> Vec<DecodedAudioData> {
        self.shared.lock().outputs.drain(..).collect()
    }

    pub fn take_error(&self) -> Option<String> {
        self.shared.lock().error.take()
    }
}

impl Drop for AudioDecoderQueue {
    fn drop(&mut self) {
        self.close();
        if let Some(handle) = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

fn run_audio_decoder_worker(
    decoder: &dyn MediaDecoder,
    shared: &AudioQueueShared,
    waker: &Option<Waker>,
) {
    let wake = || {
        if let Some(waker) = waker {
            waker();
        }
    };
    let mut active: Option<Box<dyn AudioPacketDecoder>> = None;
    loop {
        let command = {
            let mut inner = shared.lock();
            while !inner.closed && inner.commands.is_empty() {
                inner = shared
                    .changed
                    .wait(inner)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if inner.closed {
                return;
            }
            inner.commands.pop_front()
        };
        let Some(command) = command else {
            continue;
        };
        match command {
            AudioDecoderCommand::Configure { epoch, config } => {
                if shared.lock().epoch != epoch {
                    continue;
                }
                let opened = decoder.open_audio_decoder(&config);
                let mut inner = shared.lock();
                if inner.closed {
                    return;
                }
                if inner.epoch != epoch {
                    continue;
                }
                match opened {
                    Ok(packet_decoder) => active = Some(packet_decoder),
                    Err(error) => {
                        fail_audio_decoder_queue(&mut inner, error);
                        drop(inner);
                        wake();
                        shared.changed.notify_all();
                        return;
                    }
                }
            }
            AudioDecoderCommand::Decode { epoch, chunk } => {
                if shared.lock().epoch != epoch {
                    continue;
                }
                let decoded = match active.as_mut() {
                    Some(packet_decoder) => packet_decoder.decode(&chunk),
                    None => Err("audio decoder is not configured".to_string()),
                };
                let mut inner = shared.lock();
                if inner.closed {
                    return;
                }
                if inner.epoch != epoch {
                    if let Ok(frames) = decoded {
                        inner.dropped_on_reset =
                            inner.dropped_on_reset.saturating_add(frames.len() as u64);
                    }
                    continue;
                }
                inner.pending_decodes = inner.pending_decodes.saturating_sub(1);
                match decoded {
                    Ok(frames) => {
                        let produced = frames.len() as u64;
                        inner.decoded_frames = inner.decoded_frames.saturating_add(produced);
                        inner.outputs.extend(frames);
                        drop(inner);
                        if produced > 0 {
                            wake();
                        }
                        shared.changed.notify_all();
                    }
                    Err(error) => {
                        fail_audio_decoder_queue(&mut inner, error);
                        drop(inner);
                        wake();
                        shared.changed.notify_all();
                        return;
                    }
                }
            }
            AudioDecoderCommand::Flush { epoch, token } => {
                if shared.lock().epoch != epoch {
                    continue;
                }
                let flushed = match active.as_mut() {
                    Some(packet_decoder) => packet_decoder.flush(),
                    None => Ok(Vec::new()),
                };
                let mut inner = shared.lock();
                if inner.closed {
                    return;
                }
                if inner.epoch != epoch {
                    if let Ok(frames) = flushed {
                        inner.dropped_on_reset =
                            inner.dropped_on_reset.saturating_add(frames.len() as u64);
                    }
                    continue;
                }
                match flushed {
                    Ok(frames) => {
                        inner.decoded_frames =
                            inner.decoded_frames.saturating_add(frames.len() as u64);
                        inner.outputs.extend(frames);
                        drop(inner);
                        wake();
                        let mut inner = shared.lock();
                        if inner.closed {
                            return;
                        }
                        if inner.epoch == epoch {
                            inner.completed_flush = inner.completed_flush.max(token);
                            shared.changed.notify_all();
                        }
                    }
                    Err(error) => {
                        fail_audio_decoder_queue(&mut inner, error);
                        drop(inner);
                        wake();
                        shared.changed.notify_all();
                        return;
                    }
                }
            }
            AudioDecoderCommand::Reset => {
                if let Some(packet_decoder) = active.as_mut() {
                    let _ = packet_decoder.reset();
                }
                active = None;
            }
        }
    }
}

fn fail_audio_decoder_queue(inner: &mut AudioQueueInner, error: String) {
    inner.error = Some(error);
    inner.state = DecoderQueueState::Closed;
    inner.closed = true;
    inner.pending_decodes = 0;
    inner.commands.clear();
}

const MAX_WEBCODECS_BITRATE: u64 = 1_000_000_000;
const MAX_WEBCODECS_AUDIO_BITRATE: u64 = 10_000_000;
const MAX_WEBCODECS_AUDIO_FRAMES: usize = 48_000 * 10;

#[derive(Clone, Debug, PartialEq)]
pub struct VideoEncoderConfig {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub bitrate: Option<u64>,
    pub framerate: Option<f64>,
    pub hardware_acceleration: HardwareAcceleration,
    pub latency_mode_realtime: bool,
}

impl VideoEncoderConfig {
    pub fn new(codec: impl Into<String>, width: u32, height: u32) -> Self {
        Self {
            codec: codec.into(),
            width,
            height,
            bitrate: None,
            framerate: None,
            hardware_acceleration: HardwareAcceleration::NoPreference,
            latency_mode_realtime: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VideoEncoderSupport {
    pub supported: bool,
    pub codec: Option<MediaCodec>,
    pub hardware_accelerated: bool,
    pub config: VideoEncoderConfig,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoEncodeOptions {
    pub key_frame: bool,
}

#[derive(Clone)]
pub struct EncodedVideoPacket {
    pub chunk: EncodedVideoChunk,
    pub decoder_config: Option<VideoDecoderConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioEncoderConfig {
    pub codec: String,
    pub sample_rate: u32,
    pub number_of_channels: u32,
    pub bitrate: Option<u64>,
}

impl AudioEncoderConfig {
    pub fn new(codec: impl Into<String>, sample_rate: u32, number_of_channels: u32) -> Self {
        Self {
            codec: codec.into(),
            sample_rate,
            number_of_channels,
            bitrate: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioEncoderSupport {
    pub supported: bool,
    pub codec: Option<MediaCodec>,
    pub config: AudioEncoderConfig,
}

#[derive(Clone)]
pub struct EncodedAudioPacket {
    pub chunk: EncodedAudioChunk,
    pub decoder_config: Option<AudioDecoderConfig>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderQueueState {
    Unconfigured,
    Configured,
    Closed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncoderQueueMetrics {
    pub encode_queue_size: usize,
    pub output_queue_size: usize,
    pub encoded_chunks: u64,
    pub dropped_on_reset: u64,
    pub hardware_accelerated: bool,
}

pub trait VideoPacketEncoder: Send {
    fn encode(
        &mut self,
        frame: &VideoFrame,
        timestamp_us: i64,
        duration_us: Option<u64>,
        options: VideoEncodeOptions,
    ) -> Result<Vec<EncodedVideoPacket>, String>;
    fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>, String>;
    fn reset(&mut self) -> Result<(), String>;
    // updates target bitrate in-place; returning Ok(false) triggers worker drain and reopen
    fn reconfigure_bitrate(&mut self, _bitrate: u64) -> Result<bool, String> {
        Ok(false)
    }
}

pub trait AudioPacketEncoder: Send {
    fn encode(&mut self, audio: &DecodedAudioData) -> Result<Vec<EncodedAudioPacket>, String>;
    fn flush(&mut self) -> Result<Vec<EncodedAudioPacket>, String>;
    fn reset(&mut self) -> Result<(), String>;
    // updates target bitrate in-place; returning Ok(false) triggers worker drain and reopen
    fn reconfigure_bitrate(&mut self, _bitrate: u64) -> Result<bool, String> {
        Ok(false)
    }
}

pub trait MediaEncoder: Send + Sync {
    fn encoder_capability_matrix(&self) -> CodecCapabilityMatrix {
        CodecCapabilityMatrix::default()
    }

    fn is_video_encoder_config_supported(
        &self,
        config: &VideoEncoderConfig,
    ) -> VideoEncoderSupport {
        check_video_encoder_support(config, self.encoder_capability_matrix())
    }

    fn open_video_encoder(
        &self,
        _config: &VideoEncoderConfig,
    ) -> Result<Box<dyn VideoPacketEncoder>, String> {
        Err("packet video encoding is not supported by this encoder".to_string())
    }

    fn is_audio_encoder_config_supported(
        &self,
        config: &AudioEncoderConfig,
    ) -> AudioEncoderSupport {
        check_audio_encoder_support(config, self.encoder_capability_matrix())
    }

    fn open_audio_encoder(
        &self,
        _config: &AudioEncoderConfig,
    ) -> Result<Box<dyn AudioPacketEncoder>, String> {
        Err("packet audio encoding is not supported by this encoder".to_string())
    }
}

// evaluates a webcodecs video encoder config against probed sw/hw encoder capabilities
pub fn check_video_encoder_support(
    config: &VideoEncoderConfig,
    matrix: CodecCapabilityMatrix,
) -> VideoEncoderSupport {
    let trimmed = config.codec.trim().to_string();
    let normalized = VideoEncoderConfig {
        codec: trimmed.clone(),
        width: config.width,
        height: config.height,
        bitrate: config.bitrate,
        framerate: config.framerate,
        hardware_acceleration: config.hardware_acceleration,
        latency_mode_realtime: config.latency_mode_realtime,
    };
    // yuv420 encoders require positive even frame dimensions within webcodecs bounds
    let dims_ok = (2..=MAX_WEBCODECS_DIM).contains(&normalized.width)
        && (2..=MAX_WEBCODECS_DIM).contains(&normalized.height)
        && normalized.width.is_multiple_of(2)
        && normalized.height.is_multiple_of(2)
        && u64::from(normalized.width) * u64::from(normalized.height) <= MAX_WEBCODECS_PIXELS;
    let bitrate_ok = normalized
        .bitrate
        .is_none_or(|bps| (1..=MAX_WEBCODECS_BITRATE).contains(&bps));
    let fps_ok = normalized
        .framerate
        .is_none_or(|fps| fps.is_finite() && fps > 0.0 && fps <= 240.0);
    let codec = MediaCodec::from_rfc6381(&trimmed).filter(|codec| codec.is_video());
    let Some(codec) = codec.filter(|_| dims_ok && bitrate_ok && fps_ok) else {
        return VideoEncoderSupport {
            supported: false,
            codec: None,
            hardware_accelerated: false,
            config: normalized,
        };
    };
    let detail = matrix.detail(codec);
    let supported = detail.available();
    let hardware_accelerated = if !supported {
        false
    } else {
        match normalized.hardware_acceleration {
            HardwareAcceleration::PreferSoftware => !detail.software && detail.hardware,
            HardwareAcceleration::PreferHardware | HardwareAcceleration::NoPreference => {
                detail.hardware
            }
        }
    };
    VideoEncoderSupport {
        supported,
        codec: Some(codec),
        hardware_accelerated,
        config: normalized,
    }
}

// evaluates a webcodecs audio encoder config against probed encoder capabilities
pub fn check_audio_encoder_support(
    config: &AudioEncoderConfig,
    matrix: CodecCapabilityMatrix,
) -> AudioEncoderSupport {
    let trimmed = config.codec.trim().to_string();
    let normalized = AudioEncoderConfig {
        codec: trimmed.clone(),
        sample_rate: config.sample_rate,
        number_of_channels: config.number_of_channels,
        bitrate: config.bitrate,
    };
    let rate_ok =
        (MIN_WEBCODECS_AUDIO_RATE..=MAX_WEBCODECS_AUDIO_RATE).contains(&normalized.sample_rate);
    let channels_ok = (1..=MAX_WEBCODECS_AUDIO_CHANNELS).contains(&normalized.number_of_channels);
    let bitrate_ok = normalized
        .bitrate
        .is_none_or(|bps| (1..=MAX_WEBCODECS_AUDIO_BITRATE).contains(&bps));
    let codec = MediaCodec::from_rfc6381(&trimmed).filter(|codec| codec.is_audio());
    let Some(codec) = codec.filter(|_| rate_ok && channels_ok && bitrate_ok) else {
        return AudioEncoderSupport {
            supported: false,
            codec: None,
            config: normalized,
        };
    };
    let supported = matrix.detail(codec).available();
    AudioEncoderSupport {
        supported,
        codec: Some(codec),
        config: normalized,
    }
}

enum VideoEncoderCommand {
    Configure {
        epoch: u64,
        config: VideoEncoderConfig,
    },
    ReconfigureBitrate {
        epoch: u64,
        bitrate: u64,
        config: VideoEncoderConfig,
    },
    Encode {
        epoch: u64,
        frame: VideoFrame,
        timestamp_us: i64,
        duration_us: Option<u64>,
        options: VideoEncodeOptions,
    },
    Flush {
        epoch: u64,
        token: u64,
    },
    Reset,
}

struct VideoEncoderQueueInner {
    state: EncoderQueueState,
    epoch: u64,
    configured_size: Option<(u32, u32)>,
    configured_config: Option<VideoEncoderConfig>,
    bitrate_reconfigurations: u64,
    hardware_accelerated: bool,
    commands: VecDeque<VideoEncoderCommand>,
    pending_encodes: usize,
    outputs: VecDeque<EncodedVideoPacket>,
    next_flush_token: u64,
    completed_flush: u64,
    encoded_chunks: u64,
    dropped_on_reset: u64,
    error: Option<String>,
    closed: bool,
}

impl Default for VideoEncoderQueueInner {
    fn default() -> Self {
        Self {
            state: EncoderQueueState::Unconfigured,
            epoch: 0,
            configured_size: None,
            configured_config: None,
            bitrate_reconfigurations: 0,
            hardware_accelerated: false,
            commands: VecDeque::new(),
            pending_encodes: 0,
            outputs: VecDeque::new(),
            next_flush_token: 1,
            completed_flush: 0,
            encoded_chunks: 0,
            dropped_on_reset: 0,
            error: None,
            closed: false,
        }
    }
}

struct VideoEncoderQueueShared {
    inner: Mutex<VideoEncoderQueueInner>,
    changed: Condvar,
}

impl VideoEncoderQueueShared {
    fn lock(&self) -> MutexGuard<'_, VideoEncoderQueueInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

// webcodecs-ready asynchronous host video-encoder queue with generation-epoch cancellation
pub struct VideoEncoderHost {
    encoder: Arc<dyn MediaEncoder>,
    shared: Arc<VideoEncoderQueueShared>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl VideoEncoderHost {
    pub fn new(encoder: Arc<dyn MediaEncoder>, waker: Option<Waker>) -> Self {
        let shared = Arc::new(VideoEncoderQueueShared {
            inner: Mutex::default(),
            changed: Condvar::new(),
        });
        let worker_encoder = encoder.clone();
        let worker_shared = shared.clone();
        let handle = match std::thread::Builder::new()
            .name("ceri-webcodecs-venc".into())
            .spawn(move || run_video_encoder_worker(&*worker_encoder, &worker_shared, &waker))
        {
            Ok(handle) => Some(handle),
            Err(error) => {
                let mut inner = shared.lock();
                inner.state = EncoderQueueState::Closed;
                inner.closed = true;
                inner.error = Some(error.to_string());
                None
            }
        };
        Self {
            encoder,
            shared,
            worker: Mutex::new(handle),
        }
    }

    pub fn is_config_supported(&self, config: &VideoEncoderConfig) -> VideoEncoderSupport {
        self.encoder.is_video_encoder_config_supported(config)
    }

    pub fn state(&self) -> EncoderQueueState {
        self.shared.lock().state
    }

    pub fn encode_queue_size(&self) -> usize {
        self.shared.lock().pending_encodes
    }

    pub fn metrics(&self) -> EncoderQueueMetrics {
        let inner = self.shared.lock();
        EncoderQueueMetrics {
            encode_queue_size: inner.pending_encodes,
            output_queue_size: inner.outputs.len(),
            encoded_chunks: inner.encoded_chunks,
            dropped_on_reset: inner.dropped_on_reset,
            hardware_accelerated: inner.hardware_accelerated,
        }
    }

    pub fn configure(&self, config: VideoEncoderConfig) -> Result<(), String> {
        let support = self.encoder.is_video_encoder_config_supported(&config);
        let mut inner = self.shared.lock();
        if inner.state == EncoderQueueState::Closed {
            return Err("video encoder is closed".to_string());
        }
        if !support.supported {
            return Err(format!(
                "unsupported video encoder config: {}",
                config.codec
            ));
        }
        inner.state = EncoderQueueState::Configured;
        inner.configured_size = Some((support.config.width, support.config.height));
        inner.configured_config = Some(support.config.clone());
        inner.hardware_accelerated = support.hardware_accelerated;
        let epoch = inner.epoch;
        inner.commands.push_back(VideoEncoderCommand::Configure {
            epoch,
            config: support.config,
        });
        self.shared.changed.notify_all();
        Ok(())
    }

    pub fn configured_bitrate(&self) -> Option<u64> {
        self.shared
            .lock()
            .configured_config
            .as_ref()
            .and_then(|cfg| cfg.bitrate)
    }

    pub fn bitrate_reconfigurations(&self) -> u64 {
        self.shared.lock().bitrate_reconfigurations
    }

    // updates target bitrate mid-stream without resetting epoch or dropping queued frames
    pub fn reconfigure_bitrate(&self, bitrate: u64) -> Result<(), String> {
        if !(1..=MAX_WEBCODECS_BITRATE).contains(&bitrate) {
            return Err(format!(
                "video encoder bitrate {bitrate} outside 1..={MAX_WEBCODECS_BITRATE}"
            ));
        }
        let (expected_epoch, mut updated) = {
            let inner = self.shared.lock();
            if inner.state != EncoderQueueState::Configured {
                return Err(
                    "video encoder must be configured before reconfigure_bitrate".to_string(),
                );
            }
            let Some(cfg) = inner.configured_config.clone() else {
                return Err(
                    "video encoder must be configured before reconfigure_bitrate".to_string(),
                );
            };
            (inner.epoch, cfg)
        };
        updated.bitrate = Some(bitrate);
        let support = self.encoder.is_video_encoder_config_supported(&updated);
        if !support.supported {
            return Err(format!(
                "unsupported video encoder bitrate {bitrate} for {}",
                updated.codec
            ));
        }
        let mut inner = self.shared.lock();
        if inner.state != EncoderQueueState::Configured || inner.epoch != expected_epoch {
            return Err("video encoder state changed during reconfigure_bitrate".to_string());
        }
        inner.configured_config = Some(support.config.clone());
        inner.bitrate_reconfigurations = inner.bitrate_reconfigurations.saturating_add(1);
        inner
            .commands
            .push_back(VideoEncoderCommand::ReconfigureBitrate {
                epoch: expected_epoch,
                bitrate,
                config: support.config,
            });
        self.shared.changed.notify_all();
        Ok(())
    }

    pub fn encode(
        &self,
        frame: VideoFrame,
        timestamp_us: i64,
        duration_us: Option<u64>,
        options: VideoEncodeOptions,
    ) -> Result<(), String> {
        let expected_bytes = (frame.width as usize)
            .checked_mul(frame.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "video frame byte size overflowed".to_string())?;
        if frame.width == 0 || frame.height == 0 || frame.bgra.len() != expected_bytes {
            return Err(format!(
                "video frame bgra buffer length {} does not match {}x{}x4",
                frame.bgra.len(),
                frame.width,
                frame.height
            ));
        }
        let mut inner = self.shared.lock();
        if inner.state != EncoderQueueState::Configured {
            return Err("video encoder must be configured before encode".to_string());
        }
        if let Some((w, h)) = inner.configured_size
            && (frame.width != w || frame.height != h)
        {
            return Err(format!(
                "video frame size {}x{} does not match configured {}x{}",
                frame.width, frame.height, w, h
            ));
        }
        if inner.pending_encodes >= MAX_WEBCODECS_QUEUE_DEPTH {
            return Err("video encoder queue is full".to_string());
        }
        let epoch = inner.epoch;
        inner.pending_encodes += 1;
        inner.commands.push_back(VideoEncoderCommand::Encode {
            epoch,
            frame,
            timestamp_us,
            duration_us,
            options,
        });
        self.shared.changed.notify_all();
        Ok(())
    }

    pub fn flush(&self) -> Result<u64, String> {
        let mut inner = self.shared.lock();
        if inner.state != EncoderQueueState::Configured {
            return Err("video encoder must be configured before flush".to_string());
        }
        let token = inner.next_flush_token;
        inner.next_flush_token = inner.next_flush_token.saturating_add(1);
        let epoch = inner.epoch;
        inner
            .commands
            .push_back(VideoEncoderCommand::Flush { epoch, token });
        self.shared.changed.notify_all();
        Ok(token)
    }

    pub fn wait_flush(&self, token: u64, timeout: std::time::Duration) -> Result<(), String> {
        let deadline = std::time::Instant::now() + timeout;
        let mut inner = self.shared.lock();
        let start_epoch = inner.epoch;
        loop {
            if let Some(error) = &inner.error {
                return Err(error.clone());
            }
            if inner.completed_flush >= token {
                return Ok(());
            }
            if inner.state == EncoderQueueState::Closed {
                return Err("video encoder closed during flush".to_string());
            }
            if inner.epoch != start_epoch {
                return Err("video encoder was reset during flush".to_string());
            }
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return Err("video encoder flush timed out".to_string());
            };
            let (guard, timed_out) = self
                .shared
                .changed
                .wait_timeout(inner, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            inner = guard;
            if timed_out.timed_out() && inner.completed_flush < token {
                if let Some(error) = &inner.error {
                    return Err(error.clone());
                }
                return Err("video encoder flush timed out".to_string());
            }
        }
    }

    pub fn reset(&self) -> Result<(), String> {
        let mut inner = self.shared.lock();
        if inner.state == EncoderQueueState::Closed {
            return Err("video encoder is closed".to_string());
        }
        inner.epoch = inner.epoch.wrapping_add(1);
        inner.state = EncoderQueueState::Unconfigured;
        inner.configured_size = None;
        inner.configured_config = None;
        inner.dropped_on_reset = inner
            .dropped_on_reset
            .saturating_add((inner.pending_encodes + inner.outputs.len()) as u64);
        inner.pending_encodes = 0;
        inner.outputs.clear();
        inner.commands.clear();
        inner.commands.push_back(VideoEncoderCommand::Reset);
        self.shared.changed.notify_all();
        Ok(())
    }

    pub fn close(&self) {
        let mut inner = self.shared.lock();
        inner.epoch = inner.epoch.wrapping_add(1);
        inner.state = EncoderQueueState::Closed;
        inner.closed = true;
        inner.configured_size = None;
        inner.configured_config = None;
        inner.pending_encodes = 0;
        inner.outputs.clear();
        inner.commands.clear();
        self.shared.changed.notify_all();
    }

    pub fn take_packet(&self) -> Option<EncodedVideoPacket> {
        self.shared.lock().outputs.pop_front()
    }

    pub fn drain_packets(&self) -> Vec<EncodedVideoPacket> {
        self.shared.lock().outputs.drain(..).collect()
    }

    pub fn take_error(&self) -> Option<String> {
        self.shared.lock().error.take()
    }
}

impl Drop for VideoEncoderHost {
    fn drop(&mut self) {
        self.close();
        if let Some(handle) = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

fn run_video_encoder_worker(
    encoder: &dyn MediaEncoder,
    shared: &VideoEncoderQueueShared,
    waker: &Option<Waker>,
) {
    let wake = || {
        if let Some(waker) = waker {
            waker();
        }
    };
    let mut active: Option<Box<dyn VideoPacketEncoder>> = None;
    loop {
        let command = {
            let mut inner = shared.lock();
            while !inner.closed && inner.commands.is_empty() {
                inner = shared
                    .changed
                    .wait(inner)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if inner.closed {
                return;
            }
            inner.commands.pop_front()
        };
        let Some(command) = command else {
            continue;
        };
        match command {
            VideoEncoderCommand::Configure { epoch, config } => {
                if shared.lock().epoch != epoch {
                    continue;
                }
                let opened = encoder.open_video_encoder(&config);
                let mut inner = shared.lock();
                if inner.closed {
                    return;
                }
                if inner.epoch != epoch {
                    continue;
                }
                match opened {
                    Ok(packet_encoder) => active = Some(packet_encoder),
                    Err(error) => {
                        fail_video_encoder_queue(&mut inner, error);
                        drop(inner);
                        wake();
                        shared.changed.notify_all();
                        return;
                    }
                }
            }
            VideoEncoderCommand::ReconfigureBitrate {
                epoch,
                bitrate,
                config,
            } => {
                if shared.lock().epoch != epoch {
                    continue;
                }
                type VideoReconfigResult =
                    Result<(Option<Box<dyn VideoPacketEncoder>>, Vec<EncodedVideoPacket>), String>;
                let result: VideoReconfigResult = (|| match active.as_mut() {
                    Some(packet_encoder) => {
                        if packet_encoder.reconfigure_bitrate(bitrate)? {
                            Ok((None, Vec::new()))
                        } else {
                            let drained = packet_encoder.flush()?;
                            let fresh = encoder.open_video_encoder(&config)?;
                            Ok((Some(fresh), drained))
                        }
                    }
                    None => Err("video encoder is not configured".to_string()),
                })();
                let mut inner = shared.lock();
                if inner.closed {
                    return;
                }
                if inner.epoch != epoch {
                    if let Ok((_, drained)) = result {
                        inner.dropped_on_reset =
                            inner.dropped_on_reset.saturating_add(drained.len() as u64);
                    }
                    continue;
                }
                match result {
                    Ok((replacement, drained)) => {
                        if let Some(fresh) = replacement {
                            active = Some(fresh);
                        }
                        let produced = drained.len() as u64;
                        if produced > 0 {
                            inner.encoded_chunks = inner.encoded_chunks.saturating_add(produced);
                            inner.outputs.extend(drained);
                        }
                        drop(inner);
                        if produced > 0 {
                            wake();
                        }
                        shared.changed.notify_all();
                    }
                    Err(error) => {
                        fail_video_encoder_queue(&mut inner, error);
                        drop(inner);
                        wake();
                        shared.changed.notify_all();
                        return;
                    }
                }
            }
            VideoEncoderCommand::Encode {
                epoch,
                frame,
                timestamp_us,
                duration_us,
                options,
            } => {
                if shared.lock().epoch != epoch {
                    continue;
                }
                let encoded = match active.as_mut() {
                    Some(packet_encoder) => {
                        packet_encoder.encode(&frame, timestamp_us, duration_us, options)
                    }
                    None => Err("video encoder is not configured".to_string()),
                };
                let mut inner = shared.lock();
                if inner.closed {
                    return;
                }
                if inner.epoch != epoch {
                    if let Ok(packets) = encoded {
                        inner.dropped_on_reset =
                            inner.dropped_on_reset.saturating_add(packets.len() as u64);
                    }
                    continue;
                }
                inner.pending_encodes = inner.pending_encodes.saturating_sub(1);
                match encoded {
                    Ok(packets) => {
                        let produced = packets.len() as u64;
                        inner.encoded_chunks = inner.encoded_chunks.saturating_add(produced);
                        inner.outputs.extend(packets);
                        drop(inner);
                        if produced > 0 {
                            wake();
                        }
                        shared.changed.notify_all();
                    }
                    Err(error) => {
                        fail_video_encoder_queue(&mut inner, error);
                        drop(inner);
                        wake();
                        shared.changed.notify_all();
                        return;
                    }
                }
            }
            VideoEncoderCommand::Flush { epoch, token } => {
                if shared.lock().epoch != epoch {
                    continue;
                }
                let flushed = match active.as_mut() {
                    Some(packet_encoder) => packet_encoder.flush(),
                    None => Ok(Vec::new()),
                };
                let mut inner = shared.lock();
                if inner.closed {
                    return;
                }
                if inner.epoch != epoch {
                    if let Ok(packets) = flushed {
                        inner.dropped_on_reset =
                            inner.dropped_on_reset.saturating_add(packets.len() as u64);
                    }
                    continue;
                }
                match flushed {
                    Ok(packets) => {
                        inner.encoded_chunks =
                            inner.encoded_chunks.saturating_add(packets.len() as u64);
                        inner.outputs.extend(packets);
                        drop(inner);
                        wake();
                        let mut inner = shared.lock();
                        if inner.closed {
                            return;
                        }
                        if inner.epoch == epoch {
                            inner.completed_flush = inner.completed_flush.max(token);
                            shared.changed.notify_all();
                        }
                    }
                    Err(error) => {
                        fail_video_encoder_queue(&mut inner, error);
                        drop(inner);
                        wake();
                        shared.changed.notify_all();
                        return;
                    }
                }
            }
            VideoEncoderCommand::Reset => {
                if let Some(packet_encoder) = active.as_mut() {
                    let _ = packet_encoder.reset();
                }
                active = None;
            }
        }
    }
}

fn fail_video_encoder_queue(inner: &mut VideoEncoderQueueInner, error: String) {
    inner.error = Some(error);
    inner.state = EncoderQueueState::Closed;
    inner.closed = true;
    inner.configured_size = None;
    inner.configured_config = None;
    inner.pending_encodes = 0;
    inner.commands.clear();
}

enum AudioEncoderCommand {
    Configure {
        epoch: u64,
        config: AudioEncoderConfig,
    },
    ReconfigureBitrate {
        epoch: u64,
        bitrate: u64,
        config: AudioEncoderConfig,
    },
    Encode {
        epoch: u64,
        audio: DecodedAudioData,
    },
    Flush {
        epoch: u64,
        token: u64,
    },
    Reset,
}

struct AudioEncoderQueueInner {
    state: EncoderQueueState,
    epoch: u64,
    configured_format: Option<(u32, u32)>,
    configured_config: Option<AudioEncoderConfig>,
    bitrate_reconfigurations: u64,
    commands: VecDeque<AudioEncoderCommand>,
    pending_encodes: usize,
    outputs: VecDeque<EncodedAudioPacket>,
    next_flush_token: u64,
    completed_flush: u64,
    encoded_chunks: u64,
    dropped_on_reset: u64,
    error: Option<String>,
    closed: bool,
}

impl Default for AudioEncoderQueueInner {
    fn default() -> Self {
        Self {
            state: EncoderQueueState::Unconfigured,
            epoch: 0,
            configured_format: None,
            configured_config: None,
            bitrate_reconfigurations: 0,
            commands: VecDeque::new(),
            pending_encodes: 0,
            outputs: VecDeque::new(),
            next_flush_token: 1,
            completed_flush: 0,
            encoded_chunks: 0,
            dropped_on_reset: 0,
            error: None,
            closed: false,
        }
    }
}

struct AudioEncoderQueueShared {
    inner: Mutex<AudioEncoderQueueInner>,
    changed: Condvar,
}

impl AudioEncoderQueueShared {
    fn lock(&self) -> MutexGuard<'_, AudioEncoderQueueInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

// webcodecs-ready asynchronous host audio-encoder queue with generation-epoch cancellation
pub struct AudioEncoderHost {
    encoder: Arc<dyn MediaEncoder>,
    shared: Arc<AudioEncoderQueueShared>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl AudioEncoderHost {
    pub fn new(encoder: Arc<dyn MediaEncoder>, waker: Option<Waker>) -> Self {
        let shared = Arc::new(AudioEncoderQueueShared {
            inner: Mutex::default(),
            changed: Condvar::new(),
        });
        let worker_encoder = encoder.clone();
        let worker_shared = shared.clone();
        let handle = match std::thread::Builder::new()
            .name("ceri-webcodecs-aenc".into())
            .spawn(move || run_audio_encoder_worker(&*worker_encoder, &worker_shared, &waker))
        {
            Ok(handle) => Some(handle),
            Err(error) => {
                let mut inner = shared.lock();
                inner.state = EncoderQueueState::Closed;
                inner.closed = true;
                inner.error = Some(error.to_string());
                None
            }
        };
        Self {
            encoder,
            shared,
            worker: Mutex::new(handle),
        }
    }

    pub fn is_config_supported(&self, config: &AudioEncoderConfig) -> AudioEncoderSupport {
        self.encoder.is_audio_encoder_config_supported(config)
    }

    pub fn state(&self) -> EncoderQueueState {
        self.shared.lock().state
    }

    pub fn encode_queue_size(&self) -> usize {
        self.shared.lock().pending_encodes
    }

    pub fn metrics(&self) -> EncoderQueueMetrics {
        let inner = self.shared.lock();
        EncoderQueueMetrics {
            encode_queue_size: inner.pending_encodes,
            output_queue_size: inner.outputs.len(),
            encoded_chunks: inner.encoded_chunks,
            dropped_on_reset: inner.dropped_on_reset,
            hardware_accelerated: false,
        }
    }

    pub fn configure(&self, config: AudioEncoderConfig) -> Result<(), String> {
        let support = self.encoder.is_audio_encoder_config_supported(&config);
        let mut inner = self.shared.lock();
        if inner.state == EncoderQueueState::Closed {
            return Err("audio encoder is closed".to_string());
        }
        if !support.supported {
            return Err(format!(
                "unsupported audio encoder config: {}",
                config.codec
            ));
        }
        inner.state = EncoderQueueState::Configured;
        inner.configured_format = Some((
            support.config.sample_rate,
            support.config.number_of_channels,
        ));
        inner.configured_config = Some(support.config.clone());
        let epoch = inner.epoch;
        inner.commands.push_back(AudioEncoderCommand::Configure {
            epoch,
            config: support.config,
        });
        self.shared.changed.notify_all();
        Ok(())
    }

    pub fn configured_bitrate(&self) -> Option<u64> {
        self.shared
            .lock()
            .configured_config
            .as_ref()
            .and_then(|cfg| cfg.bitrate)
    }

    pub fn bitrate_reconfigurations(&self) -> u64 {
        self.shared.lock().bitrate_reconfigurations
    }

    // updates target audio bitrate mid-stream without resetting epoch or dropping queued frames
    pub fn reconfigure_bitrate(&self, bitrate: u64) -> Result<(), String> {
        if !(1..=MAX_WEBCODECS_AUDIO_BITRATE).contains(&bitrate) {
            return Err(format!(
                "audio encoder bitrate {bitrate} outside 1..={MAX_WEBCODECS_AUDIO_BITRATE}"
            ));
        }
        let (expected_epoch, mut updated) = {
            let inner = self.shared.lock();
            if inner.state != EncoderQueueState::Configured {
                return Err(
                    "audio encoder must be configured before reconfigure_bitrate".to_string(),
                );
            }
            let Some(cfg) = inner.configured_config.clone() else {
                return Err(
                    "audio encoder must be configured before reconfigure_bitrate".to_string(),
                );
            };
            (inner.epoch, cfg)
        };
        updated.bitrate = Some(bitrate);
        let support = self.encoder.is_audio_encoder_config_supported(&updated);
        if !support.supported {
            return Err(format!(
                "unsupported audio encoder bitrate {bitrate} for {}",
                updated.codec
            ));
        }
        let mut inner = self.shared.lock();
        if inner.state != EncoderQueueState::Configured || inner.epoch != expected_epoch {
            return Err("audio encoder state changed during reconfigure_bitrate".to_string());
        }
        inner.configured_config = Some(support.config.clone());
        inner.bitrate_reconfigurations = inner.bitrate_reconfigurations.saturating_add(1);
        inner
            .commands
            .push_back(AudioEncoderCommand::ReconfigureBitrate {
                epoch: expected_epoch,
                bitrate,
                config: support.config,
            });
        self.shared.changed.notify_all();
        Ok(())
    }

    pub fn encode(&self, audio: DecodedAudioData) -> Result<(), String> {
        let frames = audio.number_of_frames as usize;
        let channels = audio.number_of_channels as usize;
        if frames == 0 || frames > MAX_WEBCODECS_AUDIO_FRAMES || channels == 0 {
            return Err(format!(
                "invalid audio frame count {frames} or channels {channels}"
            ));
        }
        let expected_samples = frames
            .checked_mul(channels)
            .ok_or_else(|| "audio sample count overflowed".to_string())?;
        if audio.samples.len() != expected_samples {
            return Err(format!(
                "audio sample length {} does not match {frames}x{channels}",
                audio.samples.len()
            ));
        }
        let mut inner = self.shared.lock();
        if inner.state != EncoderQueueState::Configured {
            return Err("audio encoder must be configured before encode".to_string());
        }
        if let Some((rate, ch)) = inner.configured_format
            && (audio.sample_rate != rate || audio.number_of_channels != ch)
        {
            return Err(format!(
                "audio data {} Hz / {} ch does not match configured {} Hz / {} ch",
                audio.sample_rate, audio.number_of_channels, rate, ch
            ));
        }
        if inner.pending_encodes >= MAX_WEBCODECS_QUEUE_DEPTH {
            return Err("audio encoder queue is full".to_string());
        }
        let epoch = inner.epoch;
        inner.pending_encodes += 1;
        inner
            .commands
            .push_back(AudioEncoderCommand::Encode { epoch, audio });
        self.shared.changed.notify_all();
        Ok(())
    }

    pub fn flush(&self) -> Result<u64, String> {
        let mut inner = self.shared.lock();
        if inner.state != EncoderQueueState::Configured {
            return Err("audio encoder must be configured before flush".to_string());
        }
        let token = inner.next_flush_token;
        inner.next_flush_token = inner.next_flush_token.saturating_add(1);
        let epoch = inner.epoch;
        inner
            .commands
            .push_back(AudioEncoderCommand::Flush { epoch, token });
        self.shared.changed.notify_all();
        Ok(token)
    }

    pub fn wait_flush(&self, token: u64, timeout: std::time::Duration) -> Result<(), String> {
        let deadline = std::time::Instant::now() + timeout;
        let mut inner = self.shared.lock();
        let start_epoch = inner.epoch;
        loop {
            if let Some(error) = &inner.error {
                return Err(error.clone());
            }
            if inner.completed_flush >= token {
                return Ok(());
            }
            if inner.state == EncoderQueueState::Closed {
                return Err("audio encoder closed during flush".to_string());
            }
            if inner.epoch != start_epoch {
                return Err("audio encoder was reset during flush".to_string());
            }
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return Err("audio encoder flush timed out".to_string());
            };
            let (guard, timed_out) = self
                .shared
                .changed
                .wait_timeout(inner, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            inner = guard;
            if timed_out.timed_out() && inner.completed_flush < token {
                if let Some(error) = &inner.error {
                    return Err(error.clone());
                }
                return Err("audio encoder flush timed out".to_string());
            }
        }
    }

    pub fn reset(&self) -> Result<(), String> {
        let mut inner = self.shared.lock();
        if inner.state == EncoderQueueState::Closed {
            return Err("audio encoder is closed".to_string());
        }
        inner.epoch = inner.epoch.wrapping_add(1);
        inner.state = EncoderQueueState::Unconfigured;
        inner.configured_format = None;
        inner.configured_config = None;
        inner.dropped_on_reset = inner
            .dropped_on_reset
            .saturating_add((inner.pending_encodes + inner.outputs.len()) as u64);
        inner.pending_encodes = 0;
        inner.outputs.clear();
        inner.commands.clear();
        inner.commands.push_back(AudioEncoderCommand::Reset);
        self.shared.changed.notify_all();
        Ok(())
    }

    pub fn close(&self) {
        let mut inner = self.shared.lock();
        inner.epoch = inner.epoch.wrapping_add(1);
        inner.state = EncoderQueueState::Closed;
        inner.closed = true;
        inner.configured_format = None;
        inner.configured_config = None;
        inner.pending_encodes = 0;
        inner.outputs.clear();
        inner.commands.clear();
        self.shared.changed.notify_all();
    }

    pub fn take_packet(&self) -> Option<EncodedAudioPacket> {
        self.shared.lock().outputs.pop_front()
    }

    pub fn drain_packets(&self) -> Vec<EncodedAudioPacket> {
        self.shared.lock().outputs.drain(..).collect()
    }

    pub fn take_error(&self) -> Option<String> {
        self.shared.lock().error.take()
    }
}

impl Drop for AudioEncoderHost {
    fn drop(&mut self) {
        self.close();
        if let Some(handle) = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

fn run_audio_encoder_worker(
    encoder: &dyn MediaEncoder,
    shared: &AudioEncoderQueueShared,
    waker: &Option<Waker>,
) {
    let wake = || {
        if let Some(waker) = waker {
            waker();
        }
    };
    let mut active: Option<Box<dyn AudioPacketEncoder>> = None;
    loop {
        let command = {
            let mut inner = shared.lock();
            while !inner.closed && inner.commands.is_empty() {
                inner = shared
                    .changed
                    .wait(inner)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if inner.closed {
                return;
            }
            inner.commands.pop_front()
        };
        let Some(command) = command else {
            continue;
        };
        match command {
            AudioEncoderCommand::Configure { epoch, config } => {
                if shared.lock().epoch != epoch {
                    continue;
                }
                let opened = encoder.open_audio_encoder(&config);
                let mut inner = shared.lock();
                if inner.closed {
                    return;
                }
                if inner.epoch != epoch {
                    continue;
                }
                match opened {
                    Ok(packet_encoder) => active = Some(packet_encoder),
                    Err(error) => {
                        fail_audio_encoder_queue(&mut inner, error);
                        drop(inner);
                        wake();
                        shared.changed.notify_all();
                        return;
                    }
                }
            }
            AudioEncoderCommand::ReconfigureBitrate {
                epoch,
                bitrate,
                config,
            } => {
                if shared.lock().epoch != epoch {
                    continue;
                }
                type AudioReconfigResult =
                    Result<(Option<Box<dyn AudioPacketEncoder>>, Vec<EncodedAudioPacket>), String>;
                let result: AudioReconfigResult = (|| match active.as_mut() {
                    Some(packet_encoder) => {
                        if packet_encoder.reconfigure_bitrate(bitrate)? {
                            Ok((None, Vec::new()))
                        } else {
                            let drained = packet_encoder.flush()?;
                            let fresh = encoder.open_audio_encoder(&config)?;
                            Ok((Some(fresh), drained))
                        }
                    }
                    None => Err("audio encoder is not configured".to_string()),
                })();
                let mut inner = shared.lock();
                if inner.closed {
                    return;
                }
                if inner.epoch != epoch {
                    if let Ok((_, drained)) = result {
                        inner.dropped_on_reset =
                            inner.dropped_on_reset.saturating_add(drained.len() as u64);
                    }
                    continue;
                }
                match result {
                    Ok((replacement, drained)) => {
                        if let Some(fresh) = replacement {
                            active = Some(fresh);
                        }
                        let produced = drained.len() as u64;
                        if produced > 0 {
                            inner.encoded_chunks = inner.encoded_chunks.saturating_add(produced);
                            inner.outputs.extend(drained);
                        }
                        drop(inner);
                        if produced > 0 {
                            wake();
                        }
                        shared.changed.notify_all();
                    }
                    Err(error) => {
                        fail_audio_encoder_queue(&mut inner, error);
                        drop(inner);
                        wake();
                        shared.changed.notify_all();
                        return;
                    }
                }
            }
            AudioEncoderCommand::Encode { epoch, audio } => {
                if shared.lock().epoch != epoch {
                    continue;
                }
                let encoded = match active.as_mut() {
                    Some(packet_encoder) => packet_encoder.encode(&audio),
                    None => Err("audio encoder is not configured".to_string()),
                };
                let mut inner = shared.lock();
                if inner.closed {
                    return;
                }
                if inner.epoch != epoch {
                    if let Ok(packets) = encoded {
                        inner.dropped_on_reset =
                            inner.dropped_on_reset.saturating_add(packets.len() as u64);
                    }
                    continue;
                }
                inner.pending_encodes = inner.pending_encodes.saturating_sub(1);
                match encoded {
                    Ok(packets) => {
                        let produced = packets.len() as u64;
                        inner.encoded_chunks = inner.encoded_chunks.saturating_add(produced);
                        inner.outputs.extend(packets);
                        drop(inner);
                        if produced > 0 {
                            wake();
                        }
                        shared.changed.notify_all();
                    }
                    Err(error) => {
                        fail_audio_encoder_queue(&mut inner, error);
                        drop(inner);
                        wake();
                        shared.changed.notify_all();
                        return;
                    }
                }
            }
            AudioEncoderCommand::Flush { epoch, token } => {
                if shared.lock().epoch != epoch {
                    continue;
                }
                let flushed = match active.as_mut() {
                    Some(packet_encoder) => packet_encoder.flush(),
                    None => Ok(Vec::new()),
                };
                let mut inner = shared.lock();
                if inner.closed {
                    return;
                }
                if inner.epoch != epoch {
                    if let Ok(packets) = flushed {
                        inner.dropped_on_reset =
                            inner.dropped_on_reset.saturating_add(packets.len() as u64);
                    }
                    continue;
                }
                match flushed {
                    Ok(packets) => {
                        inner.encoded_chunks =
                            inner.encoded_chunks.saturating_add(packets.len() as u64);
                        inner.outputs.extend(packets);
                        drop(inner);
                        wake();
                        let mut inner = shared.lock();
                        if inner.closed {
                            return;
                        }
                        if inner.epoch == epoch {
                            inner.completed_flush = inner.completed_flush.max(token);
                            shared.changed.notify_all();
                        }
                    }
                    Err(error) => {
                        fail_audio_encoder_queue(&mut inner, error);
                        drop(inner);
                        wake();
                        shared.changed.notify_all();
                        return;
                    }
                }
            }
            AudioEncoderCommand::Reset => {
                if let Some(packet_encoder) = active.as_mut() {
                    let _ = packet_encoder.reset();
                }
                active = None;
            }
        }
    }
}

fn fail_audio_encoder_queue(inner: &mut AudioEncoderQueueInner, error: String) {
    inner.error = Some(error);
    inner.state = EncoderQueueState::Closed;
    inner.closed = true;
    inner.configured_format = None;
    inner.configured_config = None;
    inner.pending_encodes = 0;
    inner.commands.clear();
}

pub trait VideoReader: Send {
    fn info(&self) -> MediaInfo;
    // presentation duration in seconds of the most recent frame, when the decoder supplies it
    fn last_frame_duration(&self) -> Option<f64> {
        None
    }
    // moves to the key frame at or before seconds
    fn seek(&mut self, seconds: f64) -> Result<(), String>;
    // none at the end of the stream
    fn read(&mut self) -> Result<Option<VideoFrame>, String>;
}

// frames decoded ahead of the one on screen
const AHEAD: usize = 3;
// a frame whose time is this close to a seek target counts as at it
const NEAR: f64 = 0.0005;
// short forward seeks step through the active stream instead of flushing the codec
const FORWARD_STEP: f64 = 0.5;
// how long the decoder follows the playback clock on its own while the page is busy
const UNWATCHED: std::time::Duration = std::time::Duration::from_secs(2);

// where playback stood when the page last looked, so frames a busy page misses are let go in
// time rather than held until it looks again
#[derive(Clone, Copy)]
pub(crate) struct PlaybackClock {
    pub(crate) at: std::time::Instant,
    pub(crate) time: f64,
    pub(crate) rate: f64,
    // playback goes no further than this until more is buffered
    pub(crate) limit: f64,
}

impl PlaybackClock {
    fn now(&self) -> f64 {
        let gone = self.at.elapsed().min(UNWATCHED).as_secs_f64();
        (self.time + gone * self.rate).min(self.limit)
    }

    // how long until a frame is due, none when the clock stops before it
    fn until(&self, time: f64) -> Option<std::time::Duration> {
        if self.rate <= 0.0 || time > self.limit {
            return None;
        }
        let due = std::time::Duration::try_from_secs_f64((time - self.time) / self.rate).ok()?;
        (due <= UNWATCHED).then(|| due.saturating_sub(self.at.elapsed()))
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Seek {
    id: u64,
    target: f64,
    // step forward from the decoder's current position instead of calling reader.seek
    forward: bool,
}

pub(crate) struct Track(Arc<Shared>);

struct Shared {
    state: Mutex<TrackState>,
    changed: Condvar,
}

#[derive(Default)]
pub(crate) struct TrackState {
    revision: u64,
    pub(crate) opened: Option<Result<MediaInfo, String>>,
    frames: VecDeque<(f64, Picture)>,
    pub(crate) end_time: f64,
    // the seek the frames answer, and a newer one not reached yet
    pub(crate) reached: u64,
    wanted: Option<Seek>,
    pub(crate) ended: bool,
    closed: bool,
    // the last paint showed the frames as a plane, so a surface needs no reading back
    pub(crate) planed: bool,
    // set while a live page plays the frames
    pub(crate) clock: Option<PlaybackClock>,
    // frames whose time passed before the page took them
    pub(crate) dropped: u64,
}

impl TrackState {
    fn reseek(&mut self, id: u64, target: f64) {
        self.wanted = Some(Seek {
            id,
            target,
            forward: false,
        });
        self.clock = None;
        self.frames.clear();
        self.ended = false;
    }

    // lets go of frames that a later one already due stands in for
    fn drop_late(&mut self) {
        let Some(clock) = self.clock else { return };
        let now = clock.now();
        while self.frames.get(1).is_some_and(|(at, _)| *at <= now + NEAR) {
            self.frames.pop_front();
            self.dropped += 1;
        }
    }

    // the newest frame due at time, or the first one after a seek when the seek just landed
    pub(crate) fn take_frame(&mut self, time: f64, first: bool) -> Option<(f64, Picture)> {
        if self.wanted.is_some() {
            return None;
        }
        let mut taken = first.then(|| self.frames.pop_front()).flatten();
        while self
            .frames
            .front()
            .is_some_and(|(at, _)| *at <= time + NEAR)
        {
            // what a seek steps over was never meant to show
            self.dropped += u64::from(!first && taken.is_some());
            taken = self.frames.pop_front();
        }
        taken
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.wanted.is_none() && self.ended && self.frames.is_empty()
    }

    // whether the frame last taken is the one for time, with none before it still to decode
    pub(crate) fn caught_up(&self, time: f64) -> bool {
        self.wanted.is_none()
            && match self.frames.front() {
                Some((at, _)) => *at > time + NEAR,
                None => self.ended,
            }
    }
}

impl Track {
    pub(crate) fn open(
        decoder: Arc<dyn MediaDecoder>,
        source: MediaSource,
        waker: Option<Waker>,
    ) -> Self {
        Self::from_reader(waker, move || decoder.open(&source))
    }

    pub(crate) fn from_reader(
        waker: Option<Waker>,
        open: impl FnOnce() -> Result<Box<dyn VideoReader>, String> + Send + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        let decoding = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("ceri-media".into())
            .spawn(move || decode(open(), &decoding, &waker));
        if let Err(error) = spawned {
            shared.lock().opened = Some(Err(error.to_string()));
        }
        Self(shared)
    }

    pub(crate) fn appended(&self) {
        let mut state = self.lock();
        state.revision += 1;
        state.ended = false;
    }

    // whatever script changes, a frame taken or a seek asked, may give the thread work; it
    // wakes once this guard lets the state go
    pub(crate) fn lock(&self) -> MutexGuard<'_, TrackState> {
        let state = self.0.lock();
        self.0.changed.notify_all();
        state
    }

    pub(crate) fn seek(&self, id: u64, seconds: f64) {
        let seconds = if seconds.is_finite() {
            seconds.max(0.0)
        } else {
            0.0
        };
        let mut state = self.lock();
        state.clock = None;
        if state.wanted.is_none()
            && let (Some((front, _)), Some((back, _))) = (state.frames.front(), state.frames.back())
            && *front <= seconds + NEAR
        {
            if *back > seconds + NEAR || state.ended {
                while state.frames.len() >= 2 && state.frames[1].0 <= seconds + NEAR {
                    state.frames.pop_front();
                }
                state.reached = id;
                return;
            }
            if seconds - *back <= FORWARD_STEP {
                while state.frames.len() > 1 {
                    state.frames.pop_front();
                }
                state.wanted = Some(Seek {
                    id,
                    target: seconds,
                    forward: true,
                });
                return;
            }
        }
        state.reseek(id, seconds);
    }

    pub(crate) fn reseek(&self, id: u64, seconds: f64) {
        self.lock().reseek(id, seconds);
    }
}

impl Drop for Track {
    fn drop(&mut self) {
        // the thread may sit in a slow read; it sees this after and lets the reader go
        self.lock().closed = true;
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, TrackState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn decode(opened: Result<Box<dyn VideoReader>, String>, shared: &Shared, waker: &Option<Waker>) {
    let wake = || {
        if let Some(waker) = waker {
            waker();
        }
    };
    let mut reader = match opened {
        Ok(reader) => reader,
        Err(error) => {
            shared.lock().opened = Some(Err(error));
            wake();
            return;
        }
    };
    let info = reader.info();
    let mut previous_time = None;
    let mut end_time = 0.0;
    shared.lock().opened = Some(Ok(info));
    wake();
    loop {
        let (wanted, planed, revision) = {
            let mut state = shared.lock();
            loop {
                state.drop_late();
                if state.closed
                    || state.wanted.is_some()
                    || !(state.ended || state.frames.len() >= AHEAD)
                {
                    break;
                }
                let next_due = match (state.clock, state.frames.get(1)) {
                    (Some(clock), Some((at, _))) if !state.ended => clock.until(*at),
                    _ => None,
                };
                state = match next_due {
                    Some(due) => {
                        let due = due.max(std::time::Duration::from_millis(1));
                        shared
                            .changed
                            .wait_timeout(state, due)
                            .unwrap_or_else(PoisonError::into_inner)
                            .0
                    }
                    None => shared
                        .changed
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner),
                };
            }
            if state.closed {
                return;
            }
            (state.wanted, state.planed, state.revision)
        };
        let (frames, ended) = match wanted {
            Some(seek) => seek_to(&mut *reader, seek.target, seek.forward, || {
                let state = shared.lock();
                state.closed || state.wanted != wanted
            }),
            None => match reader.read() {
                Ok(Some(frame)) => (vec![frame], false),
                Ok(None) | Err(_) => (Vec::new(), true),
            },
        };
        let frames = frames
            .into_iter()
            .filter_map(|frame| Some((frame.time, to_picture(frame, planed)?)))
            .collect::<Vec<_>>();
        if !info.duration.is_finite() {
            if wanted.is_some_and(|seek| !seek.forward) {
                previous_time = None;
            }
            for &(at, _) in &frames {
                let interval = at - previous_time.unwrap_or(at);
                let duration = reader.last_frame_duration().unwrap_or(interval);
                end_time = at + duration.max(0.0);
                previous_time = Some(at);
            }
        }
        let mut state = shared.lock();
        if state.closed {
            return;
        }
        // an append racing an empty read already supplied more work
        let ended = ended && state.revision == revision;
        if ended {
            state.end_time = end_time;
        }
        if wanted.is_none()
            && let Some(Seek {
                id,
                target,
                forward: true,
            }) = state.wanted
        {
            // consume an in-flight sequential read in order instead of discarding it and flushing
            if let Some((at, picture)) = frames.into_iter().next() {
                if at <= target + NEAR {
                    state.frames.clear();
                    state.frames.push_back((at, picture));
                } else {
                    state.frames.push_back((at, picture));
                    state.wanted = None;
                    state.reached = id;
                    state.ended = ended;
                    drop(state);
                    wake();
                    continue;
                }
            }
            if ended {
                state.wanted = None;
                state.reached = id;
                state.ended = true;
                drop(state);
                wake();
            }
            continue;
        }
        if state.wanted != wanted {
            continue;
        }
        if let Some(seek) = wanted {
            state.wanted = None;
            state.reached = seek.id;
            if seek.forward
                && frames
                    .first()
                    .is_some_and(|(at, _)| *at <= seek.target + NEAR)
            {
                state.frames.clear();
            }
        }
        state.frames.extend(frames);
        state.ended = ended;
        drop(state);
        wake();
    }
}

// decodes on from the key frame before target (or from the current cursor on a short forward
// step) to the frame showing at target, and the one after
fn seek_to(
    reader: &mut dyn VideoReader,
    target: f64,
    forward: bool,
    superseded: impl Fn() -> bool,
) -> (Vec<VideoFrame>, bool) {
    const MAX_POST_SEEK_ERRORS: usize = 4;
    let target = if target.is_finite() {
        target.max(0.0)
    } else {
        0.0
    };
    if !forward && reader.seek(target).is_err() {
        // recover from missing seek indexes by rewinding to keyframe 0 and stepping forward
        if target == 0.0 || reader.seek(0.0).is_err() {
            return (Vec::new(), true);
        }
    }
    let mut last: Option<VideoFrame> = None;
    let mut errors = 0usize;
    loop {
        if superseded() {
            return (Vec::new(), false);
        }
        match reader.read() {
            Ok(Some(frame)) if !frame.time.is_finite() => continue,
            Ok(Some(frame)) if frame.time > target + NEAR => {
                return (last.into_iter().chain([frame]).collect(), false);
            }
            Ok(Some(frame)) => {
                errors = 0;
                if last
                    .as_ref()
                    .is_none_or(|prev| frame.time + NEAR >= prev.time)
                {
                    last = Some(frame);
                }
            }
            Ok(None) => return (last.into_iter().collect(), true),
            Err(_) => {
                errors += 1;
                if errors > MAX_POST_SEEK_ERRORS {
                    return (last.into_iter().collect(), true);
                }
            }
        }
    }
}

// a painted video's surface is read here, off the engine thread
fn to_picture(frame: VideoFrame, planed: bool) -> Option<Picture> {
    let VideoFrame {
        width,
        height,
        bgra,
        surface,
        ..
    } = frame;
    let image = match &surface {
        Some(_) if planed && width > 0 && height > 0 => Image {
            premultiplied: false,
            levels: Default::default(),
            vector: None,
            width,
            height,
            pixels: Vec::new(),
        },
        Some(surface) if bgra.is_empty() => {
            // paint takes sdr, so later frames need no mapping on their way back
            surface.show_hdr(false);
            to_image(width, height, &surface.read().ok()?)?
        }
        _ => to_image(width, height, &bgra)?,
    };
    Some(Picture {
        image: Arc::new(image),
        surface,
        read: OnceLock::new(),
    })
}

fn to_image(width: u32, height: u32, bgra: &[u8]) -> Option<Image> {
    let area = width as usize * height as usize;
    if area == 0 || bgra.len() < area * 4 {
        return None;
    }
    let slice = &bgra.as_chunks::<4>().0[..area];
    // treat all-zero alpha as opaque rgbx for legacy decoders and mock fixtures
    let use_alpha = slice.iter().any(|pixel| pixel[3] != 0);
    let pixels = slice
        .iter()
        .map(|&[blue, green, red, alpha]| Color {
            red,
            green,
            blue,
            alpha: if use_alpha { alpha } else { 255 },
        })
        .collect();
    Some(Image {
        premultiplied: false,
        levels: Default::default(),
        vector: None,
        width,
        height,
        pixels,
    })
}

const MP4_VIDEO_TIMESCALE: u32 = 90_000;
const MP4_MOVIE_TIMESCALE: u32 = 1_000;
const MAX_DEMUX_SAMPLES: usize = 500_000;
const MAX_DEMUX_BOX_DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerKind {
    Mp4,
    Webm,
    Wav,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaRecorderState {
    Inactive,
    Recording,
    Paused,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WavSampleFormat {
    Pcm16,
    Float32,
}

pub struct DemuxedMedia {
    pub container: ContainerKind,
    pub mime_type: String,
    pub duration_us: u64,
    pub video_config: Option<VideoDecoderConfig>,
    pub video_chunks: Vec<EncodedVideoChunk>,
    pub audio_config: Option<AudioDecoderConfig>,
    pub audio_chunks: Vec<EncodedAudioChunk>,
    pub pcm_audio: Option<DecodedAudioData>,
}

impl DemuxedMedia {
    pub fn seek_video_keyframe_index(&self, target_pts_us: i64) -> Option<usize> {
        video_keyframe_index(&self.video_chunks, target_pts_us)
    }

    pub fn seek_audio_chunk_index(&self, target_pts_us: i64) -> Option<usize> {
        audio_chunk_index(&self.audio_chunks, target_pts_us)
    }
}

// locates the latest video keyframe in decode order whose pts is <= target_pts_us,
// handling b-frame reordered timestamps without assuming monotonic chunk pts
fn video_keyframe_index(chunks: &[EncodedVideoChunk], target_pts_us: i64) -> Option<usize> {
    if chunks.is_empty() {
        return None;
    }
    let mut best: Option<(i64, usize)> = None;
    let mut first_key: Option<usize> = None;
    for (idx, chunk) in chunks.iter().enumerate() {
        if chunk.kind != EncodedChunkKind::Key {
            continue;
        }
        if first_key.is_none() {
            first_key = Some(idx);
        }
        if chunk.timestamp_us <= target_pts_us
            && best.is_none_or(|(best_pts, _)| chunk.timestamp_us >= best_pts)
        {
            best = Some((chunk.timestamp_us, idx));
        }
    }
    best.map(|(_, idx)| idx).or(first_key).or(Some(0))
}

fn audio_chunk_index(chunks: &[EncodedAudioChunk], target_pts_us: i64) -> Option<usize> {
    if chunks.is_empty() {
        return None;
    }
    let mut best: Option<(i64, usize)> = None;
    for (idx, chunk) in chunks.iter().enumerate() {
        if chunk.timestamp_us <= target_pts_us
            && best.is_none_or(|(best_pts, _)| chunk.timestamp_us >= best_pts)
        {
            best = Some((chunk.timestamp_us, idx));
        }
    }
    best.map(|(_, idx)| idx).or(Some(0))
}

impl MediaSource {
    pub fn mp4_muxer() -> Mp4Muxer {
        Mp4Muxer::new()
    }

    pub fn webm_muxer() -> WebmMuxer {
        WebmMuxer::new()
    }

    pub fn wav_muxer(sample_rate: u32, channels: u16, float32: bool) -> Result<WavMuxer, String> {
        let format = if float32 {
            WavSampleFormat::Float32
        } else {
            WavSampleFormat::Pcm16
        };
        WavMuxer::new(sample_rate, channels, format)
    }

    pub fn media_recorder(mime_type: &str) -> Result<MediaRecorderHost, String> {
        MediaRecorderHost::new(mime_type)
    }

    pub fn demux_bytes(bytes: &[u8]) -> Result<DemuxedMedia, String> {
        ContainerDemuxer::demux(bytes)
    }

    pub fn parse_content_range(header: &str) -> Result<HttpContentRange, String> {
        HttpContentRange::parse(header)
    }

    pub fn format_byte_range(start: u64, end_inclusive: u64) -> Result<String, String> {
        Ok(HttpByteRange::closed(start, end_inclusive)?.to_header_value())
    }

    pub fn open_range_demuxer(
        fetcher: Arc<dyn ByteRangeFetcher>,
        chunk_size: usize,
    ) -> Result<ProgressiveMediaDemuxer, String> {
        ProgressiveMediaDemuxer::open(fetcher, chunk_size, 8 * 1024 * 1024)
    }

    pub fn open_http_range_demuxer(
        addr: std::net::SocketAddr,
        host: impl Into<String>,
        path: impl Into<String>,
        chunk_size: usize,
    ) -> Result<ProgressiveMediaDemuxer, String> {
        Self::open_range_demuxer(
            Arc::new(TcpHttpRangeFetcher::new(addr, host, path)),
            chunk_size,
        )
    }
}

fn is_annex_b(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1])
}

fn split_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let len = data.len();
    let mut i = 0usize;
    let mut current_start: Option<usize> = None;
    while i < len {
        let start_code_len = if i + 3 < len
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else if i + 2 < len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else {
            0
        };
        if start_code_len > 0 {
            if let Some(start) = current_start {
                let mut end = i;
                while end > start && data[end - 1] == 0 {
                    end -= 1;
                }
                if end > start {
                    nalus.push(&data[start..end]);
                }
            }
            i += start_code_len;
            current_start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(start) = current_start {
        let mut end = len;
        while end > start && data[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            nalus.push(&data[start..end]);
        }
    }
    nalus
}

fn build_avcc_from_params(sps_list: &[Vec<u8>], pps_list: &[Vec<u8>]) -> Option<Vec<u8>> {
    let first_sps = sps_list.first()?;
    if first_sps.len() < 4 || pps_list.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(16 + first_sps.len());
    out.push(1);
    out.push(first_sps[1]);
    out.push(first_sps[2]);
    out.push(first_sps[3]);
    // 4-byte length prefix field size
    out.push(0xFF);
    let sps_count = sps_list.len().min(31);
    out.push(0xE0 | sps_count as u8);
    for sps in sps_list.iter().take(sps_count) {
        if let Ok(len) = u16::try_from(sps.len()) {
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(sps);
        }
    }
    let pps_count = pps_list.len().min(255);
    out.push(pps_count as u8);
    for pps in pps_list.iter().take(pps_count) {
        if let Ok(len) = u16::try_from(pps.len()) {
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(pps);
        }
    }
    Some(out)
}

fn build_hvcc_from_params(
    vps_list: &[Vec<u8>],
    sps_list: &[Vec<u8>],
    pps_list: &[Vec<u8>],
) -> Option<Vec<u8>> {
    if sps_list.is_empty() && pps_list.is_empty() {
        return None;
    }
    let mut arrays: Vec<(u8, &[Vec<u8>])> = Vec::new();
    if !vps_list.is_empty() {
        arrays.push((32, vps_list));
    }
    if !sps_list.is_empty() {
        arrays.push((33, sps_list));
    }
    if !pps_list.is_empty() {
        arrays.push((34, pps_list));
    }
    let mut out = Vec::with_capacity(48);
    out.push(1);
    // general profile space/tier/idc, compatibility flags, constraint flags, level idc
    out.extend_from_slice(&[
        0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 93,
    ]);
    out.extend_from_slice(&0xF000u16.to_be_bytes());
    out.push(0xFC);
    out.push(0xFD);
    out.push(0xF8);
    out.push(0xF8);
    out.extend_from_slice(&0u16.to_be_bytes());
    // 4-byte length prefix
    out.push(0x0F);
    out.push(arrays.len() as u8);
    for (nal_type, list) in arrays {
        out.push(0x80 | (nal_type & 0x3F));
        let count = list.len().min(u16::MAX as usize) as u16;
        out.extend_from_slice(&count.to_be_bytes());
        for nalu in list.iter().take(count as usize) {
            if let Ok(len) = u16::try_from(nalu.len()) {
                out.extend_from_slice(&len.to_be_bytes());
                out.extend_from_slice(nalu);
            }
        }
    }
    Some(out)
}

fn convert_h264_sample_for_mp4(
    data: &[u8],
    sps_out: &mut Vec<Vec<u8>>,
    pps_out: &mut Vec<Vec<u8>>,
) -> Result<Vec<u8>, String> {
    if !is_annex_b(data) {
        return Ok(data.to_vec());
    }
    let nalus = split_annex_b_nalus(data);
    let mut sample = Vec::with_capacity(data.len() + nalus.len() * 4);
    let mut fallback = Vec::with_capacity(data.len() + nalus.len() * 4);
    for nalu in nalus {
        let Some(&hdr) = nalu.first() else {
            continue;
        };
        let nal_type = hdr & 0x1F;
        let len_u32 = u32::try_from(nalu.len())
            .map_err(|_| "h264 nalu exceeds u32 byte length".to_string())?;
        fallback.extend_from_slice(&len_u32.to_be_bytes());
        fallback.extend_from_slice(nalu);
        match nal_type {
            7 => {
                if !sps_out.iter().any(|existing| existing.as_slice() == nalu) {
                    sps_out.push(nalu.to_vec());
                }
            }
            8 => {
                if !pps_out.iter().any(|existing| existing.as_slice() == nalu) {
                    pps_out.push(nalu.to_vec());
                }
            }
            9 => {}
            _ => {
                sample.extend_from_slice(&len_u32.to_be_bytes());
                sample.extend_from_slice(nalu);
            }
        }
    }
    if sample.is_empty() {
        Ok(fallback)
    } else {
        Ok(sample)
    }
}

fn convert_hevc_sample_for_mp4(
    data: &[u8],
    vps_out: &mut Vec<Vec<u8>>,
    sps_out: &mut Vec<Vec<u8>>,
    pps_out: &mut Vec<Vec<u8>>,
) -> Result<Vec<u8>, String> {
    if !is_annex_b(data) {
        return Ok(data.to_vec());
    }
    let nalus = split_annex_b_nalus(data);
    let mut sample = Vec::with_capacity(data.len() + nalus.len() * 4);
    let mut fallback = Vec::with_capacity(data.len() + nalus.len() * 4);
    for nalu in nalus {
        let Some(&hdr) = nalu.first() else {
            continue;
        };
        let nal_type = (hdr >> 1) & 0x3F;
        let len_u32 = u32::try_from(nalu.len())
            .map_err(|_| "hevc nalu exceeds u32 byte length".to_string())?;
        fallback.extend_from_slice(&len_u32.to_be_bytes());
        fallback.extend_from_slice(nalu);
        match nal_type {
            32 => {
                if !vps_out.iter().any(|existing| existing.as_slice() == nalu) {
                    vps_out.push(nalu.to_vec());
                }
            }
            33 => {
                if !sps_out.iter().any(|existing| existing.as_slice() == nalu) {
                    sps_out.push(nalu.to_vec());
                }
            }
            34 => {
                if !pps_out.iter().any(|existing| existing.as_slice() == nalu) {
                    pps_out.push(nalu.to_vec());
                }
            }
            35 => {}
            _ => {
                sample.extend_from_slice(&len_u32.to_be_bytes());
                sample.extend_from_slice(nalu);
            }
        }
    }
    if sample.is_empty() {
        Ok(fallback)
    } else {
        Ok(sample)
    }
}

const AAC_SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

fn synthesize_aac_specific_config(sample_rate: u32, channels: u32) -> Vec<u8> {
    let object_type: u8 = 2;
    let ch = channels.clamp(1, 7) as u8;
    if let Some(freq_idx) = AAC_SAMPLE_RATES.iter().position(|&r| r == sample_rate) {
        let idx = freq_idx as u8;
        vec![
            (object_type << 3) | (idx >> 1),
            ((idx & 1) << 7) | (ch << 3),
        ]
    } else {
        let freq_idx = 0x0Fu8;
        let r = sample_rate & 0x00FF_FFFF;
        vec![
            (object_type << 3) | (freq_idx >> 1),
            ((freq_idx & 1) << 7) | ((r >> 17) as u8 & 0x7F),
            ((r >> 9) as u8),
            ((r >> 1) as u8),
            (((r & 1) as u8) << 7) | (ch << 3),
        ]
    }
}

fn strip_aac_adts_if_present(data: &[u8]) -> (&[u8], Option<Vec<u8>>) {
    if data.len() >= 7 && data[0] == 0xFF && (data[1] & 0xF0) == 0xF0 {
        let protection_absent = (data[1] & 0x01) != 0;
        let header_len = if protection_absent { 7usize } else { 9usize };
        let frame_len = ((usize::from(data[3] & 0x03)) << 11)
            | (usize::from(data[4]) << 3)
            | (usize::from(data[5]) >> 5);
        if data.len() >= header_len && frame_len >= header_len && frame_len <= data.len() {
            let object_type = ((data[2] >> 6) & 0x03) + 1;
            let freq_idx = (data[2] >> 2) & 0x0F;
            let ch = ((data[2] & 0x01) << 2) | ((data[3] >> 6) & 0x03);
            let asc = vec![
                (object_type << 3) | (freq_idx >> 1),
                ((freq_idx & 1) << 7) | (ch << 3),
            ];
            return (&data[header_len..frame_len], Some(asc));
        }
    }
    (data, None)
}

pub(crate) fn opus_duration_us(packet: &[u8]) -> Result<u64, String> {
    let &toc = packet.first().ok_or("empty opus packet")?;
    let frame = match toc >> 3 {
        config @ 0..=11 => [10_000, 20_000, 40_000, 60_000][usize::from(config % 4)],
        config @ 12..=15 => [10_000, 20_000][usize::from(config % 2)],
        config => 2_500 << (config % 4),
    };
    let count = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u64::from(packet.get(1).ok_or("missing opus frame count")? & 63),
    };
    let duration = frame * count;
    if !(1..=120_000).contains(&duration) {
        return Err("invalid opus packet duration".into());
    }
    Ok(duration)
}

fn synthesize_opus_head(sample_rate: u32, channels: u32, existing: Option<&[u8]>) -> Vec<u8> {
    if let Some(raw) = existing
        && raw.len() >= 19
        && raw.starts_with(b"OpusHead")
    {
        return raw.to_vec();
    }
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1);
    head.push(channels.clamp(1, 255) as u8);
    // standard 312-sample (6.5 ms at 48 khz) encoder pre-skip
    head.extend_from_slice(&312u16.to_le_bytes());
    head.extend_from_slice(&sample_rate.to_le_bytes());
    head.extend_from_slice(&0i16.to_le_bytes());
    head.push(0);
    head
}

fn opus_head_to_dops(opus_head: &[u8]) -> Vec<u8> {
    let channels = opus_head.get(9).copied().unwrap_or(2);
    let pre_skip = opus_head
        .get(10..12)
        .and_then(|s| s.try_into().ok())
        .map(u16::from_le_bytes)
        .unwrap_or(312);
    let input_rate = opus_head
        .get(12..16)
        .and_then(|s| s.try_into().ok())
        .map(u32::from_le_bytes)
        .unwrap_or(48_000);
    let gain = opus_head
        .get(16..18)
        .and_then(|s| s.try_into().ok())
        .map(i16::from_le_bytes)
        .unwrap_or(0);
    let mapping = opus_head.get(18).copied().unwrap_or(0);
    let mut dops = Vec::with_capacity(11 + opus_head.len().saturating_sub(19));
    dops.push(0);
    dops.push(channels);
    dops.extend_from_slice(&pre_skip.to_be_bytes());
    dops.extend_from_slice(&input_rate.to_be_bytes());
    dops.extend_from_slice(&gain.to_be_bytes());
    dops.push(mapping);
    if mapping > 0 && opus_head.len() > 19 {
        dops.extend_from_slice(&opus_head[19..]);
    }
    dops
}

fn dops_to_opus_head(dops: &[u8], fallback_rate: u32, fallback_channels: u32) -> Vec<u8> {
    if dops.len() < 11 {
        return synthesize_opus_head(fallback_rate, fallback_channels, None);
    }
    let channels = dops[1];
    let pre_skip = u16::from_be_bytes([dops[2], dops[3]]);
    let input_rate = u32::from_be_bytes([dops[4], dops[5], dops[6], dops[7]]);
    let gain = i16::from_be_bytes([dops[8], dops[9]]);
    let mapping = dops[10];
    let mut head = Vec::with_capacity(19 + dops.len().saturating_sub(11));
    head.extend_from_slice(b"OpusHead");
    head.push(1);
    head.push(channels);
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&input_rate.to_le_bytes());
    head.extend_from_slice(&gain.to_le_bytes());
    head.push(mapping);
    if mapping > 0 && dops.len() > 11 {
        head.extend_from_slice(&dops[11..]);
    }
    head
}

fn write_mp4_box(out: &mut Vec<u8>, tag: &[u8; 4], body: &[u8]) {
    let total = 8u32.saturating_add(body.len() as u32);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(body);
}

fn write_mp4_fullbox(out: &mut Vec<u8>, tag: &[u8; 4], version: u8, flags: u32, body: &[u8]) {
    let total = 12u32.saturating_add(body.len() as u32);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(tag);
    let vf = (u32::from(version) << 24) | (flags & 0x00FF_FFFF);
    out.extend_from_slice(&vf.to_be_bytes());
    out.extend_from_slice(body);
}

fn write_mp4_descr_len(out: &mut Vec<u8>, len: usize) {
    let len = len as u32;
    if len >= (1 << 21) {
        out.push(((len >> 21) as u8 & 0x7F) | 0x80);
    }
    if len >= (1 << 14) {
        out.push(((len >> 14) as u8 & 0x7F) | 0x80);
    }
    if len >= (1 << 7) {
        out.push(((len >> 7) as u8 & 0x7F) | 0x80);
    }
    out.push((len & 0x7F) as u8);
}

fn build_esds_body(track_id: u16, asc: &[u8]) -> Vec<u8> {
    let mut dec_spec = Vec::with_capacity(2 + asc.len());
    dec_spec.push(0x05);
    write_mp4_descr_len(&mut dec_spec, asc.len());
    dec_spec.extend_from_slice(asc);

    let mut dec_cfg_body = Vec::with_capacity(13 + dec_spec.len());
    dec_cfg_body.push(0x40);
    dec_cfg_body.push(0x15);
    dec_cfg_body.extend_from_slice(&[0, 0, 0]);
    dec_cfg_body.extend_from_slice(&128_000u32.to_be_bytes());
    dec_cfg_body.extend_from_slice(&128_000u32.to_be_bytes());
    dec_cfg_body.extend_from_slice(&dec_spec);

    let mut dec_cfg = Vec::with_capacity(2 + dec_cfg_body.len());
    dec_cfg.push(0x04);
    write_mp4_descr_len(&mut dec_cfg, dec_cfg_body.len());
    dec_cfg.extend_from_slice(&dec_cfg_body);

    let sl_cfg = [0x06u8, 0x01, 0x02];
    let mut es_body = Vec::with_capacity(3 + dec_cfg.len() + sl_cfg.len());
    es_body.extend_from_slice(&track_id.to_be_bytes());
    es_body.push(0x00);
    es_body.extend_from_slice(&dec_cfg);
    es_body.extend_from_slice(&sl_cfg);

    let mut out = Vec::with_capacity(2 + es_body.len());
    out.push(0x03);
    write_mp4_descr_len(&mut out, es_body.len());
    out.extend_from_slice(&es_body);
    out
}

fn us_to_ticks(us: i64, timescale: u32) -> i64 {
    let num = i128::from(us) * i128::from(timescale);
    let rounded = if num >= 0 {
        (num + 500_000) / 1_000_000
    } else {
        (num - 500_000) / 1_000_000
    };
    rounded.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn ticks_to_us(ticks: i64, timescale: u32) -> i64 {
    if timescale == 0 {
        return 0;
    }
    let den = i128::from(timescale);
    let num = i128::from(ticks) * 1_000_000;
    let rounded = if num >= 0 {
        (num + den / 2) / den
    } else {
        (num - den / 2) / den
    };
    rounded.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

#[derive(Clone)]
struct Mp4Sample {
    pts_us: i64,
    duration_us: Option<u64>,
    is_key: bool,
    data: Vec<u8>,
}

#[derive(Clone)]
struct Mp4VideoTrack {
    codec: MediaCodec,
    width: u32,
    height: u32,
    timescale: u32,
    description: Option<Vec<u8>>,
    vps: Vec<Vec<u8>>,
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
    samples: Vec<Mp4Sample>,
    fragmented_until: u64,
}

#[derive(Clone)]
struct Mp4AudioTrack {
    codec: MediaCodec,
    sample_rate: u32,
    channels: u32,
    timescale: u32,
    description: Option<Vec<u8>>,
    samples: Vec<Mp4Sample>,
    fragmented_until: u64,
}

impl Mp4AudioTrack {
    fn default_delta(&self) -> u32 {
        if self.codec == MediaCodec::Opus {
            960
        } else {
            1024
        }
    }
}

struct Mp4TrackTiming {
    dts: Vec<u64>,
    durations: Vec<u32>,
    cts_offsets: Vec<i32>,
    has_ctts: bool,
    ctts_signed: bool,
    total_duration: u64,
    min_pts_us: i64,
}

fn compute_mp4_track_timing(
    samples: &[Mp4Sample],
    timescale: u32,
    default_delta: u32,
) -> Mp4TrackTiming {
    if samples.is_empty() {
        return Mp4TrackTiming {
            dts: Vec::new(),
            durations: Vec::new(),
            cts_offsets: Vec::new(),
            has_ctts: false,
            ctts_signed: false,
            total_duration: 0,
            min_pts_us: 0,
        };
    }
    let min_pts = samples.iter().map(|s| s.pts_us).min().unwrap_or(0);
    let pts_ticks: Vec<i64> = samples
        .iter()
        .map(|s| us_to_ticks(s.pts_us.saturating_sub(min_pts), timescale))
        .collect();
    let monotonic = pts_ticks.windows(2).all(|w| w[1] >= w[0]);

    let mut dts = Vec::with_capacity(samples.len());
    let mut durations = Vec::with_capacity(samples.len());
    let mut cts_offsets = Vec::with_capacity(samples.len());
    let mut has_ctts = false;
    let mut ctts_signed = false;

    if monotonic {
        let mut cursor = 0u64;
        for i in 0..samples.len() {
            let target = pts_ticks[i].max(0) as u64;
            let sample_dts = if i == 0 {
                0
            } else {
                target.max(cursor.saturating_add(1))
            };
            if i > 0 {
                let prev_delta = sample_dts
                    .saturating_sub(dts[i - 1])
                    .clamp(1, u64::from(u32::MAX)) as u32;
                durations.push(prev_delta);
            }
            dts.push(sample_dts);
            let cts = (pts_ticks[i] - sample_dts as i64)
                .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            if cts != 0 {
                has_ctts = true;
                if cts < 0 {
                    ctts_signed = true;
                }
            }
            cts_offsets.push(cts);
            cursor = sample_dts;
        }
        let last_dur = samples
            .last()
            .and_then(|s| s.duration_us)
            .map(|d| us_to_ticks(d as i64, timescale).max(1) as u32)
            .or_else(|| durations.last().copied())
            .unwrap_or(default_delta.max(1));
        durations.push(last_dur);
    } else {
        let mut cursor = 0u64;
        for sample in samples {
            let delta = sample
                .duration_us
                .map(|d| us_to_ticks(d as i64, timescale).clamp(1, i64::from(u32::MAX)) as u32)
                .unwrap_or(default_delta.max(1));
            dts.push(cursor);
            durations.push(delta);
            cursor = cursor.saturating_add(u64::from(delta));
        }
        for i in 0..samples.len() {
            let cts = (pts_ticks[i] - dts[i] as i64).clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                as i32;
            if cts != 0 {
                has_ctts = true;
                if cts < 0 {
                    ctts_signed = true;
                }
            }
            cts_offsets.push(cts);
        }
    }

    let total_duration = dts
        .last()
        .copied()
        .unwrap_or(0)
        .saturating_add(u64::from(durations.last().copied().unwrap_or(0)));
    Mp4TrackTiming {
        dts,
        durations,
        cts_offsets,
        has_ctts,
        ctts_signed,
        total_duration,
        min_pts_us: min_pts,
    }
}

struct Mp4ChunkRun {
    sample_count: u32,
    mdat_relative_offset: u64,
}

// pure-rust iso bmff (mp4) fast-start muxer supporting h264, hevc, vp9, av1, aac, and opus
pub struct Mp4Muxer {
    video: Option<Mp4VideoTrack>,
    audio: Option<Mp4AudioTrack>,
    fragments: u32,
}

impl Default for Mp4Muxer {
    fn default() -> Self {
        Self::new()
    }
}

impl Mp4Muxer {
    pub fn new() -> Self {
        Self {
            video: None,
            audio: None,
            fragments: 0,
        }
    }

    pub fn add_video_track(
        &mut self,
        codec: MediaCodec,
        width: u32,
        height: u32,
        description: Option<&[u8]>,
    ) -> Result<(), String> {
        if !codec.is_video() || codec == MediaCodec::Vp8 {
            return Err(format!("unsupported mp4 video codec: {codec:?}"));
        }
        if width == 0 || height == 0 || width > MAX_WEBCODECS_DIM || height > MAX_WEBCODECS_DIM {
            return Err(format!("invalid mp4 video dimensions {width}x{height}"));
        }
        let mut vps = Vec::new();
        let mut sps = Vec::new();
        let mut pps = Vec::new();
        let parsed_desc = match (codec, description) {
            (MediaCodec::H264, Some(desc)) if is_annex_b(desc) => {
                let _ = convert_h264_sample_for_mp4(desc, &mut sps, &mut pps)?;
                build_avcc_from_params(&sps, &pps)
            }
            (MediaCodec::Hevc, Some(desc)) if is_annex_b(desc) => {
                let _ = convert_hevc_sample_for_mp4(desc, &mut vps, &mut sps, &mut pps)?;
                build_hvcc_from_params(&vps, &sps, &pps)
            }
            (_, Some(desc)) if !desc.is_empty() => Some(desc.to_vec()),
            _ => None,
        };
        self.video = Some(Mp4VideoTrack {
            codec,
            width,
            height,
            timescale: MP4_VIDEO_TIMESCALE,
            description: parsed_desc,
            vps,
            sps,
            pps,
            samples: Vec::new(),
            fragmented_until: 0,
        });
        Ok(())
    }

    pub fn add_audio_track(
        &mut self,
        codec: MediaCodec,
        sample_rate: u32,
        channels: u32,
        description: Option<&[u8]>,
    ) -> Result<(), String> {
        if !codec.is_audio() || codec == MediaCodec::Vorbis {
            return Err(format!("unsupported mp4 audio codec: {codec:?}"));
        }
        if !(MIN_WEBCODECS_AUDIO_RATE..=MAX_WEBCODECS_AUDIO_RATE).contains(&sample_rate)
            || !(1..=MAX_WEBCODECS_AUDIO_CHANNELS).contains(&channels)
        {
            return Err(format!(
                "invalid mp4 audio format {sample_rate} hz / {channels} ch"
            ));
        }
        let timescale = match codec {
            MediaCodec::Opus => 48_000,
            MediaCodec::Aac => sample_rate,
            _ => unreachable!(),
        };
        self.audio = Some(Mp4AudioTrack {
            codec,
            sample_rate,
            channels,
            timescale,
            description: description.filter(|d| !d.is_empty()).map(|d| d.to_vec()),
            samples: Vec::new(),
            fragmented_until: 0,
        });
        Ok(())
    }

    pub fn write_video_packet(&mut self, packet: &EncodedVideoPacket) -> Result<(), String> {
        if self.video.is_none() {
            let cfg = packet
                .decoder_config
                .as_ref()
                .ok_or_else(|| "mp4 video track not configured before first packet".to_string())?;
            let codec = MediaCodec::from_rfc6381(&cfg.codec)
                .filter(|c| c.is_video())
                .ok_or_else(|| format!("unsupported mp4 video codec: {}", cfg.codec))?;
            let width = cfg
                .coded_width
                .ok_or_else(|| "mp4 video config missing coded_width".to_string())?;
            let height = cfg
                .coded_height
                .ok_or_else(|| "mp4 video config missing coded_height".to_string())?;
            self.add_video_track(codec, width, height, cfg.description.as_deref())?;
        }
        let track = self.video.as_mut().expect("video track initialized");
        if track.description.is_none()
            && let Some(desc) = packet
                .decoder_config
                .as_ref()
                .and_then(|c| c.description.as_deref())
            && !desc.is_empty()
        {
            track.description = Some(desc.to_vec());
        }
        if packet.chunk.data.is_empty() {
            return Err("mp4 video packet payload must not be empty".to_string());
        }
        let payload = match track.codec {
            MediaCodec::H264 => {
                convert_h264_sample_for_mp4(&packet.chunk.data, &mut track.sps, &mut track.pps)?
            }
            MediaCodec::Hevc => convert_hevc_sample_for_mp4(
                &packet.chunk.data,
                &mut track.vps,
                &mut track.sps,
                &mut track.pps,
            )?,
            MediaCodec::Vp9 | MediaCodec::Av1 => packet.chunk.data.to_vec(),
            _ => unreachable!(),
        };
        track.samples.push(Mp4Sample {
            pts_us: packet.chunk.timestamp_us,
            duration_us: packet.chunk.duration_us,
            is_key: packet.chunk.kind == EncodedChunkKind::Key,
            data: payload,
        });
        Ok(())
    }

    pub fn write_audio_packet(&mut self, packet: &EncodedAudioPacket) -> Result<(), String> {
        if self.audio.is_none() {
            let cfg = packet
                .decoder_config
                .as_ref()
                .ok_or_else(|| "mp4 audio track not configured before first packet".to_string())?;
            let codec = MediaCodec::from_rfc6381(&cfg.codec)
                .filter(|c| c.is_audio())
                .ok_or_else(|| format!("unsupported mp4 audio codec: {}", cfg.codec))?;
            self.add_audio_track(
                codec,
                cfg.sample_rate,
                cfg.number_of_channels,
                cfg.description.as_deref(),
            )?;
        }
        let track = self.audio.as_mut().expect("audio track initialized");
        if track.description.is_none()
            && let Some(desc) = packet
                .decoder_config
                .as_ref()
                .and_then(|c| c.description.as_deref())
            && !desc.is_empty()
        {
            track.description = Some(desc.to_vec());
        }
        if packet.chunk.data.is_empty() {
            return Err("mp4 audio packet payload must not be empty".to_string());
        }
        let payload = match track.codec {
            MediaCodec::Aac => {
                let (raw, adts_asc) = strip_aac_adts_if_present(&packet.chunk.data);
                if track.description.is_none()
                    && let Some(asc) = adts_asc
                {
                    track.description = Some(asc);
                }
                raw.to_vec()
            }
            MediaCodec::Opus => packet.chunk.data.to_vec(),
            _ => unreachable!(),
        };
        track.samples.push(Mp4Sample {
            pts_us: packet.chunk.timestamp_us,
            duration_us: packet.chunk.duration_us,
            is_key: true,
            data: payload,
        });
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn file_type(&self) -> Vec<u8> {
        let mut body = Vec::with_capacity(24);
        body.extend_from_slice(b"isom");
        body.extend_from_slice(&0x0000_0200u32.to_be_bytes());
        body.extend_from_slice(if self.fragments > 0 { b"iso5" } else { b"isom" });
        body.extend_from_slice(b"iso2");
        if let Some(v) = &self.video {
            body.extend_from_slice(match v.codec {
                MediaCodec::H264 => b"avc1",
                MediaCodec::Hevc => b"hvc1",
                MediaCodec::Vp9 => b"vp09",
                MediaCodec::Av1 => b"av01",
                _ => b"mp41",
            });
        }
        body.extend_from_slice(b"mp41");
        let mut out = Vec::with_capacity(8 + body.len());
        write_mp4_box(&mut out, b"ftyp", &body);
        out
    }

    // takes the samples written so far as the next piece of a fragmented file, whose first
    // piece also carries the headers, so every track must be configured by then
    pub fn flush(&mut self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        if self.fragments == 0 {
            if self.video.is_none() && self.audio.is_none() {
                return Err("mp4 muxer requires at least one track".to_string());
            }
            self.fragments = 1;
            out = self.file_type();
            out.extend_from_slice(&self.fragmented_moov()?);
        }
        let video = self.video.as_mut().map(|v| {
            let samples = std::mem::take(&mut v.samples);
            let until = &mut v.fragmented_until;
            Mp4TrackFragment::new(1, samples, v.timescale, v.timescale / 30, until)
        });
        let audio_id = 1 + u32::from(self.video.is_some());
        let audio = self.audio.as_mut().map(|a| {
            let samples = std::mem::take(&mut a.samples);
            let delta = a.default_delta();
            let until = &mut a.fragmented_until;
            Mp4TrackFragment::new(audio_id, samples, a.timescale, delta, until)
        });
        let tracks: Vec<_> = [video, audio].into_iter().flatten().flatten().collect();
        if !tracks.is_empty() {
            write_mp4_fragment(&mut out, self.fragments, &tracks)?;
            self.fragments = self.fragments.saturating_add(1);
        }
        Ok(out)
    }

    // the headers of a fragmented file: tracks without samples, and an mvex announcing fragments
    fn fragmented_moov(&self) -> Result<Vec<u8>, String> {
        let video = self.video.as_ref().map(|v| Mp4VideoTrack {
            samples: Vec::new(),
            ..v.clone()
        });
        let audio = self.audio.as_ref().map(|a| Mp4AudioTrack {
            samples: Vec::new(),
            ..a.clone()
        });
        let timing = compute_mp4_track_timing(&[], 1, 1);
        let moov = build_mp4_moov(
            video.as_ref(),
            Some(&timing),
            &[],
            audio.as_ref(),
            Some(&timing),
            &[],
            0,
            false,
        )?;
        let mut mvex = Vec::new();
        for track_id in 1..=u32::from(video.is_some()) + u32::from(audio.is_some()) {
            let body: Vec<u8> = [track_id, 1, 0, 0, 0]
                .iter()
                .flat_map(|field| field.to_be_bytes())
                .collect();
            write_mp4_fullbox(&mut mvex, b"trex", 0, 0, &body);
        }
        let mut body = moov[8..].to_vec();
        write_mp4_box(&mut body, b"mvex", &mvex);
        let mut out = Vec::with_capacity(8 + body.len());
        write_mp4_box(&mut out, b"moov", &body);
        Ok(out)
    }

    pub fn finish(self) -> Result<Vec<u8>, String> {
        let has_video = self.video.as_ref().is_some_and(|v| !v.samples.is_empty());
        let has_audio = self.audio.as_ref().is_some_and(|a| !a.samples.is_empty());
        if !has_video && !has_audio {
            return Err("mp4 muxer requires at least one video or audio sample".to_string());
        }

        let video_timing = self
            .video
            .as_ref()
            .filter(|v| !v.samples.is_empty())
            .map(|v| compute_mp4_track_timing(&v.samples, v.timescale, v.timescale / 30));
        let audio_timing = self
            .audio
            .as_ref()
            .filter(|a| !a.samples.is_empty())
            .map(|a| compute_mp4_track_timing(&a.samples, a.timescale, a.default_delta()));

        // interleave video and audio payloads into mdat in movie-timeline dts order
        let mut order: Vec<(i64, u8, usize)> = Vec::new();
        if let (Some(v), Some(vt)) = (&self.video, &video_timing) {
            for (idx, &dts) in vt.dts.iter().enumerate() {
                let movie_dts_us = vt
                    .min_pts_us
                    .saturating_add(ticks_to_us(dts as i64, v.timescale));
                order.push((movie_dts_us, 0, idx));
            }
        }
        if let (Some(a), Some(at)) = (&self.audio, &audio_timing) {
            for (idx, &dts) in at.dts.iter().enumerate() {
                let movie_dts_us = at
                    .min_pts_us
                    .saturating_add(ticks_to_us(dts as i64, a.timescale));
                order.push((movie_dts_us, 1, idx));
            }
        }
        order.sort_by_key(|&(movie_dts_us, kind, idx)| (movie_dts_us, kind, idx));

        let mut mdat_body = Vec::new();
        let mut video_runs: Vec<Mp4ChunkRun> = Vec::new();
        let mut audio_runs: Vec<Mp4ChunkRun> = Vec::new();
        let mut prev_kind: Option<u8> = None;
        for (_, kind, idx) in order {
            let bytes = if kind == 0 {
                &self.video.as_ref().unwrap().samples[idx].data
            } else {
                &self.audio.as_ref().unwrap().samples[idx].data
            };
            let rel_offset = mdat_body.len() as u64;
            mdat_body.extend_from_slice(bytes);
            let runs = if kind == 0 {
                &mut video_runs
            } else {
                &mut audio_runs
            };
            if prev_kind == Some(kind)
                && let Some(last) = runs.last_mut()
            {
                last.sample_count = last.sample_count.saturating_add(1);
            } else {
                runs.push(Mp4ChunkRun {
                    sample_count: 1,
                    mdat_relative_offset: rel_offset,
                });
            }
            prev_kind = Some(kind);
        }

        let ftyp = self.file_type();

        // two-pass fast-start layout places moov before mdat with exact absolute chunk offsets
        let moov_pass1 = build_mp4_moov(
            self.video.as_ref().filter(|v| !v.samples.is_empty()),
            video_timing.as_ref(),
            &video_runs,
            self.audio.as_ref().filter(|a| !a.samples.is_empty()),
            audio_timing.as_ref(),
            &audio_runs,
            0,
            false,
        )?;
        let mdat_header_len = if mdat_body.len() as u64 + 8 > u64::from(u32::MAX) {
            16u64
        } else {
            8u64
        };
        let tentative_base = ftyp.len() as u64 + moov_pass1.len() as u64 + mdat_header_len;
        let use_co64 = tentative_base + mdat_body.len() as u64 > u64::from(u32::MAX);
        let moov_size = if use_co64 {
            build_mp4_moov(
                self.video.as_ref().filter(|v| !v.samples.is_empty()),
                video_timing.as_ref(),
                &video_runs,
                self.audio.as_ref().filter(|a| !a.samples.is_empty()),
                audio_timing.as_ref(),
                &audio_runs,
                0,
                true,
            )?
            .len() as u64
        } else {
            moov_pass1.len() as u64
        };
        let mdat_data_offset = ftyp.len() as u64 + moov_size + mdat_header_len;
        let moov = build_mp4_moov(
            self.video.as_ref().filter(|v| !v.samples.is_empty()),
            video_timing.as_ref(),
            &video_runs,
            self.audio.as_ref().filter(|a| !a.samples.is_empty()),
            audio_timing.as_ref(),
            &audio_runs,
            mdat_data_offset,
            use_co64,
        )?;
        debug_assert_eq!(moov.len() as u64, moov_size);

        let mut out = Vec::with_capacity(
            ftyp.len() + moov.len() + mdat_header_len as usize + mdat_body.len(),
        );
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&moov);
        if mdat_header_len == 16 {
            out.extend_from_slice(&1u32.to_be_bytes());
            out.extend_from_slice(b"mdat");
            out.extend_from_slice(&(16u64 + mdat_body.len() as u64).to_be_bytes());
        } else {
            let total = (8 + mdat_body.len()) as u32;
            out.extend_from_slice(&total.to_be_bytes());
            out.extend_from_slice(b"mdat");
        }
        out.extend_from_slice(&mdat_body);
        Ok(out)
    }
}

struct Mp4TrackFragment {
    track_id: u32,
    start: u64,
    // how much later than its composition time the first sample had to start
    held_back: i64,
    timing: Mp4TrackTiming,
    samples: Vec<Mp4Sample>,
}

impl Mp4TrackFragment {
    fn new(
        track_id: u32,
        samples: Vec<Mp4Sample>,
        timescale: u32,
        default_delta: u32,
        until: &mut u64,
    ) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        let timing = compute_mp4_track_timing(&samples, timescale, default_delta);
        let wanted = us_to_ticks(timing.min_pts_us, timescale);
        let start = (wanted.max(0) as u64).max(*until);
        *until = start + timing.dts.last().copied().unwrap_or(0) + 1;
        Some(Self {
            track_id,
            start,
            held_back: start as i64 - wanted,
            timing,
            samples,
        })
    }

    fn write(&self, moof_body: &mut Vec<u8>, data_offset: u32) {
        let mut traf = Vec::new();
        // the default-base-is-moof flag
        write_mp4_fullbox(
            &mut traf,
            b"tfhd",
            0,
            0x02_0000,
            &self.track_id.to_be_bytes(),
        );
        write_mp4_fullbox(&mut traf, b"tfdt", 1, 0, &self.start.to_be_bytes());
        let mut runs = Vec::with_capacity(8 + self.samples.len() * 16);
        runs.extend_from_slice(&(self.samples.len() as u32).to_be_bytes());
        runs.extend_from_slice(&data_offset.to_be_bytes());
        for (index, sample) in self.samples.iter().enumerate() {
            let flags: u32 = if sample.is_key {
                0x0200_0000
            } else {
                0x0101_0000
            };
            let offset = i64::from(self.timing.cts_offsets[index]) - self.held_back;
            let offset = offset.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            runs.extend_from_slice(&self.timing.durations[index].to_be_bytes());
            runs.extend_from_slice(&(sample.data.len() as u32).to_be_bytes());
            runs.extend_from_slice(&flags.to_be_bytes());
            runs.extend_from_slice(&offset.to_be_bytes());
        }
        // data offset, then per sample duration, size, flags and a signed composition offset
        write_mp4_fullbox(&mut traf, b"trun", 1, 0x0F01, &runs);
        write_mp4_box(moof_body, b"traf", &traf);
    }
}

fn write_mp4_fragment(
    out: &mut Vec<u8>,
    sequence: u32,
    tracks: &[Mp4TrackFragment],
) -> Result<(), String> {
    let moof = |header: usize| {
        let mut body = Vec::new();
        write_mp4_fullbox(&mut body, b"mfhd", 0, 0, &sequence.to_be_bytes());
        let mut offset = header;
        for track in tracks {
            track.write(&mut body, offset as u32);
            offset += track.samples.iter().map(|s| s.data.len()).sum::<usize>();
        }
        let mut moof = Vec::with_capacity(8 + body.len());
        write_mp4_box(&mut moof, b"moof", &body);
        (moof, offset - header)
    };
    let (sized, payload) = moof(0);
    let header = sized.len() + 8;
    if header + payload > i32::MAX as usize {
        return Err("mp4 fragment exceeds 2 GiB".to_string());
    }
    out.extend_from_slice(&moof(header).0);
    out.extend_from_slice(&(8 + payload as u32).to_be_bytes());
    out.extend_from_slice(b"mdat");
    for sample in tracks.iter().flat_map(|track| &track.samples) {
        out.extend_from_slice(&sample.data);
    }
    Ok(())
}

fn mp4_track_movie_span_ms(timing: &Mp4TrackTiming, timescale: u32) -> u64 {
    let active_ms = ((u128::from(timing.total_duration) * u128::from(MP4_MOVIE_TIMESCALE)
        + u128::from(timescale) / 2)
        / u128::from(timescale.max(1))) as u64;
    if timing.min_pts_us >= 0 {
        let delay_ms = us_to_ticks(timing.min_pts_us, MP4_MOVIE_TIMESCALE).max(0) as u64;
        delay_ms.saturating_add(active_ms)
    } else {
        let trim_ms = us_to_ticks(-timing.min_pts_us, MP4_MOVIE_TIMESCALE).max(0) as u64;
        active_ms.saturating_sub(trim_ms)
    }
}

fn build_mp4_edts(
    edit_offset_us: i64,
    active_duration: u64,
    track_timescale: u32,
) -> Option<Vec<u8>> {
    if edit_offset_us == 0 {
        return None;
    }
    let active_ms = ((u128::from(active_duration) * u128::from(MP4_MOVIE_TIMESCALE)
        + u128::from(track_timescale) / 2)
        / u128::from(track_timescale.max(1)))
    .max(1) as u64;
    let mut entries: Vec<(u64, i64)> = Vec::with_capacity(2);
    if edit_offset_us > 0 {
        let delay_ms = us_to_ticks(edit_offset_us, MP4_MOVIE_TIMESCALE).max(1) as u64;
        entries.push((delay_ms, -1));
        entries.push((active_ms, 0));
    } else {
        let media_time = us_to_ticks(-edit_offset_us, track_timescale).max(1);
        entries.push((active_ms, media_time));
    }
    let wide = entries.iter().any(|&(dur, mt)| {
        dur > u64::from(u32::MAX) || mt < i64::from(i32::MIN) || mt > i64::from(i32::MAX)
    });
    let entry_bytes = if wide { 20 } else { 12 };
    let mut elst_body = Vec::with_capacity(4 + entries.len() * entry_bytes);
    elst_body.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for (dur, mt) in entries {
        if wide {
            elst_body.extend_from_slice(&dur.to_be_bytes());
            elst_body.extend_from_slice(&mt.to_be_bytes());
        } else {
            elst_body.extend_from_slice(&(dur as u32).to_be_bytes());
            elst_body.extend_from_slice(&(mt as i32).to_be_bytes());
        }
        elst_body.extend_from_slice(&1i16.to_be_bytes());
        elst_body.extend_from_slice(&0u16.to_be_bytes());
    }
    let mut elst = Vec::with_capacity(12 + elst_body.len());
    write_mp4_fullbox(&mut elst, b"elst", u8::from(wide), 0, &elst_body);
    let mut edts = Vec::with_capacity(8 + elst.len());
    write_mp4_box(&mut edts, b"edts", &elst);
    Some(edts)
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(debug_assertions, inline(never))]
fn build_mp4_moov(
    video: Option<&Mp4VideoTrack>,
    video_timing: Option<&Mp4TrackTiming>,
    video_runs: &[Mp4ChunkRun],
    audio: Option<&Mp4AudioTrack>,
    audio_timing: Option<&Mp4TrackTiming>,
    audio_runs: &[Mp4ChunkRun],
    mdat_data_offset: u64,
    use_co64: bool,
) -> Result<Vec<u8>, String> {
    let video_dur_ms = match (video, video_timing) {
        (Some(v), Some(t)) => mp4_track_movie_span_ms(t, v.timescale),
        _ => 0,
    };
    let audio_dur_ms = match (audio, audio_timing) {
        (Some(a), Some(t)) => mp4_track_movie_span_ms(t, a.timescale),
        _ => 0,
    };
    let movie_dur_ms = video_dur_ms.max(audio_dur_ms);
    let track_count = u32::from(video.is_some()) + u32::from(audio.is_some());

    let mut moov_body = Vec::new();
    let mut mvhd_body = Vec::with_capacity(96);
    mvhd_body.extend_from_slice(&0u32.to_be_bytes());
    mvhd_body.extend_from_slice(&0u32.to_be_bytes());
    mvhd_body.extend_from_slice(&MP4_MOVIE_TIMESCALE.to_be_bytes());
    mvhd_body.extend_from_slice(&(movie_dur_ms.min(u64::from(u32::MAX)) as u32).to_be_bytes());
    mvhd_body.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd_body.extend_from_slice(&0x0100u16.to_be_bytes());
    mvhd_body.extend_from_slice(&[0u8; 10]);
    for &entry in &[0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        mvhd_body.extend_from_slice(&entry.to_be_bytes());
    }
    mvhd_body.extend_from_slice(&[0u8; 24]);
    mvhd_body.extend_from_slice(&(track_count + 1).to_be_bytes());
    write_mp4_fullbox(&mut moov_body, b"mvhd", 0, 0, &mvhd_body);

    let mut next_track_id = 1u32;
    if let (Some(v), Some(t)) = (video, video_timing) {
        let trak = build_mp4_video_trak(
            next_track_id,
            v,
            t,
            video_runs,
            video_dur_ms,
            mdat_data_offset,
            use_co64,
        )?;
        moov_body.extend_from_slice(&trak);
        next_track_id += 1;
    }
    if let (Some(a), Some(t)) = (audio, audio_timing) {
        let trak = build_mp4_audio_trak(
            next_track_id,
            a,
            t,
            audio_runs,
            audio_dur_ms,
            mdat_data_offset,
            use_co64,
        )?;
        moov_body.extend_from_slice(&trak);
    }

    let mut moov = Vec::with_capacity(8 + moov_body.len());
    write_mp4_box(&mut moov, b"moov", &moov_body);
    Ok(moov)
}

fn build_mp4_tkhd(
    track_id: u32,
    duration_ms: u64,
    width: u32,
    height: u32,
    is_audio: bool,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(80);
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&track_id.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&(duration_ms.min(u64::from(u32::MAX)) as u32).to_be_bytes());
    body.extend_from_slice(&[0u8; 8]);
    body.extend_from_slice(&0u16.to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes());
    body.extend_from_slice(&(if is_audio { 0x0100u16 } else { 0u16 }).to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes());
    for &entry in &[0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        body.extend_from_slice(&entry.to_be_bytes());
    }
    body.extend_from_slice(&(width.min(0xFFFF) << 16).to_be_bytes());
    body.extend_from_slice(&(height.min(0xFFFF) << 16).to_be_bytes());
    let mut out = Vec::with_capacity(12 + body.len());
    write_mp4_fullbox(&mut out, b"tkhd", 0, 0x000003, &body);
    out
}

fn build_mp4_stbl_common(
    stsd_box: &[u8],
    samples: &[Mp4Sample],
    timing: &Mp4TrackTiming,
    runs: &[Mp4ChunkRun],
    mdat_data_offset: u64,
    use_co64: bool,
    emit_stss: bool,
) -> Vec<u8> {
    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(stsd_box);

    // stts: run-length encode consecutive equal sample deltas
    let mut stts_entries: Vec<(u32, u32)> = Vec::new();
    for &delta in &timing.durations {
        if let Some(last) = stts_entries.last_mut()
            && last.1 == delta
        {
            last.0 = last.0.saturating_add(1);
        } else {
            stts_entries.push((1, delta));
        }
    }
    let mut stts_body = Vec::with_capacity(4 + stts_entries.len() * 8);
    stts_body.extend_from_slice(&(stts_entries.len() as u32).to_be_bytes());
    for (count, delta) in stts_entries {
        stts_body.extend_from_slice(&count.to_be_bytes());
        stts_body.extend_from_slice(&delta.to_be_bytes());
    }
    write_mp4_fullbox(&mut stbl_body, b"stts", 0, 0, &stts_body);

    if timing.has_ctts {
        let mut ctts_entries: Vec<(u32, i32)> = Vec::new();
        for &offset in &timing.cts_offsets {
            if let Some(last) = ctts_entries.last_mut()
                && last.1 == offset
            {
                last.0 = last.0.saturating_add(1);
            } else {
                ctts_entries.push((1, offset));
            }
        }
        let mut ctts_body = Vec::with_capacity(4 + ctts_entries.len() * 8);
        ctts_body.extend_from_slice(&(ctts_entries.len() as u32).to_be_bytes());
        for (count, offset) in ctts_entries {
            ctts_body.extend_from_slice(&count.to_be_bytes());
            ctts_body.extend_from_slice(&offset.to_be_bytes());
        }
        let version = u8::from(timing.ctts_signed);
        write_mp4_fullbox(&mut stbl_body, b"ctts", version, 0, &ctts_body);
    }

    if emit_stss {
        let sync: Vec<u32> = samples
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.is_key.then_some((i + 1) as u32))
            .collect();
        if !sync.is_empty() && sync.len() < samples.len() {
            let mut stss_body = Vec::with_capacity(4 + sync.len() * 4);
            stss_body.extend_from_slice(&(sync.len() as u32).to_be_bytes());
            for idx in sync {
                stss_body.extend_from_slice(&idx.to_be_bytes());
            }
            write_mp4_fullbox(&mut stbl_body, b"stss", 0, 0, &stss_body);
        }
    }

    // stsc: compact consecutive chunks that share identical sample_count
    let mut stsc_entries: Vec<(u32, u32, u32)> = Vec::new();
    for (idx, run) in runs.iter().enumerate() {
        let first_chunk = (idx + 1) as u32;
        if stsc_entries
            .last()
            .is_none_or(|&(_, count, _)| count != run.sample_count)
        {
            stsc_entries.push((first_chunk, run.sample_count, 1));
        }
    }
    let mut stsc_body = Vec::with_capacity(4 + stsc_entries.len() * 12);
    stsc_body.extend_from_slice(&(stsc_entries.len() as u32).to_be_bytes());
    for (first_chunk, samples_per_chunk, desc_idx) in stsc_entries {
        stsc_body.extend_from_slice(&first_chunk.to_be_bytes());
        stsc_body.extend_from_slice(&samples_per_chunk.to_be_bytes());
        stsc_body.extend_from_slice(&desc_idx.to_be_bytes());
    }
    write_mp4_fullbox(&mut stbl_body, b"stsc", 0, 0, &stsc_body);

    let mut stsz_body = Vec::with_capacity(8 + samples.len() * 4);
    stsz_body.extend_from_slice(&0u32.to_be_bytes());
    stsz_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    for s in samples {
        stsz_body.extend_from_slice(&(s.data.len() as u32).to_be_bytes());
    }
    write_mp4_fullbox(&mut stbl_body, b"stsz", 0, 0, &stsz_body);

    if use_co64 {
        let mut co64_body = Vec::with_capacity(4 + runs.len() * 8);
        co64_body.extend_from_slice(&(runs.len() as u32).to_be_bytes());
        for run in runs {
            let abs = mdat_data_offset.saturating_add(run.mdat_relative_offset);
            co64_body.extend_from_slice(&abs.to_be_bytes());
        }
        write_mp4_fullbox(&mut stbl_body, b"co64", 0, 0, &co64_body);
    } else {
        let mut stco_body = Vec::with_capacity(4 + runs.len() * 4);
        stco_body.extend_from_slice(&(runs.len() as u32).to_be_bytes());
        for run in runs {
            let abs = mdat_data_offset.saturating_add(run.mdat_relative_offset) as u32;
            stco_body.extend_from_slice(&abs.to_be_bytes());
        }
        write_mp4_fullbox(&mut stbl_body, b"stco", 0, 0, &stco_body);
    }

    let mut stbl = Vec::with_capacity(8 + stbl_body.len());
    write_mp4_box(&mut stbl, b"stbl", &stbl_body);
    stbl
}

fn build_mp4_dinf() -> Vec<u8> {
    let mut url_box = Vec::with_capacity(12);
    write_mp4_fullbox(&mut url_box, b"url ", 0, 1, &[]);
    let mut dref_body = Vec::with_capacity(4 + url_box.len());
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url_box);
    let mut dref = Vec::with_capacity(12 + dref_body.len());
    write_mp4_fullbox(&mut dref, b"dref", 0, 0, &dref_body);
    let mut dinf = Vec::with_capacity(8 + dref.len());
    write_mp4_box(&mut dinf, b"dinf", &dref);
    dinf
}

fn build_mp4_mdia(
    timescale: u32,
    duration: u64,
    handler: &[u8; 4],
    handler_name: &[u8],
    is_video: bool,
    stbl: &[u8],
) -> Vec<u8> {
    let mut mdia_body = Vec::new();
    let mut mdhd_body = Vec::with_capacity(20);
    mdhd_body.extend_from_slice(&0u32.to_be_bytes());
    mdhd_body.extend_from_slice(&0u32.to_be_bytes());
    mdhd_body.extend_from_slice(&timescale.to_be_bytes());
    mdhd_body.extend_from_slice(&(duration.min(u64::from(u32::MAX)) as u32).to_be_bytes());
    mdhd_body.extend_from_slice(&0x55C4u16.to_be_bytes());
    mdhd_body.extend_from_slice(&0u16.to_be_bytes());
    write_mp4_fullbox(&mut mdia_body, b"mdhd", 0, 0, &mdhd_body);

    let mut hdlr_body = Vec::with_capacity(20 + handler_name.len() + 1);
    hdlr_body.extend_from_slice(&0u32.to_be_bytes());
    hdlr_body.extend_from_slice(handler);
    hdlr_body.extend_from_slice(&[0u8; 12]);
    hdlr_body.extend_from_slice(handler_name);
    hdlr_body.push(0);
    write_mp4_fullbox(&mut mdia_body, b"hdlr", 0, 0, &hdlr_body);

    let mut minf_body = Vec::new();
    if is_video {
        write_mp4_fullbox(&mut minf_body, b"vmhd", 0, 1, &[0u8; 8]);
    } else {
        write_mp4_fullbox(&mut minf_body, b"smhd", 0, 0, &[0u8; 4]);
    }
    minf_body.extend_from_slice(&build_mp4_dinf());
    minf_body.extend_from_slice(stbl);
    write_mp4_box(&mut mdia_body, b"minf", &minf_body);

    let mut mdia = Vec::with_capacity(8 + mdia_body.len());
    write_mp4_box(&mut mdia, b"mdia", &mdia_body);
    mdia
}

#[cfg_attr(debug_assertions, inline(never))]
fn build_mp4_video_trak(
    track_id: u32,
    video: &Mp4VideoTrack,
    timing: &Mp4TrackTiming,
    runs: &[Mp4ChunkRun],
    duration_ms: u64,
    mdat_data_offset: u64,
    use_co64: bool,
) -> Result<Vec<u8>, String> {
    let (sample_tag, config_box) = match video.codec {
        MediaCodec::H264 => {
            let avcc = video
                .description
                .clone()
                .or_else(|| build_avcc_from_params(&video.sps, &video.pps))
                .ok_or_else(|| {
                    "mp4 h264 track missing avcC description or annex-b sps/pps".to_string()
                })?;
            let mut box_bytes = Vec::with_capacity(8 + avcc.len());
            write_mp4_box(&mut box_bytes, b"avcC", &avcc);
            (b"avc1", box_bytes)
        }
        MediaCodec::Hevc => {
            let hvcc = video
                .description
                .clone()
                .or_else(|| build_hvcc_from_params(&video.vps, &video.sps, &video.pps))
                .ok_or_else(|| {
                    "mp4 hevc track missing hvcC description or annex-b parameter sets".to_string()
                })?;
            let mut box_bytes = Vec::with_capacity(8 + hvcc.len());
            write_mp4_box(&mut box_bytes, b"hvcC", &hvcc);
            (b"hvc1", box_bytes)
        }
        MediaCodec::Vp9 => {
            let vpcc = video
                .description
                .clone()
                .filter(|d| d.len() >= 8)
                .unwrap_or_else(|| vec![0, 10, 0x82, 1, 1, 1, 0, 0]);
            let mut box_bytes = Vec::with_capacity(12 + vpcc.len());
            write_mp4_fullbox(&mut box_bytes, b"vpcC", 1, 0, &vpcc);
            (b"vp09", box_bytes)
        }
        MediaCodec::Av1 => {
            let av1c = video
                .description
                .clone()
                .filter(|d| d.len() >= 4 && d[0] == 0x81)
                .unwrap_or_else(|| vec![0x81, 0x04, 0x0C, 0x00]);
            let mut box_bytes = Vec::with_capacity(8 + av1c.len());
            write_mp4_box(&mut box_bytes, b"av1C", &av1c);
            (b"av01", box_bytes)
        }
        _ => unreachable!(),
    };

    let mut entry_body = Vec::with_capacity(78 + config_box.len());
    entry_body.extend_from_slice(&[0u8; 6]);
    entry_body.extend_from_slice(&1u16.to_be_bytes());
    entry_body.extend_from_slice(&[0u8; 16]);
    entry_body.extend_from_slice(&(video.width as u16).to_be_bytes());
    entry_body.extend_from_slice(&(video.height as u16).to_be_bytes());
    entry_body.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    entry_body.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    entry_body.extend_from_slice(&0u32.to_be_bytes());
    entry_body.extend_from_slice(&1u16.to_be_bytes());
    entry_body.extend_from_slice(&[0u8; 32]);
    entry_body.extend_from_slice(&0x0018u16.to_be_bytes());
    entry_body.extend_from_slice(&(-1i16).to_be_bytes());
    entry_body.extend_from_slice(&config_box);

    let mut sample_entry = Vec::with_capacity(8 + entry_body.len());
    write_mp4_box(&mut sample_entry, sample_tag, &entry_body);
    let mut stsd_body = Vec::with_capacity(4 + sample_entry.len());
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&sample_entry);
    let mut stsd = Vec::with_capacity(12 + stsd_body.len());
    write_mp4_fullbox(&mut stsd, b"stsd", 0, 0, &stsd_body);

    let stbl = build_mp4_stbl_common(
        &stsd,
        &video.samples,
        timing,
        runs,
        mdat_data_offset,
        use_co64,
        true,
    );
    let mut trak_body = build_mp4_tkhd(track_id, duration_ms, video.width, video.height, false);
    if let Some(edts) = build_mp4_edts(timing.min_pts_us, timing.total_duration, video.timescale) {
        trak_body.extend_from_slice(&edts);
    }
    trak_body.extend_from_slice(&build_mp4_mdia(
        video.timescale,
        timing.total_duration,
        b"vide",
        b"VideoHandler",
        true,
        &stbl,
    ));
    let mut trak = Vec::with_capacity(8 + trak_body.len());
    write_mp4_box(&mut trak, b"trak", &trak_body);
    Ok(trak)
}

#[cfg_attr(debug_assertions, inline(never))]
fn build_mp4_audio_trak(
    track_id: u32,
    audio: &Mp4AudioTrack,
    timing: &Mp4TrackTiming,
    runs: &[Mp4ChunkRun],
    duration_ms: u64,
    mdat_data_offset: u64,
    use_co64: bool,
) -> Result<Vec<u8>, String> {
    let (sample_tag, config_box, entry_rate) = match audio.codec {
        MediaCodec::Aac => {
            let asc = audio
                .description
                .clone()
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| {
                    synthesize_aac_specific_config(audio.sample_rate, audio.channels)
                });
            let esds_body = build_esds_body(track_id as u16, &asc);
            let mut box_bytes = Vec::with_capacity(12 + esds_body.len());
            write_mp4_fullbox(&mut box_bytes, b"esds", 0, 0, &esds_body);
            (b"mp4a", box_bytes, audio.sample_rate)
        }
        MediaCodec::Opus => {
            let head = synthesize_opus_head(
                audio.sample_rate,
                audio.channels,
                audio.description.as_deref(),
            );
            let dops = opus_head_to_dops(&head);
            let mut box_bytes = Vec::with_capacity(8 + dops.len());
            write_mp4_box(&mut box_bytes, b"dOps", &dops);
            (b"Opus", box_bytes, 48_000)
        }
        _ => unreachable!(),
    };

    let mut entry_body = Vec::with_capacity(28 + config_box.len());
    entry_body.extend_from_slice(&[0u8; 6]);
    entry_body.extend_from_slice(&1u16.to_be_bytes());
    entry_body.extend_from_slice(&[0u8; 8]);
    entry_body.extend_from_slice(&(audio.channels as u16).to_be_bytes());
    entry_body.extend_from_slice(&16u16.to_be_bytes());
    entry_body.extend_from_slice(&0u16.to_be_bytes());
    entry_body.extend_from_slice(&0u16.to_be_bytes());
    entry_body.extend_from_slice(&(entry_rate.min(0xFFFF) << 16).to_be_bytes());
    entry_body.extend_from_slice(&config_box);

    let mut sample_entry = Vec::with_capacity(8 + entry_body.len());
    write_mp4_box(&mut sample_entry, sample_tag, &entry_body);
    let mut stsd_body = Vec::with_capacity(4 + sample_entry.len());
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&sample_entry);
    let mut stsd = Vec::with_capacity(12 + stsd_body.len());
    write_mp4_fullbox(&mut stsd, b"stsd", 0, 0, &stsd_body);

    let stbl = build_mp4_stbl_common(
        &stsd,
        &audio.samples,
        timing,
        runs,
        mdat_data_offset,
        use_co64,
        false,
    );
    let mut trak_body = build_mp4_tkhd(track_id, duration_ms, 0, 0, true);
    if let Some(edts) = build_mp4_edts(timing.min_pts_us, timing.total_duration, audio.timescale) {
        trak_body.extend_from_slice(&edts);
    }
    trak_body.extend_from_slice(&build_mp4_mdia(
        audio.timescale,
        timing.total_duration,
        b"soun",
        b"SoundHandler",
        false,
        &stbl,
    ));
    let mut trak = Vec::with_capacity(8 + trak_body.len());
    write_mp4_box(&mut trak, b"trak", &trak_body);
    Ok(trak)
}

fn write_ebml_id(out: &mut Vec<u8>, id: u32) {
    if id > 0x00FF_FFFF {
        out.extend_from_slice(&id.to_be_bytes());
    } else if id > 0xFFFF {
        out.extend_from_slice(&id.to_be_bytes()[1..]);
    } else if id > 0xFF {
        out.extend_from_slice(&id.to_be_bytes()[2..]);
    } else {
        out.push(id as u8);
    }
}

fn write_ebml_vint_size(out: &mut Vec<u8>, value: u64) -> Result<(), String> {
    for width in 1..=8u32 {
        let max_val = (1u64 << (7 * width)) - 2;
        if value <= max_val {
            let encoded = (1u64 << (7 * width)) | value;
            let bytes = encoded.to_be_bytes();
            out.extend_from_slice(&bytes[(8 - width as usize)..]);
            return Ok(());
        }
    }
    Err("ebml element size exceeds 56-bit vint limit".to_string())
}

fn write_ebml_elem(out: &mut Vec<u8>, id: u32, payload: &[u8]) -> Result<(), String> {
    write_ebml_id(out, id);
    write_ebml_vint_size(out, payload.len() as u64)?;
    out.extend_from_slice(payload);
    Ok(())
}

fn write_ebml_uint(out: &mut Vec<u8>, id: u32, val: u64) -> Result<(), String> {
    let bytes = val.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    write_ebml_elem(out, id, &bytes[start..])
}

fn write_ebml_f64(out: &mut Vec<u8>, id: u32, val: f64) -> Result<(), String> {
    write_ebml_elem(out, id, &val.to_be_bytes())
}

fn write_ebml_str(out: &mut Vec<u8>, id: u32, val: &str) -> Result<(), String> {
    write_ebml_elem(out, id, val.as_bytes())
}

struct WebmVideoTrack {
    track_number: u64,
    codec: MediaCodec,
    width: u32,
    height: u32,
    codec_private: Option<Vec<u8>>,
}

struct WebmAudioTrack {
    track_number: u64,
    channels: u32,
    codec_private: Vec<u8>,
    pre_skip_samples: u16,
}

struct WebmPacket {
    track_number: u64,
    is_video: bool,
    timestamp_us: i64,
    duration_us: Option<u64>,
    is_key: bool,
    data: Vec<u8>,
}

// pure-rust ebml/webm muxer supporting vp9, av1, and opus with automatic cluster splitting
pub struct WebmMuxer {
    video: Option<WebmVideoTrack>,
    audio: Option<WebmAudioTrack>,
    packets: Vec<WebmPacket>,
    next_track_number: u64,
    // the first timestamp of a file being written in pieces
    streamed_from_us: Option<i64>,
}

impl Default for WebmMuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl WebmMuxer {
    pub fn new() -> Self {
        Self {
            video: None,
            audio: None,
            packets: Vec::new(),
            next_track_number: 1,
            streamed_from_us: None,
        }
    }

    pub fn add_video_track(
        &mut self,
        codec: MediaCodec,
        width: u32,
        height: u32,
        description: Option<&[u8]>,
    ) -> Result<(), String> {
        if !matches!(codec, MediaCodec::Vp9 | MediaCodec::Av1) {
            return Err(format!(
                "webm video track only supports vp9 or av1, got {codec:?}"
            ));
        }
        if width == 0 || height == 0 || width > MAX_WEBCODECS_DIM || height > MAX_WEBCODECS_DIM {
            return Err(format!("invalid webm video dimensions {width}x{height}"));
        }
        let track_number = self.next_track_number;
        self.next_track_number += 1;
        self.video = Some(WebmVideoTrack {
            track_number,
            codec,
            width,
            height,
            codec_private: description.filter(|d| !d.is_empty()).map(|d| d.to_vec()),
        });
        Ok(())
    }

    pub fn add_audio_track(
        &mut self,
        codec: MediaCodec,
        sample_rate: u32,
        channels: u32,
        description: Option<&[u8]>,
    ) -> Result<(), String> {
        if codec != MediaCodec::Opus {
            return Err(format!(
                "webm audio track only supports opus, got {codec:?}"
            ));
        }
        if !(MIN_WEBCODECS_AUDIO_RATE..=MAX_WEBCODECS_AUDIO_RATE).contains(&sample_rate)
            || !(1..=MAX_WEBCODECS_AUDIO_CHANNELS).contains(&channels)
        {
            return Err(format!(
                "invalid webm audio format {sample_rate} hz / {channels} ch"
            ));
        }
        let opus_head = synthesize_opus_head(sample_rate, channels, description);
        let pre_skip_samples = opus_head
            .get(10..12)
            .and_then(|s| s.try_into().ok())
            .map(u16::from_le_bytes)
            .unwrap_or(312);
        let track_number = self.next_track_number;
        self.next_track_number += 1;
        self.audio = Some(WebmAudioTrack {
            track_number,
            channels,
            codec_private: opus_head,
            pre_skip_samples,
        });
        Ok(())
    }

    pub fn write_video_packet(&mut self, packet: &EncodedVideoPacket) -> Result<(), String> {
        if self.video.is_none() {
            let cfg = packet
                .decoder_config
                .as_ref()
                .ok_or_else(|| "webm video track not configured before first packet".to_string())?;
            let codec = MediaCodec::from_rfc6381(&cfg.codec)
                .ok_or_else(|| format!("unsupported webm video codec: {}", cfg.codec))?;
            let width = cfg
                .coded_width
                .ok_or_else(|| "webm video config missing coded_width".to_string())?;
            let height = cfg
                .coded_height
                .ok_or_else(|| "webm video config missing coded_height".to_string())?;
            self.add_video_track(codec, width, height, cfg.description.as_deref())?;
        }
        if packet.chunk.data.is_empty() {
            return Err("webm video packet payload must not be empty".to_string());
        }
        let track_number = self
            .video
            .as_ref()
            .expect("video track present")
            .track_number;
        self.packets.push(WebmPacket {
            track_number,
            is_video: true,
            timestamp_us: packet.chunk.timestamp_us,
            duration_us: packet.chunk.duration_us,
            is_key: packet.chunk.kind == EncodedChunkKind::Key,
            data: packet.chunk.data.to_vec(),
        });
        Ok(())
    }

    pub fn write_audio_packet(&mut self, packet: &EncodedAudioPacket) -> Result<(), String> {
        if self.audio.is_none() {
            let cfg = packet
                .decoder_config
                .as_ref()
                .ok_or_else(|| "webm audio track not configured before first packet".to_string())?;
            let codec = MediaCodec::from_rfc6381(&cfg.codec)
                .ok_or_else(|| format!("unsupported webm audio codec: {}", cfg.codec))?;
            self.add_audio_track(
                codec,
                cfg.sample_rate,
                cfg.number_of_channels,
                cfg.description.as_deref(),
            )?;
        }
        if packet.chunk.data.is_empty() {
            return Err("webm audio packet payload must not be empty".to_string());
        }
        let track_number = self
            .audio
            .as_ref()
            .expect("audio track present")
            .track_number;
        self.packets.push(WebmPacket {
            track_number,
            is_video: false,
            timestamp_us: packet.chunk.timestamp_us,
            duration_us: packet.chunk.duration_us,
            is_key: true,
            data: packet.chunk.data.to_vec(),
        });
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn finish(mut self) -> Result<Vec<u8>, String> {
        if self.packets.is_empty() {
            return Err("webm muxer requires at least one video or audio packet".to_string());
        }
        self.packets
            .sort_by_key(|p| (p.timestamp_us, p.track_number));
        let base_ts_us = self.packets.first().map_or(0, |p| p.timestamp_us);
        let max_end_us = self
            .packets
            .iter()
            .map(|p| {
                let rel = p.timestamp_us.saturating_sub(base_ts_us).max(0) as u64;
                rel.saturating_add(p.duration_us.unwrap_or(20_000))
            })
            .max()
            .unwrap_or(0);
        let duration_ms = (max_end_us as f64) / 1_000.0;

        let mut segment_body = self.track_headers(Some(duration_ms.max(1.0)))?;
        segment_body.extend_from_slice(&self.clusters(base_ts_us)?);
        let mut out = Self::file_header()?;
        write_ebml_elem(&mut out, 0x18538067, &segment_body)?;
        Ok(out)
    }

    // takes the packets written so far as the next piece of a file whose segment has no known
    // size, whose first piece also carries the headers, so every track must be configured by then
    pub fn flush(&mut self) -> Result<Vec<u8>, String> {
        self.packets
            .sort_by_key(|p| (p.timestamp_us, p.track_number));
        let Some(first) = self.packets.first().map(|p| p.timestamp_us) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        let base_ts_us = match self.streamed_from_us {
            Some(base) => base,
            None => {
                out = Self::file_header()?;
                write_ebml_id(&mut out, 0x18538067);
                out.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
                out.extend_from_slice(&self.track_headers(None)?);
                self.streamed_from_us = Some(first);
                first
            }
        };
        out.extend_from_slice(&self.clusters(base_ts_us)?);
        self.packets.clear();
        Ok(out)
    }

    fn file_header() -> Result<Vec<u8>, String> {
        let mut header_body = Vec::with_capacity(48);
        write_ebml_uint(&mut header_body, 0x4286, 1)?;
        write_ebml_uint(&mut header_body, 0x42F7, 1)?;
        write_ebml_uint(&mut header_body, 0x42F2, 4)?;
        write_ebml_uint(&mut header_body, 0x42F3, 8)?;
        write_ebml_str(&mut header_body, 0x4282, "webm")?;
        write_ebml_uint(&mut header_body, 0x4287, 4)?;
        write_ebml_uint(&mut header_body, 0x4285, 2)?;
        let mut out = Vec::with_capacity(header_body.len() + 16);
        write_ebml_elem(&mut out, 0x1A45DFA3, &header_body)?;
        Ok(out)
    }

    fn track_headers(&self, duration_ms: Option<f64>) -> Result<Vec<u8>, String> {
        let mut info_body = Vec::with_capacity(64);
        write_ebml_uint(&mut info_body, 0x2AD7B1, 1_000_000)?;
        write_ebml_str(&mut info_body, 0x4D80, "ceri")?;
        write_ebml_str(&mut info_body, 0x5741, "ceri")?;
        if let Some(duration_ms) = duration_ms {
            write_ebml_f64(&mut info_body, 0x4489, duration_ms)?;
        }

        let mut tracks_body = Vec::new();
        if let Some(v) = &self.video {
            let mut video_el = Vec::with_capacity(16);
            write_ebml_uint(&mut video_el, 0xB0, u64::from(v.width))?;
            write_ebml_uint(&mut video_el, 0xBA, u64::from(v.height))?;
            let mut entry = Vec::with_capacity(64);
            write_ebml_uint(&mut entry, 0xD7, v.track_number)?;
            write_ebml_uint(&mut entry, 0x73C5, v.track_number)?;
            write_ebml_uint(&mut entry, 0x83, 1)?;
            let codec_id = match v.codec {
                MediaCodec::Vp9 => "V_VP9",
                MediaCodec::Av1 => "V_AV1",
                _ => unreachable!(),
            };
            write_ebml_str(&mut entry, 0x86, codec_id)?;
            if let Some(priv_bytes) = &v.codec_private {
                write_ebml_elem(&mut entry, 0x63A2, priv_bytes)?;
            }
            write_ebml_elem(&mut entry, 0xE0, &video_el)?;
            write_ebml_elem(&mut tracks_body, 0xAE, &entry)?;
        }
        if let Some(a) = &self.audio {
            let mut audio_el = Vec::with_capacity(24);
            // webm opus tracks carry 48 khz nominal sampling frequency per matroska spec
            write_ebml_f64(&mut audio_el, 0xB5, 48_000.0)?;
            write_ebml_uint(&mut audio_el, 0x9F, u64::from(a.channels))?;
            let mut entry = Vec::with_capacity(96);
            write_ebml_uint(&mut entry, 0xD7, a.track_number)?;
            write_ebml_uint(&mut entry, 0x73C5, a.track_number)?;
            write_ebml_uint(&mut entry, 0x83, 2)?;
            write_ebml_str(&mut entry, 0x86, "A_OPUS")?;
            write_ebml_elem(&mut entry, 0x63A2, &a.codec_private)?;
            let codec_delay_ns = u64::from(a.pre_skip_samples) * 1_000_000_000 / 48_000;
            write_ebml_uint(&mut entry, 0x56AA, codec_delay_ns)?;
            write_ebml_uint(&mut entry, 0x56BB, 80_000_000)?;
            write_ebml_elem(&mut entry, 0xE1, &audio_el)?;
            write_ebml_elem(&mut tracks_body, 0xAE, &entry)?;
        }

        let mut out = Vec::with_capacity(info_body.len() + tracks_body.len() + 16);
        write_ebml_elem(&mut out, 0x1549A966, &info_body)?;
        write_ebml_elem(&mut out, 0x1654AE6B, &tracks_body)?;
        Ok(out)
    }

    fn clusters(&self, base_ts_us: i64) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut cluster_start_ms: Option<u64> = None;
        let mut cluster_body = Vec::new();
        for pkt in &self.packets {
            let pkt_ms =
                ((pkt.timestamp_us.saturating_sub(base_ts_us).max(0) as u64) + 500) / 1_000;
            let start_new = match cluster_start_ms {
                None => true,
                Some(base) => {
                    let span = pkt_ms.saturating_sub(base);
                    span > 30_000 || (pkt.is_video && pkt.is_key && span >= 5_000)
                }
            };
            if start_new {
                if !cluster_body.is_empty() {
                    write_ebml_elem(&mut out, 0x1F43B675, &cluster_body)?;
                    cluster_body.clear();
                }
                cluster_start_ms = Some(pkt_ms);
                write_ebml_uint(&mut cluster_body, 0xE7, pkt_ms)?;
            }
            let rel_ms = (pkt_ms as i64 - cluster_start_ms.unwrap_or(0) as i64)
                .clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
            let mut block = Vec::with_capacity(4 + pkt.data.len());
            write_ebml_vint_size(&mut block, pkt.track_number)?;
            block.extend_from_slice(&rel_ms.to_be_bytes());
            block.push(if pkt.is_key { 0x80 } else { 0x00 });
            block.extend_from_slice(&pkt.data);
            write_ebml_elem(&mut cluster_body, 0xA3, &block)?;
        }
        if !cluster_body.is_empty() {
            write_ebml_elem(&mut out, 0x1F43B675, &cluster_body)?;
        }
        Ok(out)
    }
}

// pure-rust riff wave muxer supporting 16-bit integer pcm and 32-bit ieee float pcm
pub struct WavMuxer {
    sample_rate: u32,
    channels: u16,
    format: WavSampleFormat,
    data: Vec<u8>,
    streamed: bool,
}

impl WavMuxer {
    pub fn new(sample_rate: u32, channels: u16, format: WavSampleFormat) -> Result<Self, String> {
        if !(MIN_WEBCODECS_AUDIO_RATE..=MAX_WEBCODECS_AUDIO_RATE).contains(&sample_rate)
            || channels == 0
            || u32::from(channels) > MAX_WEBCODECS_AUDIO_CHANNELS
        {
            return Err(format!(
                "invalid wav format {sample_rate} hz / {channels} ch"
            ));
        }
        Ok(Self {
            sample_rate,
            channels,
            format,
            data: Vec::new(),
            streamed: false,
        })
    }

    pub fn write_interleaved_f32(&mut self, samples: &[f32]) -> Result<(), String> {
        let ch = usize::from(self.channels);
        if !samples.len().is_multiple_of(ch) {
            return Err(format!(
                "wav interleaved sample count {} is not a multiple of {ch} channels",
                samples.len()
            ));
        }
        match self.format {
            WavSampleFormat::Pcm16 => {
                self.data.reserve(samples.len() * 2);
                for &s in samples {
                    let clamped = if s.is_finite() {
                        s.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                    let scaled = (clamped * 32_767.0).round() as i16;
                    self.data.extend_from_slice(&scaled.to_le_bytes());
                }
            }
            WavSampleFormat::Float32 => {
                self.data.reserve(samples.len() * 4);
                for &s in samples {
                    let clean = if s.is_finite() { s } else { 0.0 };
                    self.data.extend_from_slice(&clean.to_le_bytes());
                }
            }
        }
        Ok(())
    }

    pub fn write_interleaved_i16(&mut self, samples: &[i16]) -> Result<(), String> {
        let ch = usize::from(self.channels);
        if !samples.len().is_multiple_of(ch) {
            return Err(format!(
                "wav i16 sample count {} is not a multiple of {ch} channels",
                samples.len()
            ));
        }
        match self.format {
            WavSampleFormat::Pcm16 => {
                self.data.reserve(samples.len() * 2);
                for &s in samples {
                    self.data.extend_from_slice(&s.to_le_bytes());
                }
            }
            WavSampleFormat::Float32 => {
                self.data.reserve(samples.len() * 4);
                for &s in samples {
                    let f = f32::from(s) / 32_768.0;
                    self.data.extend_from_slice(&f.to_le_bytes());
                }
            }
        }
        Ok(())
    }

    pub fn write_audio_data(&mut self, audio: &DecodedAudioData) -> Result<(), String> {
        if audio.sample_rate != self.sample_rate
            || audio.number_of_channels != u32::from(self.channels)
        {
            return Err(format!(
                "wav audio data {} hz / {} ch does not match muxer {} hz / {} ch",
                audio.sample_rate, audio.number_of_channels, self.sample_rate, self.channels
            ));
        }
        let chunk = audio.to_audio_chunk();
        self.write_interleaved_f32(&chunk.samples)
    }

    pub fn finish(self) -> Result<Vec<u8>, String> {
        let data_len = u32::try_from(self.data.len())
            .map_err(|_| "wav payload exceeds 4 GiB riff limit".to_string())?;
        let pad = usize::from(!data_len.is_multiple_of(2));
        let riff_size = 36u32
            .checked_add(data_len)
            .and_then(|v| v.checked_add(pad as u32))
            .ok_or_else(|| "wav riff chunk size overflowed".to_string())?;
        let mut out = self.header(riff_size, data_len);
        out.extend_from_slice(&self.data);
        if pad > 0 {
            out.push(0);
        }
        Ok(out)
    }

    // takes the samples written so far as the next piece of a file of unknown length
    pub fn flush(&mut self) -> Vec<u8> {
        let data = std::mem::take(&mut self.data);
        if std::mem::replace(&mut self.streamed, true) {
            return data;
        }
        let mut out = self.header(u32::MAX, u32::MAX);
        out.extend_from_slice(&data);
        out
    }

    fn header(&self, riff_size: u32, data_len: u32) -> Vec<u8> {
        let (tag, bits_per_sample): (u16, u16) = match self.format {
            WavSampleFormat::Pcm16 => (1, 16),
            WavSampleFormat::Float32 => (3, 32),
        };
        let block_align = self.channels * (bits_per_sample / 8);
        let byte_rate = self.sample_rate.saturating_mul(u32::from(block_align));
        let mut out = Vec::with_capacity(45 + self.data.len());
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_size.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&self.channels.to_le_bytes());
        out.extend_from_slice(&self.sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits_per_sample.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        out
    }
}

enum RecorderMuxer {
    Mp4(Mp4Muxer),
    Webm(WebmMuxer),
    Wav(Option<WavMuxer>, WavSampleFormat),
}

// w3c mediarecorder-aligned host recorder wrapping mp4, webm, and wav muxers
pub struct MediaRecorderHost {
    mime_type: String,
    container: ContainerKind,
    state: MediaRecorderState,
    muxer: Option<RecorderMuxer>,
    video_packets: usize,
    audio_packets: usize,
    pause_started_us: Option<i64>,
    paused_offset_us: i64,
    last_end_us: Option<i64>,
    streamed: bool,
}

impl MediaRecorderHost {
    pub fn new(mime_type: &str) -> Result<Self, String> {
        let trimmed = mime_type.trim();
        let essence = trimmed
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let (container, muxer) = match essence.as_str() {
            "video/mp4" | "audio/mp4" | "video/quicktime" => {
                (ContainerKind::Mp4, RecorderMuxer::Mp4(Mp4Muxer::new()))
            }
            "video/webm" | "audio/webm" => {
                (ContainerKind::Webm, RecorderMuxer::Webm(WebmMuxer::new()))
            }
            "audio/wav" | "audio/wave" | "audio/x-wav" => (
                ContainerKind::Wav,
                RecorderMuxer::Wav(None, WavSampleFormat::Pcm16),
            ),
            _ => {
                return Err(format!("unsupported media recorder mime type: {mime_type}"));
            }
        };
        Ok(Self {
            mime_type: trimmed.to_string(),
            container,
            state: MediaRecorderState::Inactive,
            muxer: Some(muxer),
            video_packets: 0,
            audio_packets: 0,
            pause_started_us: None,
            paused_offset_us: 0,
            last_end_us: None,
            streamed: false,
        })
    }

    pub fn state(&self) -> MediaRecorderState {
        self.state
    }

    pub fn mime_type(&self) -> &str {
        &self.mime_type
    }

    pub fn container(&self) -> ContainerKind {
        self.container
    }

    pub fn video_packet_count(&self) -> usize {
        self.video_packets
    }

    pub fn audio_packet_count(&self) -> usize {
        self.audio_packets
    }

    pub fn start(&mut self) -> Result<(), String> {
        if self.state != MediaRecorderState::Inactive {
            return Err(format!(
                "cannot start media recorder from {:?} state",
                self.state
            ));
        }
        self.state = MediaRecorderState::Recording;
        Ok(())
    }

    pub fn pause(&mut self) -> Result<(), String> {
        if self.state != MediaRecorderState::Recording {
            return Err(format!(
                "cannot pause media recorder from {:?} state",
                self.state
            ));
        }
        self.state = MediaRecorderState::Paused;
        self.pause_started_us = self.last_end_us;
        Ok(())
    }

    pub fn resume(&mut self) -> Result<(), String> {
        if self.state != MediaRecorderState::Paused {
            return Err(format!(
                "cannot resume media recorder from {:?} state",
                self.state
            ));
        }
        self.state = MediaRecorderState::Recording;
        Ok(())
    }

    pub fn configure_video(&mut self, config: &VideoDecoderConfig) -> Result<(), String> {
        let codec = MediaCodec::from_rfc6381(&config.codec)
            .filter(|c| c.is_video())
            .ok_or_else(|| format!("unsupported video codec: {}", config.codec))?;
        let width = config
            .coded_width
            .ok_or_else(|| "video config missing coded_width".to_string())?;
        let height = config
            .coded_height
            .ok_or_else(|| "video config missing coded_height".to_string())?;
        match self.muxer.as_mut() {
            Some(RecorderMuxer::Mp4(m)) => {
                m.add_video_track(codec, width, height, config.description.as_deref())
            }
            Some(RecorderMuxer::Webm(m)) => {
                m.add_video_track(codec, width, height, config.description.as_deref())
            }
            Some(RecorderMuxer::Wav(..)) => {
                Err("wav media recorder does not support video tracks".to_string())
            }
            None => Err("media recorder is already stopped".to_string()),
        }
    }

    pub fn configure_audio(&mut self, config: &AudioDecoderConfig) -> Result<(), String> {
        let codec = MediaCodec::from_rfc6381(&config.codec)
            .filter(|c| c.is_audio())
            .ok_or_else(|| format!("unsupported audio codec: {}", config.codec))?;
        match self.muxer.as_mut() {
            Some(RecorderMuxer::Mp4(m)) => m.add_audio_track(
                codec,
                config.sample_rate,
                config.number_of_channels,
                config.description.as_deref(),
            ),
            Some(RecorderMuxer::Webm(m)) => m.add_audio_track(
                codec,
                config.sample_rate,
                config.number_of_channels,
                config.description.as_deref(),
            ),
            Some(RecorderMuxer::Wav(..)) => {
                Err("wav media recorder accepts pcm audio via push_pcm_audio".to_string())
            }
            None => Err("media recorder is already stopped".to_string()),
        }
    }

    fn rebase_timestamp(&mut self, ts_us: i64, duration_us: Option<u64>) -> i64 {
        if let Some(paused_at) = self.pause_started_us.take() {
            let gap = ts_us.saturating_sub(paused_at).max(0);
            self.paused_offset_us = self.paused_offset_us.saturating_add(gap);
        }
        let end_us = ts_us.saturating_add(duration_us.unwrap_or(0) as i64);
        self.last_end_us = Some(self.last_end_us.map_or(end_us, |prev| prev.max(end_us)));
        ts_us.saturating_sub(self.paused_offset_us)
    }

    pub fn push_video_packet(&mut self, packet: &EncodedVideoPacket) -> Result<(), String> {
        match self.state {
            MediaRecorderState::Paused => return Ok(()),
            MediaRecorderState::Recording => {}
            other => {
                return Err(format!(
                    "cannot push video packet while media recorder is {other:?}"
                ));
            }
        }
        let mut adjusted = packet.clone();
        adjusted.chunk.timestamp_us =
            self.rebase_timestamp(packet.chunk.timestamp_us, packet.chunk.duration_us);
        match self.muxer.as_mut() {
            Some(RecorderMuxer::Mp4(m)) => m.write_video_packet(&adjusted)?,
            Some(RecorderMuxer::Webm(m)) => m.write_video_packet(&adjusted)?,
            Some(RecorderMuxer::Wav(..)) => {
                return Err("wav media recorder does not accept video packets".to_string());
            }
            None => return Err("media recorder is already stopped".to_string()),
        }
        self.video_packets += 1;
        Ok(())
    }

    pub fn push_audio_packet(&mut self, packet: &EncodedAudioPacket) -> Result<(), String> {
        match self.state {
            MediaRecorderState::Paused => return Ok(()),
            MediaRecorderState::Recording => {}
            other => {
                return Err(format!(
                    "cannot push audio packet while media recorder is {other:?}"
                ));
            }
        }
        let mut adjusted = packet.clone();
        adjusted.chunk.timestamp_us =
            self.rebase_timestamp(packet.chunk.timestamp_us, packet.chunk.duration_us);
        match self.muxer.as_mut() {
            Some(RecorderMuxer::Mp4(m)) => m.write_audio_packet(&adjusted)?,
            Some(RecorderMuxer::Webm(m)) => m.write_audio_packet(&adjusted)?,
            Some(RecorderMuxer::Wav(..)) => {
                return Err("wav media recorder accepts pcm audio via push_pcm_audio".to_string());
            }
            None => return Err("media recorder is already stopped".to_string()),
        }
        self.audio_packets += 1;
        Ok(())
    }

    pub fn push_pcm_audio(&mut self, audio: &DecodedAudioData) -> Result<(), String> {
        match self.state {
            MediaRecorderState::Paused => return Ok(()),
            MediaRecorderState::Recording => {}
            other => {
                return Err(format!(
                    "cannot push pcm audio while media recorder is {other:?}"
                ));
            }
        }
        match self.muxer.as_mut() {
            Some(RecorderMuxer::Wav(slot, format)) => {
                if slot.is_none() {
                    *slot = Some(WavMuxer::new(
                        audio.sample_rate,
                        audio.number_of_channels as u16,
                        *format,
                    )?);
                }
                slot.as_mut().unwrap().write_audio_data(audio)?;
                self.audio_packets += 1;
                Ok(())
            }
            Some(_) => Err("push_pcm_audio is only supported for wav media recorders".to_string()),
            None => Err("media recorder is already stopped".to_string()),
        }
    }

    // the next piece of the recording; the pieces and what stop returns join into one file
    pub fn flush(&mut self) -> Result<Vec<u8>, String> {
        let piece = match self.muxer.as_mut() {
            Some(RecorderMuxer::Mp4(m)) => m.flush()?,
            Some(RecorderMuxer::Webm(m)) => m.flush()?,
            Some(RecorderMuxer::Wav(Some(m), _)) => m.flush(),
            Some(RecorderMuxer::Wav(None, _)) => Vec::new(),
            None => return Err("media recorder is already stopped".to_string()),
        };
        self.streamed |= !piece.is_empty();
        Ok(piece)
    }

    // the whole seekable file, or its last piece once some of it was flushed
    pub fn stop(&mut self) -> Result<Vec<u8>, String> {
        if !matches!(
            self.state,
            MediaRecorderState::Recording | MediaRecorderState::Paused
        ) {
            return Err(format!(
                "cannot stop media recorder from {:?} state",
                self.state
            ));
        }
        self.state = MediaRecorderState::Stopped;
        if self.streamed {
            let last = self.flush();
            self.muxer = None;
            return last;
        }
        match self.muxer.take() {
            Some(RecorderMuxer::Mp4(m)) => m.finish(),
            Some(RecorderMuxer::Webm(m)) => m.finish(),
            Some(RecorderMuxer::Wav(Some(m), _)) => m.finish(),
            Some(RecorderMuxer::Wav(None, _)) => {
                Err("wav media recorder received no audio samples".to_string())
            }
            None => Err("media recorder is already stopped".to_string()),
        }
    }
}

pub struct ContainerDemuxer;

impl ContainerDemuxer {
    pub fn detect(bytes: &[u8]) -> Option<ContainerKind> {
        if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
            return Some(ContainerKind::Wav);
        }
        if bytes.len() >= 4 && bytes[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
            return Some(ContainerKind::Webm);
        }
        if bytes.len() >= 8
            && matches!(
                &bytes[4..8],
                b"ftyp" | b"styp" | b"sidx" | b"moov" | b"moof" | b"mdat" | b"free" | b"skip"
            )
        {
            return Some(ContainerKind::Mp4);
        }
        None
    }

    pub fn demux(bytes: &[u8]) -> Result<DemuxedMedia, String> {
        match Self::detect(bytes) {
            Some(ContainerKind::Mp4) => demux_mp4(bytes),
            Some(ContainerKind::Webm) => demux_webm(bytes),
            Some(ContainerKind::Wav) => demux_wav(bytes),
            None => Err("unrecognized media container header".to_string()),
        }
    }
}

fn read_be_u16(slice: &[u8], off: usize) -> Result<u16, String> {
    let chunk: [u8; 2] = slice
        .get(off..off + 2)
        .ok_or_else(|| "truncated mp4 u16 field".to_string())?
        .try_into()
        .unwrap();
    Ok(u16::from_be_bytes(chunk))
}

fn read_be_u32(slice: &[u8], off: usize) -> Result<u32, String> {
    let chunk: [u8; 4] = slice
        .get(off..off + 4)
        .ok_or_else(|| "truncated mp4 u32 field".to_string())?
        .try_into()
        .unwrap();
    Ok(u32::from_be_bytes(chunk))
}

fn read_be_u64(slice: &[u8], off: usize) -> Result<u64, String> {
    let chunk: [u8; 8] = slice
        .get(off..off + 8)
        .ok_or_else(|| "truncated mp4 u64 field".to_string())?
        .try_into()
        .unwrap();
    Ok(u64::from_be_bytes(chunk))
}

fn read_be_i32(slice: &[u8], off: usize) -> Result<i32, String> {
    Ok(read_be_u32(slice, off)? as i32)
}

fn read_be_i64(slice: &[u8], off: usize) -> Result<i64, String> {
    Ok(read_be_u64(slice, off)? as i64)
}

struct Mp4BoxView<'a> {
    tag: [u8; 4],
    offset: usize,
    body: &'a [u8],
}

fn iter_mp4_boxes(slice: &[u8]) -> Result<Vec<Mp4BoxView<'_>>, String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < slice.len() {
        if pos + 8 > slice.len() {
            return Err("truncated mp4 box header".to_string());
        }
        let size32 = read_be_u32(slice, pos)?;
        let tag: [u8; 4] = slice[pos + 4..pos + 8].try_into().unwrap();
        let (header_len, total_len) = match size32 {
            0 => (8usize, slice.len() - pos),
            1 => {
                let large = read_be_u64(slice, pos + 8)?;
                if large < 16 {
                    return Err("invalid mp4 largesize box header".to_string());
                }
                let total = usize::try_from(large)
                    .map_err(|_| "mp4 box size exceeds address space".to_string())?;
                (16usize, total)
            }
            n if n < 8 => return Err(format!("invalid mp4 box size {n}")),
            n => (8usize, n as usize),
        };
        let end = pos
            .checked_add(total_len)
            .filter(|&end| end <= slice.len())
            .ok_or_else(|| "mp4 box extends past end of buffer".to_string())?;
        out.push(Mp4BoxView {
            tag,
            offset: pos,
            body: &slice[pos + header_len..end],
        });
        pos = end;
        if out.len() > MAX_DEMUX_SAMPLES * 2 {
            return Err("mp4 box count exceeds demux limit".to_string());
        }
    }
    Ok(out)
}

fn read_mp4_descr_len(slice: &[u8], pos: &mut usize) -> Result<usize, String> {
    let mut value = 0usize;
    for _ in 0..4 {
        let byte = *slice
            .get(*pos)
            .ok_or_else(|| "truncated esds descriptor length".to_string())?;
        *pos += 1;
        value = (value << 7) | usize::from(byte & 0x7F);
        if (byte & 0x80) == 0 {
            return Ok(value);
        }
    }
    Ok(value)
}

fn parse_esds_asc(fullbox_body: &[u8]) -> Option<Vec<u8>> {
    if fullbox_body.len() < 4 {
        return None;
    }
    let data = &fullbox_body[4..];
    let mut pos = 0usize;
    while pos < data.len() {
        let tag = data[pos];
        pos += 1;
        let len = read_mp4_descr_len(data, &mut pos).ok()?;
        let end = pos.checked_add(len)?;
        if end > data.len() {
            return None;
        }
        match tag {
            0x03 => {
                // skip es_id (2) and flags (1) plus optional stream dependence/url/ocr fields
                if pos + 3 > end {
                    return None;
                }
                let flags = data[pos + 2];
                pos += 3;
                if (flags & 0x80) != 0 {
                    pos = pos.checked_add(2)?;
                }
                if (flags & 0x40) != 0 {
                    let url_len = usize::from(*data.get(pos)?);
                    pos = pos.checked_add(1 + url_len)?;
                }
                if (flags & 0x20) != 0 {
                    pos = pos.checked_add(2)?;
                }
            }
            0x04 => {
                if pos + 13 > end {
                    return None;
                }
                pos += 13;
            }
            0x05 => {
                return Some(data[pos..end].to_vec());
            }
            _ => {
                pos = end;
            }
        }
    }
    None
}

struct IndexedMp4Sample {
    offset: u64,
    size: u32,
    #[cfg_attr(not(test), allow(dead_code))]
    dts_us: i64,
    pts_us: i64,
    duration_us: u64,
    kind: EncodedChunkKind,
}

struct IndexedMp4Track {
    track_id: u32,
    is_video: bool,
    timescale: u32,
    duration: u64,
    edit_offset_us: i64,
    next_dts_ticks: i64,
    video_config: Option<VideoDecoderConfig>,
    audio_config: Option<AudioDecoderConfig>,
    samples: Vec<IndexedMp4Sample>,
}

struct ParsedMp4Track {
    track_id: u32,
    is_video: bool,
    timescale: u32,
    duration: u64,
    edit_offset_us: i64,
    next_dts_ticks: i64,
    video_config: Option<VideoDecoderConfig>,
    audio_config: Option<AudioDecoderConfig>,
    video_chunks: Vec<EncodedVideoChunk>,
    audio_chunks: Vec<EncodedAudioChunk>,
}

#[derive(Clone, Copy, Default)]
struct Mp4TrackExtDefaults {
    default_sample_duration: u32,
    default_sample_size: u32,
    default_sample_flags: u32,
}

struct Mp4FragmentTrackState {
    is_video: bool,
    timescale: u32,
    edit_offset_us: i64,
    dts_ticks: i64,
    defaults: Mp4TrackExtDefaults,
}

fn parse_mvhd_timescale_and_duration(moov_boxes: &[Mp4BoxView<'_>]) -> Result<(u32, u64), String> {
    let mut movie_timescale = MP4_MOVIE_TIMESCALE;
    let mut movie_duration_us = 0u64;
    if let Some(mvhd) = moov_boxes.iter().find(|b| &b.tag == b"mvhd")
        && mvhd.body.len() >= 20
    {
        let version = mvhd.body[0];
        let (scale, dur) = if version == 0 {
            (
                read_be_u32(mvhd.body, 12)?,
                u64::from(read_be_u32(mvhd.body, 16)?),
            )
        } else if version == 1 && mvhd.body.len() >= 32 {
            (read_be_u32(mvhd.body, 20)?, read_be_u64(mvhd.body, 24)?)
        } else {
            (0, 0)
        };
        if scale > 0 {
            movie_timescale = scale;
            movie_duration_us = ticks_to_us(dur.min(i64::MAX as u64) as i64, scale).max(0) as u64;
        }
    }
    Ok((movie_timescale, movie_duration_us))
}

fn parse_mp4_edts_offset_us(
    trak_boxes: &[Mp4BoxView<'_>],
    movie_timescale: u32,
    track_timescale: u32,
) -> Result<i64, String> {
    let Some(edts) = trak_boxes.iter().find(|b| &b.tag == b"edts") else {
        return Ok(0);
    };
    let edts_boxes = iter_mp4_boxes(edts.body)?;
    let Some(elst) = edts_boxes.iter().find(|b| &b.tag == b"elst") else {
        return Ok(0);
    };
    if elst.body.len() < 8 {
        return Err("truncated mp4 elst box".to_string());
    }
    let version = elst.body[0];
    let entry_size = match version {
        0 => 12usize,
        1 => 20usize,
        _ => return Err(format!("unsupported mp4 elst version {version}")),
    };
    let count = read_be_u32(elst.body, 4)? as usize;
    let table_len = count
        .checked_mul(entry_size)
        .and_then(|n| 8usize.checked_add(n))
        .ok_or_else(|| "mp4 elst table size overflow".to_string())?;
    if count > MAX_DEMUX_SAMPLES || table_len > elst.body.len() {
        return Err("invalid mp4 elst table".to_string());
    }
    let m_scale = movie_timescale.max(1);
    let t_scale = track_timescale.max(1);
    let mut delay_us = 0i64;
    for i in 0..count {
        let at = 8 + i * entry_size;
        let (seg_dur, media_time) = if version == 1 {
            (read_be_u64(elst.body, at)?, read_be_i64(elst.body, at + 8)?)
        } else {
            (
                u64::from(read_be_u32(elst.body, at)?),
                i64::from(read_be_i32(elst.body, at + 4)?),
            )
        };
        if media_time == -1 {
            let empty_us = ticks_to_us(seg_dur.min(i64::MAX as u64) as i64, m_scale);
            delay_us = delay_us.saturating_add(empty_us);
        } else {
            let start_us = ticks_to_us(media_time, t_scale);
            return Ok(delay_us.saturating_sub(start_us));
        }
    }
    Ok(delay_us)
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_mp4_stsd(
    stsd_body: &[u8],
    is_video: bool,
    timescale: u32,
) -> Result<(Option<VideoDecoderConfig>, Option<AudioDecoderConfig>), String> {
    if stsd_body.len() < 8 {
        return Err("truncated stsd box".to_string());
    }
    let entries = iter_mp4_boxes(&stsd_body[8..])?;
    let Some(entry) = entries.first() else {
        return Err("stsd box has no sample entries".to_string());
    };
    if is_video {
        if entry.body.len() < 78 {
            return Err("truncated video sample entry".to_string());
        }
        let width = u32::from(read_be_u16(entry.body, 24)?);
        let height = u32::from(read_be_u16(entry.body, 26)?);
        let children = iter_mp4_boxes(&entry.body[78..])?;
        let (codec_str, desc) = match &entry.tag {
            b"avc1" | b"avc3" => {
                let avcc = children
                    .iter()
                    .find(|c| &c.tag == b"avcC")
                    .map(|c| c.body.to_vec());
                let codec = match avcc.as_deref() {
                    Some(d) if d.len() >= 4 => {
                        format!("avc1.{:02x}{:02x}{:02x}", d[1], d[2], d[3])
                    }
                    _ => "avc1.42e01e".to_string(),
                };
                (codec, avcc)
            }
            b"hvc1" | b"hev1" => {
                let hvcc = children
                    .iter()
                    .find(|c| &c.tag == b"hvcC")
                    .map(|c| c.body.to_vec());
                ("hvc1.1.6.L93.B0".to_string(), hvcc)
            }
            b"vp09" => {
                let vpcc = children
                    .iter()
                    .find(|c| &c.tag == b"vpcC")
                    .and_then(|c| c.body.get(4..))
                    .map(|s| s.to_vec());
                ("vp09.00.10.08".to_string(), vpcc)
            }
            b"av01" => {
                let av1c = children
                    .iter()
                    .find(|c| &c.tag == b"av1C")
                    .map(|c| c.body.to_vec());
                ("av01.0.04M.08".to_string(), av1c)
            }
            other => {
                return Err(format!(
                    "unsupported mp4 video sample entry: {}",
                    String::from_utf8_lossy(other)
                ));
            }
        };
        let mut cfg = VideoDecoderConfig::new(codec_str);
        cfg.coded_width = (width > 0).then_some(width);
        cfg.coded_height = (height > 0).then_some(height);
        cfg.description = desc.map(MediaBytes::from);
        return Ok((Some(cfg), None));
    }
    if entry.body.len() < 28 {
        return Err("truncated audio sample entry".to_string());
    }
    let channels = u32::from(read_be_u16(entry.body, 16)?).max(1);
    let entry_rate = read_be_u32(entry.body, 24)? >> 16;
    let sample_rate = if entry_rate > 0 {
        entry_rate
    } else {
        timescale
    };
    let children = iter_mp4_boxes(&entry.body[28..])?;
    let (codec_str, real_rate, real_ch, desc) = match &entry.tag {
        b"mp4a" => {
            let asc = children
                .iter()
                .find(|c| &c.tag == b"esds")
                .and_then(|c| parse_esds_asc(c.body));
            ("mp4a.40.2".to_string(), sample_rate, channels, asc)
        }
        b"Opus" => {
            let dops = children.iter().find(|c| &c.tag == b"dOps");
            let head = dops
                .map(|c| dops_to_opus_head(c.body, sample_rate, channels))
                .unwrap_or_else(|| synthesize_opus_head(sample_rate, channels, None));
            let ch = head.get(9).copied().map(u32::from).unwrap_or(channels);
            let rate = head
                .get(12..16)
                .and_then(|s| s.try_into().ok())
                .map(u32::from_le_bytes)
                .filter(|&r| r > 0)
                .unwrap_or(48_000);
            ("opus".to_string(), rate, ch, Some(head))
        }
        other => {
            return Err(format!(
                "unsupported mp4 audio sample entry: {}",
                String::from_utf8_lossy(other)
            ));
        }
    };
    let mut cfg = AudioDecoderConfig::new(codec_str, real_rate, real_ch);
    cfg.description = desc.map(MediaBytes::from);
    Ok((None, Some(cfg)))
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_mp4_trak_index(
    trak_body: &[u8],
    total_file_len: u64,
    movie_timescale: u32,
    depth: usize,
) -> Result<Option<IndexedMp4Track>, String> {
    if depth > MAX_DEMUX_BOX_DEPTH {
        return Err("mp4 box nesting exceeded depth limit".to_string());
    }
    let boxes = iter_mp4_boxes(trak_body)?;
    let mut track_id = 1u32;
    if let Some(tkhd) = boxes.iter().find(|b| &b.tag == b"tkhd")
        && let Some(&version) = tkhd.body.first()
    {
        if version == 0 && tkhd.body.len() >= 16 {
            track_id = read_be_u32(tkhd.body, 12)?;
        } else if version == 1 && tkhd.body.len() >= 24 {
            track_id = read_be_u32(tkhd.body, 20)?;
        }
    }
    let Some(mdia) = boxes.iter().find(|b| &b.tag == b"mdia") else {
        return Ok(None);
    };
    let mdia_boxes = iter_mp4_boxes(mdia.body)?;
    let mut timescale = 0u32;
    let mut duration = 0u64;
    let mut handler = [0u8; 4];
    let mut stbl_body: Option<&[u8]> = None;

    for b in &mdia_boxes {
        match &b.tag {
            b"mdhd" => {
                if b.body.len() < 4 {
                    return Err("truncated mdhd box".to_string());
                }
                let version = b.body[0];
                if version == 0 {
                    timescale = read_be_u32(b.body, 12)?;
                    duration = u64::from(read_be_u32(b.body, 16)?);
                } else if version == 1 {
                    timescale = read_be_u32(b.body, 20)?;
                    duration = read_be_u64(b.body, 24)?;
                }
            }
            b"hdlr" => {
                if b.body.len() >= 12 {
                    handler.copy_from_slice(&b.body[8..12]);
                }
            }
            b"minf" => {
                for mb in iter_mp4_boxes(b.body)? {
                    if &mb.tag == b"stbl" {
                        stbl_body = Some(mb.body);
                    }
                }
            }
            _ => {}
        }
    }
    let is_video = match &handler {
        b"vide" => true,
        b"soun" => false,
        _ => return Ok(None),
    };
    if timescale == 0 {
        return Err("mp4 track has zero timescale".to_string());
    }
    let edit_offset_us = parse_mp4_edts_offset_us(&boxes, movie_timescale, timescale)?;
    let stbl_body = stbl_body.ok_or_else(|| "mp4 track missing stbl box".to_string())?;
    let stbl_boxes = iter_mp4_boxes(stbl_body)?;

    let mut video_cfg: Option<VideoDecoderConfig> = None;
    let mut audio_cfg: Option<AudioDecoderConfig> = None;
    let mut stts: Vec<(u32, u32)> = Vec::new();
    let mut ctts: Vec<(u32, i64)> = Vec::new();
    let mut sync_samples: Option<Vec<u32>> = None;
    let mut stsc: Vec<(u32, u32)> = Vec::new();
    let mut sample_sizes: Vec<u32> = Vec::new();
    let mut chunk_offsets: Vec<u64> = Vec::new();

    for b in &stbl_boxes {
        match &b.tag {
            b"stsd" => {
                let (v, a) = parse_mp4_stsd(b.body, is_video, timescale)?;
                if v.is_some() {
                    video_cfg = v;
                }
                if a.is_some() {
                    audio_cfg = a;
                }
            }
            b"stts" => {
                let count = read_be_u32(b.body, 4)? as usize;
                if count > MAX_DEMUX_SAMPLES || 8 + count * 8 > b.body.len() {
                    return Err("invalid mp4 stts table".to_string());
                }
                for i in 0..count {
                    stts.push((
                        read_be_u32(b.body, 8 + i * 8)?,
                        read_be_u32(b.body, 12 + i * 8)?,
                    ));
                }
            }
            b"ctts" => {
                let version = *b.body.first().ok_or_else(|| "truncated ctts".to_string())?;
                let count = read_be_u32(b.body, 4)? as usize;
                if count > MAX_DEMUX_SAMPLES || 8 + count * 8 > b.body.len() {
                    return Err("invalid mp4 ctts table".to_string());
                }
                for i in 0..count {
                    let sample_count = read_be_u32(b.body, 8 + i * 8)?;
                    let raw = read_be_u32(b.body, 12 + i * 8)?;
                    let offset = if version == 1 {
                        i64::from(raw as i32)
                    } else {
                        i64::from(raw)
                    };
                    ctts.push((sample_count, offset));
                }
            }
            b"stss" => {
                let count = read_be_u32(b.body, 4)? as usize;
                if count > MAX_DEMUX_SAMPLES || 8 + count * 4 > b.body.len() {
                    return Err("invalid mp4 stss table".to_string());
                }
                let mut keys = Vec::with_capacity(count);
                for i in 0..count {
                    keys.push(read_be_u32(b.body, 8 + i * 4)?);
                }
                if keys.windows(2).any(|w| w[0] > w[1]) {
                    keys.sort_unstable();
                }
                sync_samples = Some(keys);
            }
            b"stsc" => {
                let count = read_be_u32(b.body, 4)? as usize;
                if count > MAX_DEMUX_SAMPLES || 8 + count * 12 > b.body.len() {
                    return Err("invalid mp4 stsc table".to_string());
                }
                for i in 0..count {
                    stsc.push((
                        read_be_u32(b.body, 8 + i * 12)?,
                        read_be_u32(b.body, 12 + i * 12)?,
                    ));
                }
            }
            b"stsz" => {
                let uniform = read_be_u32(b.body, 4)?;
                let count = read_be_u32(b.body, 8)? as usize;
                if count > MAX_DEMUX_SAMPLES {
                    return Err("mp4 sample count exceeds demux limit".to_string());
                }
                if uniform > 0 {
                    sample_sizes = vec![uniform; count];
                } else {
                    if 12 + count * 4 > b.body.len() {
                        return Err("truncated mp4 stsz table".to_string());
                    }
                    sample_sizes.reserve(count);
                    for i in 0..count {
                        sample_sizes.push(read_be_u32(b.body, 12 + i * 4)?);
                    }
                }
            }
            b"stco" => {
                let count = read_be_u32(b.body, 4)? as usize;
                if count > MAX_DEMUX_SAMPLES || 8 + count * 4 > b.body.len() {
                    return Err("invalid mp4 stco table".to_string());
                }
                chunk_offsets.reserve(count);
                for i in 0..count {
                    chunk_offsets.push(u64::from(read_be_u32(b.body, 8 + i * 4)?));
                }
            }
            b"co64" => {
                let count = read_be_u32(b.body, 4)? as usize;
                if count > MAX_DEMUX_SAMPLES || 8 + count * 8 > b.body.len() {
                    return Err("invalid mp4 co64 table".to_string());
                }
                chunk_offsets.reserve(count);
                for i in 0..count {
                    chunk_offsets.push(read_be_u64(b.body, 8 + i * 8)?);
                }
            }
            _ => {}
        }
    }

    let sample_count = sample_sizes.len();
    let mut deltas = Vec::with_capacity(sample_count);
    for (run_count, delta) in stts {
        let take = (run_count as usize).min(sample_count.saturating_sub(deltas.len()));
        deltas.extend(std::iter::repeat_n(delta, take));
    }
    while deltas.len() < sample_count {
        deltas.push(deltas.last().copied().unwrap_or(1));
    }

    let mut ctts_flat = Vec::with_capacity(sample_count);
    for (run_count, offset) in ctts {
        let take = (run_count as usize).min(sample_count.saturating_sub(ctts_flat.len()));
        ctts_flat.extend(std::iter::repeat_n(offset, take));
    }

    // expand chunk offsets and stsc linearly using a monotonic cursor with early exit
    if stsc.windows(2).any(|w| w[0].0 > w[1].0) {
        stsc.sort_by_key(|&(first, _)| first);
    }
    let mut sample_offsets = Vec::with_capacity(sample_count);
    let mut stsc_idx = 0usize;
    for (chunk_idx, &chunk_off) in chunk_offsets.iter().enumerate() {
        if sample_offsets.len() >= sample_count {
            break;
        }
        let one_based = (chunk_idx + 1) as u32;
        while stsc_idx + 1 < stsc.len() && stsc[stsc_idx + 1].0 <= one_based {
            stsc_idx += 1;
        }
        let samples_in_chunk = match stsc.get(stsc_idx) {
            Some(&(first, spc)) if first <= one_based => spc as usize,
            _ => 1,
        };
        let mut cursor = chunk_off;
        for _ in 0..samples_in_chunk {
            let s_idx = sample_offsets.len();
            if s_idx >= sample_count {
                break;
            }
            sample_offsets.push(cursor);
            cursor = cursor.saturating_add(u64::from(sample_sizes[s_idx]));
        }
    }
    if sample_offsets.len() != sample_count {
        return Err(format!(
            "mp4 stsc/stco mapped {} samples, expected {sample_count}",
            sample_offsets.len()
        ));
    }

    let mut dts_ticks = 0i64;
    let mut samples = Vec::with_capacity(sample_count);
    for i in 0..sample_count {
        let offset = sample_offsets[i];
        let size = sample_sizes[i];
        let end = offset
            .checked_add(u64::from(size))
            .filter(|&e| e <= total_file_len)
            .ok_or_else(|| "mp4 sample range extends past end of file".to_string())?;
        let _ = end;
        let cts = ctts_flat.get(i).copied().unwrap_or(0);
        let dts_us = ticks_to_us(dts_ticks, timescale);
        let pts_us =
            ticks_to_us(dts_ticks.saturating_add(cts), timescale).saturating_add(edit_offset_us);
        let duration_us = ticks_to_us(i64::from(deltas[i]), timescale).max(0) as u64;
        dts_ticks = dts_ticks.saturating_add(i64::from(deltas[i]));
        let kind = if !is_video {
            EncodedChunkKind::Key
        } else {
            match &sync_samples {
                None => EncodedChunkKind::Key,
                Some(keys) => {
                    if keys.binary_search(&((i + 1) as u32)).is_ok() {
                        EncodedChunkKind::Key
                    } else {
                        EncodedChunkKind::Delta
                    }
                }
            }
        };
        samples.push(IndexedMp4Sample {
            offset,
            size,
            dts_us,
            pts_us,
            duration_us,
            kind,
        });
    }

    Ok(Some(IndexedMp4Track {
        track_id,
        is_video,
        timescale,
        duration,
        edit_offset_us,
        next_dts_ticks: dts_ticks,
        video_config: video_cfg,
        audio_config: audio_cfg,
        samples,
    }))
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_mp4_trak(
    trak_body: &[u8],
    full_file: &[u8],
    movie_timescale: u32,
    depth: usize,
) -> Result<Option<ParsedMp4Track>, String> {
    let Some(indexed) =
        parse_mp4_trak_index(trak_body, full_file.len() as u64, movie_timescale, depth)?
    else {
        return Ok(None);
    };
    let mut video_chunks = Vec::new();
    let mut audio_chunks = Vec::new();
    for sample in indexed.samples {
        let start = usize::try_from(sample.offset)
            .map_err(|_| "mp4 sample offset overflows usize".to_string())?;
        let end = start + sample.size as usize;
        let data = MediaBytes::from(full_file[start..end].to_vec());
        if indexed.is_video {
            video_chunks.push(EncodedVideoChunk {
                kind: sample.kind,
                timestamp_us: sample.pts_us,
                duration_us: Some(sample.duration_us),
                data,
            });
        } else {
            audio_chunks.push(EncodedAudioChunk {
                kind: EncodedChunkKind::Key,
                timestamp_us: sample.pts_us,
                duration_us: Some(sample.duration_us),
                data,
            });
        }
    }
    Ok(Some(ParsedMp4Track {
        track_id: indexed.track_id,
        is_video: indexed.is_video,
        timescale: indexed.timescale,
        duration: indexed.duration,
        edit_offset_us: indexed.edit_offset_us,
        next_dts_ticks: indexed.next_dts_ticks,
        video_config: indexed.video_config,
        audio_config: indexed.audio_config,
        video_chunks,
        audio_chunks,
    }))
}

#[derive(Default)]
struct DecodeTimes {
    video: Vec<i64>,
    audio: Vec<i64>,
}

struct Mp4Fragment<'a> {
    video: &'a mut Vec<EncodedVideoChunk>,
    audio: &'a mut Vec<EncodedAudioChunk>,
    duration: &'a mut u64,
    decode: Option<&'a mut DecodeTimes>,
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_mp4_moof(
    moof_offset: usize,
    moof_body: &[u8],
    full_file: &[u8],
    tracks: &mut std::collections::HashMap<u32, Mp4FragmentTrackState>,
    mut output: Mp4Fragment<'_>,
) -> Result<(), String> {
    let moof_boxes = iter_mp4_boxes(moof_body)?;
    let mut implicit_data_offset = moof_offset as u64;
    for traf in moof_boxes.iter().filter(|b| &b.tag == b"traf") {
        let traf_boxes = iter_mp4_boxes(traf.body)?;
        let tfhd = traf_boxes
            .iter()
            .find(|b| &b.tag == b"tfhd")
            .ok_or_else(|| "mp4 traf box missing tfhd".to_string())?;
        if tfhd.body.len() < 8 {
            return Err("truncated mp4 tfhd box".to_string());
        }
        let tf_flags = (u32::from(tfhd.body[1]) << 16)
            | (u32::from(tfhd.body[2]) << 8)
            | u32::from(tfhd.body[3]);
        let track_id = read_be_u32(tfhd.body, 4)?;
        let mut off = 8usize;
        let explicit_base = if (tf_flags & 0x00_0001) != 0 {
            let v = read_be_u64(tfhd.body, off)?;
            off += 8;
            Some(v)
        } else {
            None
        };
        if (tf_flags & 0x00_0002) != 0 {
            let _ = read_be_u32(tfhd.body, off)?;
            off += 4;
        }
        let tf_dur = if (tf_flags & 0x00_0008) != 0 {
            let v = read_be_u32(tfhd.body, off)?;
            off += 4;
            Some(v)
        } else {
            None
        };
        let tf_size = if (tf_flags & 0x00_0010) != 0 {
            let v = read_be_u32(tfhd.body, off)?;
            off += 4;
            Some(v)
        } else {
            None
        };
        let tf_sample_flags = if (tf_flags & 0x00_0020) != 0 {
            let v = read_be_u32(tfhd.body, off)?;
            Some(v)
        } else {
            None
        };
        let default_base_is_moof = (tf_flags & 0x02_0000) != 0;
        let base_data_offset = if let Some(b) = explicit_base {
            b
        } else if default_base_is_moof {
            moof_offset as u64
        } else {
            implicit_data_offset
        };

        let Some(track) = tracks.get_mut(&track_id) else {
            continue;
        };
        let default_dur = tf_dur.unwrap_or(track.defaults.default_sample_duration);
        let default_size = tf_size.unwrap_or(track.defaults.default_sample_size);
        let default_flags = tf_sample_flags.unwrap_or(track.defaults.default_sample_flags);

        if let Some(tfdt) = traf_boxes.iter().find(|b| &b.tag == b"tfdt") {
            let ver = *tfdt
                .body
                .first()
                .ok_or_else(|| "truncated mp4 tfdt box".to_string())?;
            let base_dts = if ver == 1 {
                read_be_u64(tfdt.body, 4)?
            } else {
                u64::from(read_be_u32(tfdt.body, 4)?)
            };
            track.dts_ticks = base_dts.min(i64::MAX as u64) as i64;
        }

        let mut running_offset = base_data_offset;
        for trun in traf_boxes.iter().filter(|b| &b.tag == b"trun") {
            if trun.body.len() < 8 {
                return Err("truncated mp4 trun box".to_string());
            }
            let ver = trun.body[0];
            let tr_flags = (u32::from(trun.body[1]) << 16)
                | (u32::from(trun.body[2]) << 8)
                | u32::from(trun.body[3]);
            let sample_count = read_be_u32(trun.body, 4)? as usize;
            let total_so_far = output.video.len().saturating_add(output.audio.len());
            if sample_count > MAX_DEMUX_SAMPLES
                || total_so_far.saturating_add(sample_count) > MAX_DEMUX_SAMPLES
            {
                return Err("mp4 fragment sample count exceeds demux limit".to_string());
            }
            let mut pos = 8usize;
            let data_offset = if (tr_flags & 0x00_0001) != 0 {
                let v = read_be_u32(trun.body, pos)? as i32;
                pos += 4;
                Some(v)
            } else {
                None
            };
            let first_sample_flags = if (tr_flags & 0x00_0004) != 0 {
                let v = read_be_u32(trun.body, pos)?;
                pos += 4;
                Some(v)
            } else {
                None
            };
            let has_dur = (tr_flags & 0x00_0100) != 0;
            let has_size = (tr_flags & 0x00_0200) != 0;
            let has_flags = (tr_flags & 0x00_0400) != 0;
            let has_cts = (tr_flags & 0x00_0800) != 0;
            let per_entry = usize::from(has_dur) * 4
                + usize::from(has_size) * 4
                + usize::from(has_flags) * 4
                + usize::from(has_cts) * 4;
            let table_bytes = sample_count
                .checked_mul(per_entry)
                .and_then(|n| pos.checked_add(n))
                .ok_or_else(|| "mp4 trun table size overflow".to_string())?;
            if table_bytes > trun.body.len() {
                return Err("truncated mp4 trun sample table".to_string());
            }
            let mut cursor = match data_offset {
                Some(delta) => base_data_offset
                    .checked_add_signed(i64::from(delta))
                    .ok_or_else(|| "mp4 trun data offset underflow/overflow".to_string())?,
                None => running_offset,
            };
            for i in 0..sample_count {
                let dur = if has_dur {
                    let v = read_be_u32(trun.body, pos)?;
                    pos += 4;
                    v
                } else {
                    default_dur
                };
                let size = if has_size {
                    let v = read_be_u32(trun.body, pos)?;
                    pos += 4;
                    v
                } else {
                    default_size
                };
                let sflags = if has_flags {
                    let v = read_be_u32(trun.body, pos)?;
                    pos += 4;
                    v
                } else if i == 0 {
                    first_sample_flags.unwrap_or(default_flags)
                } else {
                    default_flags
                };
                let cts = if has_cts {
                    let raw = read_be_u32(trun.body, pos)?;
                    pos += 4;
                    if ver == 0 {
                        i64::from(raw)
                    } else {
                        i64::from(raw as i32)
                    }
                } else {
                    0
                };
                let start = usize::try_from(cursor)
                    .map_err(|_| "mp4 fragment sample offset overflows usize".to_string())?;
                let end = start
                    .checked_add(size as usize)
                    .filter(|&e| e <= full_file.len())
                    .ok_or_else(|| "mp4 fragment sample extends past end of file".to_string())?;
                let pts_us = ticks_to_us(track.dts_ticks.saturating_add(cts), track.timescale)
                    .saturating_add(track.edit_offset_us);
                if let Some(times) = &mut output.decode {
                    let dts = if cts == 0 {
                        pts_us
                    } else {
                        ticks_to_us(track.dts_ticks, track.timescale)
                            .saturating_add(track.edit_offset_us)
                    };
                    if track.is_video {
                        times.video.push(dts);
                    } else {
                        times.audio.push(dts);
                    }
                }
                let dur_us = ticks_to_us(i64::from(dur), track.timescale).max(0) as u64;
                track.dts_ticks = track.dts_ticks.saturating_add(i64::from(dur));
                cursor = cursor
                    .checked_add(u64::from(size))
                    .ok_or_else(|| "mp4 fragment data cursor overflow".to_string())?;
                *output.duration =
                    (*output.duration).max((pts_us.max(0) as u64).saturating_add(dur_us));
                let data = MediaBytes::from(full_file[start..end].to_vec());
                if track.is_video {
                    // iso 14496-12 sample_flags: bit 16 is non-sync, bits 24..25 == 1 means depends-on-others
                    let is_key = (sflags & 0x0001_0000) == 0 && ((sflags >> 24) & 0x03) != 1;
                    output.video.push(EncodedVideoChunk {
                        kind: if is_key {
                            EncodedChunkKind::Key
                        } else {
                            EncodedChunkKind::Delta
                        },
                        timestamp_us: pts_us,
                        duration_us: Some(dur_us),
                        data,
                    });
                } else {
                    output.audio.push(EncodedAudioChunk {
                        kind: EncodedChunkKind::Key,
                        timestamp_us: pts_us,
                        duration_us: Some(dur_us),
                        data,
                    });
                }
            }
            running_offset = cursor;
        }
        implicit_data_offset = running_offset;
    }
    Ok(())
}

#[cfg_attr(debug_assertions, inline(never))]
fn demux_mp4(bytes: &[u8]) -> Result<DemuxedMedia, String> {
    let top = iter_mp4_boxes(bytes)?;
    let moov = top
        .iter()
        .find(|b| &b.tag == b"moov")
        .ok_or_else(|| "mp4 container missing moov box".to_string())?;
    let mut tracks = std::collections::HashMap::new();
    let mut media = mp4_header(moov.body, bytes, &mut tracks)?;
    for moof in top.iter().filter(|b| &b.tag == b"moof") {
        parse_mp4_moof(
            moof.offset,
            moof.body,
            bytes,
            &mut tracks,
            Mp4Fragment {
                video: &mut media.video_chunks,
                audio: &mut media.audio_chunks,
                duration: &mut media.duration_us,
                decode: None,
            },
        )?;
    }
    Ok(media)
}

fn mp4_header(
    moov: &[u8],
    bytes: &[u8],
    frag_tracks: &mut std::collections::HashMap<u32, Mp4FragmentTrackState>,
) -> Result<DemuxedMedia, String> {
    let moov_boxes = iter_mp4_boxes(moov)?;
    let (movie_timescale, mut movie_duration_us) = parse_mvhd_timescale_and_duration(&moov_boxes)?;
    let mut video_config = None;
    let mut video_chunks = Vec::new();
    let mut audio_config = None;
    let mut audio_chunks = Vec::new();
    let mut trex_defaults: std::collections::HashMap<u32, Mp4TrackExtDefaults> =
        std::collections::HashMap::new();
    for b in &moov_boxes {
        match &b.tag {
            b"mvex" => {
                for mb in iter_mp4_boxes(b.body)? {
                    if &mb.tag == b"trex" && mb.body.len() >= 24 {
                        let tid = read_be_u32(mb.body, 4)?;
                        trex_defaults.insert(
                            tid,
                            Mp4TrackExtDefaults {
                                default_sample_duration: read_be_u32(mb.body, 12)?,
                                default_sample_size: read_be_u32(mb.body, 16)?,
                                default_sample_flags: read_be_u32(mb.body, 20)?,
                            },
                        );
                    }
                }
            }
            b"trak" => {
                if let Some(track) = parse_mp4_trak(b.body, bytes, movie_timescale, 1)? {
                    let track_us =
                        ticks_to_us(track.duration.min(i64::MAX as u64) as i64, track.timescale)
                            .saturating_add(track.edit_offset_us)
                            .max(0) as u64;
                    movie_duration_us = movie_duration_us.max(track_us);
                    let mut accepted = false;
                    if track.is_video && video_config.is_none() {
                        for chunk in &track.video_chunks {
                            let end = (chunk.timestamp_us.max(0) as u64)
                                .saturating_add(chunk.duration_us.unwrap_or(0));
                            movie_duration_us = movie_duration_us.max(end);
                        }
                        video_config = track.video_config;
                        video_chunks = track.video_chunks;
                        accepted = video_config.is_some();
                    } else if !track.is_video && audio_config.is_none() {
                        for chunk in &track.audio_chunks {
                            let end = (chunk.timestamp_us.max(0) as u64)
                                .saturating_add(chunk.duration_us.unwrap_or(0));
                            movie_duration_us = movie_duration_us.max(end);
                        }
                        audio_config = track.audio_config;
                        audio_chunks = track.audio_chunks;
                        accepted = audio_config.is_some();
                    }
                    if accepted {
                        frag_tracks.insert(
                            track.track_id,
                            Mp4FragmentTrackState {
                                is_video: track.is_video,
                                timescale: track.timescale,
                                edit_offset_us: track.edit_offset_us,
                                dts_ticks: track.next_dts_ticks,
                                defaults: Mp4TrackExtDefaults::default(),
                            },
                        );
                    }
                }
            }
            _ => {}
        }
    }
    for (tid, state) in frag_tracks {
        if let Some(&defaults) = trex_defaults.get(tid) {
            state.defaults = defaults;
        }
    }
    if video_config.is_none() && audio_config.is_none() {
        return Err("mp4 container contains no supported video or audio tracks".to_string());
    }
    let mime_type = if video_config.is_some() {
        "video/mp4".to_string()
    } else {
        "audio/mp4".to_string()
    };
    Ok(DemuxedMedia {
        container: ContainerKind::Mp4,
        mime_type,
        duration_us: movie_duration_us,
        video_config,
        video_chunks,
        audio_config,
        audio_chunks,
        pcm_audio: None,
    })
}

fn read_ebml_id(slice: &[u8], pos: &mut usize) -> Result<u32, String> {
    let first = *slice
        .get(*pos)
        .ok_or_else(|| "truncated ebml element id".to_string())?;
    if first == 0 {
        return Err("invalid zero ebml element id".to_string());
    }
    let width = first.leading_zeros() as usize + 1;
    if width > 4 || *pos + width > slice.len() {
        return Err("invalid or truncated ebml element id".to_string());
    }
    let mut id = 0u32;
    for &b in &slice[*pos..*pos + width] {
        id = (id << 8) | u32::from(b);
    }
    *pos += width;
    Ok(id)
}

fn read_ebml_vint(slice: &[u8], pos: &mut usize) -> Result<(u64, bool), String> {
    let first = *slice
        .get(*pos)
        .ok_or_else(|| "truncated ebml vint".to_string())?;
    if first == 0 {
        return Err("invalid zero ebml vint".to_string());
    }
    let width = first.leading_zeros() as usize + 1;
    if width > 8 || *pos + width > slice.len() {
        return Err("invalid or truncated ebml vint".to_string());
    }
    let mask = (1u8 << (8 - width)) - 1;
    let mut value = u64::from(first & mask);
    for &b in &slice[*pos + 1..*pos + width] {
        value = (value << 8) | u64::from(b);
    }
    *pos += width;
    let all_ones = (1u64 << (7 * width)) - 1;
    Ok((value, value == all_ones))
}

fn read_ebml_uint_val(body: &[u8]) -> Result<u64, String> {
    if body.len() > 8 {
        return Err("ebml uint exceeds 8 bytes".to_string());
    }
    let mut val = 0u64;
    for &b in body {
        val = (val << 8) | u64::from(b);
    }
    Ok(val)
}

fn read_ebml_float_val(body: &[u8]) -> Result<f64, String> {
    match body.len() {
        0 => Ok(0.0),
        4 => Ok(f64::from(f32::from_be_bytes(body.try_into().unwrap()))),
        8 => Ok(f64::from_be_bytes(body.try_into().unwrap())),
        _ => Err(format!("invalid ebml float length {}", body.len())),
    }
}

struct EbmlElement<'a> {
    id: u32,
    body: &'a [u8],
}

fn iter_ebml_elements(slice: &[u8]) -> Result<Vec<EbmlElement<'_>>, String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < slice.len() {
        let id = read_ebml_id(slice, &mut pos)?;
        let (size, unknown) = read_ebml_vint(slice, &mut pos)?;
        let end = if unknown {
            slice.len()
        } else {
            let len =
                usize::try_from(size).map_err(|_| "ebml element size exceeds usize".to_string())?;
            pos.checked_add(len)
                .filter(|&e| e <= slice.len())
                .ok_or_else(|| "ebml element extends past end of buffer".to_string())?
        };
        out.push(EbmlElement {
            id,
            body: &slice[pos..end],
        });
        pos = end;
        if out.len() > MAX_DEMUX_SAMPLES * 2 {
            return Err("ebml element count exceeds demux limit".to_string());
        }
    }
    Ok(out)
}

struct WebmHeader {
    scale_ns: u64,
    duration_ticks: f64,
    video_track_num: Option<u64>,
    audio_track_num: Option<u64>,
    video_config: Option<VideoDecoderConfig>,
    audio_config: Option<AudioDecoderConfig>,
    frame_us: Option<u64>,
    vorbis_max_us: Option<u64>,
    delay_us: i64,
}

impl Default for WebmHeader {
    fn default() -> Self {
        Self {
            scale_ns: 1_000_000,
            duration_ticks: 0.0,
            video_track_num: None,
            audio_track_num: None,
            video_config: None,
            audio_config: None,
            frame_us: None,
            vorbis_max_us: None,
            delay_us: 0,
        }
    }
}

impl WebmHeader {
    fn info(&mut self, body: &[u8]) -> Result<(), String> {
        for sub in iter_ebml_elements(body)? {
            match sub.id {
                0x2AD7B1 => self.scale_ns = read_ebml_uint_val(sub.body)?.max(1),
                0x4489 => self.duration_ticks = read_ebml_float_val(sub.body)?,
                _ => {}
            }
        }
        Ok(())
    }

    fn duration_us(&self) -> u64 {
        if self.duration_ticks.is_finite() && self.duration_ticks > 0.0 {
            (self.duration_ticks * self.scale_ns as f64 / 1000.0).round() as u64
        } else {
            0
        }
    }

    fn tracks(&mut self, body: &[u8]) -> Result<(), String> {
        for track_el in iter_ebml_elements(body)? {
            if track_el.id != 0xAE {
                continue;
            }
            let mut track_num = 0u64;
            let mut track_type = 0u64;
            let mut codec_id = String::new();
            let mut codec_priv: Option<Vec<u8>> = None;
            let mut width = 0u32;
            let mut height = 0u32;
            let mut sample_rate = 48_000u32;
            let mut channels = 2u32;
            let mut duration_us = None;
            let mut delay_us = 0;
            for field in iter_ebml_elements(track_el.body)? {
                match field.id {
                    0x23E383 => duration_us = Some(read_ebml_uint_val(field.body)? / 1000),
                    0x56AA => delay_us = read_ebml_uint_val(field.body)? / 1000,
                    0xD7 => track_num = read_ebml_uint_val(field.body)?,
                    0x83 => track_type = read_ebml_uint_val(field.body)?,
                    0x86 => codec_id = String::from_utf8_lossy(field.body).into_owned(),
                    0x63A2 => codec_priv = Some(field.body.to_vec()),
                    0xE0 => {
                        for vf in iter_ebml_elements(field.body)? {
                            if vf.id == 0xB0 {
                                width = read_ebml_uint_val(vf.body)? as u32;
                            } else if vf.id == 0xBA {
                                height = read_ebml_uint_val(vf.body)? as u32;
                            }
                        }
                    }
                    0xE1 => {
                        for af in iter_ebml_elements(field.body)? {
                            if af.id == 0xB5 {
                                let sr = read_ebml_float_val(af.body)?;
                                if sr.is_finite() && sr >= 1.0 {
                                    sample_rate = sr.round() as u32;
                                }
                            } else if af.id == 0x9F {
                                channels = (read_ebml_uint_val(af.body)? as u32).max(1);
                            }
                        }
                    }
                    _ => {}
                }
            }
            if track_type == 1 && self.video_config.is_none() {
                let codec_str = match codec_id.as_str() {
                    "V_VP8" => Some("vp8"),
                    "V_VP9" => Some("vp09.00.10.08"),
                    "V_AV1" => Some("av01.0.04M.08"),
                    _ => None,
                };
                if let Some(codec_str) = codec_str {
                    let mut cfg = VideoDecoderConfig::new(codec_str);
                    cfg.coded_width = (width > 0).then_some(width);
                    cfg.coded_height = (height > 0).then_some(height);
                    cfg.description = codec_priv.map(MediaBytes::from);
                    self.video_config = Some(cfg);
                    self.frame_us = duration_us.filter(|&d| d > 0);
                    self.video_track_num = Some(track_num);
                }
            } else if track_type == 2 && self.audio_config.is_none() {
                let codec = match codec_id.as_str() {
                    "A_OPUS" => "opus",
                    "A_VORBIS" => "vorbis",
                    _ => continue,
                };
                let mut cfg = AudioDecoderConfig::new(codec, sample_rate, channels);
                cfg.description = codec_priv.map(MediaBytes::from);
                if codec == "vorbis" {
                    let id = cfg.vorbis_headers().ok_or("invalid webm vorbis headers")?[0];
                    let block_size = 1u64 << (id[28] >> 4);
                    self.vorbis_max_us =
                        Some((500_000 * block_size).div_ceil(u64::from(sample_rate)));
                }
                self.audio_config = Some(cfg);
                self.delay_us = delay_us as i64;
                self.audio_track_num = Some(track_num);
            }
        }
        Ok(())
    }

    fn media(&self) -> Result<DemuxedMedia, String> {
        if self.video_config.is_none() && self.audio_config.is_none() {
            return Err("webm container contains no supported video or audio tracks".into());
        }
        Ok(DemuxedMedia {
            container: ContainerKind::Webm,
            mime_type: if self.video_config.is_some() {
                "video/webm"
            } else {
                "audio/webm"
            }
            .into(),
            duration_us: self.duration_us(),
            video_config: self.video_config.clone(),
            audio_config: self.audio_config.clone(),
            video_chunks: Vec::new(),
            audio_chunks: Vec::new(),
            pcm_audio: None,
        })
    }
}

struct WebmBlock<'a> {
    track: u64,
    timestamp_us: i64,
    duration_us: Option<u64>,
    kind: EncodedChunkKind,
    padding_us: i64,
    payload: &'a [u8],
}

fn webm_block<'a>(
    element: &EbmlElement<'a>,
    cluster_ts: i64,
    scale_ns: u64,
) -> Result<WebmBlock<'a>, String> {
    let mut duration_us = None;
    let mut padding_us = 0;
    let mut key = true;
    let simple = element.id == 0xA3;
    let body = if simple {
        element.body
    } else {
        let mut block = None;
        for field in iter_ebml_elements(element.body)? {
            match field.id {
                0xA1 => block = Some(field.body),
                0xFB => key = false,
                0x9B => {
                    let ticks = read_ebml_uint_val(field.body)?;
                    duration_us = Some(
                        ((u128::from(ticks) * u128::from(scale_ns)) / 1000)
                            .min(u128::from(u64::MAX)) as u64,
                    );
                }
                0x75A2 if !field.body.is_empty() => {
                    let raw = read_ebml_uint_val(field.body)?;
                    let shift = 64 - field.body.len() * 8;
                    padding_us = (((raw << shift) as i64) >> shift) / 1000;
                }
                _ => {}
            }
        }
        block.ok_or("webm block group missing block")?
    };
    let mut pos = 0;
    let (track, _) = read_ebml_vint(body, &mut pos)?;
    if pos + 3 > body.len() {
        return Err("truncated webm block".into());
    }
    let relative = i16::from_be_bytes([body[pos], body[pos + 1]]);
    let flags = body[pos + 2];
    if flags & 6 != 0 {
        return Err("laced webm blocks are not supported".into());
    }
    if simple {
        key = flags & 0x80 != 0;
    }
    let ticks = cluster_ts.saturating_add(i64::from(relative));
    let timestamp_us = ((i128::from(ticks) * i128::from(scale_ns)) / 1000)
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    Ok(WebmBlock {
        track,
        timestamp_us,
        duration_us,
        kind: if key {
            EncodedChunkKind::Key
        } else {
            EncodedChunkKind::Delta
        },
        padding_us,
        payload: &body[pos + 3..],
    })
}

impl MediaSource {
    fn webm_elements(&self) -> Option<Vec<EbmlElement<'_>>> {
        let Self::Bytes { body: bytes, .. } = self else {
            return None;
        };
        if !bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
            return None;
        }
        let top = iter_ebml_elements(bytes).ok()?;
        let segment = top.iter().find(|e| e.id == 0x18538067)?;
        iter_ebml_elements(segment.body).ok()
    }

    // a webm file with no declared duration needs the end of the decoded tracks
    pub fn webm_duration(&self) -> Option<f64> {
        let elements = self.webm_elements()?;
        let mut header = WebmHeader::default();
        header
            .info(elements.iter().find(|e| e.id == 0x1549A966)?.body)
            .ok()?;
        Some(match header.duration_us() {
            0 => f64::NAN,
            us => us as f64 / 1e6,
        })
    }

    // seconds of codec delay and the unshifted end of the last audio packet after discard padding
    pub fn webm_audio_timing(&self) -> Option<(f64, f64)> {
        let elements = self.webm_elements()?;
        let mut header = WebmHeader::default();
        header
            .info(elements.iter().find(|e| e.id == 0x1549A966)?.body)
            .ok()?;
        header
            .tracks(elements.iter().find(|e| e.id == 0x1654AE6B)?.body)
            .ok()?;
        let track = header.audio_track_num?;
        let last = elements.iter().rfind(|e| e.id == 0x1F43B675)?;
        let blocks = iter_ebml_elements(last.body).ok()?;
        let start = read_ebml_uint_val(blocks.iter().find(|e| e.id == 0xE7)?.body).ok()?;
        for element in blocks.iter().rev().filter(|e| matches!(e.id, 0xA3 | 0xA0)) {
            let block = webm_block(element, start.try_into().ok()?, header.scale_ns).ok()?;
            if block.track != track {
                continue;
            }
            let duration = match header.vorbis_max_us {
                Some(max) if block.padding_us > 0 => max,
                Some(_) => return None,
                None => opus_duration_us(block.payload).ok()?,
            };
            let end = block
                .timestamp_us
                .checked_add_unsigned(duration)?
                .checked_sub(block.padding_us.max(0))?;
            return (end > header.delay_us)
                .then_some((header.delay_us as f64 / 1e6, end as f64 / 1e6));
        }
        None
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn demux_webm(bytes: &[u8]) -> Result<DemuxedMedia, String> {
    let top = iter_ebml_elements(bytes)?;
    let ebml_hdr = top
        .iter()
        .find(|e| e.id == 0x1A45DFA3)
        .ok_or_else(|| "webm missing ebml header".to_string())?;
    let mut doctype = String::new();
    for el in iter_ebml_elements(ebml_hdr.body)? {
        if el.id == 0x4282 {
            doctype = String::from_utf8_lossy(el.body).into_owned();
        }
    }
    if !doctype.is_empty() && doctype != "webm" && doctype != "matroska" {
        return Err(format!("unsupported ebml doctype: {doctype}"));
    }
    let segment = top
        .iter()
        .find(|e| e.id == 0x18538067)
        .ok_or_else(|| "webm missing segment element".to_string())?;

    let mut header = WebmHeader::default();
    let mut video = VecDeque::new();
    let mut audio = VecDeque::new();
    for element in iter_ebml_elements(segment.body)? {
        match element.id {
            0x1549A966 => header.info(element.body)?,
            0x1654AE6B => header.tracks(element.body)?,
            0x1F43B675 => decode_webm_cluster_into(
                element.body,
                header.scale_ns,
                header.video_track_num,
                header.audio_track_num,
                &mut video,
                &mut audio,
            )?,
            _ => {}
        }
    }
    let mut media = header.media()?;
    media.video_chunks = video.into();
    media.audio_chunks = audio.into();
    Ok(media)
}

#[cfg_attr(debug_assertions, inline(never))]
fn demux_wav(bytes: &[u8]) -> Result<DemuxedMedia, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("invalid wav riff header".to_string());
    }
    let mut chunks = &bytes[12..];
    let mut fmt_body: Option<&[u8]> = None;
    let mut data_body: Option<&[u8]> = None;
    while chunks.len() >= 8 {
        let id = &chunks[0..4];
        let size = u32::from_le_bytes(chunks[4..8].try_into().unwrap()) as usize;
        let rest = &chunks[8..];
        // a streamed file does not know its length
        let size = if id == b"data" && size == u32::MAX as usize {
            rest.len()
        } else {
            size
        };
        if size > rest.len() {
            return Err("truncated wav chunk payload".to_string());
        }
        let body = &rest[..size];
        match id {
            b"fmt " => fmt_body = Some(body),
            b"data" => data_body = Some(body),
            _ => {}
        }
        let step = size.saturating_add(size & 1);
        chunks = rest.get(step..).unwrap_or_default();
    }
    let fmt = fmt_body.ok_or_else(|| "wav missing fmt chunk".to_string())?;
    let data = data_body.ok_or_else(|| "wav missing data chunk".to_string())?;
    let format = crate::audio::wave_format(fmt)
        .ok_or_else(|| "unsupported wav fmt specification".to_string())?;
    let frame_bytes = format
        .width
        .checked_mul(format.channels)
        .filter(|&v| v > 0)
        .ok_or_else(|| "invalid wav frame byte width".to_string())?;
    let frames = data.len() / frame_bytes;
    if frames > MAX_WEBCODECS_AUDIO_FRAMES {
        return Err(format!("wav frame count {frames} exceeds limit"));
    }
    let mut samples = Vec::with_capacity(frames * format.channels);
    for frame in data.chunks_exact(frame_bytes) {
        for slot in frame.chunks_exact(format.width) {
            samples.push((format.sample)(slot));
        }
    }
    let decoded =
        DecodedAudioData::from_interleaved(0, format.rate, format.channels as u32, samples);
    let duration_us = decoded.duration_us;
    Ok(DemuxedMedia {
        container: ContainerKind::Wav,
        mime_type: "audio/wav".to_string(),
        duration_us,
        video_config: None,
        video_chunks: Vec::new(),
        audio_config: None,
        audio_chunks: Vec::new(),
        pcm_audio: Some(decoded),
    })
}

const MAX_RANGE_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_RANGE_HEADERS_BYTES: usize = 64 * 1024;
const MAX_PROGRESSIVE_BOXES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpByteRange {
    Closed { start: u64, end_inclusive: u64 },
    From { start: u64 },
    Suffix { length: u64 },
}

impl HttpByteRange {
    pub fn closed(start: u64, end_inclusive: u64) -> Result<Self, String> {
        if start > end_inclusive {
            return Err(format!("invalid byte range {start}-{end_inclusive}"));
        }
        Ok(Self::Closed {
            start,
            end_inclusive,
        })
    }

    pub fn to_header_value(self) -> String {
        match self {
            Self::Closed {
                start,
                end_inclusive,
            } => format!("bytes={start}-{end_inclusive}"),
            Self::From { start } => format!("bytes={start}-"),
            Self::Suffix { length } => format!("bytes=-{length}"),
        }
    }

    // resolves an rfc 9110 single byte-range specifier against total_len; returns None for 416
    pub fn parse_request(header: &str, total_len: u64) -> Result<Option<(u64, u64)>, String> {
        let trimmed = header.trim();
        let Some((unit, spec)) = trimmed.split_once('=') else {
            return Err("range header missing '='".to_string());
        };
        if !unit.trim().eq_ignore_ascii_case("bytes") {
            return Err(format!("unsupported range unit '{unit}'"));
        }
        let spec = spec.trim();
        if spec.is_empty() || spec.contains(',') {
            return Err("only single byte-range specifiers are supported".to_string());
        }
        let Some((lo, hi)) = spec.split_once('-') else {
            return Err("range specifier missing '-'".to_string());
        };
        let lo = lo.trim();
        let hi = hi.trim();
        if lo.is_empty() && hi.is_empty() {
            return Err("empty byte range specifier".to_string());
        }
        if total_len == 0 {
            return Ok(None);
        }
        if lo.is_empty() {
            let suffix: u64 = hi
                .parse()
                .map_err(|_| format!("invalid suffix range length '{hi}'"))?;
            if suffix == 0 {
                return Ok(None);
            }
            let start = total_len.saturating_sub(suffix);
            return Ok(Some((start, total_len - 1)));
        }
        let start: u64 = lo
            .parse()
            .map_err(|_| format!("invalid range start '{lo}'"))?;
        if start >= total_len {
            return Ok(None);
        }
        if hi.is_empty() {
            return Ok(Some((start, total_len - 1)));
        }
        let end: u64 = hi
            .parse()
            .map_err(|_| format!("invalid range end '{hi}'"))?;
        if end < start {
            return Err(format!("range end {end} precedes start {start}"));
        }
        Ok(Some((start, end.min(total_len - 1))))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpContentRange {
    Satisfied {
        start: u64,
        end_inclusive: u64,
        total: Option<u64>,
    },
    Unsatisfied {
        total: u64,
    },
}

impl HttpContentRange {
    pub fn parse(header: &str) -> Result<Self, String> {
        let trimmed = header.trim();
        let mut parts = trimmed.split_ascii_whitespace();
        let Some(unit) = parts.next() else {
            return Err("empty Content-Range header".to_string());
        };
        if !unit.eq_ignore_ascii_case("bytes") {
            return Err(format!("unsupported Content-Range unit '{unit}'"));
        }
        let Some(range_resp) = parts.next() else {
            return Err("Content-Range missing range response".to_string());
        };
        if parts.next().is_some() {
            return Err("unexpected trailing tokens in Content-Range".to_string());
        }
        let Some((span, total_str)) = range_resp.split_once('/') else {
            return Err("Content-Range missing '/'".to_string());
        };
        if span == "*" {
            if total_str == "*" {
                return Err("Content-Range 'bytes */*' is invalid".to_string());
            }
            let total: u64 = total_str
                .parse()
                .map_err(|_| format!("invalid Content-Range total '{total_str}'"))?;
            return Ok(Self::Unsatisfied { total });
        }
        let Some((start_str, end_str)) = span.split_once('-') else {
            return Err("Content-Range span missing '-'".to_string());
        };
        let start: u64 = start_str
            .parse()
            .map_err(|_| format!("invalid Content-Range start '{start_str}'"))?;
        let end_inclusive: u64 = end_str
            .parse()
            .map_err(|_| format!("invalid Content-Range end '{end_str}'"))?;
        if start > end_inclusive {
            return Err(format!(
                "Content-Range start {start} exceeds end {end_inclusive}"
            ));
        }
        let total = if total_str == "*" {
            None
        } else {
            let t: u64 = total_str
                .parse()
                .map_err(|_| format!("invalid Content-Range total '{total_str}'"))?;
            if end_inclusive >= t {
                return Err(format!(
                    "Content-Range end {end_inclusive} out of bounds for total {t}"
                ));
            }
            Some(t)
        };
        Ok(Self::Satisfied {
            start,
            end_inclusive,
            total,
        })
    }

    pub fn to_header_value(self) -> String {
        match self {
            Self::Satisfied {
                start,
                end_inclusive,
                total: Some(total),
            } => format!("bytes {start}-{end_inclusive}/{total}"),
            Self::Satisfied {
                start,
                end_inclusive,
                total: None,
            } => format!("bytes {start}-{end_inclusive}/*"),
            Self::Unsatisfied { total } => format!("bytes */{total}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRangeRequest {
    pub range: HttpByteRange,
    pub if_range: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRangeResponse {
    pub status: u16,
    pub content_range: Option<HttpContentRange>,
    pub content_length: Option<u64>,
    pub accept_ranges: bool,
    pub etag: Option<String>,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

pub trait ByteRangeFetcher: Send + Sync {
    fn fetch_range(&self, req: &HttpRangeRequest) -> Result<HttpRangeResponse, String>;
}

pub struct TcpHttpRangeFetcher {
    addr: std::net::SocketAddr,
    host: String,
    path: String,
    timeout: std::time::Duration,
}

impl TcpHttpRangeFetcher {
    pub fn new(
        addr: std::net::SocketAddr,
        host: impl Into<String>,
        path: impl Into<String>,
    ) -> Self {
        Self {
            addr,
            host: host.into(),
            path: path.into(),
            timeout: std::time::Duration::from_secs(5),
        }
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn decode_http_chunked_body(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let Some(rel_end) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Err("truncated chunked transfer size line".to_string());
        };
        let line = std::str::from_utf8(&raw[pos..pos + rel_end])
            .map_err(|_| "non-utf8 chunked size line".to_string())?;
        let hex = line.split(';').next().unwrap_or("").trim();
        let size =
            usize::from_str_radix(hex, 16).map_err(|_| format!("invalid chunked size '{hex}'"))?;
        pos += rel_end + 2;
        if size == 0 {
            return Ok(out);
        }
        let end = pos
            .checked_add(size)
            .filter(|&e| e + 2 <= raw.len())
            .ok_or_else(|| "truncated chunked transfer payload".to_string())?;
        if out.len().saturating_add(size) > MAX_RANGE_BODY_BYTES {
            return Err("chunked range response exceeded size cap".to_string());
        }
        out.extend_from_slice(&raw[pos..end]);
        if &raw[end..end + 2] != b"\r\n" {
            return Err("missing crlf after chunked transfer payload".to_string());
        }
        pos = end + 2;
    }
    Err("unterminated chunked transfer body".to_string())
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_http_range_wire_response(wire: &[u8]) -> Result<HttpRangeResponse, String> {
    let Some(hdr_end) = wire.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err("http range response missing header terminator".to_string());
    };
    let head = std::str::from_utf8(&wire[..hdr_end])
        .map_err(|_| "http range response headers are not utf-8".to_string())?;
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "http range response missing status line".to_string())?;
    let status: u16 = status_line
        .split_ascii_whitespace()
        .nth(1)
        .ok_or_else(|| format!("malformed http status line '{status_line}'"))?
        .parse()
        .map_err(|_| format!("invalid http status code in '{status_line}'"))?;

    let mut content_range = None;
    let mut content_length = None;
    let mut accept_ranges = false;
    let mut etag = None;
    let mut content_type = None;
    let mut chunked = false;

    for line in lines {
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let val = val.trim();
        if name.eq_ignore_ascii_case("content-range") {
            content_range = Some(HttpContentRange::parse(val)?);
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = Some(
                val.parse::<u64>()
                    .map_err(|_| format!("invalid Content-Length '{val}'"))?,
            );
        } else if name.eq_ignore_ascii_case("accept-ranges") {
            accept_ranges = val
                .split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("bytes"));
        } else if name.eq_ignore_ascii_case("etag") {
            etag = Some(val.to_string());
        } else if name.eq_ignore_ascii_case("content-type") {
            content_type = Some(val.to_string());
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && val.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }

    let raw_body = &wire[hdr_end + 4..];
    let body = if chunked {
        decode_http_chunked_body(raw_body)?
    } else if let Some(cl) = content_length {
        let want = usize::try_from(cl)
            .ok()
            .filter(|&n| n <= MAX_RANGE_BODY_BYTES)
            .ok_or_else(|| format!("http range response Content-Length {cl} exceeds limit"))?;
        if raw_body.len() < want {
            return Err(format!(
                "truncated http range body: got {} bytes, expected {want}",
                raw_body.len()
            ));
        }
        raw_body[..want].to_vec()
    } else {
        raw_body.to_vec()
    };

    Ok(HttpRangeResponse {
        status,
        content_range,
        content_length,
        accept_ranges: accept_ranges || status == 206,
        etag,
        content_type,
        body,
    })
}

impl ByteRangeFetcher for TcpHttpRangeFetcher {
    #[cfg_attr(debug_assertions, inline(never))]
    fn fetch_range(&self, req: &HttpRangeRequest) -> Result<HttpRangeResponse, String> {
        use std::io::{Read, Write};

        let mut stream = std::net::TcpStream::connect_timeout(&self.addr, self.timeout)
            .map_err(|e| format!("http range connect failed: {e}"))?;
        let _ = stream.set_read_timeout(Some(self.timeout));
        let _ = stream.set_write_timeout(Some(self.timeout));

        let mut raw_req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nRange: {}\r\n",
            self.path,
            self.host,
            req.range.to_header_value()
        );
        if let Some(if_range) = &req.if_range {
            raw_req.push_str(&format!("If-Range: {if_range}\r\n"));
        }
        raw_req.push_str("Connection: close\r\n\r\n");
        stream
            .write_all(raw_req.as_bytes())
            .map_err(|e| format!("http range write failed: {e}"))?;

        let mut wire = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if wire.len().saturating_add(n) > MAX_RANGE_BODY_BYTES + MAX_RANGE_HEADERS_BYTES
                    {
                        return Err("http range response exceeded maximum size".to_string());
                    }
                    wire.extend_from_slice(&buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("http range read failed: {e}")),
            }
        }
        parse_http_range_wire_response(&wire)
    }
}

#[derive(Clone, Debug)]
struct CachedByteSpan {
    start: u64,
    data: Vec<u8>,
    pinned: bool,
    last_touch: u64,
}

impl CachedByteSpan {
    fn end(&self) -> u64 {
        self.start.saturating_add(self.data.len() as u64)
    }
}

#[derive(Clone, Debug)]
pub struct ByteRangeBuffer {
    spans: Vec<CachedByteSpan>,
    chunk_size: usize,
    max_cached_bytes: usize,
    total_length: Option<u64>,
    touch_seq: u64,
}

impl ByteRangeBuffer {
    pub fn new(chunk_size: usize, max_cached_bytes: usize) -> Self {
        let chunk_size = chunk_size.max(64);
        Self {
            spans: Vec::new(),
            chunk_size,
            max_cached_bytes: max_cached_bytes.max(chunk_size),
            total_length: None,
            touch_seq: 0,
        }
    }

    pub fn set_total_length(&mut self, total: u64) {
        self.total_length = Some(total);
    }

    pub fn total_length(&self) -> Option<u64> {
        self.total_length
    }

    pub fn total_cached_bytes(&self) -> usize {
        self.spans.iter().map(|s| s.data.len()).sum()
    }

    pub fn clear(&mut self) {
        self.spans.clear();
        self.total_length = None;
    }

    pub fn buffered_ranges(&self) -> Vec<(u64, u64)> {
        self.spans.iter().map(|s| (s.start, s.end())).collect()
    }

    pub fn is_cached(&self, start: u64, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        let Some(end) = start.checked_add(len as u64) else {
            return false;
        };
        let mut cursor = start;
        for span in &self.spans {
            if span.end() <= cursor {
                continue;
            }
            if span.start > cursor {
                return false;
            }
            cursor = span.end().min(end);
            if cursor >= end {
                return true;
            }
        }
        false
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn insert_range(&mut self, start: u64, data: &[u8], pinned: bool) -> Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        let end = start
            .checked_add(data.len() as u64)
            .ok_or_else(|| "byte range overflow".to_string())?;
        if let Some(total) = self.total_length
            && end > total
        {
            return Err(format!(
                "inserted range {start}..{end} exceeds total length {total}"
            ));
        }
        self.touch_seq = self.touch_seq.saturating_add(1);
        let touch = self.touch_seq;

        let mut merged_start = start;
        let mut merged_end = end;
        let mut merged_pinned = pinned;
        let mut first_overlap = None;
        let mut last_overlap = 0usize;

        for (i, span) in self.spans.iter().enumerate() {
            if span.end() < start {
                continue;
            }
            if span.start > end {
                break;
            }
            if first_overlap.is_none() {
                first_overlap = Some(i);
            }
            last_overlap = i;
            merged_start = merged_start.min(span.start);
            merged_end = merged_end.max(span.end());
            merged_pinned |= span.pinned;
        }

        let Some(first) = first_overlap else {
            let pos = self.spans.partition_point(|s| s.start < start);
            self.spans.insert(
                pos,
                CachedByteSpan {
                    start,
                    data: data.to_vec(),
                    pinned,
                    last_touch: touch,
                },
            );
            return Ok(());
        };

        let merged_len = usize::try_from(merged_end - merged_start)
            .map_err(|_| "merged byte range exceeds address space".to_string())?;
        let mut merged_data = vec![0u8; merged_len];
        for span in &self.spans[first..=last_overlap] {
            let off = (span.start - merged_start) as usize;
            merged_data[off..off + span.data.len()].copy_from_slice(&span.data);
        }
        let new_off = (start - merged_start) as usize;
        merged_data[new_off..new_off + data.len()].copy_from_slice(data);

        self.spans.splice(
            first..=last_overlap,
            std::iter::once(CachedByteSpan {
                start: merged_start,
                data: merged_data,
                pinned: merged_pinned,
                last_touch: touch,
            }),
        );
        Ok(())
    }

    pub fn read_cached(&mut self, start: u64, len: usize) -> Option<Vec<u8>> {
        if !self.is_cached(start, len) {
            return None;
        }
        if len == 0 {
            return Some(Vec::new());
        }
        self.touch_seq = self.touch_seq.saturating_add(1);
        let touch = self.touch_seq;
        let end = start + len as u64;
        let mut out = Vec::with_capacity(len);
        let mut cursor = start;
        for span in &mut self.spans {
            if span.end() <= cursor {
                continue;
            }
            if span.start > cursor {
                return None;
            }
            span.last_touch = touch;
            let take_end = span.end().min(end);
            let s_off = (cursor - span.start) as usize;
            let e_off = (take_end - span.start) as usize;
            out.extend_from_slice(&span.data[s_off..e_off]);
            cursor = take_end;
            if cursor >= end {
                break;
            }
        }
        (out.len() == len).then_some(out)
    }

    pub fn next_missing_range(&self, start: u64, len: usize) -> Option<(u64, u64)> {
        if len == 0 {
            return None;
        }
        let req_end = start.saturating_add(len as u64);
        let mut missing_start = start;
        let mut next_cached_start: Option<u64> = None;

        for span in &self.spans {
            if span.end() <= missing_start {
                continue;
            }
            if span.start <= missing_start {
                missing_start = span.end();
                if missing_start >= req_end {
                    return None;
                }
            } else {
                next_cached_start = Some(span.start);
                break;
            }
        }

        let desired_end_excl = req_end.max(missing_start.saturating_add(self.chunk_size as u64));
        let capped_end_excl = match (next_cached_start, self.total_length) {
            (Some(nc), Some(tot)) => desired_end_excl.min(nc).min(tot),
            (Some(nc), None) => desired_end_excl.min(nc),
            (None, Some(tot)) => desired_end_excl.min(tot),
            (None, None) => desired_end_excl,
        };
        if capped_end_excl <= missing_start {
            return None;
        }
        Some((missing_start, capped_end_excl - 1))
    }

    // evicts non-pinned spans farthest from keep_near to stay within memory budget
    pub fn evict_to_budget(&mut self, keep_near: u64) {
        while self.total_cached_bytes() > self.max_cached_bytes {
            let victim = self
                .spans
                .iter()
                .enumerate()
                .filter(|(_, s)| !s.pinned)
                .max_by_key(|(_, s)| {
                    let dist = if keep_near < s.start {
                        s.start - keep_near
                    } else if keep_near > s.end() {
                        keep_near - s.end()
                    } else {
                        0
                    };
                    (dist, std::cmp::Reverse(s.last_touch))
                })
                .map(|(i, _)| i);
            match victim {
                Some(idx) => {
                    self.spans.remove(idx);
                }
                None => break,
            }
        }
    }
}

pub struct SeekableRangeStream {
    fetcher: Arc<dyn ByteRangeFetcher>,
    buffer: ByteRangeBuffer,
    etag: Option<String>,
    content_type: Option<String>,
    accept_ranges: bool,
    fetch_count: usize,
    bytes_fetched: u64,
    revalidations: usize,
}

impl SeekableRangeStream {
    pub fn new(
        fetcher: Arc<dyn ByteRangeFetcher>,
        chunk_size: usize,
        max_cached_bytes: usize,
    ) -> Self {
        Self {
            fetcher,
            buffer: ByteRangeBuffer::new(chunk_size, max_cached_bytes),
            etag: None,
            content_type: None,
            accept_ranges: true,
            fetch_count: 0,
            bytes_fetched: 0,
            revalidations: 0,
        }
    }

    pub fn total_length(&self) -> Option<u64> {
        self.buffer.total_length()
    }

    pub fn accept_ranges(&self) -> bool {
        self.accept_ranges
    }

    pub fn etag(&self) -> Option<&str> {
        self.etag.as_deref()
    }

    pub fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    pub fn fetch_count(&self) -> usize {
        self.fetch_count
    }

    pub fn bytes_fetched(&self) -> u64 {
        self.bytes_fetched
    }

    pub fn revalidations(&self) -> usize {
        self.revalidations
    }

    pub fn buffered_ranges(&self) -> Vec<(u64, u64)> {
        self.buffer.buffered_ranges()
    }

    pub fn total_cached_bytes(&self) -> usize {
        self.buffer.total_cached_bytes()
    }

    pub fn is_cached(&self, offset: u64, len: usize) -> bool {
        self.buffer.is_cached(offset, len)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn read_exact_at(&mut self, offset: u64, len: usize, pin: bool) -> Result<Vec<u8>, String> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let Some(end_excl) = offset.checked_add(len as u64) else {
            return Err("byte range read offset overflow".to_string());
        };
        for _ in 0..64 {
            if let Some(total) = self.buffer.total_length()
                && end_excl > total
            {
                return Err(format!(
                    "range read {offset}..{end_excl} exceeds media length {total}"
                ));
            }
            if let Some(bytes) = self.buffer.read_cached(offset, len) {
                return Ok(bytes);
            }
            let Some((req_start, req_end)) = self.buffer.next_missing_range(offset, len) else {
                return Err(format!(
                    "unable to satisfy range read {offset}..{end_excl} from stream"
                ));
            };
            let req = HttpRangeRequest {
                range: HttpByteRange::closed(req_start, req_end)?,
                if_range: self.etag.clone(),
            };
            let resp = self.fetcher.fetch_range(&req)?;
            self.fetch_count = self.fetch_count.saturating_add(1);
            self.bytes_fetched = self.bytes_fetched.saturating_add(resp.body.len() as u64);
            if self.content_type.is_none() {
                self.content_type = resp.content_type.clone();
            }

            match resp.status {
                206 => {
                    let Some(HttpContentRange::Satisfied {
                        start,
                        end_inclusive,
                        total,
                    }) = resp.content_range
                    else {
                        return Err(
                            "http 206 response missing satisfied Content-Range header".to_string()
                        );
                    };
                    let expected_len = end_inclusive
                        .checked_sub(start)
                        .and_then(|d| d.checked_add(1))
                        .ok_or_else(|| "http 206 Content-Range span overflow".to_string())?;
                    if expected_len != resp.body.len() as u64 {
                        return Err(format!(
                            "http 206 body length {} does not match Content-Range span {expected_len}",
                            resp.body.len()
                        ));
                    }
                    if start > req_start || end_inclusive < req_start {
                        return Err(format!(
                            "http 206 Content-Range {start}-{end_inclusive} does not cover requested start {req_start}"
                        ));
                    }
                    let etag_changed = match (&self.etag, &resp.etag) {
                        (Some(prev), Some(next)) => prev != next,
                        _ => false,
                    };
                    let total_changed = match (self.buffer.total_length(), total) {
                        (Some(prev), Some(next)) => prev != next,
                        _ => false,
                    };
                    if etag_changed || total_changed {
                        self.buffer.clear();
                        self.revalidations = self.revalidations.saturating_add(1);
                    }
                    if let Some(et) = resp.etag {
                        self.etag = Some(et);
                    }
                    if let Some(tot) = total {
                        self.buffer.set_total_length(tot);
                    }
                    self.accept_ranges = true;
                    self.buffer.insert_range(start, &resp.body, pin)?;
                    self.buffer.evict_to_budget(offset);
                }
                200 => {
                    let had_cached = self.buffer.total_cached_bytes() > 0;
                    let etag_changed = match (&self.etag, &resp.etag) {
                        (Some(prev), Some(next)) => prev != next,
                        _ => false,
                    };
                    if had_cached || etag_changed {
                        self.buffer.clear();
                        if had_cached {
                            self.revalidations = self.revalidations.saturating_add(1);
                        }
                    }
                    if let Some(et) = resp.etag {
                        self.etag = Some(et);
                    }
                    self.accept_ranges = resp.accept_ranges;
                    let total = resp.body.len() as u64;
                    self.buffer.set_total_length(total);
                    self.buffer.insert_range(0, &resp.body, false)?;
                }
                416 => {
                    if let Some(HttpContentRange::Unsatisfied { total }) = resp.content_range {
                        self.buffer.set_total_length(total);
                        if end_excl > total {
                            return Err(format!(
                                "http 416 range {offset}..{end_excl} exceeds media length {total}"
                            ));
                        }
                        continue;
                    }
                    return Err("http 416 range not satisfiable".to_string());
                }
                other => {
                    return Err(format!("unexpected http range status {other}"));
                }
            }
        }
        Err("exceeded maximum range fetches for single read".to_string())
    }

    pub fn read_up_to(
        &mut self,
        offset: u64,
        max_len: usize,
        pin: bool,
    ) -> Result<Vec<u8>, String> {
        let len = match self.buffer.total_length() {
            Some(total) if offset >= total => return Ok(Vec::new()),
            Some(total) => (total - offset).min(max_len as u64) as usize,
            None => max_len,
        };
        if len == 0 {
            return Ok(Vec::new());
        }
        match self.read_exact_at(offset, len, pin) {
            Ok(bytes) => Ok(bytes),
            Err(_) if self.buffer.total_length().is_some() => {
                let total = self.buffer.total_length().unwrap();
                if offset >= total {
                    return Ok(Vec::new());
                }
                let avail = (total - offset).min(max_len as u64) as usize;
                self.read_exact_at(offset, avail, pin)
            }
            Err(err) => Err(err),
        }
    }
}

struct WebmClusterIndexEntry {
    body_offset: u64,
    body_len: usize,
    timecode_us: i64,
}

enum ProgressiveIndex {
    Mp4 {
        video_samples: Vec<IndexedMp4Sample>,
        audio_samples: Vec<IndexedMp4Sample>,
        video_cursor: usize,
        audio_cursor: usize,
    },
    Webm {
        ts_scale_ns: u64,
        video_track_num: Option<u64>,
        audio_track_num: Option<u64>,
        clusters: Vec<WebmClusterIndexEntry>,
        cluster_cursor: usize,
        buffered_video: VecDeque<EncodedVideoChunk>,
        buffered_audio: VecDeque<EncodedAudioChunk>,
    },
    Wav {
        format: crate::audio::WaveFormat,
        frame_bytes: usize,
        data_offset: u64,
        total_frames: usize,
        frame_cursor: usize,
    },
}

pub struct ProgressiveMediaDemuxer {
    stream: SeekableRangeStream,
    container: ContainerKind,
    mime_type: String,
    duration_us: u64,
    video_config: Option<VideoDecoderConfig>,
    audio_config: Option<AudioDecoderConfig>,
    index: ProgressiveIndex,
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_progressive_mp4(
    stream: &mut SeekableRangeStream,
) -> Result<
    (
        u64,
        Option<VideoDecoderConfig>,
        Option<AudioDecoderConfig>,
        ProgressiveIndex,
    ),
    String,
> {
    let mut pos = 0u64;
    let mut moov_range: Option<(u64, usize)> = None;
    for _ in 0..MAX_PROGRESSIVE_BOXES {
        if let Some(total) = stream.total_length()
            && pos >= total
        {
            break;
        }
        let hdr = stream.read_up_to(pos, 16, true)?;
        if hdr.len() < 8 {
            break;
        }
        let size32 = read_be_u32(&hdr, 0)?;
        let tag: [u8; 4] = hdr[4..8].try_into().unwrap();
        let (hdr_len, total_len) = match size32 {
            0 => {
                let total = stream.total_length().ok_or_else(|| {
                    "mp4 unbounded box requires known Content-Range total".to_string()
                })?;
                (8u64, total.saturating_sub(pos))
            }
            1 => {
                if hdr.len() < 16 {
                    return Err("truncated mp4 largesize box header".to_string());
                }
                let large = read_be_u64(&hdr, 8)?;
                if large < 16 {
                    return Err("invalid mp4 largesize box header".to_string());
                }
                (16u64, large)
            }
            n if n < 8 => return Err(format!("invalid mp4 box size {n}")),
            n => (8u64, u64::from(n)),
        };
        let next = pos
            .checked_add(total_len)
            .ok_or_else(|| "mp4 box offset overflow".to_string())?;
        if &tag == b"moov" {
            let body_len = usize::try_from(total_len - hdr_len)
                .ok()
                .filter(|&n| n <= MAX_RANGE_BODY_BYTES)
                .ok_or_else(|| "mp4 moov box exceeds maximum size".to_string())?;
            moov_range = Some((pos + hdr_len, body_len));
            break;
        }
        // skip mdat/free/ftyp bodies without fetching them over http 206
        pos = next;
    }

    let (moov_off, moov_len) =
        moov_range.ok_or_else(|| "progressive mp4 stream missing moov box".to_string())?;
    let moov_body = stream.read_exact_at(moov_off, moov_len, true)?;
    let total_file_len = stream
        .total_length()
        .unwrap_or_else(|| moov_off.saturating_add(moov_len as u64));

    let moov_boxes = iter_mp4_boxes(&moov_body)?;
    let (movie_timescale, mut duration_us) = parse_mvhd_timescale_and_duration(&moov_boxes)?;

    let mut video_config = None;
    let mut audio_config = None;
    let mut video_samples = Vec::new();
    let mut audio_samples = Vec::new();
    for trak in moov_boxes.iter().filter(|b| &b.tag == b"trak") {
        let Some(parsed) = parse_mp4_trak_index(trak.body, total_file_len, movie_timescale, 1)?
        else {
            continue;
        };
        let track_dur_us = ticks_to_us(
            parsed.duration.min(i64::MAX as u64) as i64,
            parsed.timescale,
        )
        .saturating_add(parsed.edit_offset_us)
        .max(0) as u64;
        duration_us = duration_us.max(track_dur_us);
        for s in &parsed.samples {
            let end = (s.pts_us.max(0) as u64).saturating_add(s.duration_us);
            duration_us = duration_us.max(end);
        }
        if parsed.is_video && video_config.is_none() {
            video_config = parsed.video_config;
            video_samples = parsed.samples;
        } else if !parsed.is_video && audio_config.is_none() {
            audio_config = parsed.audio_config;
            audio_samples = parsed.samples;
        }
    }
    Ok((
        duration_us,
        video_config,
        audio_config,
        ProgressiveIndex::Mp4 {
            video_samples,
            audio_samples,
            video_cursor: 0,
            audio_cursor: 0,
        },
    ))
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_progressive_wav(
    stream: &mut SeekableRangeStream,
) -> Result<(u64, ProgressiveIndex), String> {
    let riff = stream.read_exact_at(0, 12, true)?;
    if &riff[0..4] != b"RIFF" || &riff[8..12] != b"WAVE" {
        return Err("invalid wav header".to_string());
    }
    let mut pos = 12u64;
    let mut format = None;
    let mut data_span: Option<(u64, u64)> = None;
    for _ in 0..MAX_PROGRESSIVE_BOXES {
        if let Some(total) = stream.total_length()
            && pos + 8 > total
        {
            break;
        }
        let hdr = stream.read_up_to(pos, 8, true)?;
        if hdr.len() < 8 {
            break;
        }
        let id = &hdr[0..4];
        let size = u64::from(u32::from_le_bytes(hdr[4..8].try_into().unwrap()));
        let body_start = pos + 8;
        if id == b"fmt " {
            let fmt_len = usize::try_from(size)
                .ok()
                .filter(|&n| n <= 65_536)
                .ok_or_else(|| "wav fmt chunk size invalid".to_string())?;
            let fmt_body = stream.read_exact_at(body_start, fmt_len, true)?;
            format = crate::audio::wave_format(&fmt_body);
        } else if id == b"data" {
            let clamped = match stream.total_length() {
                Some(total) => size.min(total.saturating_sub(body_start)),
                None => size,
            };
            data_span = Some((body_start, clamped));
            if format.is_some() {
                break;
            }
        }
        let padded = size.saturating_add(size & 1);
        pos = body_start.saturating_add(padded);
    }
    let format = format.ok_or_else(|| "wav stream missing valid fmt chunk".to_string())?;
    let (data_offset, data_size) =
        data_span.ok_or_else(|| "wav stream missing data chunk".to_string())?;
    let frame_bytes = format
        .width
        .checked_mul(format.channels)
        .filter(|&n| n > 0)
        .ok_or_else(|| "invalid wav frame size".to_string())?;
    let total_frames = (data_size as usize) / frame_bytes;
    let duration_us =
        ((u128::from(total_frames as u64) * 1_000_000) / u128::from(format.rate.max(1))) as u64;
    Ok((
        duration_us,
        ProgressiveIndex::Wav {
            format,
            frame_bytes,
            data_offset,
            total_frames,
            frame_cursor: 0,
        },
    ))
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_progressive_webm(
    stream: &mut SeekableRangeStream,
) -> Result<
    (
        u64,
        Option<VideoDecoderConfig>,
        Option<AudioDecoderConfig>,
        ProgressiveIndex,
    ),
    String,
> {
    let read_header_at = |stream: &mut SeekableRangeStream,
                          off: u64,
                          pin: bool|
     -> Result<Option<(u32, u64, bool, u64)>, String> {
        let probe = stream.read_up_to(off, 16, pin)?;
        if probe.is_empty() {
            return Ok(None);
        }
        let mut p = 0usize;
        let id = read_ebml_id(&probe, &mut p)?;
        let (size, unknown) = read_ebml_vint(&probe, &mut p)?;
        Ok(Some((id, size, unknown, p as u64)))
    };

    // walk top-level EBML + Segment header without loading cluster payloads
    let Some((ebml_id, ebml_size, ebml_unk, ebml_hdr_len)) = read_header_at(stream, 0, true)?
    else {
        return Err("empty webm stream".to_string());
    };
    if ebml_id != 0x1A45DFA3 || ebml_unk {
        return Err("webm stream missing valid ebml header".to_string());
    }
    let seg_off = ebml_hdr_len.saturating_add(ebml_size);
    let Some((seg_id, seg_size, seg_unk, seg_hdr_len)) = read_header_at(stream, seg_off, true)?
    else {
        return Err("webm stream missing segment element".to_string());
    };
    if seg_id != 0x18538067 {
        return Err("webm stream expected segment element".to_string());
    }
    let seg_body_start = seg_off + seg_hdr_len;
    let seg_end = if seg_unk {
        stream.total_length().unwrap_or(u64::MAX)
    } else {
        seg_body_start.saturating_add(seg_size)
    };

    let mut header = WebmHeader::default();
    let mut clusters = Vec::new();

    let mut pos = seg_body_start;
    for _ in 0..MAX_PROGRESSIVE_BOXES {
        if pos >= seg_end {
            break;
        }
        if let Some(total) = stream.total_length()
            && pos >= total
        {
            break;
        }
        let Some((id, size, unknown, hdr_len)) = read_header_at(stream, pos, true)? else {
            break;
        };
        let body_off = pos + hdr_len;
        let body_len = if unknown {
            let end = stream.total_length().unwrap_or(seg_end).min(seg_end);
            end.saturating_sub(body_off)
        } else {
            size
        };
        match id {
            0x1549A966 => {
                let len = usize::try_from(body_len)
                    .ok()
                    .filter(|&n| n <= 1024 * 1024)
                    .ok_or_else(|| "webm info element too large".to_string())?;
                let body = stream.read_exact_at(body_off, len, true)?;
                header.info(&body)?;
            }
            0x1654AE6B => {
                let len = usize::try_from(body_len)
                    .ok()
                    .filter(|&n| n <= 4 * 1024 * 1024)
                    .ok_or_else(|| "webm tracks element too large".to_string())?;
                let body = stream.read_exact_at(body_off, len, true)?;
                header.tracks(&body)?;
            }
            0x1F43B675 => {
                // probe only the leading 20 bytes of each cluster to read its Timecode (0xE7)
                let probe_len = body_len.min(20) as usize;
                let probe = stream.read_exact_at(body_off, probe_len, false)?;
                let mut cluster_ts = 0i64;
                let mut cp = 0usize;
                if cp < probe.len()
                    && let Ok(sub_id) = read_ebml_id(&probe, &mut cp)
                    && sub_id == 0xE7
                    && let Ok((ts_len, false)) = read_ebml_vint(&probe, &mut cp)
                {
                    let end = cp.saturating_add(ts_len as usize);
                    if end <= probe.len()
                        && let Ok(raw_ts) = read_ebml_uint_val(&probe[cp..end])
                    {
                        cluster_ts = raw_ts as i64;
                    }
                }
                let timecode_us = ((i128::from(cluster_ts) * i128::from(header.scale_ns)) / 1_000)
                    .clamp(i128::from(i64::MIN), i128::from(i64::MAX))
                    as i64;
                let clen = usize::try_from(body_len)
                    .ok()
                    .filter(|&n| n <= MAX_RANGE_BODY_BYTES)
                    .ok_or_else(|| "webm cluster exceeds maximum size".to_string())?;
                clusters.push(WebmClusterIndexEntry {
                    body_offset: body_off,
                    body_len: clen,
                    timecode_us,
                });
            }
            _ => {}
        }
        if unknown {
            break;
        }
        pos = body_off.saturating_add(body_len);
    }

    let duration_us = match header.duration_us() {
        0 => clusters
            .last()
            .map(|c| c.timecode_us.max(0) as u64)
            .unwrap_or(0),
        duration => duration,
    };
    Ok((
        duration_us,
        header.video_config,
        header.audio_config,
        ProgressiveIndex::Webm {
            ts_scale_ns: header.scale_ns,
            video_track_num: header.video_track_num,
            audio_track_num: header.audio_track_num,
            clusters,
            cluster_cursor: 0,
            buffered_video: VecDeque::new(),
            buffered_audio: VecDeque::new(),
        },
    ))
}

#[cfg_attr(debug_assertions, inline(never))]
fn decode_webm_cluster_into(
    body: &[u8],
    ts_scale_ns: u64,
    video_track_num: Option<u64>,
    audio_track_num: Option<u64>,
    video_out: &mut VecDeque<EncodedVideoChunk>,
    audio_out: &mut VecDeque<EncodedAudioChunk>,
) -> Result<(), String> {
    let mut cluster_ts = 0i64;
    for sub in iter_ebml_elements(body)? {
        match sub.id {
            0xE7 => cluster_ts = read_ebml_uint_val(sub.body)? as i64,
            0xA3 | 0xA0 => {
                let b = webm_block(&sub, cluster_ts, ts_scale_ns)?;
                if video_out.len() + audio_out.len() >= MAX_DEMUX_SAMPLES {
                    return Err("webm sample count exceeds demux limit".into());
                }
                if Some(b.track) == video_track_num {
                    video_out.push_back(EncodedVideoChunk {
                        kind: b.kind,
                        timestamp_us: b.timestamp_us,
                        duration_us: b.duration_us,
                        data: MediaBytes::from(b.payload.to_vec()),
                    });
                } else if Some(b.track) == audio_track_num {
                    let duration_us = match u64::try_from(b.padding_us) {
                        Ok(padding) if padding > 0 => opus_duration_us(b.payload)
                            .ok()
                            .and_then(|duration| duration.checked_sub(padding))
                            .or(b.duration_us),
                        _ => b.duration_us,
                    };
                    audio_out.push_back(EncodedAudioChunk {
                        kind: EncodedChunkKind::Key,
                        timestamp_us: b.timestamp_us,
                        duration_us,
                        data: MediaBytes::from(b.payload.to_vec()),
                    });
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4AvSyncReport {
    pub video_edit_offset_us: i64,
    pub audio_edit_offset_us: i64,
    pub video_first_pts_us: Option<i64>,
    pub audio_first_pts_us: Option<i64>,
    pub video_sample_count: usize,
    pub audio_sample_count: usize,
    pub video_dts_monotonic: bool,
    pub audio_dts_monotonic: bool,
    pub max_interleave_dts_inversion_us: i64,
    pub max_adjacent_av_dts_gap_us: i64,
}

#[cfg_attr(not(test), allow(dead_code))]
#[cfg_attr(debug_assertions, inline(never))]
pub fn verify_mp4_av_sync(bytes: &[u8], max_skew_us: i64) -> Result<Mp4AvSyncReport, String> {
    let top = iter_mp4_boxes(bytes)?;
    let moov = top
        .iter()
        .find(|b| &b.tag == b"moov")
        .ok_or_else(|| "mp4 container missing moov box".to_string())?;
    let moov_boxes = iter_mp4_boxes(moov.body)?;
    let (movie_timescale, _) = parse_mvhd_timescale_and_duration(&moov_boxes)?;

    let mut video_track: Option<IndexedMp4Track> = None;
    let mut audio_track: Option<IndexedMp4Track> = None;
    for b in &moov_boxes {
        if &b.tag != b"trak" {
            continue;
        }
        if let Some(track) = parse_mp4_trak_index(b.body, bytes.len() as u64, movie_timescale, 1)? {
            if track.is_video && video_track.is_none() {
                video_track = Some(track);
            } else if !track.is_video && audio_track.is_none() {
                audio_track = Some(track);
            }
        }
    }
    if video_track.is_none() && audio_track.is_none() {
        return Err("mp4 container has no audio or video tracks".to_string());
    }

    let check_track_dts = |track: Option<&IndexedMp4Track>| -> (bool, i64, Option<i64>, usize) {
        let Some(t) = track else {
            return (true, 0, None, 0);
        };
        let monotonic = t.samples.windows(2).all(|w| w[1].dts_us >= w[0].dts_us);
        let first_pts = t.samples.iter().map(|s| s.pts_us).min();
        (monotonic, t.edit_offset_us, first_pts, t.samples.len())
    };
    let (video_dts_monotonic, video_edit_offset_us, video_first_pts_us, video_sample_count) =
        check_track_dts(video_track.as_ref());
    let (audio_dts_monotonic, audio_edit_offset_us, audio_first_pts_us, audio_sample_count) =
        check_track_dts(audio_track.as_ref());

    let mut placed: Vec<(u64, i64, bool)> = Vec::new();
    if let Some(v) = &video_track {
        for s in &v.samples {
            placed.push((s.offset, s.dts_us.saturating_add(v.edit_offset_us), true));
        }
    }
    if let Some(a) = &audio_track {
        for s in &a.samples {
            placed.push((s.offset, a.edit_offset_us.saturating_add(s.dts_us), false));
        }
    }
    placed.sort_by_key(|&(offset, _, _)| offset);

    let mut max_inversion = 0i64;
    let mut max_dts_seen = i64::MIN;
    let mut max_adjacent_gap = 0i64;
    let mut prev: Option<(i64, bool)> = None;
    for &(_, timeline_dts_us, is_video) in &placed {
        if max_dts_seen != i64::MIN && timeline_dts_us < max_dts_seen {
            max_inversion = max_inversion.max(max_dts_seen.saturating_sub(timeline_dts_us));
        }
        max_dts_seen = max_dts_seen.max(timeline_dts_us);
        if let Some((prev_dts, prev_is_video)) = prev
            && prev_is_video != is_video
        {
            max_adjacent_gap = max_adjacent_gap.max(timeline_dts_us.saturating_sub(prev_dts).abs());
        }
        prev = Some((timeline_dts_us, is_video));
    }

    let report = Mp4AvSyncReport {
        video_edit_offset_us,
        audio_edit_offset_us,
        video_first_pts_us,
        audio_first_pts_us,
        video_sample_count,
        audio_sample_count,
        video_dts_monotonic,
        audio_dts_monotonic,
        max_interleave_dts_inversion_us: max_inversion,
        max_adjacent_av_dts_gap_us: max_adjacent_gap,
    };
    if !video_dts_monotonic || !audio_dts_monotonic {
        return Err("mp4 track dts sequence is non-monotonic".to_string());
    }
    if max_inversion > max_skew_us {
        return Err(format!(
            "mp4 a/v mdat interleave dts inversion {max_inversion}us exceeds {max_skew_us}us"
        ));
    }
    Ok(report)
}

impl ProgressiveMediaDemuxer {
    #[cfg_attr(debug_assertions, inline(never))]
    pub fn open(
        fetcher: Arc<dyn ByteRangeFetcher>,
        chunk_size: usize,
        max_cached_bytes: usize,
    ) -> Result<Self, String> {
        let mut stream = SeekableRangeStream::new(fetcher, chunk_size, max_cached_bytes);
        let probe = stream.read_up_to(0, 16, true)?;
        let container = ContainerDemuxer::detect(&probe)
            .ok_or_else(|| "unrecognized progressive media container header".to_string())?;
        let (mime_type, duration_us, video_config, audio_config, index) = match container {
            ContainerKind::Mp4 => {
                let (dur, vc, ac, idx) = parse_progressive_mp4(&mut stream)?;
                let mime = if vc.is_some() {
                    "video/mp4"
                } else {
                    "audio/mp4"
                };
                (mime.to_string(), dur, vc, ac, idx)
            }
            ContainerKind::Webm => {
                let (dur, vc, ac, idx) = parse_progressive_webm(&mut stream)?;
                let mime = if vc.is_some() {
                    "video/webm"
                } else {
                    "audio/webm"
                };
                (mime.to_string(), dur, vc, ac, idx)
            }
            ContainerKind::Wav => {
                let (dur, idx) = parse_progressive_wav(&mut stream)?;
                ("audio/wav".to_string(), dur, None, None, idx)
            }
        };
        Ok(Self {
            stream,
            container,
            mime_type,
            duration_us,
            video_config,
            audio_config,
            index,
        })
    }

    pub fn container(&self) -> ContainerKind {
        self.container
    }

    pub fn mime_type(&self) -> &str {
        &self.mime_type
    }

    pub fn duration_us(&self) -> u64 {
        self.duration_us
    }

    pub fn video_config(&self) -> Option<&VideoDecoderConfig> {
        self.video_config.as_ref()
    }

    pub fn audio_config(&self) -> Option<&AudioDecoderConfig> {
        self.audio_config.as_ref()
    }

    pub fn stream(&self) -> &SeekableRangeStream {
        &self.stream
    }

    pub fn seek_video(&mut self, target_pts_us: i64) -> Option<usize> {
        match &mut self.index {
            ProgressiveIndex::Mp4 {
                video_samples,
                video_cursor,
                ..
            } => {
                if video_samples.is_empty() {
                    return None;
                }
                let mut best: Option<(i64, usize)> = None;
                let mut first_key: Option<usize> = None;
                for (i, s) in video_samples.iter().enumerate() {
                    if s.kind != EncodedChunkKind::Key {
                        continue;
                    }
                    if first_key.is_none() {
                        first_key = Some(i);
                    }
                    if s.pts_us <= target_pts_us && best.is_none_or(|(bp, _)| s.pts_us >= bp) {
                        best = Some((s.pts_us, i));
                    }
                }
                let idx = best.map(|(_, i)| i).or(first_key).unwrap_or(0);
                *video_cursor = idx;
                Some(idx)
            }
            ProgressiveIndex::Webm {
                clusters,
                cluster_cursor,
                buffered_video,
                buffered_audio,
                ..
            } => {
                if clusters.is_empty() {
                    return None;
                }
                let mut chosen = 0usize;
                for (i, c) in clusters.iter().enumerate() {
                    if c.timecode_us <= target_pts_us {
                        chosen = i;
                    }
                }
                *cluster_cursor = chosen;
                buffered_video.clear();
                buffered_audio.clear();
                Some(chosen)
            }
            ProgressiveIndex::Wav { .. } => None,
        }
    }

    pub fn seek_audio(&mut self, target_pts_us: i64) -> Option<usize> {
        match &mut self.index {
            ProgressiveIndex::Mp4 {
                audio_samples,
                audio_cursor,
                ..
            } => {
                if audio_samples.is_empty() {
                    return None;
                }
                let mut best: Option<(i64, usize)> = None;
                for (i, s) in audio_samples.iter().enumerate() {
                    if s.pts_us <= target_pts_us && best.is_none_or(|(bp, _)| s.pts_us >= bp) {
                        best = Some((s.pts_us, i));
                    }
                }
                let idx = best.map(|(_, i)| i).unwrap_or(0);
                *audio_cursor = idx;
                Some(idx)
            }
            ProgressiveIndex::Webm { .. } => self.seek_video(target_pts_us),
            ProgressiveIndex::Wav {
                format,
                total_frames,
                frame_cursor,
                ..
            } => {
                let target_frame = if target_pts_us <= 0 {
                    0
                } else {
                    (((target_pts_us as u128) * u128::from(format.rate)) / 1_000_000) as usize
                }
                .min(*total_frames);
                *frame_cursor = target_frame;
                Some(target_frame)
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn read_next_video_chunk(&mut self) -> Result<Option<EncodedVideoChunk>, String> {
        match &mut self.index {
            ProgressiveIndex::Mp4 {
                video_samples,
                video_cursor,
                ..
            } => {
                let Some(sample) = video_samples.get(*video_cursor) else {
                    return Ok(None);
                };
                let data = self
                    .stream
                    .read_exact_at(sample.offset, sample.size as usize, false)?;
                *video_cursor += 1;
                Ok(Some(EncodedVideoChunk {
                    kind: sample.kind,
                    timestamp_us: sample.pts_us,
                    duration_us: Some(sample.duration_us),
                    data: MediaBytes::from(data),
                }))
            }
            ProgressiveIndex::Webm {
                ts_scale_ns,
                video_track_num,
                audio_track_num,
                clusters,
                cluster_cursor,
                buffered_video,
                buffered_audio,
            } => {
                while buffered_video.is_empty() {
                    let Some(cluster) = clusters.get(*cluster_cursor) else {
                        return Ok(None);
                    };
                    let body =
                        self.stream
                            .read_exact_at(cluster.body_offset, cluster.body_len, false)?;
                    *cluster_cursor += 1;
                    decode_webm_cluster_into(
                        &body,
                        *ts_scale_ns,
                        *video_track_num,
                        *audio_track_num,
                        buffered_video,
                        buffered_audio,
                    )?;
                }
                Ok(buffered_video.pop_front())
            }
            ProgressiveIndex::Wav { .. } => Ok(None),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn read_next_audio_chunk(&mut self) -> Result<Option<EncodedAudioChunk>, String> {
        match &mut self.index {
            ProgressiveIndex::Mp4 {
                audio_samples,
                audio_cursor,
                ..
            } => {
                let Some(sample) = audio_samples.get(*audio_cursor) else {
                    return Ok(None);
                };
                let data = self
                    .stream
                    .read_exact_at(sample.offset, sample.size as usize, false)?;
                *audio_cursor += 1;
                Ok(Some(EncodedAudioChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: sample.pts_us,
                    duration_us: Some(sample.duration_us),
                    data: MediaBytes::from(data),
                }))
            }
            ProgressiveIndex::Webm {
                ts_scale_ns,
                video_track_num,
                audio_track_num,
                clusters,
                cluster_cursor,
                buffered_video,
                buffered_audio,
            } => {
                while buffered_audio.is_empty() {
                    let Some(cluster) = clusters.get(*cluster_cursor) else {
                        return Ok(None);
                    };
                    let body =
                        self.stream
                            .read_exact_at(cluster.body_offset, cluster.body_len, false)?;
                    *cluster_cursor += 1;
                    decode_webm_cluster_into(
                        &body,
                        *ts_scale_ns,
                        *video_track_num,
                        *audio_track_num,
                        buffered_video,
                        buffered_audio,
                    )?;
                }
                Ok(buffered_audio.pop_front())
            }
            ProgressiveIndex::Wav { .. } => Ok(None),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn read_next_pcm_chunk(
        &mut self,
        max_frames: usize,
    ) -> Result<Option<DecodedAudioData>, String> {
        let ProgressiveIndex::Wav {
            format,
            frame_bytes,
            data_offset,
            total_frames,
            frame_cursor,
        } = &mut self.index
        else {
            return Ok(None);
        };
        if *frame_cursor >= *total_frames || max_frames == 0 {
            return Ok(None);
        }
        let take = max_frames.min(*total_frames - *frame_cursor);
        let start_byte = *data_offset + (*frame_cursor as u64) * (*frame_bytes as u64);
        let raw = self
            .stream
            .read_exact_at(start_byte, take * *frame_bytes, false)?;
        let ts_us = (((*frame_cursor as i128) * 1_000_000) / i128::from(format.rate.max(1))) as i64;
        let mut samples = Vec::with_capacity(take * format.channels);
        for frame in raw.chunks_exact(*frame_bytes) {
            for slot in frame.chunks_exact(format.width) {
                samples.push((format.sample)(slot));
            }
        }
        *frame_cursor += take;
        Ok(Some(DecodedAudioData::from_interleaved(
            ts_us,
            format.rate,
            format.channels as u32,
            samples,
        )))
    }

    // maps currently cached byte ranges onto coalesced (start_us, end_us) media time spans
    pub fn buffered_time_ranges(&self) -> Vec<(u64, u64)> {
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        let push_range = |ranges: &mut Vec<(u64, u64)>, s: u64, e: u64| {
            if e <= s {
                return;
            }
            if let Some(last) = ranges.last_mut()
                && s <= last.1
            {
                last.1 = last.1.max(e);
                return;
            }
            ranges.push((s, e));
        };
        match &self.index {
            ProgressiveIndex::Mp4 {
                video_samples,
                audio_samples,
                ..
            } => {
                let primary = if !video_samples.is_empty() {
                    video_samples
                } else {
                    audio_samples
                };
                for s in primary {
                    if self.stream.is_cached(s.offset, s.size as usize) {
                        let start = s.pts_us.max(0) as u64;
                        let end = start.saturating_add(s.duration_us.max(1));
                        push_range(&mut ranges, start, end);
                    }
                }
            }
            ProgressiveIndex::Webm { clusters, .. } => {
                for (i, c) in clusters.iter().enumerate() {
                    if self.stream.is_cached(c.body_offset, c.body_len) {
                        let start = c.timecode_us.max(0) as u64;
                        let end = clusters
                            .get(i + 1)
                            .map(|next| next.timecode_us.max(0) as u64)
                            .unwrap_or(self.duration_us)
                            .max(start + 1);
                        push_range(&mut ranges, start, end);
                    }
                }
            }
            ProgressiveIndex::Wav {
                format,
                frame_bytes,
                data_offset,
                total_frames,
                ..
            } => {
                let data_end = *data_offset + (*total_frames as u64) * (*frame_bytes as u64);
                for (bs, be) in self.stream.buffered_ranges() {
                    let s = bs.max(*data_offset);
                    let e = be.min(data_end);
                    if e <= s {
                        continue;
                    }
                    let sf = (s - *data_offset) / (*frame_bytes as u64);
                    let ef = (e - *data_offset) / (*frame_bytes as u64);
                    let sus =
                        ((u128::from(sf) * 1_000_000) / u128::from(format.rate.max(1))) as u64;
                    let eus =
                        ((u128::from(ef) * 1_000_000) / u128::from(format.rate.max(1))) as u64;
                    push_range(&mut ranges, sus, eus);
                }
            }
        }
        ranges
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    // a surface whose first read fails
    struct Flaky(AtomicUsize);

    impl VideoSurface for Flaky {
        fn shared_handle(&self) -> isize {
            0
        }

        fn read(&self) -> Result<Vec<u8>, String> {
            match self.0.fetch_add(1, Ordering::Relaxed) {
                0 => Err("busy".to_string()),
                _ => Ok(vec![10, 20, 30, 255]),
            }
        }
    }

    #[test]
    fn a_surface_whose_read_fails_is_read_again_and_then_kept() {
        let surface = Arc::new(Flaky(AtomicUsize::new(0)));
        let picture = Picture {
            image: Arc::new(Image {
                premultiplied: false,
                levels: Default::default(),
                vector: None,
                width: 1,
                height: 1,
                pixels: Vec::new(),
            }),
            surface: Some(surface.clone()),
            read: OnceLock::new(),
        };
        let blank = picture.pixels();
        assert_eq!(blank.pixels, Image::new(1, 1).pixels);
        // nothing was kept, so paint still sees a frame without pixels and asks again
        assert!(picture.image().pixels.is_empty());
        let read = picture.pixels();
        assert_ne!(read.pixels, blank.pixels);
        assert!(Arc::ptr_eq(&read, &picture.pixels()));
        assert_eq!(surface.0.load(Ordering::Relaxed), 2);
    }

    struct CountingDecoder {
        seeks: Arc<AtomicUsize>,
        frames: usize,
        step: f64,
    }

    struct CountingReader {
        seeks: Arc<AtomicUsize>,
        index: usize,
        frames: usize,
        step: f64,
    }

    impl MediaDecoder for CountingDecoder {
        fn open(&self, _source: &MediaSource) -> Result<Box<dyn VideoReader>, String> {
            Ok(Box::new(CountingReader {
                seeks: self.seeks.clone(),
                index: 0,
                frames: self.frames,
                step: self.step,
            }))
        }
    }

    impl VideoReader for CountingReader {
        fn info(&self) -> MediaInfo {
            MediaInfo {
                duration: self.frames as f64 * self.step,
                width: 2,
                height: 2,
            }
        }

        fn seek(&mut self, seconds: f64) -> Result<(), String> {
            self.seeks.fetch_add(1, Ordering::Relaxed);
            self.index = ((seconds / self.step).floor().max(0.0) as usize).min(self.frames);
            Ok(())
        }

        fn read(&mut self) -> Result<Option<VideoFrame>, String> {
            if self.index >= self.frames {
                return Ok(None);
            }
            let time = self.index as f64 * self.step;
            self.index += 1;
            Ok(Some(VideoFrame {
                time,
                width: 2,
                height: 2,
                bgra: vec![255; 16],
                surface: None,
            }))
        }
    }

    fn wait_until(mut check: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !check() {
            assert!(std::time::Instant::now() < deadline, "timed out waiting");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn forward_seeks_reuse_buffered_and_upcoming_frames_without_flushing() {
        let seeks = Arc::new(AtomicUsize::new(0));
        let decoder = Arc::new(CountingDecoder {
            seeks: seeks.clone(),
            frames: 30,
            step: 0.1,
        });
        let track = Track::open(
            decoder,
            MediaSource::Bytes {
                body: Vec::new().into(),
                mime_type: "video/mp4".into(),
            },
            None,
        );
        wait_until(|| track.lock().frames.len() >= AHEAD);

        // target inside already buffered [0.0, 0.1, 0.2] lands synchronously with zero reader seeks
        track.seek(1, 0.12);
        {
            let mut state = track.lock();
            assert_eq!(state.reached, 1);
            let (at, _) = state.take_frame(0.12, true).expect("buffered frame");
            assert!((at - 0.1).abs() < 1e-6, "{at}");
        }
        assert_eq!(seeks.load(Ordering::Relaxed), 0);

        // target just ahead of the buffered tail steps forward without calling reader.seek
        wait_until(|| !track.lock().frames.is_empty());
        track.seek(2, 0.42);
        wait_until(|| {
            let state = track.lock();
            state.reached == 2 && !state.frames.is_empty()
        });
        {
            let mut state = track.lock();
            let (at, _) = state.take_frame(0.42, true).expect("stepped frame");
            assert!((at - 0.4).abs() < 1e-6, "{at}");
        }
        assert_eq!(seeks.load(Ordering::Relaxed), 0);

        // backward seek still invokes reader.seek
        track.seek(3, 0.05);
        wait_until(|| {
            let state = track.lock();
            state.reached == 3 && !state.frames.is_empty()
        });
        assert_eq!(seeks.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn frames_a_busy_page_misses_are_dropped_and_counted_by_the_decoder() {
        let track = Track::open(
            Arc::new(CountingDecoder {
                seeks: Arc::new(AtomicUsize::new(0)),
                frames: 600,
                step: 0.01,
            }),
            MediaSource::Bytes {
                body: Vec::new().into(),
                mime_type: "video/mp4".into(),
            },
            None,
        );
        wait_until(|| track.lock().frames.len() >= AHEAD);
        // nothing moves on without a clock
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(track.lock().frames.front().expect("a frame").0, 0.0);

        track.lock().clock = Some(PlaybackClock {
            at: std::time::Instant::now(),
            time: 0.0,
            rate: 1.0,
            limit: 0.3,
        });
        // the page looks at nothing, and the frame for the end of what is buffered waits for it
        wait_until(|| track.0.lock().dropped == 30);
        std::thread::sleep(std::time::Duration::from_millis(50));
        let mut state = track.lock();
        assert_eq!(state.dropped, 30);
        let (at, _) = state.take_frame(0.3, false).expect("the due frame");
        assert!((at - 0.3).abs() < 1e-6, "{at}");
        assert_eq!(state.dropped, 30);
    }

    #[test]
    fn late_frames_count_as_dropped_except_those_a_seek_steps_over() {
        for (first, dropped) in [(false, 2), (true, 0)] {
            let mut state = TrackState::default();
            for index in 0..4 {
                let image = Arc::new(Image::new(1, 1));
                let at = f64::from(index) * 0.1;
                state.frames.push_back((at, Picture::from_image(image)));
            }
            let (at, _) = state.take_frame(0.25, first).expect("the due frame");
            assert!((at - 0.2).abs() < 1e-6, "{at}");
            assert_eq!(state.dropped, dropped);
        }
    }

    #[test]
    fn to_image_preserves_alpha_and_treats_all_zero_alpha_as_opaque() {
        let alpha_frame = vec![
            0, 0, 255, 255, // opaque red
            0, 255, 0, 128, // semi-transparent green
            255, 0, 0, 0, // transparent blue
            10, 20, 30, 64,
        ];
        let image = to_image(2, 2, &alpha_frame).expect("alpha image");
        assert_eq!(image.pixels[0].alpha, 255);
        assert_eq!(image.pixels[1].alpha, 128);
        assert_eq!(image.pixels[2].alpha, 0);
        assert_eq!(image.pixels[3].alpha, 64);

        let rgbx_frame = vec![0, 0, 200, 0, 0, 150, 0, 0];
        let opaque = to_image(2, 1, &rgbx_frame).expect("rgbx image");
        assert_eq!(opaque.pixels[0].alpha, 255);
        assert_eq!(opaque.pixels[1].alpha, 255);
    }

    #[test]
    fn bare_containers_and_invalid_codecs_do_not_query_the_system() {
        let containers = &["video/mp4", "audio/mpeg"];
        for (mime, expected) in [
            ("video/mp4", "maybe"),
            ("video/mp4; other=1", "maybe"),
            ("video/x-unknown; codecs=avc1.42E01E", ""),
            ("video/mp4; codecs=vp8", ""),
            ("video/mp4; codecs=unknown", ""),
            ("video/mp4; codecs=mp3", ""),
            ("audio/mpeg; codecs=\"mp3\"", "probably"),
            ("audio/mpeg; codecs=\"mp4a.40.2\"", ""),
        ] {
            assert_eq!(
                can_play_mime_with(mime, containers, |_| panic!("{mime}")),
                expected
            );
        }
        assert_eq!(
            can_play_mime_with("video/mp4; codecs=avc1.42E01E", containers, |codec| {
                assert_eq!(codec, MediaCodec::H264);
                true
            }),
            "probably"
        );
    }

    #[test]
    fn can_play_mime_probes_rfc6381_codecs_and_containers() {
        let containers = &["video/mp4", "video/webm", "audio/mp4", "audio/webm"];
        let caps = CodecCapabilities {
            h264: true,
            hevc: true,
            vp8: true,
            vorbis: true,
            vp9: true,
            av1: false,
            opus: true,
            aac: true,
        };
        assert_eq!(can_play_mime("video/mp4", containers, caps), "maybe");
        assert_eq!(
            can_play_mime("video/webm; codecs=\"vp8, vorbis\"", containers, caps),
            "probably"
        );
        assert_eq!(
            can_play_mime("audio/webm; codecs=vp8", containers, caps),
            ""
        );
        assert_eq!(
            can_play_mime("video/mp4; codecs=vorbis", containers, caps),
            ""
        );
        assert_eq!(can_play_mime("video/mp4; codecs=vp8", containers, caps), "");
        assert_eq!(
            can_play_mime(
                "video/webm; codecs=\"vp8, vorbis\"",
                containers,
                CodecCapabilities {
                    vorbis: false,
                    ..caps
                }
            ),
            ""
        );
        assert_eq!(
            can_play_mime(
                "video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\"",
                containers,
                caps
            ),
            "probably"
        );
        assert_eq!(
            can_play_mime(
                "video/mp4; codecs=\"hvc1.1.6.L93.B0, mp4a.40.2\"",
                containers,
                caps
            ),
            "probably"
        );
        assert_eq!(
            can_play_mime("video/webm; codecs=\"hev1.1.6.L93.B0\"", containers, caps),
            ""
        );
        assert_eq!(
            can_play_mime(
                "video/webm; codecs=\"vp09.00.10.08, opus\"",
                containers,
                caps
            ),
            "probably"
        );
        // unsupported av1 returns empty string even in a known container
        assert_eq!(
            can_play_mime("video/mp4; codecs=\"av01.0.04M.08\"", containers, caps),
            ""
        );
        // container/codec mismatch (h264 in webm, vp9 in audio/mp4) returns empty string
        assert_eq!(
            can_play_mime("video/webm; codecs=\"avc1.42E01E\"", containers, caps),
            ""
        );
        assert_eq!(
            can_play_mime("audio/mp4; codecs=\"vp9\"", containers, caps),
            ""
        );
        // unknown or malformed codec tokens return empty string
        assert_eq!(
            can_play_mime("video/mp4; codecs=\"not-a-codec\"", containers, caps),
            ""
        );
        assert_eq!(
            can_play_mime("video/mp4; codecs=\"\"", containers, caps),
            ""
        );
        assert_eq!(can_play_mime("video/x-unknown", containers, caps), "");
    }

    #[test]
    fn seek_recovers_from_failed_index_seek_and_transient_corrupt_packets() {
        struct FlakySeekReader {
            index: usize,
            glitch_left: usize,
            rewound_to_zero: bool,
        }

        impl VideoReader for FlakySeekReader {
            fn info(&self) -> MediaInfo {
                MediaInfo {
                    duration: 1.0,
                    width: 1,
                    height: 1,
                }
            }

            fn seek(&mut self, seconds: f64) -> Result<(), String> {
                if seconds > 0.0 {
                    return Err("no seek index".to_string());
                }
                self.rewound_to_zero = true;
                self.index = 0;
                self.glitch_left = 2;
                Ok(())
            }

            fn read(&mut self) -> Result<Option<VideoFrame>, String> {
                if self.glitch_left > 0 {
                    self.glitch_left -= 1;
                    return Err("transient corrupt packet".to_string());
                }
                if self.index >= 10 {
                    return Ok(None);
                }
                let time = self.index as f64 * 0.1;
                self.index += 1;
                Ok(Some(VideoFrame {
                    time,
                    width: 1,
                    height: 1,
                    bgra: vec![0, 0, 255, 255],
                    surface: None,
                }))
            }
        }

        let mut reader = FlakySeekReader {
            index: 8,
            glitch_left: 0,
            rewound_to_zero: false,
        };
        let (frames, ended) = seek_to(&mut reader, 0.35, false, || false);
        assert!(reader.rewound_to_zero);
        assert!(!ended);
        assert_eq!(frames.len(), 2);
        assert!((frames[0].time - 0.3).abs() < 1e-6, "{}", frames[0].time);
        assert!((frames[1].time - 0.4).abs() < 1e-6, "{}", frames[1].time);
    }

    #[test]
    fn webcodecs_video_decoder_queue_lifecycle_flush_reset_and_capabilities() {
        struct DelayedPacketDecoder {
            buffered: Option<DecodedVideoFrame>,
            fail_on_ts: Option<i64>,
        }

        impl VideoPacketDecoder for DelayedPacketDecoder {
            fn decode(
                &mut self,
                chunk: &EncodedVideoChunk,
            ) -> Result<Vec<DecodedVideoFrame>, String> {
                if self.fail_on_ts == Some(chunk.timestamp_us) {
                    return Err("corrupt bitstream".to_string());
                }
                let next = DecodedVideoFrame {
                    timestamp_us: chunk.timestamp_us,
                    duration_us: chunk.duration_us,
                    frame: VideoFrame {
                        time: chunk.timestamp_us as f64 / 1_000_000.0,
                        width: 2,
                        height: 2,
                        bgra: vec![chunk.data[0]; 16],
                        surface: None,
                    },
                };
                // one-frame reorder delay to exercise flush() draining
                let out = self.buffered.replace(next).into_iter().collect();
                Ok(out)
            }

            fn flush(&mut self) -> Result<Vec<DecodedVideoFrame>, String> {
                Ok(self.buffered.take().into_iter().collect())
            }

            fn reset(&mut self) -> Result<(), String> {
                self.buffered = None;
                Ok(())
            }
        }

        struct MockWebCodecsDecoder {
            matrix: CodecCapabilityMatrix,
            fail_on_ts: Option<i64>,
        }

        impl MediaDecoder for MockWebCodecsDecoder {
            fn open(&self, _source: &MediaSource) -> Result<Box<dyn VideoReader>, String> {
                Err("unused".to_string())
            }

            fn codec_capabilities(&self) -> CodecCapabilities {
                self.matrix.summary()
            }

            fn codec_capability_matrix(&self) -> CodecCapabilityMatrix {
                self.matrix
            }

            fn open_video_decoder(
                &self,
                _config: &VideoDecoderConfig,
            ) -> Result<Box<dyn VideoPacketDecoder>, String> {
                Ok(Box::new(DelayedPacketDecoder {
                    buffered: None,
                    fail_on_ts: self.fail_on_ts,
                }))
            }
        }

        let matrix = CodecCapabilityMatrix {
            h264: CodecCapabilityDetail {
                software: true,
                hardware: true,
            },
            hevc: CodecCapabilityDetail {
                software: false,
                hardware: true,
            },
            vp9: CodecCapabilityDetail {
                software: true,
                hardware: false,
            },
            av1: CodecCapabilityDetail {
                software: false,
                hardware: false,
            },
            opus: CodecCapabilityDetail {
                software: true,
                hardware: false,
            },
            aac: CodecCapabilityDetail {
                software: true,
                hardware: false,
            },
            ..Default::default()
        };
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = wakes.clone();
        let queue = VideoDecoderQueue::new(
            Arc::new(MockWebCodecsDecoder {
                matrix,
                fail_on_ts: None,
            }),
            Some(Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::Relaxed);
            })),
        );

        assert_eq!(queue.state(), DecoderQueueState::Unconfigured);
        // capability queries are stateless and validate codecs, dimensions, and acceleration hints
        let h264_hw = queue.is_config_supported(&VideoDecoderConfig {
            hardware_acceleration: HardwareAcceleration::PreferHardware,
            ..VideoDecoderConfig::new("avc1.42E01E")
        });
        assert!(h264_hw.supported && h264_hw.hardware_accelerated);
        assert_eq!(h264_hw.codec, Some(MediaCodec::H264));

        let h264_sw = queue.is_config_supported(&VideoDecoderConfig {
            hardware_acceleration: HardwareAcceleration::PreferSoftware,
            ..VideoDecoderConfig::new("avc1.42E01E")
        });
        assert!(h264_sw.supported && !h264_sw.hardware_accelerated);

        let vp9_hw = queue.is_config_supported(&VideoDecoderConfig {
            hardware_acceleration: HardwareAcceleration::PreferHardware,
            ..VideoDecoderConfig::new("vp09.00.10.08")
        });
        assert!(vp9_hw.supported && !vp9_hw.hardware_accelerated);

        let hevc_hw = queue.is_config_supported(&VideoDecoderConfig {
            hardware_acceleration: HardwareAcceleration::PreferHardware,
            ..VideoDecoderConfig::new("hvc1.1.6.L93.B0")
        });
        assert!(hevc_hw.supported && hevc_hw.hardware_accelerated);
        assert_eq!(hevc_hw.codec, Some(MediaCodec::Hevc));

        // audio codecs, unavailable codecs, and zero/oversized dimensions are unsupported
        assert!(
            !queue
                .is_config_supported(&VideoDecoderConfig::new("opus"))
                .supported
        );
        assert!(
            !queue
                .is_config_supported(&VideoDecoderConfig::new("av01.0.04M.08"))
                .supported
        );
        assert!(
            !queue
                .is_config_supported(&VideoDecoderConfig {
                    coded_width: Some(0),
                    ..VideoDecoderConfig::new("avc1.42E01E")
                })
                .supported
        );

        let chunk = |kind, ts, byte| EncodedVideoChunk {
            kind,
            timestamp_us: ts,
            duration_us: Some(33_333),
            data: vec![byte].into(),
        };
        // decoding or flushing before configure fails
        assert!(queue.decode(chunk(EncodedChunkKind::Key, 0, 1)).is_err());
        assert!(queue.flush().is_err());

        queue
            .configure(VideoDecoderConfig::new("avc1.42E01E"))
            .expect("configure h264");
        assert_eq!(queue.state(), DecoderQueueState::Configured);
        // first chunk after configure must be a keyframe
        assert!(queue.decode(chunk(EncodedChunkKind::Delta, 0, 1)).is_err());

        queue
            .decode(chunk(EncodedChunkKind::Key, 1000, 11))
            .expect("keyframe 0");
        queue
            .decode(chunk(EncodedChunkKind::Delta, 2000, 22))
            .expect("delta 1");
        let token = queue.flush().expect("flush");
        queue
            .wait_flush(token, std::time::Duration::from_secs(2))
            .expect("flush completes");
        assert_eq!(queue.decode_queue_size(), 0);
        let frames = queue.drain_frames();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].timestamp_us, 1000);
        assert_eq!(frames[0].frame.bgra[0], 11);
        assert_eq!(frames[1].timestamp_us, 2000);
        assert_eq!(frames[1].frame.bgra[0], 22);
        assert!(wakes.load(Ordering::Relaxed) >= 2);
        assert_eq!(queue.metrics().decoded_frames, 2);

        // after flush, keyframe is required again
        assert!(
            queue
                .decode(chunk(EncodedChunkKind::Delta, 3000, 33))
                .is_err()
        );

        // reset discards pending output and transitions back to unconfigured
        queue
            .decode(chunk(EncodedChunkKind::Key, 3000, 33))
            .expect("keyframe 2");
        queue.reset().expect("reset");
        assert_eq!(queue.state(), DecoderQueueState::Unconfigured);
        assert!(queue.drain_frames().is_empty());

        // decoder errors transition to closed and surface through take_error
        let failing = VideoDecoderQueue::new(
            Arc::new(MockWebCodecsDecoder {
                matrix,
                fail_on_ts: Some(5000),
            }),
            None,
        );
        failing
            .configure(VideoDecoderConfig::new("avc1.42E01E"))
            .expect("configure failing");
        failing
            .decode(chunk(EncodedChunkKind::Key, 5000, 1))
            .expect("enqueue bad chunk");
        let fail_token = failing.flush().expect("flush bad");
        assert!(
            failing
                .wait_flush(fail_token, std::time::Duration::from_secs(2))
                .is_err()
        );
        assert_eq!(failing.state(), DecoderQueueState::Closed);
        assert!(failing.take_error().is_some_and(|e| e.contains("corrupt")));
        assert!(
            failing
                .configure(VideoDecoderConfig::new("avc1.42E01E"))
                .is_err()
        );
        assert!(failing.reset().is_err());
    }

    struct MockAudioPacketDecoder {
        rate: u32,
        channels: u32,
        fail_on_ts: Option<i64>,
    }

    impl AudioPacketDecoder for MockAudioPacketDecoder {
        fn decode(&mut self, chunk: &EncodedAudioChunk) -> Result<Vec<DecodedAudioData>, String> {
            if self.fail_on_ts == Some(chunk.timestamp_us) {
                return Err("corrupt audio packet".to_string());
            }
            let level = chunk.data.first().copied().unwrap_or(0) as f32 / 255.0;
            let frames = 4usize;
            let mut samples = Vec::with_capacity(frames * self.channels as usize);
            for frame_idx in 0..frames {
                for ch in 0..self.channels {
                    samples.push(level + ch as f32 * 0.25 + frame_idx as f32 * 0.01);
                }
            }
            Ok(vec![DecodedAudioData::from_interleaved(
                chunk.timestamp_us,
                self.rate,
                self.channels,
                samples,
            )])
        }

        fn flush(&mut self) -> Result<Vec<DecodedAudioData>, String> {
            Ok(Vec::new())
        }

        fn reset(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    struct MockWebCodecsAudioHost {
        matrix: CodecCapabilityMatrix,
        fail_on_ts: Option<i64>,
    }

    impl MediaDecoder for MockWebCodecsAudioHost {
        fn open(&self, _source: &MediaSource) -> Result<Box<dyn VideoReader>, String> {
            Err("unused".to_string())
        }

        fn codec_capability_matrix(&self) -> CodecCapabilityMatrix {
            self.matrix
        }

        fn open_audio_decoder(
            &self,
            config: &AudioDecoderConfig,
        ) -> Result<Box<dyn AudioPacketDecoder>, String> {
            Ok(Box::new(MockAudioPacketDecoder {
                rate: config.sample_rate,
                channels: config.number_of_channels,
                fail_on_ts: self.fail_on_ts,
            }))
        }
    }

    #[test]
    fn webcodecs_audio_decoder_queue_lifecycle_flush_reset_and_capabilities() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let matrix = CodecCapabilityMatrix {
            h264: CodecCapabilityDetail {
                software: true,
                hardware: false,
            },
            hevc: CodecCapabilityDetail::default(),
            vp9: CodecCapabilityDetail::default(),
            av1: CodecCapabilityDetail::default(),
            opus: CodecCapabilityDetail {
                software: true,
                hardware: false,
            },
            aac: CodecCapabilityDetail {
                software: true,
                hardware: false,
            },
            ..Default::default()
        };
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = wakes.clone();
        let queue = AudioDecoderQueue::new(
            Arc::new(MockWebCodecsAudioHost {
                matrix,
                fail_on_ts: None,
            }),
            Some(Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::Relaxed);
            })),
        );

        assert_eq!(queue.state(), DecoderQueueState::Unconfigured);
        let aac_sup = queue.is_config_supported(&AudioDecoderConfig::new("mp4a.40.2", 48_000, 2));
        assert!(aac_sup.supported);
        assert_eq!(aac_sup.codec, Some(MediaCodec::Aac));
        let opus_sup = queue.is_config_supported(&AudioDecoderConfig::new("opus", 48_000, 1));
        assert!(opus_sup.supported);
        assert_eq!(opus_sup.codec, Some(MediaCodec::Opus));
        // video codecs and invalid sample rates or channel counts are rejected
        assert!(
            !queue
                .is_config_supported(&AudioDecoderConfig::new("avc1.42E01E", 48_000, 2))
                .supported
        );
        assert!(
            !queue
                .is_config_supported(&AudioDecoderConfig::new("opus", 0, 2))
                .supported
        );
        assert!(
            !queue
                .is_config_supported(&AudioDecoderConfig::new("mp4a.40.2", 48_000, 0))
                .supported
        );

        let chunk = |kind, ts, byte| EncodedAudioChunk {
            kind,
            timestamp_us: ts,
            duration_us: Some(20_000),
            data: vec![byte].into(),
        };
        assert!(queue.decode(chunk(EncodedChunkKind::Key, 0, 1)).is_err());
        assert!(queue.flush().is_err());

        queue
            .configure(AudioDecoderConfig::new("mp4a.40.2", 48_000, 2))
            .expect("configure aac");
        assert_eq!(queue.state(), DecoderQueueState::Configured);
        assert!(queue.decode(chunk(EncodedChunkKind::Delta, 0, 1)).is_err());

        queue
            .decode(chunk(EncodedChunkKind::Key, 0, 128))
            .expect("key chunk");
        queue
            .decode(chunk(EncodedChunkKind::Delta, 20_000, 64))
            .expect("delta chunk");
        let token = queue.flush().expect("flush audio");
        queue
            .wait_flush(token, std::time::Duration::from_secs(2))
            .expect("audio flush completes");
        let out = queue.drain_data();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].sample_rate, 48_000);
        assert_eq!(out[0].number_of_channels, 2);
        assert_eq!(out[0].number_of_frames, 4);
        assert_eq!(out[0].allocation_size(), 8 * 4);
        let mut ch1 = [0.0f32; 4];
        assert_eq!(out[0].copy_to_channel(1, &mut ch1).expect("copy ch1"), 4);
        assert!((ch1[0] - (128.0 / 255.0 + 0.25)).abs() < 1e-4);
        assert!(out[0].copy_to_channel(2, &mut ch1).is_err());
        let bridged = out[1].to_audio_chunk();
        assert!((bridged.time - 0.02).abs() < 1e-6);
        assert_eq!(bridged.samples.len(), 8);
        assert!(wakes.load(Ordering::Relaxed) >= 2);
        assert_eq!(queue.metrics().decoded_frames, 2);

        // reset discards queued output and returns to unconfigured
        queue
            .decode(chunk(EncodedChunkKind::Key, 40_000, 32))
            .expect("post-flush key");
        queue.reset().expect("reset audio");
        assert_eq!(queue.state(), DecoderQueueState::Unconfigured);
        assert!(queue.drain_data().is_empty());

        // decoder errors transition to closed and surface through take_error
        let failing = AudioDecoderQueue::new(
            Arc::new(MockWebCodecsAudioHost {
                matrix,
                fail_on_ts: Some(10_000),
            }),
            None,
        );
        failing
            .configure(AudioDecoderConfig::new("opus", 48_000, 1))
            .expect("configure failing audio");
        failing
            .decode(chunk(EncodedChunkKind::Key, 10_000, 9))
            .expect("enqueue bad audio");
        // the worker can meet the bad chunk and close the decoder before the flush is asked for
        if let Ok(bad_token) = failing.flush() {
            assert!(
                failing
                    .wait_flush(bad_token, std::time::Duration::from_secs(2))
                    .is_err()
            );
        }
        assert_eq!(failing.state(), DecoderQueueState::Closed);
        assert!(failing.take_error().is_some_and(|e| e.contains("corrupt")));
        assert!(failing.reset().is_err());
    }

    struct MockVideoEncoder {
        matrix: CodecCapabilityMatrix,
        fail_on_ts: Option<i64>,
    }

    struct MockVideoPacketEncoder {
        codec: String,
        width: u32,
        height: u32,
        emitted_config: bool,
        fail_on_ts: Option<i64>,
    }

    impl VideoPacketEncoder for MockVideoPacketEncoder {
        fn encode(
            &mut self,
            frame: &VideoFrame,
            timestamp_us: i64,
            duration_us: Option<u64>,
            options: VideoEncodeOptions,
        ) -> Result<Vec<EncodedVideoPacket>, String> {
            if self.fail_on_ts == Some(timestamp_us) {
                return Err("mock video encode failure".to_string());
            }
            let kind = if !self.emitted_config || options.key_frame {
                EncodedChunkKind::Key
            } else {
                EncodedChunkKind::Delta
            };
            let decoder_config = if !self.emitted_config {
                self.emitted_config = true;
                Some(VideoDecoderConfig {
                    codec: self.codec.clone(),
                    coded_width: Some(self.width),
                    coded_height: Some(self.height),
                    description: None,
                    hardware_acceleration: HardwareAcceleration::NoPreference,
                    optimize_for_latency: true,
                })
            } else {
                None
            };
            Ok(vec![EncodedVideoPacket {
                chunk: EncodedVideoChunk {
                    kind,
                    timestamp_us,
                    duration_us,
                    data: MediaBytes::from(vec![frame.bgra[0], frame.bgra[1], frame.bgra[2], 1]),
                },
                decoder_config,
            }])
        }

        fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>, String> {
            Ok(Vec::new())
        }

        fn reset(&mut self) -> Result<(), String> {
            self.emitted_config = false;
            Ok(())
        }
    }

    struct MockAudioPacketEncoder {
        config: AudioEncoderConfig,
        emitted_config: bool,
        fail_on_ts: Option<i64>,
    }

    impl AudioPacketEncoder for MockAudioPacketEncoder {
        fn encode(&mut self, audio: &DecodedAudioData) -> Result<Vec<EncodedAudioPacket>, String> {
            if self.fail_on_ts == Some(audio.timestamp_us) {
                return Err("mock audio encode failure".to_string());
            }
            let decoder_config = if !self.emitted_config {
                self.emitted_config = true;
                Some(AudioDecoderConfig::new(
                    self.config.codec.clone(),
                    self.config.sample_rate,
                    self.config.number_of_channels,
                ))
            } else {
                None
            };
            let peak = audio
                .samples
                .iter()
                .fold(0.0f32, |acc, &s| acc.max(s.abs()));
            Ok(vec![EncodedAudioPacket {
                chunk: EncodedAudioChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: audio.timestamp_us,
                    duration_us: Some(audio.duration_us),
                    data: MediaBytes::from(vec![(peak.clamp(0.0, 1.0) * 255.0) as u8, 0xaa]),
                },
                decoder_config,
            }])
        }

        fn flush(&mut self) -> Result<Vec<EncodedAudioPacket>, String> {
            Ok(Vec::new())
        }

        fn reset(&mut self) -> Result<(), String> {
            self.emitted_config = false;
            Ok(())
        }
    }

    impl MediaEncoder for MockVideoEncoder {
        fn encoder_capability_matrix(&self) -> CodecCapabilityMatrix {
            self.matrix
        }

        fn open_video_encoder(
            &self,
            config: &VideoEncoderConfig,
        ) -> Result<Box<dyn VideoPacketEncoder>, String> {
            Ok(Box::new(MockVideoPacketEncoder {
                codec: config.codec.clone(),
                width: config.width,
                height: config.height,
                emitted_config: false,
                fail_on_ts: self.fail_on_ts,
            }))
        }

        fn open_audio_encoder(
            &self,
            config: &AudioEncoderConfig,
        ) -> Result<Box<dyn AudioPacketEncoder>, String> {
            Ok(Box::new(MockAudioPacketEncoder {
                config: config.clone(),
                emitted_config: false,
                fail_on_ts: self.fail_on_ts,
            }))
        }
    }

    #[test]
    fn video_and_audio_encoder_hosts_enforce_state_keyframes_and_epoch_reset() {
        let matrix = CodecCapabilityMatrix {
            h264: CodecCapabilityDetail {
                software: true,
                hardware: true,
            },
            aac: CodecCapabilityDetail {
                software: true,
                hardware: false,
            },
            opus: CodecCapabilityDetail {
                software: true,
                hardware: false,
            },
            ..CodecCapabilityMatrix::default()
        };
        let host = Arc::new(MockVideoEncoder {
            matrix,
            fail_on_ts: None,
        });
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_clone = wakes.clone();
        let waker: Waker = Arc::new(move || {
            wakes_clone.fetch_add(1, Ordering::Relaxed);
        });

        let video = VideoEncoderHost::new(host.clone(), Some(waker.clone()));
        assert_eq!(video.state(), EncoderQueueState::Unconfigured);
        assert!(
            video
                .is_config_supported(&VideoEncoderConfig::new("avc1.42e01e", 64, 64))
                .supported
        );
        // odd dimensions are rejected for yuv420 codecs
        assert!(
            !video
                .is_config_supported(&VideoEncoderConfig::new("avc1.42e01e", 63, 64))
                .supported
        );
        assert!(
            !video
                .is_config_supported(&VideoEncoderConfig::new("unknown-codec", 64, 64))
                .supported
        );

        let make_frame = |w: u32, h: u32, fill: u8| VideoFrame {
            time: 0.0,
            width: w,
            height: h,
            bgra: vec![fill; (w * h * 4) as usize],
            surface: None,
        };
        assert!(
            video
                .encode(
                    make_frame(16, 16, 10),
                    0,
                    Some(33_333),
                    VideoEncodeOptions::default()
                )
                .is_err()
        );
        video
            .configure(VideoEncoderConfig::new("avc1.42e01e", 16, 16))
            .expect("configure video encoder");
        assert!(
            video
                .encode(
                    make_frame(32, 16, 10),
                    0,
                    Some(33_333),
                    VideoEncodeOptions::default()
                )
                .is_err()
        );
        video
            .encode(
                make_frame(16, 16, 40),
                0,
                Some(33_333),
                VideoEncodeOptions { key_frame: true },
            )
            .expect("encode frame 0");
        video
            .encode(
                make_frame(16, 16, 80),
                33_333,
                Some(33_333),
                VideoEncodeOptions { key_frame: false },
            )
            .expect("encode frame 1");
        video
            .encode(
                make_frame(16, 16, 120),
                66_666,
                Some(33_333),
                VideoEncodeOptions { key_frame: true },
            )
            .expect("encode frame 2 forced keyframe");
        let token = video.flush().expect("flush video");
        video
            .wait_flush(token, std::time::Duration::from_secs(2))
            .expect("wait video flush");
        let packets = video.drain_packets();
        assert_eq!(packets.len(), 3);
        assert_eq!(packets[0].chunk.kind, EncodedChunkKind::Key);
        assert!(packets[0].decoder_config.is_some());
        assert_eq!(packets[1].chunk.kind, EncodedChunkKind::Delta);
        assert_eq!(packets[2].chunk.kind, EncodedChunkKind::Key);
        assert_eq!(video.metrics().encoded_chunks, 3);

        video.reset().expect("reset video encoder");
        assert_eq!(video.state(), EncoderQueueState::Unconfigured);
        video.close();
        assert_eq!(video.state(), EncoderQueueState::Closed);
        assert!(video.reset().is_err());

        let audio = AudioEncoderHost::new(host, Some(waker));
        assert!(
            audio
                .is_config_supported(&AudioEncoderConfig::new("mp4a.40.2", 48_000, 2))
                .supported
        );
        assert!(
            audio
                .is_config_supported(&AudioEncoderConfig::new("opus", 48_000, 2))
                .supported
        );
        assert!(
            !audio
                .is_config_supported(&AudioEncoderConfig::new("mp4a.40.2", 100, 2))
                .supported
        );
        audio
            .configure(AudioEncoderConfig::new("mp4a.40.2", 48_000, 2))
            .expect("configure audio encoder");
        // mismatched channel count rejected before enqueue
        let wrong_ch = DecodedAudioData::from_interleaved(0, 48_000, 1, vec![0.5; 64]);
        assert!(audio.encode(wrong_ch).is_err());
        let pcm = DecodedAudioData::from_interleaved(0, 48_000, 2, vec![0.5; 256]);
        audio.encode(pcm).expect("encode audio chunk");
        let atoken = audio.flush().expect("flush audio");
        audio
            .wait_flush(atoken, std::time::Duration::from_secs(2))
            .expect("wait audio flush");
        let apackets = audio.drain_packets();
        assert_eq!(apackets.len(), 1);
        assert!(apackets[0].decoder_config.is_some());
        assert!(wakes.load(Ordering::Relaxed) >= 4);

        // worker error transitions encoder to closed and surfaces through take_error
        let failing = VideoEncoderHost::new(
            Arc::new(MockVideoEncoder {
                matrix,
                fail_on_ts: Some(33_333),
            }),
            None,
        );
        failing
            .configure(VideoEncoderConfig::new("avc1.42e01e", 16, 16))
            .expect("configure failing encoder");
        failing
            .encode(
                make_frame(16, 16, 1),
                33_333,
                Some(33_333),
                VideoEncodeOptions::default(),
            )
            .expect("enqueue failing frame");
        // the worker can meet the bad frame and close the encoder before the flush is asked for
        if let Ok(ftok) = failing.flush() {
            assert!(
                failing
                    .wait_flush(ftok, std::time::Duration::from_secs(2))
                    .is_err()
            );
        }
        assert_eq!(failing.state(), EncoderQueueState::Closed);
        assert!(failing.take_error().is_some_and(|e| e.contains("failure")));
    }

    #[test]
    fn video_and_audio_encoder_hosts_reconfigure_bitrate_mid_stream_in_place_and_via_reopen() {
        struct BitrateMockEncoder {
            matrix: CodecCapabilityMatrix,
            in_place: bool,
            observed_video: Arc<Mutex<Vec<u64>>>,
            observed_audio: Arc<Mutex<Vec<u64>>>,
        }

        struct BitrateVideoPkt {
            codec: String,
            width: u32,
            height: u32,
            bitrate: u64,
            in_place: bool,
            observed: Arc<Mutex<Vec<u64>>>,
            emitted_config: bool,
        }

        impl VideoPacketEncoder for BitrateVideoPkt {
            fn encode(
                &mut self,
                _frame: &VideoFrame,
                timestamp_us: i64,
                duration_us: Option<u64>,
                options: VideoEncodeOptions,
            ) -> Result<Vec<EncodedVideoPacket>, String> {
                self.observed.lock().unwrap().push(self.bitrate);
                let kind = if !self.emitted_config || options.key_frame {
                    EncodedChunkKind::Key
                } else {
                    EncodedChunkKind::Delta
                };
                let decoder_config = if !self.emitted_config {
                    self.emitted_config = true;
                    Some(VideoDecoderConfig {
                        codec: self.codec.clone(),
                        coded_width: Some(self.width),
                        coded_height: Some(self.height),
                        description: None,
                        hardware_acceleration: HardwareAcceleration::NoPreference,
                        optimize_for_latency: true,
                    })
                } else {
                    None
                };
                Ok(vec![EncodedVideoPacket {
                    chunk: EncodedVideoChunk {
                        kind,
                        timestamp_us,
                        duration_us,
                        data: MediaBytes::from(self.bitrate.to_le_bytes().to_vec()),
                    },
                    decoder_config,
                }])
            }

            fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>, String> {
                Ok(Vec::new())
            }

            fn reset(&mut self) -> Result<(), String> {
                self.emitted_config = false;
                Ok(())
            }

            fn reconfigure_bitrate(&mut self, bitrate: u64) -> Result<bool, String> {
                if self.in_place {
                    self.bitrate = bitrate;
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
        }

        struct BitrateAudioPkt {
            config: AudioEncoderConfig,
            bitrate: u64,
            in_place: bool,
            observed: Arc<Mutex<Vec<u64>>>,
            emitted_config: bool,
        }

        impl AudioPacketEncoder for BitrateAudioPkt {
            fn encode(
                &mut self,
                audio: &DecodedAudioData,
            ) -> Result<Vec<EncodedAudioPacket>, String> {
                self.observed.lock().unwrap().push(self.bitrate);
                let decoder_config = if !self.emitted_config {
                    self.emitted_config = true;
                    Some(AudioDecoderConfig::new(
                        self.config.codec.clone(),
                        self.config.sample_rate,
                        self.config.number_of_channels,
                    ))
                } else {
                    None
                };
                Ok(vec![EncodedAudioPacket {
                    chunk: EncodedAudioChunk {
                        kind: EncodedChunkKind::Key,
                        timestamp_us: audio.timestamp_us,
                        duration_us: Some(audio.duration_us),
                        data: MediaBytes::from(self.bitrate.to_le_bytes().to_vec()),
                    },
                    decoder_config,
                }])
            }

            fn flush(&mut self) -> Result<Vec<EncodedAudioPacket>, String> {
                Ok(Vec::new())
            }

            fn reset(&mut self) -> Result<(), String> {
                self.emitted_config = false;
                Ok(())
            }

            fn reconfigure_bitrate(&mut self, bitrate: u64) -> Result<bool, String> {
                if self.in_place {
                    self.bitrate = bitrate;
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
        }

        impl MediaEncoder for BitrateMockEncoder {
            fn encoder_capability_matrix(&self) -> CodecCapabilityMatrix {
                self.matrix
            }

            fn open_video_encoder(
                &self,
                config: &VideoEncoderConfig,
            ) -> Result<Box<dyn VideoPacketEncoder>, String> {
                Ok(Box::new(BitrateVideoPkt {
                    codec: config.codec.clone(),
                    width: config.width,
                    height: config.height,
                    bitrate: config.bitrate.unwrap_or(500_000),
                    in_place: self.in_place,
                    observed: self.observed_video.clone(),
                    emitted_config: false,
                }))
            }

            fn open_audio_encoder(
                &self,
                config: &AudioEncoderConfig,
            ) -> Result<Box<dyn AudioPacketEncoder>, String> {
                Ok(Box::new(BitrateAudioPkt {
                    config: config.clone(),
                    bitrate: config.bitrate.unwrap_or(64_000),
                    in_place: self.in_place,
                    observed: self.observed_audio.clone(),
                    emitted_config: false,
                }))
            }
        }

        let matrix = CodecCapabilityMatrix {
            h264: CodecCapabilityDetail {
                software: true,
                hardware: true,
            },
            aac: CodecCapabilityDetail {
                software: true,
                hardware: false,
            },
            ..CodecCapabilityMatrix::default()
        };

        for in_place in [true, false] {
            let obs_v = Arc::new(Mutex::new(Vec::new()));
            let obs_a = Arc::new(Mutex::new(Vec::new()));
            let enc = Arc::new(BitrateMockEncoder {
                matrix,
                in_place,
                observed_video: obs_v.clone(),
                observed_audio: obs_a.clone(),
            });

            // video host: rejects unconfigured, zero, and over-limit bitrates
            let video = VideoEncoderHost::new(enc.clone(), None);
            assert!(video.reconfigure_bitrate(1_000_000).is_err());
            let mut vcfg = VideoEncoderConfig::new("avc1.42e01e", 16, 16);
            vcfg.bitrate = Some(500_000);
            video.configure(vcfg).expect("configure video");
            assert_eq!(video.configured_bitrate(), Some(500_000));
            assert!(video.reconfigure_bitrate(0).is_err());
            assert!(
                video
                    .reconfigure_bitrate(MAX_WEBCODECS_BITRATE + 1)
                    .is_err()
            );

            let mk_frame = |fill: u8| VideoFrame {
                time: 0.0,
                width: 16,
                height: 16,
                bgra: vec![fill; 16 * 16 * 4],
                surface: None,
            };
            video
                .encode(
                    mk_frame(10),
                    0,
                    Some(33_333),
                    VideoEncodeOptions { key_frame: true },
                )
                .expect("frame 0");
            video
                .reconfigure_bitrate(1_500_000)
                .expect("reconfigure video 1.5M");
            assert_eq!(video.configured_bitrate(), Some(1_500_000));
            assert_eq!(video.bitrate_reconfigurations(), 1);
            video
                .encode(
                    mk_frame(20),
                    33_333,
                    Some(33_333),
                    VideoEncodeOptions::default(),
                )
                .expect("frame 1");
            video
                .reconfigure_bitrate(300_000)
                .expect("reconfigure video 300k");
            assert_eq!(video.configured_bitrate(), Some(300_000));
            assert_eq!(video.bitrate_reconfigurations(), 2);
            video
                .encode(
                    mk_frame(30),
                    66_666,
                    Some(33_333),
                    VideoEncodeOptions::default(),
                )
                .expect("frame 2");
            let vtok = video.flush().expect("flush video");
            video
                .wait_flush(vtok, std::time::Duration::from_secs(2))
                .expect("wait video flush");
            let vpkts = video.drain_packets();
            assert_eq!(vpkts.len(), 3);
            assert_eq!(*obs_v.lock().unwrap(), vec![500_000, 1_500_000, 300_000]);
            video.reset().expect("reset video");
            assert_eq!(video.configured_bitrate(), None);
            assert!(video.reconfigure_bitrate(800_000).is_err());
            video.close();
            assert!(video.reconfigure_bitrate(800_000).is_err());

            // audio host: rejects unconfigured, zero, and over-limit bitrates
            let audio = AudioEncoderHost::new(enc, None);
            assert!(audio.reconfigure_bitrate(128_000).is_err());
            let mut acfg = AudioEncoderConfig::new("mp4a.40.2", 48_000, 2);
            acfg.bitrate = Some(64_000);
            audio.configure(acfg).expect("configure audio");
            assert_eq!(audio.configured_bitrate(), Some(64_000));
            assert!(audio.reconfigure_bitrate(0).is_err());
            assert!(
                audio
                    .reconfigure_bitrate(MAX_WEBCODECS_AUDIO_BITRATE + 1)
                    .is_err()
            );

            let mk_audio =
                |ts: i64| DecodedAudioData::from_interleaved(ts, 48_000, 2, vec![0.25; 256]);
            audio.encode(mk_audio(0)).expect("audio 0");
            audio
                .reconfigure_bitrate(192_000)
                .expect("reconfigure audio 192k");
            assert_eq!(audio.configured_bitrate(), Some(192_000));
            assert_eq!(audio.bitrate_reconfigurations(), 1);
            audio.encode(mk_audio(20_000)).expect("audio 1");
            audio
                .reconfigure_bitrate(96_000)
                .expect("reconfigure audio 96k");
            assert_eq!(audio.configured_bitrate(), Some(96_000));
            assert_eq!(audio.bitrate_reconfigurations(), 2);
            audio.encode(mk_audio(40_000)).expect("audio 2");
            let atok = audio.flush().expect("flush audio");
            audio
                .wait_flush(atok, std::time::Duration::from_secs(2))
                .expect("wait audio flush");
            let apkts = audio.drain_packets();
            assert_eq!(apkts.len(), 3);
            assert_eq!(*obs_a.lock().unwrap(), vec![64_000, 192_000, 96_000]);
            audio.reset().expect("reset audio");
            assert_eq!(audio.configured_bitrate(), None);
            assert!(audio.reconfigure_bitrate(128_000).is_err());
            audio.close();
            assert!(audio.reconfigure_bitrate(128_000).is_err());
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_mp4_h264_aac_and_bframe_ctts_roundtrip() {
        // annex-b h264 sps (profile 0x42, compat 0xe0, level 0x1e) + pps + idr slice
        let sps = vec![0x67, 0x42, 0xE0, 0x1E, 0x8D, 0x68, 0x05, 0x00];
        let pps = vec![0x68, 0xCE, 0x3C, 0x80];
        let idr = vec![0x65, 0x88, 0x84, 0x21, 0xA0];
        let p_slice = vec![0x41, 0x9A, 0x22, 0x33];
        let b_slice = vec![0x01, 0x9E, 0x44, 0x55];

        let mut key_annexb = Vec::new();
        for nalu in [&sps, &pps, &idr] {
            key_annexb.extend_from_slice(&[0, 0, 0, 1]);
            key_annexb.extend_from_slice(nalu);
        }
        let mut p_annexb = vec![0, 0, 1];
        p_annexb.extend_from_slice(&p_slice);
        let mut b_annexb = vec![0, 0, 0, 1];
        b_annexb.extend_from_slice(&b_slice);

        // 7-byte adts header for aac-lc 48 khz stereo wrapping a 6-byte raw aac access unit
        let raw_aac = [0x21u8, 0x10, 0x04, 0x60, 0x8C, 0x1C];
        let frame_len = 7 + raw_aac.len();
        let mut adts_pkt = vec![
            0xFF,
            0xF1,
            0x4C, // profile=1 (aac-lc), freq_idx=3 (48khz), ch_msb=0
            0x80 | ((frame_len >> 11) as u8 & 0x03), // ch=2
            ((frame_len >> 3) & 0xFF) as u8,
            (((frame_len & 0x07) as u8) << 5) | 0x1F,
            0xFC,
        ];
        adts_pkt.extend_from_slice(&raw_aac);

        let mut mux = MediaSource::mp4_muxer();
        let mut vcfg = VideoDecoderConfig::new("avc1.42e01e");
        vcfg.coded_width = Some(320);
        vcfg.coded_height = Some(180);
        // decode order: i(pts=0), p(pts=66667), b(pts=33333) to exercise signed and unsigned ctts
        mux.write_video_packet(&EncodedVideoPacket {
            chunk: EncodedVideoChunk {
                kind: EncodedChunkKind::Key,
                timestamp_us: 0,
                duration_us: Some(33_333),
                data: MediaBytes::from(key_annexb),
            },
            decoder_config: Some(vcfg),
        })
        .expect("write h264 key");
        mux.write_video_packet(&EncodedVideoPacket {
            chunk: EncodedVideoChunk {
                kind: EncodedChunkKind::Delta,
                timestamp_us: 66_667,
                duration_us: Some(33_333),
                data: MediaBytes::from(p_annexb),
            },
            decoder_config: None,
        })
        .expect("write h264 p");
        mux.write_video_packet(&EncodedVideoPacket {
            chunk: EncodedVideoChunk {
                kind: EncodedChunkKind::Delta,
                timestamp_us: 33_333,
                duration_us: Some(33_333),
                data: MediaBytes::from(b_annexb),
            },
            decoder_config: None,
        })
        .expect("write h264 b");

        let acfg = AudioDecoderConfig::new("mp4a.40.2", 48_000, 2);
        for i in 0..4i64 {
            mux.write_audio_packet(&EncodedAudioPacket {
                chunk: EncodedAudioChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: i * 21_333,
                    duration_us: Some(21_333),
                    data: MediaBytes::from(adts_pkt.clone()),
                },
                decoder_config: (i == 0).then(|| acfg.clone()),
            })
            .expect("write aac packet");
        }

        let mp4 = mux.finish().expect("finish mp4");
        // fast-start places ftyp, moov, mdat in order
        let boxes = iter_mp4_boxes(&mp4).expect("top boxes");
        assert_eq!(boxes.len(), 3);
        assert_eq!(&boxes[0].tag, b"ftyp");
        assert_eq!(&boxes[1].tag, b"moov");
        assert_eq!(&boxes[2].tag, b"mdat");

        let demuxed = MediaSource::demux_bytes(&mp4).expect("demux mp4");
        assert_eq!(demuxed.container, ContainerKind::Mp4);
        assert_eq!(demuxed.mime_type, "video/mp4");
        let dv = demuxed.video_config.expect("video config");
        assert_eq!(dv.codec, "avc1.42e01e");
        assert_eq!((dv.coded_width, dv.coded_height), (Some(320), Some(180)));
        let avcc = dv.description.expect("avcc extracted from annex-b");
        assert_eq!(avcc[0], 1);
        assert_eq!(&avcc[1..4], &[0x42, 0xE0, 0x1E]);

        assert_eq!(demuxed.video_chunks.len(), 3);
        assert_eq!(demuxed.video_chunks[0].kind, EncodedChunkKind::Key);
        assert_eq!(demuxed.video_chunks[1].kind, EncodedChunkKind::Delta);
        assert_eq!(demuxed.video_chunks[2].kind, EncodedChunkKind::Delta);
        assert_eq!(demuxed.video_chunks[0].timestamp_us, 0);
        assert!((demuxed.video_chunks[1].timestamp_us - 66_667).abs() <= 50);
        assert!((demuxed.video_chunks[2].timestamp_us - 33_333).abs() <= 50);
        // idr nalu converted to 4-byte length-prefixed avcc payload
        let expected_idr: Vec<u8> = (idr.len() as u32)
            .to_be_bytes()
            .into_iter()
            .chain(idr.iter().copied())
            .collect();
        assert_eq!(&*demuxed.video_chunks[0].data, expected_idr.as_slice());

        let da = demuxed.audio_config.expect("audio config");
        assert_eq!(da.codec, "mp4a.40.2");
        assert_eq!((da.sample_rate, da.number_of_channels), (48_000, 2));
        assert_eq!(da.description.as_deref(), Some(&[0x11u8, 0x90][..]));
        assert_eq!(demuxed.audio_chunks.len(), 4);
        // adts header stripped so sample holds raw aac payload
        assert_eq!(&*demuxed.audio_chunks[0].data, &raw_aac);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_mp4_hevc_and_opus_roundtrip() {
        let mut mux = MediaSource::mp4_muxer();
        let vps = vec![0x40, 0x01, 0x0C, 0x01];
        let sps = vec![0x42, 0x01, 0x01, 0x01];
        let pps = vec![0x44, 0x01, 0xC1, 0x73];
        let idr = vec![0x26, 0x01, 0xAF, 0x11];
        let mut hevc_key = Vec::new();
        for nalu in [&vps, &sps, &pps, &idr] {
            hevc_key.extend_from_slice(&[0, 0, 0, 1]);
            hevc_key.extend_from_slice(nalu);
        }
        let mut vcfg = VideoDecoderConfig::new("hvc1.1.6.L93.B0");
        vcfg.coded_width = Some(128);
        vcfg.coded_height = Some(72);
        mux.write_video_packet(&EncodedVideoPacket {
            chunk: EncodedVideoChunk {
                kind: EncodedChunkKind::Key,
                timestamp_us: 0,
                duration_us: Some(40_000),
                data: MediaBytes::from(hevc_key),
            },
            decoder_config: Some(vcfg),
        })
        .expect("write hevc");
        mux.write_audio_packet(&EncodedAudioPacket {
            chunk: EncodedAudioChunk {
                kind: EncodedChunkKind::Key,
                timestamp_us: 0,
                duration_us: Some(20_000),
                data: MediaBytes::from(vec![0xF8, 0xFF, 0xFE]),
            },
            decoder_config: Some(AudioDecoderConfig::new("opus", 48_000, 2)),
        })
        .expect("write opus");

        let bytes = mux.finish().expect("finish hevc+opus mp4");
        let demuxed = MediaSource::demux_bytes(&bytes).expect("demux hevc+opus mp4");
        let dv = demuxed.video_config.expect("hevc cfg");
        assert_eq!(MediaCodec::from_rfc6381(&dv.codec), Some(MediaCodec::Hevc));
        assert!(
            dv.description
                .as_deref()
                .is_some_and(|d| d.len() >= 23 && d[0] == 1)
        );
        let da = demuxed.audio_config.expect("opus cfg");
        assert_eq!(da.codec, "opus");
        assert!(
            da.description
                .as_deref()
                .is_some_and(|d| d.len() >= 19 && d.starts_with(b"OpusHead"))
        );
        assert_eq!(&*demuxed.audio_chunks[0].data, &[0xF8, 0xFF, 0xFE]);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_webm_multicluster_and_wav_roundtrip() {
        // webm vp9 + opus spanning 40 seconds to force multi-cluster splitting
        let mut webm = MediaSource::webm_muxer();
        let mut vcfg = VideoDecoderConfig::new("vp09.00.10.08");
        vcfg.coded_width = Some(160);
        vcfg.coded_height = Some(90);
        webm.write_video_packet(&EncodedVideoPacket {
            chunk: EncodedVideoChunk {
                kind: EncodedChunkKind::Key,
                timestamp_us: 0,
                duration_us: Some(33_000),
                data: MediaBytes::from(vec![0x82, 0x49, 0x83, 0x42]),
            },
            decoder_config: Some(vcfg),
        })
        .expect("vp9 key 0");
        webm.write_video_packet(&EncodedVideoPacket {
            chunk: EncodedVideoChunk {
                kind: EncodedChunkKind::Delta,
                timestamp_us: 33_000,
                duration_us: Some(33_000),
                data: MediaBytes::from(vec![0x86, 0x01, 0x02]),
            },
            decoder_config: None,
        })
        .expect("vp9 delta");
        webm.write_video_packet(&EncodedVideoPacket {
            chunk: EncodedVideoChunk {
                kind: EncodedChunkKind::Key,
                timestamp_us: 40_000_000,
                duration_us: Some(33_000),
                data: MediaBytes::from(vec![0x82, 0x49, 0x83, 0x43]),
            },
            decoder_config: None,
        })
        .expect("vp9 key at 40s");
        webm.write_audio_packet(&EncodedAudioPacket {
            chunk: EncodedAudioChunk {
                kind: EncodedChunkKind::Key,
                timestamp_us: 20_000,
                duration_us: Some(20_000),
                data: MediaBytes::from(vec![0xFC, 0xAA, 0xBB]),
            },
            decoder_config: Some(AudioDecoderConfig::new("opus", 48_000, 2)),
        })
        .expect("opus pkt");

        let bytes = webm.finish().expect("finish webm");
        let demuxed = MediaSource::demux_bytes(&bytes).expect("demux webm");
        assert_eq!(demuxed.container, ContainerKind::Webm);
        let dv = demuxed.video_config.expect("vp9 cfg");
        assert_eq!(MediaCodec::from_rfc6381(&dv.codec), Some(MediaCodec::Vp9));
        assert_eq!((dv.coded_width, dv.coded_height), (Some(160), Some(90)));
        assert_eq!(demuxed.video_chunks.len(), 3);
        assert_eq!(demuxed.video_chunks[0].kind, EncodedChunkKind::Key);
        assert_eq!(demuxed.video_chunks[1].kind, EncodedChunkKind::Delta);
        assert_eq!(demuxed.video_chunks[2].timestamp_us, 40_000_000);
        assert_eq!(&*demuxed.video_chunks[2].data, &[0x82, 0x49, 0x83, 0x43]);
        let da = demuxed.audio_config.expect("opus cfg");
        assert_eq!(da.codec, "opus");
        assert!(
            da.description
                .as_deref()
                .is_some_and(|d| d.starts_with(b"OpusHead"))
        );
        assert_eq!(demuxed.audio_chunks.len(), 1);
        assert_eq!(demuxed.audio_chunks[0].timestamp_us, 20_000);

        // wav pcm16 and float32 round-trip through both container demuxer and audio decode
        let stereo = vec![0.0f32, 0.5, -0.5, 0.25, 0.75, -0.25];
        let mut wav16 = MediaSource::wav_muxer(48_000, 2, false).expect("wav16");
        wav16.write_interleaved_f32(&stereo).expect("write wav16");
        let w16_bytes = wav16.finish().expect("finish wav16");
        let d16 = MediaSource::demux_bytes(&w16_bytes).expect("demux wav16");
        assert_eq!(d16.container, ContainerKind::Wav);
        let pcm16 = d16.pcm_audio.expect("wav16 pcm");
        assert_eq!(
            (
                pcm16.sample_rate,
                pcm16.number_of_channels,
                pcm16.number_of_frames
            ),
            (48_000, 2, 3)
        );
        for (&a, &b) in stereo.iter().zip(&pcm16.samples) {
            assert!((a - b).abs() < 0.001, "pcm16 mismatch {a} vs {b}");
        }

        let mut wav32 = MediaSource::wav_muxer(48_000, 2, true).expect("wav32");
        wav32.write_interleaved_f32(&stereo).expect("write wav32");
        let w32_bytes = wav32.finish().expect("finish wav32");
        let d32 = MediaSource::demux_bytes(&w32_bytes).expect("demux wav32");
        assert_eq!(d32.pcm_audio.expect("wav32 pcm").samples, stereo);
        let decoded_audio =
            crate::audio::decode(w32_bytes, 48_000, None).expect("audio::decode wav32");
        assert_eq!(decoded_audio.len(), 2);
        assert_eq!(decoded_audio[0], vec![0.0, -0.5, 0.75]);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_media_recorder_state_machine_and_fuzz_safety() {
        assert!(MediaSource::media_recorder("application/octet-stream").is_err());

        let mut rec = MediaSource::media_recorder("video/webm; codecs=\"vp09.00.10.08, opus\"")
            .expect("webm recorder");
        assert_eq!(rec.state(), MediaRecorderState::Inactive);
        assert!(rec.pause().is_err());
        assert!(rec.stop().is_err());

        let mut vcfg = VideoDecoderConfig::new("vp09.00.10.08");
        vcfg.coded_width = Some(64);
        vcfg.coded_height = Some(64);
        let pkt = |ts: i64, key: bool, first: bool| EncodedVideoPacket {
            chunk: EncodedVideoChunk {
                kind: if key {
                    EncodedChunkKind::Key
                } else {
                    EncodedChunkKind::Delta
                },
                timestamp_us: ts,
                duration_us: Some(33_000),
                data: MediaBytes::from(vec![0x82, 0x01, (ts / 1_000) as u8]),
            },
            decoder_config: first.then(|| vcfg.clone()),
        };
        assert!(rec.push_video_packet(&pkt(0, true, true)).is_err());

        rec.start().expect("start recorder");
        assert!(rec.start().is_err());
        rec.push_video_packet(&pkt(0, true, true)).expect("pkt 0");
        rec.push_video_packet(&pkt(33_000, false, false))
            .expect("pkt 1");
        rec.pause().expect("pause");
        assert_eq!(rec.state(), MediaRecorderState::Paused);
        // packets pushed while paused are ignored without advancing recorded count
        rec.push_video_packet(&pkt(500_000, false, false))
            .expect("ignored while paused");
        assert_eq!(rec.video_packet_count(), 2);
        rec.resume().expect("resume");
        // timestamp after 1s pause is rebased smoothly onto timeline
        rec.push_video_packet(&pkt(1_066_000, true, false))
            .expect("pkt 2 after resume");
        assert_eq!(rec.video_packet_count(), 3);
        let recorded = rec.stop().expect("stop recorder");
        assert_eq!(rec.state(), MediaRecorderState::Stopped);
        assert!(rec.stop().is_err());

        let demuxed = MediaSource::demux_bytes(&recorded).expect("demux recorded webm");
        assert_eq!(demuxed.video_chunks.len(), 3);
        assert_eq!(demuxed.video_chunks[0].timestamp_us, 0);
        assert_eq!(demuxed.video_chunks[1].timestamp_us, 33_000);
        assert_eq!(demuxed.video_chunks[2].timestamp_us, 66_000);

        // malformed and truncated container inputs fail cleanly without panicking
        for bad in [
            &b""[..],
            b"RIFF\x10\0\0\0WAVEfmt \x10\0\0\0",
            b"\x1A\x45\xDF\xA3\x01\xFF\xFF",
            b"\x00\x00\x00\x04ftyp",
            b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isom\xFF\xFF\xFF\xFFmoov",
        ] {
            assert!(MediaSource::demux_bytes(bad).is_err());
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_crafted_mp4_many_chunk_stsc_is_linear_time() {
        // craft an mp4 with 60k stco chunks, 60k stsc runs, and stsz count 0 (and another with
        // unsorted stsc) to verify linear stsc/stco parsing and early exit without cpu blowup
        let make_box = |tag: &[u8; 4], body: &[u8]| -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + body.len());
            out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
            out.extend_from_slice(tag);
            out.extend_from_slice(body);
            out
        };
        let mut mdhd = vec![0u8; 24];
        mdhd[12..16].copy_from_slice(&90_000u32.to_be_bytes());
        let mut hdlr = vec![0u8; 24];
        hdlr[8..12].copy_from_slice(b"vide");
        let stsd_entry = vec![0u8; 78];
        let avc1 = make_box(b"avc1", &stsd_entry);
        let mut stsd_body = vec![0u8; 8];
        stsd_body[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_body.extend_from_slice(&avc1);

        let n = 60_000u32;
        let mut stsc_body = Vec::with_capacity(8 + n as usize * 12);
        stsc_body.extend_from_slice(&0u32.to_be_bytes());
        stsc_body.extend_from_slice(&n.to_be_bytes());
        for i in 1..=n {
            stsc_body.extend_from_slice(&i.to_be_bytes());
            stsc_body.extend_from_slice(&1u32.to_be_bytes());
            stsc_body.extend_from_slice(&1u32.to_be_bytes());
        }
        let mut stco_body = Vec::with_capacity(8 + n as usize * 4);
        stco_body.extend_from_slice(&0u32.to_be_bytes());
        stco_body.extend_from_slice(&n.to_be_bytes());
        for _ in 0..n {
            stco_body.extend_from_slice(&0u32.to_be_bytes());
        }
        let stsz_zero = vec![0u8; 12];

        let mut stbl_body = Vec::new();
        stbl_body.extend_from_slice(&make_box(b"stsd", &stsd_body));
        stbl_body.extend_from_slice(&make_box(b"stsc", &stsc_body));
        stbl_body.extend_from_slice(&make_box(b"stco", &stco_body));
        stbl_body.extend_from_slice(&make_box(b"stsz", &stsz_zero));
        let minf = make_box(b"minf", &make_box(b"stbl", &stbl_body));
        let mut mdia_body = Vec::new();
        mdia_body.extend_from_slice(&make_box(b"mdhd", &mdhd));
        mdia_body.extend_from_slice(&make_box(b"hdlr", &hdlr));
        mdia_body.extend_from_slice(&minf);
        let trak = make_box(b"trak", &make_box(b"mdia", &mdia_body));
        let moov = make_box(b"moov", &trak);
        let mut mp4 = make_box(b"ftyp", b"isom\0\0\x02\0isom");
        mp4.extend_from_slice(&moov);

        let started = std::time::Instant::now();
        let parsed = MediaSource::demux_bytes(&mp4).expect("crafted zero-sample mp4 parses");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "mp4 stsc/stco demux took {:?} (expected linear time)",
            started.elapsed()
        );
        assert!(parsed.video_chunks.is_empty());
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn build_synthetic_fmp4_two_fragments() -> Vec<u8> {
        let make_box = |tag: &[u8; 4], body: &[u8]| -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + body.len());
            out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
            out.extend_from_slice(tag);
            out.extend_from_slice(body);
            out
        };
        let make_full = |tag: &[u8; 4], ver: u8, flags: u32, payload: &[u8]| -> Vec<u8> {
            let mut body = Vec::with_capacity(4 + payload.len());
            body.push(ver);
            body.push(((flags >> 16) & 0xFF) as u8);
            body.push(((flags >> 8) & 0xFF) as u8);
            body.push((flags & 0xFF) as u8);
            body.extend_from_slice(payload);
            make_box(tag, &body)
        };

        let ftyp = make_box(b"ftyp", b"iso5\0\0\x02\0iso5iso6mp41");

        // mvhd (timescale 1000, duration 0 because fragments supply real duration)
        let mut mvhd_payload = vec![0u8; 96];
        mvhd_payload[8..12].copy_from_slice(&1000u32.to_be_bytes());
        let mvhd = make_full(b"mvhd", 0, 0, &mvhd_payload);

        // video init trak (track_id = 1, 90 khz, avc1 64x48, empty stbl)
        let mut v_tkhd_p = vec![0u8; 80];
        v_tkhd_p[8..12].copy_from_slice(&1u32.to_be_bytes());
        let v_tkhd = make_full(b"tkhd", 0, 3, &v_tkhd_p);
        let mut v_mdhd_p = vec![0u8; 20];
        v_mdhd_p[8..12].copy_from_slice(&90_000u32.to_be_bytes());
        let v_mdhd = make_full(b"mdhd", 0, 0, &v_mdhd_p);
        let mut v_hdlr_p = vec![0u8; 20];
        v_hdlr_p[4..8].copy_from_slice(b"vide");
        let v_hdlr = make_full(b"hdlr", 0, 0, &v_hdlr_p);
        let mut avc1_body = vec![0u8; 78];
        avc1_body[24..26].copy_from_slice(&64u16.to_be_bytes());
        avc1_body[26..28].copy_from_slice(&48u16.to_be_bytes());
        let avcc = make_box(b"avcC", &[1, 0x64, 0x00, 0x1F, 0xFF, 0xE0, 0x00]);
        avc1_body.extend_from_slice(&avcc);
        let avc1 = make_box(b"avc1", &avc1_body);
        let mut v_stsd_p = Vec::new();
        v_stsd_p.extend_from_slice(&1u32.to_be_bytes());
        v_stsd_p.extend_from_slice(&avc1);
        let mut v_stbl_body = Vec::new();
        v_stbl_body.extend_from_slice(&make_full(b"stsd", 0, 0, &v_stsd_p));
        v_stbl_body.extend_from_slice(&make_full(b"stts", 0, 0, &0u32.to_be_bytes()));
        v_stbl_body.extend_from_slice(&make_full(b"stsc", 0, 0, &0u32.to_be_bytes()));
        v_stbl_body.extend_from_slice(&make_full(b"stsz", 0, 0, &[0u8; 8]));
        v_stbl_body.extend_from_slice(&make_full(b"stco", 0, 0, &0u32.to_be_bytes()));
        let mut v_mdia_body = Vec::new();
        v_mdia_body.extend_from_slice(&v_mdhd);
        v_mdia_body.extend_from_slice(&v_hdlr);
        v_mdia_body.extend_from_slice(&make_box(b"minf", &make_box(b"stbl", &v_stbl_body)));
        let mut v_trak_body = v_tkhd;
        v_trak_body.extend_from_slice(&make_box(b"mdia", &v_mdia_body));
        let v_trak = make_box(b"trak", &v_trak_body);

        // audio init trak (track_id = 2, 48 khz, mp4a stereo, empty stbl)
        let mut a_tkhd_p = vec![0u8; 80];
        a_tkhd_p[8..12].copy_from_slice(&2u32.to_be_bytes());
        let a_tkhd = make_full(b"tkhd", 0, 3, &a_tkhd_p);
        let mut a_mdhd_p = vec![0u8; 20];
        a_mdhd_p[8..12].copy_from_slice(&48_000u32.to_be_bytes());
        let a_mdhd = make_full(b"mdhd", 0, 0, &a_mdhd_p);
        let mut a_hdlr_p = vec![0u8; 20];
        a_hdlr_p[4..8].copy_from_slice(b"soun");
        let a_hdlr = make_full(b"hdlr", 0, 0, &a_hdlr_p);
        let mut mp4a_body = vec![0u8; 28];
        mp4a_body[16..18].copy_from_slice(&2u16.to_be_bytes());
        mp4a_body[24..28].copy_from_slice(&(48_000u32 << 16).to_be_bytes());
        let mp4a = make_box(b"mp4a", &mp4a_body);
        let mut a_stsd_p = Vec::new();
        a_stsd_p.extend_from_slice(&1u32.to_be_bytes());
        a_stsd_p.extend_from_slice(&mp4a);
        let mut a_stbl_body = Vec::new();
        a_stbl_body.extend_from_slice(&make_full(b"stsd", 0, 0, &a_stsd_p));
        a_stbl_body.extend_from_slice(&make_full(b"stts", 0, 0, &0u32.to_be_bytes()));
        a_stbl_body.extend_from_slice(&make_full(b"stsc", 0, 0, &0u32.to_be_bytes()));
        a_stbl_body.extend_from_slice(&make_full(b"stsz", 0, 0, &[0u8; 8]));
        a_stbl_body.extend_from_slice(&make_full(b"stco", 0, 0, &0u32.to_be_bytes()));
        let mut a_mdia_body = Vec::new();
        a_mdia_body.extend_from_slice(&a_mdhd);
        a_mdia_body.extend_from_slice(&a_hdlr);
        a_mdia_body.extend_from_slice(&make_box(b"minf", &make_box(b"stbl", &a_stbl_body)));
        let mut a_trak_body = a_tkhd;
        a_trak_body.extend_from_slice(&make_box(b"mdia", &a_mdia_body));
        let a_trak = make_box(b"trak", &a_trak_body);

        // mvex with trex defaults for video (track 1) and audio (track 2)
        let mut trex1_p = Vec::new();
        trex1_p.extend_from_slice(&1u32.to_be_bytes());
        trex1_p.extend_from_slice(&1u32.to_be_bytes());
        trex1_p.extend_from_slice(&3000u32.to_be_bytes());
        trex1_p.extend_from_slice(&0u32.to_be_bytes());
        trex1_p.extend_from_slice(&0x0101_0000u32.to_be_bytes());
        let mut trex2_p = Vec::new();
        trex2_p.extend_from_slice(&2u32.to_be_bytes());
        trex2_p.extend_from_slice(&1u32.to_be_bytes());
        trex2_p.extend_from_slice(&1024u32.to_be_bytes());
        trex2_p.extend_from_slice(&4u32.to_be_bytes());
        trex2_p.extend_from_slice(&0x0200_0000u32.to_be_bytes());
        let mut mvex_body = make_full(b"trex", 0, 0, &trex1_p);
        mvex_body.extend_from_slice(&make_full(b"trex", 0, 0, &trex2_p));
        let mvex = make_box(b"mvex", &mvex_body);

        let mut moov_body = mvhd;
        moov_body.extend_from_slice(&v_trak);
        moov_body.extend_from_slice(&a_trak);
        moov_body.extend_from_slice(&mvex);
        let moov = make_box(b"moov", &moov_body);

        let mut out = Vec::new();
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&moov);

        // fragment 1: default-base-is-moof, tfdt v1 = 0, trun v1 with signed b-frame cts offsets
        // gop 1 decode order: i(dts=0,cts=0->pts=0), p(dts=3000,cts=+6000->pts=9000),
        // b1(dts=6000,cts=-3000->pts=3000), b2(dts=9000,cts=-3000->pts=6000)
        let f1_v_payloads: [&[u8]; 4] = [b"I1_KEY", b"P1_REF", b"B1_NEG", b"B2_NEG"];
        let f1_a_payloads: [&[u8]; 2] = [b"AUD0", b"AUD1"];
        let mut f1_mdat_body = Vec::new();
        for p in f1_v_payloads {
            f1_mdat_body.extend_from_slice(p);
        }
        let f1_audio_rel = f1_mdat_body.len() as i32;
        for p in f1_a_payloads {
            f1_mdat_body.extend_from_slice(p);
        }

        let build_f1_moof = |v_data_off: i32, a_data_off: i32| -> Vec<u8> {
            let mfhd = make_full(b"mfhd", 0, 0, &1u32.to_be_bytes());
            // video traf: default-base-is-moof (0x020000)
            let v_tfhd = make_full(b"tfhd", 0, 0x02_0000, &1u32.to_be_bytes());
            let v_tfdt = make_full(b"tfdt", 1, 0, &0u64.to_be_bytes());
            // trun v1: data_offset(0x1) | first_sample_flags(0x4) | size(0x200) | cts(0x800)
            let mut v_trun_p = Vec::new();
            v_trun_p.extend_from_slice(&4u32.to_be_bytes());
            v_trun_p.extend_from_slice(&v_data_off.to_be_bytes());
            v_trun_p.extend_from_slice(&0x0200_0000u32.to_be_bytes());
            let cts_vals: [i32; 4] = [0, 6000, -3000, -3000];
            for (p, &cts) in f1_v_payloads.iter().zip(&cts_vals) {
                v_trun_p.extend_from_slice(&(p.len() as u32).to_be_bytes());
                v_trun_p.extend_from_slice(&cts.to_be_bytes());
            }
            let v_trun = make_full(b"trun", 1, 0x00_0A05, &v_trun_p);
            let mut v_traf_body = v_tfhd;
            v_traf_body.extend_from_slice(&v_tfdt);
            v_traf_body.extend_from_slice(&v_trun);
            let v_traf = make_box(b"traf", &v_traf_body);

            // audio traf: inherits default dur=1024 and size=4 from trex
            let a_tfhd = make_full(b"tfhd", 0, 0x02_0000, &2u32.to_be_bytes());
            let a_tfdt = make_full(b"tfdt", 0, 0, &0u32.to_be_bytes());
            let mut a_trun_p = Vec::new();
            a_trun_p.extend_from_slice(&2u32.to_be_bytes());
            a_trun_p.extend_from_slice(&a_data_off.to_be_bytes());
            let a_trun = make_full(b"trun", 0, 0x00_0001, &a_trun_p);
            let mut a_traf_body = a_tfhd;
            a_traf_body.extend_from_slice(&a_tfdt);
            a_traf_body.extend_from_slice(&a_trun);
            let a_traf = make_box(b"traf", &a_traf_body);

            let mut moof_body = mfhd;
            moof_body.extend_from_slice(&v_traf);
            moof_body.extend_from_slice(&a_traf);
            make_box(b"moof", &moof_body)
        };
        let f1_moof_len = build_f1_moof(0, 0).len() as i32;
        let f1_moof = build_f1_moof(f1_moof_len + 8, f1_moof_len + 8 + f1_audio_rel);
        out.extend_from_slice(&f1_moof);
        out.extend_from_slice(&make_box(b"mdat", &f1_mdat_body));

        // fragment 2: explicit base-data-offset (0x01) pointing directly at mdat payload,
        // tfdt v0 = 12000 ticks, trun v0 with unsigned positive cts offsets and per-sample flags
        let f2_v_payloads: [&[u8]; 3] = [b"I2_KEY", b"P2_REF", b"B3_POS"];
        let mut f2_mdat_body = Vec::new();
        for p in f2_v_payloads {
            f2_mdat_body.extend_from_slice(p);
        }
        let build_f2_moof = |base_off: u64| -> Vec<u8> {
            let mfhd = make_full(b"mfhd", 0, 0, &2u32.to_be_bytes());
            // tfhd: base-data-offset (0x01) + default-sample-duration (0x08)
            let mut tfhd_p = Vec::new();
            tfhd_p.extend_from_slice(&1u32.to_be_bytes());
            tfhd_p.extend_from_slice(&base_off.to_be_bytes());
            tfhd_p.extend_from_slice(&3000u32.to_be_bytes());
            let tfhd = make_full(b"tfhd", 0, 0x00_0009, &tfhd_p);
            let tfdt = make_full(b"tfdt", 0, 0, &12_000u32.to_be_bytes());
            // trun v0: size(0x200) | flags(0x400) | cts(0x800)
            let mut trun_p = Vec::new();
            trun_p.extend_from_slice(&3u32.to_be_bytes());
            let specs: [(&[u8], u32, u32); 3] = [
                (f2_v_payloads[0], 0x0200_0000, 0),
                (f2_v_payloads[1], 0x0101_0000, 3000),
                (f2_v_payloads[2], 0x0101_0000, 0),
            ];
            for &(p, fl, cts) in &specs {
                trun_p.extend_from_slice(&(p.len() as u32).to_be_bytes());
                trun_p.extend_from_slice(&fl.to_be_bytes());
                trun_p.extend_from_slice(&cts.to_be_bytes());
            }
            let trun = make_full(b"trun", 0, 0x00_0E00, &trun_p);
            let mut traf_body = tfhd;
            traf_body.extend_from_slice(&tfdt);
            traf_body.extend_from_slice(&trun);
            let mut moof_body = mfhd;
            moof_body.extend_from_slice(&make_box(b"traf", &traf_body));
            make_box(b"moof", &moof_body)
        };
        let f2_start = out.len() as u64;
        let f2_moof_len = build_f2_moof(0).len() as u64;
        let f2_moof = build_f2_moof(f2_start + f2_moof_len + 8);
        out.extend_from_slice(&f2_moof);
        out.extend_from_slice(&make_box(b"mdat", &f2_mdat_body));
        out
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_fmp4_multi_fragment_bframe_ctts_and_keyframe_seek() {
        let fmp4 = build_synthetic_fmp4_two_fragments();
        let demuxed = ContainerDemuxer::demux(&fmp4).expect("demux fragmented fmp4");
        assert_eq!(demuxed.container, ContainerKind::Mp4);
        assert_eq!(demuxed.video_chunks.len(), 7);
        assert_eq!(demuxed.audio_chunks.len(), 2);

        // verify gop 1 signed negative cts b-frames and gop 2 unsigned cts offsets
        let expected_pts = [
            0i64,    // i1: dts 0 + 0
            100_000, // p1: dts 3000 + 6000 = 9000 ticks @ 90 khz = 100 ms
            33_333,  // b1: dts 6000 - 3000 = 3000 ticks = 33.333 ms
            66_667,  // b2: dts 9000 - 3000 = 6000 ticks = 66.667 ms
            133_333, // i2: dts 12000 + 0
            200_000, // p2: dts 15000 + 3000 = 18000 ticks = 200 ms
            200_000, // b3: dts 18000 + 0
        ];
        let expected_keys = [true, false, false, false, true, false, false];
        for (i, chunk) in demuxed.video_chunks.iter().enumerate() {
            assert_eq!(chunk.timestamp_us, expected_pts[i], "video pts[{i}]");
            assert_eq!(
                chunk.kind == EncodedChunkKind::Key,
                expected_keys[i],
                "video key[{i}]"
            );
        }
        assert_eq!(&*demuxed.video_chunks[0].data, b"I1_KEY");
        assert_eq!(&*demuxed.video_chunks[2].data, b"B1_NEG");
        assert_eq!(&*demuxed.video_chunks[4].data, b"I2_KEY");
        assert_eq!(&*demuxed.audio_chunks[0].data, b"AUD0");
        assert_eq!(&*demuxed.audio_chunks[1].data, b"AUD1");
        assert_eq!(demuxed.audio_chunks[0].timestamp_us, 0);
        assert_eq!(demuxed.audio_chunks[1].timestamp_us, 21_333);

        // keyframe seek accuracy across b-frame reordered timestamps
        assert_eq!(demuxed.seek_video_keyframe_index(-50_000), Some(0));
        assert_eq!(demuxed.seek_video_keyframe_index(0), Some(0));
        assert_eq!(demuxed.seek_video_keyframe_index(33_333), Some(0));
        assert_eq!(demuxed.seek_video_keyframe_index(133_332), Some(0));
        assert_eq!(demuxed.seek_video_keyframe_index(133_333), Some(4));
        assert_eq!(demuxed.seek_video_keyframe_index(199_999), Some(4));
        assert_eq!(demuxed.seek_video_keyframe_index(500_000), Some(4));
        assert_eq!(demuxed.seek_audio_chunk_index(0), Some(0));
        assert_eq!(demuxed.seek_audio_chunk_index(21_333), Some(1));
        assert_eq!(demuxed.seek_audio_chunk_index(100_000), Some(1));

        // also verify muxed mp4 with signed ctts v1 b-frame reordering seeks accurately
        let mut mux = MediaSource::mp4_muxer();
        mux.add_video_track(MediaCodec::H264, 32, 32, None).unwrap();
        let b_gop = [
            (
                0i64,
                true,
                b"\x00\x00\x00\x01\x67\x42\xe0\x1e\x00\x00\x00\x01\x68\xce\x3c\x80\x00\x00\x00\x01\x65key0".as_slice(),
            ),
            (100_000, false, b"\x00\x00\x00\x01\x41p100"),
            (33_333, false, b"\x00\x00\x00\x01\x41b033"),
            (66_666, false, b"\x00\x00\x00\x01\x41b066"),
            (133_333, true, b"\x00\x00\x00\x01\x65key1"),
            (166_666, false, b"\x00\x00\x00\x01\x41p166"),
        ];
        for &(ts, key, nal) in &b_gop {
            mux.write_video_packet(&EncodedVideoPacket {
                chunk: EncodedVideoChunk {
                    kind: if key {
                        EncodedChunkKind::Key
                    } else {
                        EncodedChunkKind::Delta
                    },
                    timestamp_us: ts,
                    duration_us: Some(33_333),
                    data: MediaBytes::from(nal.to_vec()),
                },
                decoder_config: None,
            })
            .unwrap();
        }
        let mp4_bytes = mux.finish().unwrap();
        let parsed = ContainerDemuxer::demux(&mp4_bytes).expect("demux ctts v1 mp4");
        assert_eq!(parsed.video_chunks.len(), 6);
        assert_eq!(parsed.seek_video_keyframe_index(66_666), Some(0));
        assert_eq!(parsed.seek_video_keyframe_index(133_333), Some(4));
        assert_eq!(parsed.seek_video_keyframe_index(200_000), Some(4));
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_mp4_fmp4_and_ebml_truncation_and_corrupt_fuzz_resilience() {
        let valid_fmp4 = build_synthetic_fmp4_two_fragments();
        let mut webm = MediaSource::webm_muxer();
        webm.add_video_track(MediaCodec::Vp9, 32, 32, None).unwrap();
        webm.add_audio_track(MediaCodec::Opus, 48_000, 2, None)
            .unwrap();
        webm.write_video_packet(&EncodedVideoPacket {
            chunk: EncodedVideoChunk {
                kind: EncodedChunkKind::Key,
                timestamp_us: 0,
                duration_us: Some(33_000),
                data: MediaBytes::from(vec![0x82, 0x49, 0x83, 0x42, 0x00]),
            },
            decoder_config: None,
        })
        .unwrap();
        webm.write_audio_packet(&EncodedAudioPacket {
            chunk: EncodedAudioChunk {
                kind: EncodedChunkKind::Key,
                timestamp_us: 0,
                duration_us: Some(20_000),
                data: MediaBytes::from(vec![0xF8, 0xFF, 0xFE]),
            },
            decoder_config: None,
        })
        .unwrap();
        let valid_webm = webm.finish().unwrap();

        // systematic prefix truncation across both valid fmp4 and valid webm must never panic
        for seed_buf in [&valid_fmp4, &valid_webm] {
            let mut cut = 0usize;
            while cut < seed_buf.len() {
                let _ = ContainerDemuxer::demux(&seed_buf[..cut]);
                cut += if cut < 64 { 1 } else { 7 };
            }
        }

        // deterministic xorshift64 byte-flip and splice mutations on fmp4 and webm
        let mut rng = 0xD1B5_4A32_D192_ED03u64;
        let mut next_u64 = || -> u64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for seed_buf in [&valid_fmp4, &valid_webm] {
            for _ in 0..160 {
                let mut mutated = seed_buf.clone();
                let flips = (next_u64() % 6) as usize + 1;
                for _ in 0..flips {
                    let idx = (next_u64() as usize) % mutated.len();
                    mutated[idx] ^= ((next_u64() & 0xFF) as u8).max(1);
                }
                let _ = ContainerDemuxer::demux(&mutated);
            }
        }

        // adversarial edge payloads: huge trun sample count, negative trun data_offset underflow,
        // huge ebml vint, zero ebml vint, and unknown-size truncated ebml cluster
        let adversarial: [&[u8]; 7] = [
            // zero ebml id / zero vint
            b"\x1A\x45\xDF\xA3\x00\x00\x00\x00",
            // 8-byte unknown-size ebml segment with truncated simpleblock
            b"\x1A\x45\xDF\xA3\x84\x42\x82\x80\x18\x53\x80\x67\x01\xFF\xFF\xFF\xFF\xFF\xFF\xFF\x1F\x43\xB6\x75\x84\xA3\x82\x81\x00",
            // ebml 8-byte vint claiming exabytes
            b"\x1A\x45\xDF\xA3\x01\x7F\xFF\xFF\xFF\xFF\xFF\xFF",
            // mp4 largesize box claiming max u64 length
            b"\x00\x00\x00\x01moov\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF",
            // mp4 box size < 8
            b"\x00\x00\x00\x07moov\x00\x00\x00\x00",
            // fmp4 with moof before moov and no moov at all
            b"\x00\x00\x00\x10moof\x00\x00\x00\x08traf",
            // wav claiming giant chunk size
            b"RIFF\xFF\xFF\xFF\xFFWAVEfmt \xFF\xFF\xFF\x7F",
        ];
        for payload in adversarial {
            assert!(
                ContainerDemuxer::demux(payload).is_err(),
                "adversarial payload must fail cleanly"
            );
        }

        // craft an fmp4 whose trun claims max u32 samples to guarantee oom-free rejection
        let mut huge_trun_fmp4 = valid_fmp4.clone();
        if let Some(pos) = huge_trun_fmp4.windows(4).position(|w| w == b"trun") {
            let count_at = pos + 8;
            huge_trun_fmp4[count_at..count_at + 4].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
            assert!(ContainerDemuxer::demux(&huge_trun_fmp4).is_err());
        }
        // craft an fmp4 whose trun data_offset underflows base_data_offset
        let mut neg_off_fmp4 = valid_fmp4;
        if let Some(pos) = neg_off_fmp4.windows(4).position(|w| w == b"trun") {
            let off_at = pos + 12;
            neg_off_fmp4[off_at..off_at + 4].copy_from_slice(&i32::MIN.to_be_bytes());
            assert!(ContainerDemuxer::demux(&neg_off_fmp4).is_err());
        }
    }

    #[test]
    fn flushed_recorder_pieces_join_into_the_file_written_at_once() {
        let mut config = VideoDecoderConfig::new("vp09.00.10.08");
        config.coded_width = Some(64);
        config.coded_height = Some(64);
        let video = |at: i64, first: bool| EncodedVideoPacket {
            chunk: EncodedVideoChunk {
                kind: if at % 120_000 == 0 {
                    EncodedChunkKind::Key
                } else {
                    EncodedChunkKind::Delta
                },
                timestamp_us: at,
                duration_us: Some(40_000),
                data: MediaBytes::from(vec![0x82, (at / 40_000) as u8]),
            },
            decoder_config: first.then(|| config.clone()),
        };
        let audio = |at: i64, first: bool| EncodedAudioPacket {
            chunk: EncodedAudioChunk {
                kind: EncodedChunkKind::Key,
                timestamp_us: at,
                duration_us: Some(20_000),
                data: MediaBytes::from(vec![0xFC, (at / 20_000) as u8, 7]),
            },
            decoder_config: first.then(|| AudioDecoderConfig::new("opus", 48_000, 2)),
        };
        for mime in ["video/mp4; codecs=vp9,opus", "video/webm; codecs=vp9,opus"] {
            let record = |piecewise: bool| {
                let mut host = MediaSource::media_recorder(mime).expect(mime);
                host.start().expect("start");
                let mut file = Vec::new();
                for step in 0..9 {
                    let at = step * 40_000;
                    host.push_video_packet(&video(at, step == 0))
                        .expect("video");
                    for half in [at, at + 20_000] {
                        host.push_audio_packet(&audio(half, half == 0))
                            .expect("audio");
                    }
                    if piecewise && step % 4 == 3 {
                        let piece = host.flush().expect("flush");
                        assert!(!piece.is_empty());
                        file.extend_from_slice(&piece);
                        if step == 3 {
                            MediaSource::demux_bytes(&file).expect("the first piece plays alone");
                        }
                    }
                }
                file.extend_from_slice(&host.stop().expect("stop"));
                MediaSource::demux_bytes(&file).expect(mime)
            };
            let (whole, joined) = (record(false), record(true));
            assert_eq!(joined.container, whole.container);
            assert_eq!(joined.video_chunks.len(), 9, "{mime}");
            assert_eq!(joined.audio_chunks.len(), 18, "{mime}");
            for (a, b) in joined.video_chunks.iter().zip(&whole.video_chunks) {
                assert_eq!(
                    (a.kind, a.timestamp_us, &*a.data),
                    (b.kind, b.timestamp_us, &*b.data),
                    "{mime}"
                );
            }
            for (a, b) in joined.audio_chunks.iter().zip(&whole.audio_chunks) {
                assert_eq!((a.timestamp_us, &*a.data), (b.timestamp_us, &*b.data));
            }
        }

        let tone: Vec<f32> = (0..200).map(|i| i as f32 / 400.0).collect();
        let mut host = MediaSource::media_recorder("audio/wav").expect("wav");
        host.start().expect("start");
        let mut file = host.flush().expect("nothing yet");
        assert!(file.is_empty());
        for part in tone.chunks(100) {
            host.push_pcm_audio(&DecodedAudioData::from_interleaved(
                0,
                8_000,
                2,
                part.to_vec(),
            ))
            .expect("push");
            file.extend_from_slice(&host.flush().expect("flush"));
        }
        file.extend_from_slice(&host.stop().expect("stop"));
        let pcm = MediaSource::demux_bytes(&file).expect("wav").pcm_audio;
        assert_eq!(pcm.expect("pcm").number_of_frames, 100);
    }

    #[test]
    fn media_recorder_mp4_webm_wav_mux_demux_and_fuzz_safety() {
        assert_mp4_h264_aac_and_bframe_ctts_roundtrip();
        assert_mp4_hevc_and_opus_roundtrip();
        assert_webm_multicluster_and_wav_roundtrip();
        assert_media_recorder_state_machine_and_fuzz_safety();
        assert_crafted_mp4_many_chunk_stsc_is_linear_time();
        assert_fmp4_multi_fragment_bframe_ctts_and_keyframe_seek();
        assert_mp4_fmp4_and_ebml_truncation_and_corrupt_fuzz_resilience();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn spawn_range_http_server(
        body: Vec<u8>,
        etag: &'static str,
        content_type: &'static str,
    ) -> (
        std::net::SocketAddr,
        Arc<AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback range server");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = stop.clone();

        let handle = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Acquire) {
                let Ok((mut sock, _)) = listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    continue;
                };
                let _ = sock.set_nonblocking(false);
                let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 1024];
                while let Ok(n) = sock.read(&mut tmp) {
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                    if req_buf.windows(4).any(|w| w == b"\r\n\r\n") || req_buf.len() > 16384 {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&req_buf);
                let mut range_hdr = None;
                let mut if_range_hdr = None;
                for line in text.split("\r\n").skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("range") {
                            range_hdr = Some(v.trim().to_string());
                        } else if k.trim().eq_ignore_ascii_case("if-range") {
                            if_range_hdr = Some(v.trim().to_string());
                        }
                    }
                }
                let if_range_ok = if_range_hdr.as_deref().is_none_or(|v| v == etag);
                if let Some(rh) = range_hdr
                    && if_range_ok
                {
                    match HttpByteRange::parse_request(&rh, body.len() as u64) {
                        Ok(Some((s, e))) => {
                            let slice = &body[s as usize..=e as usize];
                            let cr = HttpContentRange::Satisfied {
                                start: s,
                                end_inclusive: e,
                                total: Some(body.len() as u64),
                            }
                            .to_header_value();
                            let resp = format!(
                                "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nContent-Type: {content_type}\r\nContent-Range: {cr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                slice.len()
                            );
                            let _ = sock.write_all(resp.as_bytes());
                            let _ = sock.write_all(slice);
                        }
                        _ => {
                            let cr = HttpContentRange::Unsatisfied {
                                total: body.len() as u64,
                            }
                            .to_header_value();
                            let resp = format!(
                                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: {cr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = sock.write_all(resp.as_bytes());
                        }
                    }
                } else {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes());
                    let _ = sock.write_all(&body);
                }
            }
        });
        (addr, stop, handle)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_http_range_parsers_and_cache_eviction() {
        assert_eq!(
            MediaSource::format_byte_range(0, 1023).unwrap(),
            "bytes=0-1023"
        );
        assert!(MediaSource::format_byte_range(10, 5).is_err());
        assert_eq!(
            MediaSource::parse_content_range("BYTES 0-511/4096").unwrap(),
            HttpContentRange::Satisfied {
                start: 0,
                end_inclusive: 511,
                total: Some(4096)
            }
        );
        assert_eq!(
            MediaSource::parse_content_range("bytes 100-199/*").unwrap(),
            HttpContentRange::Satisfied {
                start: 100,
                end_inclusive: 199,
                total: None
            }
        );
        assert_eq!(
            MediaSource::parse_content_range("bytes */2048").unwrap(),
            HttpContentRange::Unsatisfied { total: 2048 }
        );
        for bad in [
            "",
            "items 0-1/2",
            "bytes */*",
            "bytes 10-5/20",
            "bytes 0-20/20",
            "bytes 0-5/10 extra",
            "bytes abc-def/10",
        ] {
            assert!(
                MediaSource::parse_content_range(bad).is_err(),
                "must reject malformed Content-Range: {bad}"
            );
        }
        assert_eq!(
            HttpByteRange::parse_request("bytes=0-99", 50).unwrap(),
            Some((0, 49))
        );
        assert_eq!(
            HttpByteRange::parse_request("bytes=40-", 50).unwrap(),
            Some((40, 49))
        );
        assert_eq!(
            HttpByteRange::parse_request("bytes=-10", 50).unwrap(),
            Some((40, 49))
        );
        assert_eq!(
            HttpByteRange::parse_request("bytes=50-60", 50).unwrap(),
            None
        );
        assert_eq!(HttpByteRange::parse_request("bytes=-0", 50).unwrap(), None);

        // sparse buffer coalescing, pinned retention, and farthest-first eviction
        let mut buf = ByteRangeBuffer::new(128, 300);
        buf.set_total_length(2000);
        buf.insert_range(0, &[1u8; 100], true).unwrap();
        buf.insert_range(100, &[2u8; 50], false).unwrap();
        // adjacent spans coalesce and preserve pinned=true
        assert_eq!(buf.buffered_ranges(), vec![(0, 150)]);
        buf.insert_range(500, &[3u8; 100], false).unwrap();
        buf.insert_range(1200, &[4u8; 100], false).unwrap();
        assert_eq!(buf.total_cached_bytes(), 350);
        // evict keeping near offset 1250 -> drops non-pinned 500..600 while preserving pinned 0..150
        buf.evict_to_budget(1250);
        assert_eq!(buf.buffered_ranges(), vec![(0, 150), (1200, 1300)]);
        assert_eq!(buf.read_cached(98, 4).unwrap(), vec![1, 1, 2, 2]);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_non_faststart_mp4_http_206_progressive_seek() {
        // build an mp4 with 8 video frames (2 keyframes at 0us and 400_000us) + large padded samples
        // and move moov to the tail after mdat so opening MUST skip over mdat via HTTP 206
        let mut mux = MediaSource::mp4_muxer();
        let mut vcfg = VideoDecoderConfig::new("avc1.42e01e");
        vcfg.coded_width = Some(160);
        vcfg.coded_height = Some(90);
        vcfg.description = Some(MediaBytes::from(vec![
            1, 0x42, 0xe0, 0x1e, 0xff, 0xe1, 0, 4, 0x67, 0x42, 0xe0, 0x1e, 1, 0, 2, 0x68, 0xce,
        ]));
        let mut acfg = AudioDecoderConfig::new("mp4a.40.2", 48_000, 2);
        acfg.description = Some(MediaBytes::from(vec![0x11, 0x90]));

        for i in 0..8usize {
            let mut frame = vec![0u8; 2048];
            frame[0..4].copy_from_slice(&(2044u32).to_be_bytes());
            frame[4] = if i % 4 == 0 { 0x65 } else { 0x41 };
            frame[5] = i as u8;
            mux.write_video_packet(&EncodedVideoPacket {
                chunk: EncodedVideoChunk {
                    kind: if i % 4 == 0 {
                        EncodedChunkKind::Key
                    } else {
                        EncodedChunkKind::Delta
                    },
                    timestamp_us: (i as i64) * 100_000,
                    duration_us: Some(100_000),
                    data: MediaBytes::from(frame),
                },
                decoder_config: (i == 0).then(|| vcfg.clone()),
            })
            .unwrap();
            mux.write_audio_packet(&EncodedAudioPacket {
                chunk: EncodedAudioChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: (i as i64) * 100_000,
                    duration_us: Some(100_000),
                    data: MediaBytes::from(vec![0xA0 + i as u8; 512]),
                },
                decoder_config: (i == 0).then(|| acfg.clone()),
            })
            .unwrap();
        }
        let faststart_mp4 = mux.finish().expect("finish mp4");
        // reorder [ftyp, moov, mdat] -> [ftyp, mdat, moov] and shift stco chunk offsets accordingly
        let top = iter_mp4_boxes(&faststart_mp4).unwrap();
        let ftyp_slice = &faststart_mp4[top[0].offset..top[1].offset];
        let moov_slice = &faststart_mp4[top[1].offset..top[2].offset];
        let mdat_slice = &faststart_mp4[top[2].offset..];
        let shift = -(moov_slice.len() as i64);
        let mut shifted_moov = moov_slice.to_vec();
        // patch stco chunk offsets in shifted_moov so they point to mdat at ftyp.len()
        let mut scan = 0usize;
        while scan + 12 <= shifted_moov.len() {
            if &shifted_moov[scan + 4..scan + 8] == b"stco" {
                let count = read_be_u32(&shifted_moov, scan + 12).unwrap() as usize;
                for k in 0..count {
                    let at = scan + 16 + k * 4;
                    let old_off = read_be_u32(&shifted_moov, at).unwrap() as i64;
                    let new_off = (old_off + shift) as u32;
                    shifted_moov[at..at + 4].copy_from_slice(&new_off.to_be_bytes());
                }
            }
            scan += 1;
        }
        let mut tail_moov_mp4 = Vec::with_capacity(faststart_mp4.len());
        tail_moov_mp4.extend_from_slice(ftyp_slice);
        tail_moov_mp4.extend_from_slice(mdat_slice);
        tail_moov_mp4.extend_from_slice(&shifted_moov);

        // verify baseline full-file demux accepts the tail-moov mp4
        let baseline = ContainerDemuxer::demux(&tail_moov_mp4).expect("baseline tail-moov demux");
        assert_eq!(baseline.video_chunks.len(), 8);
        assert_eq!(baseline.audio_chunks.len(), 8);

        let (addr, stop, srv) =
            spawn_range_http_server(tail_moov_mp4.clone(), "\"mp4-v1\"", "video/mp4");
        let fetcher = Arc::new(TcpHttpRangeFetcher::new(addr, "127.0.0.1", "/clip.mp4"));
        let mut prog = MediaSource::open_range_demuxer(fetcher, 512).expect("open 206 mp4");
        assert_eq!(prog.container(), ContainerKind::Mp4);
        assert_eq!(
            prog.stream().total_length(),
            Some(tail_moov_mp4.len() as u64)
        );
        assert!(prog.stream().accept_ranges());
        assert_eq!(prog.stream().etag(), Some("\"mp4-v1\""));
        // opening tail-moov mp4 skipped mdat completely: fetched far less than half the file
        let open_bytes = prog.stream().bytes_fetched();
        assert!(
            open_bytes < (tail_moov_mp4.len() as u64) / 2,
            "open should skip mdat: fetched {open_bytes} of {}",
            tail_moov_mp4.len()
        );

        // seek directly to 550ms -> snaps to keyframe 4 (400ms) and fetches only that late window
        assert_eq!(prog.seek_video(550_000), Some(4));
        let v4 = prog.read_next_video_chunk().unwrap().expect("v4");
        assert_eq!(v4.kind, EncodedChunkKind::Key);
        assert_eq!(v4.timestamp_us, 400_000);
        assert_eq!(v4.data, baseline.video_chunks[4].data);
        let v5 = prog.read_next_video_chunk().unwrap().expect("v5");
        assert_eq!(v5.timestamp_us, 500_000);
        assert_eq!(v5.data, baseline.video_chunks[5].data);

        assert_eq!(prog.seek_audio(620_000), Some(6));
        let a6 = prog.read_next_audio_chunk().unwrap().expect("a6");
        assert_eq!(a6.timestamp_us, 600_000);
        assert_eq!(a6.data, baseline.audio_chunks[6].data);

        // buffered_time_ranges reports the fetched 400ms..600ms video span without 0..400ms
        let buffered = prog.buffered_time_ranges();
        assert!(
            buffered.iter().any(|&(s, e)| s <= 400_000 && e >= 600_000),
            "expected 400..600ms buffered, got {buffered:?}"
        );
        assert!(
            prog.stream().bytes_fetched() < tail_moov_mp4.len() as u64,
            "sparse seek must not download entire file"
        );

        stop.store(true, Ordering::Release);
        let _ = srv.join();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_webm_and_wav_http_206_progressive_seek() {
        // 1. multi-cluster webm over real HTTP 206 (40s spacing creates 3 clusters)
        let mut webm = MediaSource::webm_muxer();
        let mut vcfg = VideoDecoderConfig::new("vp09.00.10.08");
        vcfg.coded_width = Some(320);
        vcfg.coded_height = Some(180);
        let acfg = AudioDecoderConfig::new("opus", 48_000, 2);
        for c in 0..3usize {
            let ts = (c as i64) * 40_000_000;
            webm.write_video_packet(&EncodedVideoPacket {
                chunk: EncodedVideoChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: ts,
                    duration_us: Some(33_333),
                    data: MediaBytes::from(vec![0x50 + c as u8; 1536]),
                },
                decoder_config: (c == 0).then(|| vcfg.clone()),
            })
            .unwrap();
            webm.write_audio_packet(&EncodedAudioPacket {
                chunk: EncodedAudioChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: ts + 10_000,
                    duration_us: Some(20_000),
                    data: MediaBytes::from(vec![0xC0 + c as u8; 256]),
                },
                decoder_config: (c == 0).then(|| acfg.clone()),
            })
            .unwrap();
        }
        let webm_bytes = webm.finish().expect("finish webm");
        let (addr, stop, srv) =
            spawn_range_http_server(webm_bytes.clone(), "\"webm-v1\"", "video/webm");
        let fetcher = Arc::new(TcpHttpRangeFetcher::new(addr, "127.0.0.1", "/stream.webm"));
        let mut prog = MediaSource::open_range_demuxer(fetcher, 256).expect("open 206 webm");
        assert_eq!(prog.container(), ContainerKind::Webm);
        assert!(prog.video_config().is_some());
        assert!(prog.audio_config().is_some());
        let after_open = prog.stream().bytes_fetched();
        assert!(
            after_open < webm_bytes.len() as u64,
            "webm open must skip cluster payloads ({after_open} vs {})",
            webm_bytes.len()
        );
        // seek straight to cluster 2 (80_000_000 us)
        assert_eq!(prog.seek_video(80_050_000), Some(2));
        let v2 = prog.read_next_video_chunk().unwrap().expect("webm v2");
        assert_eq!(v2.timestamp_us, 80_000_000);
        assert_eq!(&v2.data[..4], &[0x52, 0x52, 0x52, 0x52]);
        let a2 = prog.read_next_audio_chunk().unwrap().expect("webm a2");
        assert_eq!(a2.timestamp_us, 80_010_000);
        assert_eq!(&a2.data[..4], &[0xC2, 0xC2, 0xC2, 0xC2]);
        stop.store(true, Ordering::Release);
        let _ = srv.join();

        // 2. seekable wav over real HTTP 206
        let mut wav = MediaSource::wav_muxer(8_000, 1, false).expect("wav");
        let pcm: Vec<f32> = (0..8_000)
            .map(|i| if i >= 4_000 { 0.5 } else { -0.5 })
            .collect();
        wav.write_interleaved_f32(&pcm).unwrap();
        let wav_bytes = wav.finish().expect("finish wav");
        let (waddr, wstop, wsrv) =
            spawn_range_http_server(wav_bytes.clone(), "\"wav-v1\"", "audio/wav");
        let wfetch = Arc::new(TcpHttpRangeFetcher::new(waddr, "127.0.0.1", "/tone.wav"));
        let mut wprog = MediaSource::open_range_demuxer(wfetch, 256).expect("open 206 wav");
        assert_eq!(wprog.container(), ContainerKind::Wav);
        assert_eq!(wprog.duration_us(), 1_000_000);
        assert!(wprog.stream().bytes_fetched() < 1024);
        assert_eq!(wprog.seek_audio(500_000), Some(4_000));
        let chunk = wprog.read_next_pcm_chunk(128).unwrap().expect("wav chunk");
        assert_eq!(chunk.timestamp_us, 500_000);
        assert_eq!(chunk.number_of_frames, 128);
        assert!((chunk.samples[0] - 0.5).abs() < 0.01);
        assert!(
            wprog
                .buffered_time_ranges()
                .iter()
                .any(|&(s, e)| s <= 500_000 && e >= 516_000)
        );
        wstop.store(true, Ordering::Release);
        let _ = wsrv.join();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_http_206_protocol_edge_cases() {
        struct MockRangeServer {
            mode: Mutex<u8>,
            body_v1: Vec<u8>,
            body_v2: Vec<u8>,
        }
        impl ByteRangeFetcher for MockRangeServer {
            fn fetch_range(&self, req: &HttpRangeRequest) -> Result<HttpRangeResponse, String> {
                let mode = *self.mode.lock().unwrap();
                match mode {
                    // mode 0: 200 OK fallback (server ignores Range)
                    0 => Ok(HttpRangeResponse {
                        status: 200,
                        content_range: None,
                        content_length: Some(self.body_v1.len() as u64),
                        accept_ranges: false,
                        etag: Some("\"v1\"".into()),
                        content_type: Some("application/octet-stream".into()),
                        body: self.body_v1.clone(),
                    }),
                    // mode 1: 206 with ETag v1
                    1 => {
                        let HttpByteRange::Closed {
                            start,
                            end_inclusive,
                        } = req.range
                        else {
                            return Err("expected closed range".into());
                        };
                        if start >= self.body_v1.len() as u64 {
                            return Ok(HttpRangeResponse {
                                status: 416,
                                content_range: Some(HttpContentRange::Unsatisfied {
                                    total: self.body_v1.len() as u64,
                                }),
                                content_length: Some(0),
                                accept_ranges: true,
                                etag: Some("\"v1\"".into()),
                                content_type: None,
                                body: Vec::new(),
                            });
                        }
                        let end = end_inclusive.min(self.body_v1.len() as u64 - 1);
                        Ok(HttpRangeResponse {
                            status: 206,
                            content_range: Some(HttpContentRange::Satisfied {
                                start,
                                end_inclusive: end,
                                total: Some(self.body_v1.len() as u64),
                            }),
                            content_length: Some(end - start + 1),
                            accept_ranges: true,
                            etag: Some("\"v1\"".into()),
                            content_type: None,
                            body: self.body_v1[start as usize..=end as usize].to_vec(),
                        })
                    }
                    // mode 2: resource mutated -> If-Range mismatch triggers 200 OK with v2
                    2 => Ok(HttpRangeResponse {
                        status: 200,
                        content_range: None,
                        content_length: Some(self.body_v2.len() as u64),
                        accept_ranges: true,
                        etag: Some("\"v2\"".into()),
                        content_type: None,
                        body: self.body_v2.clone(),
                    }),
                    // mode 3: misbehaving 206 (body truncated relative to Content-Range)
                    _ => Ok(HttpRangeResponse {
                        status: 206,
                        content_range: Some(HttpContentRange::Satisfied {
                            start: 0,
                            end_inclusive: 63,
                            total: Some(128),
                        }),
                        content_length: Some(64),
                        accept_ranges: true,
                        etag: None,
                        content_type: None,
                        body: vec![0u8; 10],
                    }),
                }
            }
        }

        let srv = Arc::new(MockRangeServer {
            mode: Mutex::new(0),
            body_v1: (0u8..=255).collect(),
            body_v2: (0u8..=255).rev().collect(),
        });

        // 200 OK fallback caches full entity; subsequent reads cost 0 extra fetches
        let mut s200 = SeekableRangeStream::new(srv.clone(), 64, 1024);
        assert_eq!(
            s200.read_exact_at(10, 4, false).unwrap(),
            vec![10, 11, 12, 13]
        );
        assert!(!s200.accept_ranges());
        assert_eq!(s200.fetch_count(), 1);
        assert_eq!(
            s200.read_exact_at(200, 4, false).unwrap(),
            vec![200, 201, 202, 203]
        );
        assert_eq!(s200.fetch_count(), 1);

        // 206 followed by 416 out-of-range and If-Range ETag revalidation to v2
        *srv.mode.lock().unwrap() = 1;
        let mut s206 = SeekableRangeStream::new(srv.clone(), 64, 1024);
        assert_eq!(s206.read_exact_at(0, 4, false).unwrap(), vec![0, 1, 2, 3]);
        assert_eq!(s206.etag(), Some("\"v1\""));
        assert!(s206.read_exact_at(300, 4, false).is_err());
        // resource changes on server -> next uncached range triggers If-Range mismatch -> 200 v2
        *srv.mode.lock().unwrap() = 2;
        assert_eq!(
            s206.read_exact_at(128, 4, false).unwrap(),
            vec![127, 126, 125, 124]
        );
        assert_eq!(s206.etag(), Some("\"v2\""));
        assert_eq!(s206.revalidations(), 1);
        // previously cached offset 0 was invalidated and now serves v2
        assert_eq!(
            s206.read_exact_at(0, 4, false).unwrap(),
            vec![255, 254, 253, 252]
        );

        // misbehaving 206 response with mismatched body length is rejected cleanly
        *srv.mode.lock().unwrap() = 3;
        let mut sbad = SeekableRangeStream::new(srv, 64, 1024);
        assert!(
            sbad.read_exact_at(0, 16, false)
                .unwrap_err()
                .contains("Content-Range")
        );
    }

    #[test]
    fn http_206_partial_content_progressive_range_demux_and_seeking() {
        assert_http_range_parsers_and_cache_eviction();
        assert_non_faststart_mp4_http_206_progressive_seek();
        assert_webm_and_wav_http_206_progressive_seek();
        assert_http_206_protocol_edge_cases();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_mp4_positive_and_negative_elst_round_trip() {
        let vcfg = {
            let mut c = VideoDecoderConfig::new("vp09.00.10.08");
            c.coded_width = Some(320);
            c.coded_height = Some(180);
            c
        };
        let acfg = AudioDecoderConfig::new("mp4a.40.2", 48_000, 2);

        // audio delayed +200ms relative to video: edts empty edit delays audio track
        let mut mux = MediaSource::mp4_muxer();
        for i in 0..12 {
            mux.write_video_packet(&EncodedVideoPacket {
                chunk: EncodedVideoChunk {
                    kind: if i % 4 == 0 {
                        EncodedChunkKind::Key
                    } else {
                        EncodedChunkKind::Delta
                    },
                    timestamp_us: i * 40_000,
                    duration_us: Some(40_000),
                    data: MediaBytes::from(vec![0x10 + i as u8; 128]),
                },
                decoder_config: (i == 0).then(|| vcfg.clone()),
            })
            .unwrap();
        }
        for i in 0..10 {
            mux.write_audio_packet(&EncodedAudioPacket {
                chunk: EncodedAudioChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: 200_000 + i * 21_333,
                    duration_us: Some(21_333),
                    data: MediaBytes::from(vec![0x90 + i as u8; 96]),
                },
                decoder_config: (i == 0).then(|| acfg.clone()),
            })
            .unwrap();
        }
        let delayed_mp4 = mux.finish().expect("finish delayed av mp4");
        let sync = verify_mp4_av_sync(&delayed_mp4, 1_500).expect("delayed av sync");
        assert_eq!(sync.video_edit_offset_us, 0);
        assert!(
            (sync.audio_edit_offset_us - 200_000).abs() <= 1_000,
            "expected ~200ms audio elst offset, got {}",
            sync.audio_edit_offset_us
        );
        assert!(
            sync.max_adjacent_av_dts_gap_us <= 45_000,
            "unexpected interleave gap {}",
            sync.max_adjacent_av_dts_gap_us
        );
        let demuxed = ContainerDemuxer::demux(&delayed_mp4).expect("demux delayed mp4");
        assert_eq!(demuxed.video_chunks[0].timestamp_us, 0);
        assert!((demuxed.audio_chunks[0].timestamp_us - 200_000).abs() <= 1_000);

        // negative encoder priming on audio (-21333us) combined with b-frame ctts offset on video
        let mut mux2 = MediaSource::mp4_muxer();
        let v_pts = [0_i64, 80_000, 40_000, 120_000];
        for (i, &pts) in v_pts.iter().enumerate() {
            mux2.write_video_packet(&EncodedVideoPacket {
                chunk: EncodedVideoChunk {
                    kind: if i == 0 {
                        EncodedChunkKind::Key
                    } else {
                        EncodedChunkKind::Delta
                    },
                    timestamp_us: pts,
                    duration_us: Some(40_000),
                    data: MediaBytes::from(vec![0x20 + i as u8; 110]),
                },
                decoder_config: (i == 0).then(|| vcfg.clone()),
            })
            .unwrap();
        }
        for i in 0..8 {
            mux2.write_audio_packet(&EncodedAudioPacket {
                chunk: EncodedAudioChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: -21_333 + i * 21_333,
                    duration_us: Some(21_333),
                    data: MediaBytes::from(vec![0xA0 + i as u8; 80]),
                },
                decoder_config: (i == 0).then(|| acfg.clone()),
            })
            .unwrap();
        }
        let priming_mp4 = mux2.finish().expect("finish priming mp4");
        let sync2 = verify_mp4_av_sync(&priming_mp4, 1_500).expect("priming av sync");
        assert!(
            (sync2.audio_edit_offset_us + 21_333).abs() <= 1_000,
            "expected ~-21333us priming elst, got {}",
            sync2.audio_edit_offset_us
        );
        let demuxed2 = ContainerDemuxer::demux(&priming_mp4).expect("demux priming mp4");
        assert!((demuxed2.audio_chunks[0].timestamp_us + 21_333).abs() <= 1_000);
        assert!((demuxed2.audio_chunks[1].timestamp_us).abs() <= 1_000);
        assert_eq!(demuxed2.video_chunks[1].timestamp_us, 80_000);
        assert_eq!(demuxed2.video_chunks[2].timestamp_us, 40_000);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_mp4_elst_v1_fragments_and_progressive_seek() {
        // verify elst version 1 (64-bit) parser and fragmented moof application
        let vcfg = {
            let mut c = VideoDecoderConfig::new("vp09.00.10.08");
            c.coded_width = Some(160);
            c.coded_height = Some(90);
            c
        };
        let acfg = AudioDecoderConfig::new("mp4a.40.2", 48_000, 1);
        let mut mux = MediaSource::mp4_muxer();
        for i in 0..6 {
            mux.write_video_packet(&EncodedVideoPacket {
                chunk: EncodedVideoChunk {
                    kind: if i % 2 == 0 {
                        EncodedChunkKind::Key
                    } else {
                        EncodedChunkKind::Delta
                    },
                    timestamp_us: i * 100_000,
                    duration_us: Some(100_000),
                    data: MediaBytes::from(vec![0x30 + i as u8; 160]),
                },
                decoder_config: (i == 0).then(|| vcfg.clone()),
            })
            .unwrap();
        }
        for i in 0..6 {
            mux.write_audio_packet(&EncodedAudioPacket {
                chunk: EncodedAudioChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: 150_000 + i * 100_000,
                    duration_us: Some(100_000),
                    data: MediaBytes::from(vec![0xB0 + i as u8; 96]),
                },
                decoder_config: (i == 0).then(|| acfg.clone()),
            })
            .unwrap();
        }
        let mp4 = mux.finish().expect("finish seek elst mp4");
        let (addr, stop, srv) = spawn_range_http_server(mp4.clone(), "\"elst-v1\"", "video/mp4");
        let fetcher = Arc::new(TcpHttpRangeFetcher::new(addr, "127.0.0.1", "/elst.mp4"));
        let mut prog = MediaSource::open_range_demuxer(fetcher, 512).expect("open elst mp4");
        assert_eq!(prog.seek_audio(340_000), Some(1));
        let a1 = prog.read_next_audio_chunk().unwrap().expect("a1");
        assert!((a1.timestamp_us - 250_000).abs() <= 1_000);
        stop.store(true, Ordering::Release);
        let _ = srv.join();

        // direct elst v1 fullbox parsing check (1.5s delay + 0.5s media trim = +1.0s offset)
        let mut elst_body = Vec::new();
        elst_body.extend_from_slice(&2u32.to_be_bytes());
        elst_body.extend_from_slice(&1500u64.to_be_bytes());
        elst_body.extend_from_slice(&(-1i64).to_be_bytes());
        elst_body.extend_from_slice(&1i16.to_be_bytes());
        elst_body.extend_from_slice(&0u16.to_be_bytes());
        elst_body.extend_from_slice(&5000u64.to_be_bytes());
        elst_body.extend_from_slice(&24_000i64.to_be_bytes());
        elst_body.extend_from_slice(&1i16.to_be_bytes());
        elst_body.extend_from_slice(&0u16.to_be_bytes());
        let mut elst_box = Vec::new();
        write_mp4_fullbox(&mut elst_box, b"elst", 1, 0, &elst_body);
        let mut edts_box = Vec::new();
        write_mp4_box(&mut edts_box, b"edts", &elst_box);
        let edts_views = iter_mp4_boxes(&edts_box).unwrap();
        let off = parse_mp4_edts_offset_us(&edts_views, 1_000, 48_000).expect("elst v1 parse");
        assert_eq!(off, 1_000_000);

        // corrupted truncated elst entry count must error cleanly
        let mut bad_elst_body = Vec::new();
        bad_elst_body.extend_from_slice(&5u32.to_be_bytes());
        bad_elst_body.extend_from_slice(&[0u8; 12]);
        let mut bad_elst = Vec::new();
        write_mp4_fullbox(&mut bad_elst, b"elst", 0, 0, &bad_elst_body);
        let mut bad_edts = Vec::new();
        write_mp4_box(&mut bad_edts, b"edts", &bad_elst);
        let bad_views = iter_mp4_boxes(&bad_edts).unwrap();
        assert!(parse_mp4_edts_offset_us(&bad_views, 1_000, 48_000).is_err());

        // intentionally swapped mdat interleave offsets trigger av sync error
        let mut broken = mp4.clone();
        if let Some(pos) = broken.windows(4).position(|w| w == b"stco") {
            let off_v0 = read_be_u32(&broken, pos + 16).unwrap();
            let off_v1 = read_be_u32(&broken, pos + 20).unwrap();
            if off_v0 < off_v1 {
                broken[pos + 16..pos + 20].copy_from_slice(&off_v1.to_be_bytes());
                broken[pos + 20..pos + 24].copy_from_slice(&off_v0.to_be_bytes());
                assert!(verify_mp4_av_sync(&broken, 1_500).is_err());
            }
        }
    }

    #[test]
    fn mp4_elst_edit_list_and_av_lip_sync_interleave() {
        assert_mp4_positive_and_negative_elst_round_trip();
        assert_mp4_elst_v1_fragments_and_progressive_seek();
    }
}
