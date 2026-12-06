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

#[derive(Clone)]
pub enum MediaSource {
    // a file the decoder reads in place
    File(PathBuf),
    Bytes { body: MediaBytes, mime_type: String },
}

// media held in memory, which every reader of it shares: a fetched body, or a file compiled into
// the app
#[derive(Clone)]
pub enum MediaBytes {
    Shared(Arc<[u8]>),
    Static(&'static [u8]),
}

impl std::ops::Deref for MediaBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Shared(body) => body,
            Self::Static(body) => body,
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
        } else if lower == "vp9" || valid_dotted("vp09") {
            Some(Self::Vp9)
        } else if lower == "av1" || valid_dotted("av01") {
            Some(Self::Av1)
        } else if lower == "opus" {
            Some(Self::Opus)
        } else if lower == "aac" || valid_dotted("mp4a.40") {
            Some(Self::Aac)
        } else {
            None
        }
    }

    pub const fn is_video(self) -> bool {
        matches!(self, Self::H264 | Self::Hevc | Self::Vp9 | Self::Av1)
    }

    pub const fn is_audio(self) -> bool {
        matches!(self, Self::Opus | Self::Aac)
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
    let Some(codec) = codec.filter(|_| rate_ok && channels_ok && desc_ok) else {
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
        "video/mp4" | "video/x-matroska" => true,
        "audio/mp4" => matches!(codec, MediaCodec::Aac | MediaCodec::Opus),
        "video/webm" => matches!(codec, MediaCodec::Vp9 | MediaCodec::Av1 | MediaCodec::Opus),
        "audio/webm" | "video/ogg" | "audio/ogg" => matches!(codec, MediaCodec::Opus),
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
    let mut parts = mime_type.split(';');
    let essence = parts.next().unwrap_or_default().trim();
    if !containers
        .iter()
        .any(|known| known.eq_ignore_ascii_case(essence))
    {
        return "";
    }
    let mut codecs_param = None;
    for param in parts {
        let param = param.trim();
        if let Some((key, value)) = param.split_once('=')
            && key.trim().eq_ignore_ascii_case("codecs")
        {
            codecs_param = Some(value.trim());
            break;
        }
    }
    let Some(raw_codecs) = codecs_param else {
        return "maybe";
    };
    let unquoted = raw_codecs
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            raw_codecs
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })
        .unwrap_or(raw_codecs)
        .trim();
    if unquoted.is_empty() {
        return "";
    }
    for token in unquoted.split(',') {
        let Some(codec) = MediaCodec::from_rfc6381(token) else {
            return "";
        };
        if !codec_allowed_in_container(essence, codec) || !caps.supports(codec) {
            return "";
        }
    }
    "probably"
}

pub trait MediaDecoder: Send + Sync {
    fn open(&self, source: &MediaSource) -> Result<Box<dyn VideoReader>, String>;

    // the source's sound; a WAVE file of PCM never reaches here, the engine reads it itself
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
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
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
                        shared.changed.notify_all();
                        drop(inner);
                        if produced > 0 {
                            wake();
                        }
                    }
                    Err(error) => {
                        fail_decoder_queue(&mut inner, error);
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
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
                        inner.completed_flush = inner.completed_flush.max(token);
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
                    }
                    Err(error) => {
                        fail_decoder_queue(&mut inner, error);
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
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
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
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
                        shared.changed.notify_all();
                        drop(inner);
                        if produced > 0 {
                            wake();
                        }
                    }
                    Err(error) => {
                        fail_audio_decoder_queue(&mut inner, error);
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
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
                        inner.completed_flush = inner.completed_flush.max(token);
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
                    }
                    Err(error) => {
                        fail_audio_decoder_queue(&mut inner, error);
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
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
}

pub trait AudioPacketEncoder: Send {
    fn encode(&mut self, audio: &DecodedAudioData) -> Result<Vec<EncodedAudioPacket>, String>;
    fn flush(&mut self) -> Result<Vec<EncodedAudioPacket>, String>;
    fn reset(&mut self) -> Result<(), String>;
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
        inner.hardware_accelerated = support.hardware_accelerated;
        let epoch = inner.epoch;
        inner.commands.push_back(VideoEncoderCommand::Configure {
            epoch,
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
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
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
                        shared.changed.notify_all();
                        drop(inner);
                        if produced > 0 {
                            wake();
                        }
                    }
                    Err(error) => {
                        fail_video_encoder_queue(&mut inner, error);
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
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
                        inner.completed_flush = inner.completed_flush.max(token);
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
                    }
                    Err(error) => {
                        fail_video_encoder_queue(&mut inner, error);
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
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
    inner.pending_encodes = 0;
    inner.commands.clear();
}

enum AudioEncoderCommand {
    Configure {
        epoch: u64,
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
        let epoch = inner.epoch;
        inner.commands.push_back(AudioEncoderCommand::Configure {
            epoch,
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
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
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
                        shared.changed.notify_all();
                        drop(inner);
                        if produced > 0 {
                            wake();
                        }
                    }
                    Err(error) => {
                        fail_audio_encoder_queue(&mut inner, error);
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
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
                        inner.completed_flush = inner.completed_flush.max(token);
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
                    }
                    Err(error) => {
                        fail_audio_encoder_queue(&mut inner, error);
                        shared.changed.notify_all();
                        drop(inner);
                        wake();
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
    inner.pending_encodes = 0;
    inner.commands.clear();
}

pub trait VideoReader: Send {
    fn info(&self) -> MediaInfo;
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
    pub(crate) opened: Option<Result<MediaInfo, String>>,
    frames: VecDeque<(f64, Picture)>,
    // the seek the frames answer, and a newer one not reached yet
    pub(crate) reached: u64,
    wanted: Option<Seek>,
    pub(crate) ended: bool,
    closed: bool,
    // the last paint showed the frames as a plane, so a surface needs no reading back
    pub(crate) planed: bool,
}

impl TrackState {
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
            taken = self.frames.pop_front();
        }
        taken
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.wanted.is_none() && self.ended && self.frames.is_empty()
    }
}

impl Track {
    pub(crate) fn open(
        decoder: Arc<dyn MediaDecoder>,
        source: MediaSource,
        waker: Option<Waker>,
    ) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        let decoding = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("ceri-media".into())
            .spawn(move || decode(&*decoder, &source, &decoding, &waker));
        if let Err(error) = spawned {
            shared.lock().opened = Some(Err(error.to_string()));
        }
        Self(shared)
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
        state.wanted = Some(Seek {
            id,
            target: seconds,
            forward: false,
        });
        state.frames.clear();
        state.ended = false;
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

fn decode(
    decoder: &dyn MediaDecoder,
    source: &MediaSource,
    shared: &Shared,
    waker: &Option<Waker>,
) {
    let wake = || {
        if let Some(waker) = waker {
            waker();
        }
    };
    let mut reader = match decoder.open(source) {
        Ok(reader) => reader,
        Err(error) => {
            shared.lock().opened = Some(Err(error));
            wake();
            return;
        }
    };
    shared.lock().opened = Some(Ok(reader.info()));
    wake();
    loop {
        let (wanted, planed) = {
            let mut state = shared.lock();
            while !state.closed
                && state.wanted.is_none()
                && (state.ended || state.frames.len() >= AHEAD)
            {
                state = shared
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if state.closed {
                return;
            }
            (state.wanted, state.planed)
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
        let mut state = shared.lock();
        if state.closed {
            return;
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
            levels: Default::default(),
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
        levels: Default::default(),
        width,
        height,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
                levels: Default::default(),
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
    fn can_play_mime_probes_rfc6381_codecs_and_containers() {
        let containers = &["video/mp4", "video/webm", "audio/mp4", "audio/webm"];
        let caps = CodecCapabilities {
            h264: true,
            hevc: true,
            vp9: true,
            av1: false,
            opus: true,
            aac: true,
        };
        assert_eq!(can_play_mime("video/mp4", containers, caps), "maybe");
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
        let bad_token = failing.flush().expect("flush failing");
        assert!(
            failing
                .wait_flush(bad_token, std::time::Duration::from_secs(2))
                .is_err()
        );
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
        let ftok = failing.flush().expect("flush failing");
        assert!(
            failing
                .wait_flush(ftok, std::time::Duration::from_secs(2))
                .is_err()
        );
        assert_eq!(failing.state(), EncoderQueueState::Closed);
        assert!(failing.take_error().is_some_and(|e| e.contains("failure")));
    }
}
