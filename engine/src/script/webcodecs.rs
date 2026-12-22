// webcodecs api over crate::video queues/hosts and crate::host::image_decoder

use super::object::{JsObject, ObjectClass, ObjectHandle, Property, new_object};
use super::operations::{is_callable, is_primitive, plain_object};
use super::realm::{Builder, Native};
use super::*;
use crate::host::image_decoder::{HostImageDecoder, ImageDecodeOptions, ImageDecoderConfig};
use crate::video::{
    AudioDecoderConfig, AudioDecoderQueue, AudioEncoderConfig, AudioEncoderHost,
    AudioPacketDecoder, AudioPacketEncoder, AudioSampleFormat, CodecCapabilities,
    CodecCapabilityMatrix, DecodedAudioData, DecodedVideoFrame, DecoderQueueState,
    EncodedAudioChunk, EncodedAudioPacket, EncodedChunkKind, EncodedVideoChunk, EncodedVideoPacket,
    EncoderQueueState, HardwareAcceleration, MediaBytes, MediaCodec, MediaDecoder, MediaEncoder,
    MediaSource, VideoDecoderConfig, VideoDecoderQueue, VideoEncodeOptions, VideoEncoderConfig,
    VideoEncoderHost, VideoFrame as HostVideoFrame, VideoPacketDecoder, VideoPacketEncoder,
    VideoReader,
};
use std::sync::OnceLock;
use std::time::Duration;

const FLUSH_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_VIDEO_FRAME_BYTES: usize = 64 * 1024 * 1024;
const MAX_AUDIO_DATA_BYTES: usize = 32 * 1024 * 1024;
const MAX_CHUNK_BYTES: usize = 32 * 1024 * 1024;
const SW_VIDEO_MAGIC: &[u8; 4] = b"CWV1";
const SW_AUDIO_MAGIC: &[u8; 4] = b"CWA1";

pub(super) struct WebCodecsInterfaces {
    pub(super) encoded_video_chunk: ObjectHandle,
    pub(super) encoded_audio_chunk: ObjectHandle,
    pub(super) video_frame: ObjectHandle,
    pub(super) audio_data: ObjectHandle,
    pub(super) video_decoder: ObjectHandle,
    pub(super) audio_decoder: ObjectHandle,
    pub(super) video_encoder: ObjectHandle,
    pub(super) audio_encoder: ObjectHandle,
    pub(super) image_decoder: ObjectHandle,
    pub(super) image_track_list: ObjectHandle,
    pub(super) image_track: ObjectHandle,
}

impl WebCodecsInterfaces {
    pub(super) fn collect_roots(&self, out: &mut Vec<ObjectHandle>) {
        out.extend([
            self.encoded_video_chunk.clone(),
            self.encoded_audio_chunk.clone(),
            self.video_frame.clone(),
            self.audio_data.clone(),
            self.video_decoder.clone(),
            self.audio_decoder.clone(),
            self.video_encoder.clone(),
            self.audio_encoder.clone(),
            self.image_decoder.clone(),
            self.image_track_list.clone(),
            self.image_track.clone(),
        ]);
    }

    pub(super) fn matching_prototype(
        &self,
        proto: &ObjectHandle,
        other: &Self,
    ) -> Option<ObjectHandle> {
        let pairs = [
            (&self.encoded_video_chunk, &other.encoded_video_chunk),
            (&self.encoded_audio_chunk, &other.encoded_audio_chunk),
            (&self.video_frame, &other.video_frame),
            (&self.audio_data, &other.audio_data),
            (&self.video_decoder, &other.video_decoder),
            (&self.audio_decoder, &other.audio_decoder),
            (&self.video_encoder, &other.video_encoder),
            (&self.audio_encoder, &other.audio_encoder),
            (&self.image_decoder, &other.image_decoder),
            (&self.image_track_list, &other.image_track_list),
            (&self.image_track, &other.image_track),
        ];
        for (mine, theirs) in pairs {
            if ObjectHandle::ptr_eq(proto, mine) {
                return Some(theirs.clone());
            }
        }
        None
    }
}

#[derive(Clone)]
pub(super) enum WebCodecsMember {
    EncodedVideoChunkCtor,
    EncodedAudioChunkCtor,
    ChunkType,
    ChunkTimestamp,
    ChunkDuration,
    ChunkByteLength,
    ChunkCopyTo,
    VideoFrameCtor,
    VideoFrameFormat,
    VideoFrameCodedWidth,
    VideoFrameCodedHeight,
    VideoFrameDisplayWidth,
    VideoFrameDisplayHeight,
    VideoFrameCodedRect,
    VideoFrameVisibleRect,
    VideoFrameTimestamp,
    VideoFrameDuration,
    VideoFrameAllocationSize,
    VideoFrameCopyTo,
    VideoFrameClone,
    VideoFrameClose,
    AudioDataCtor,
    AudioDataFormat,
    AudioDataSampleRate,
    AudioDataNumberOfFrames,
    AudioDataNumberOfChannels,
    AudioDataDuration,
    AudioDataTimestamp,
    AudioDataAllocationSize,
    AudioDataCopyTo,
    AudioDataClone,
    AudioDataClose,
    VideoDecoderCtor,
    VideoDecoderIsConfigSupported,
    VideoDecoderState,
    VideoDecoderQueueSize,
    VideoDecoderConfigure,
    VideoDecoderDecode,
    VideoDecoderFlush,
    VideoDecoderReset,
    VideoDecoderClose,
    AudioDecoderCtor,
    AudioDecoderIsConfigSupported,
    AudioDecoderState,
    AudioDecoderQueueSize,
    AudioDecoderConfigure,
    AudioDecoderDecode,
    AudioDecoderFlush,
    AudioDecoderReset,
    AudioDecoderClose,
    VideoEncoderCtor,
    VideoEncoderIsConfigSupported,
    VideoEncoderState,
    VideoEncoderQueueSize,
    VideoEncoderConfigure,
    VideoEncoderEncode,
    VideoEncoderFlush,
    VideoEncoderReset,
    VideoEncoderClose,
    AudioEncoderCtor,
    AudioEncoderIsConfigSupported,
    AudioEncoderState,
    AudioEncoderQueueSize,
    AudioEncoderConfigure,
    AudioEncoderEncode,
    AudioEncoderFlush,
    AudioEncoderReset,
    AudioEncoderClose,
    ImageDecoderCtor,
    ImageDecoderIsTypeSupported,
    ImageDecoderType,
    ImageDecoderComplete,
    ImageDecoderCompleted,
    ImageDecoderTracks,
    ImageDecoderDecode,
    ImageDecoderReset,
    ImageDecoderClose,
    ImageTrackListReady,
    ImageTrackListSelectedIndex,
    ImageTrackListSelectedTrack,
    ImageTrackListLength,
    ImageTrackAnimated,
    ImageTrackFrameCount,
    ImageTrackRepetitionCount,
    ImageTrackSelectedGet,
    ImageTrackSelectedSet,
    CompleteVideoDecodeFlush(Rc<PendingFlush<VideoDecoderState>>),
    CompleteAudioDecodeFlush(Rc<PendingFlush<AudioDecoderState>>),
    CompleteVideoEncodeFlush(Rc<PendingFlush<VideoEncoderState>>),
    CompleteAudioEncodeFlush(Rc<PendingFlush<AudioEncoderState>>),
}

impl WebCodecsMember {
    pub(super) fn is_constructor(&self) -> bool {
        matches!(
            self,
            Self::EncodedVideoChunkCtor
                | Self::EncodedAudioChunkCtor
                | Self::VideoFrameCtor
                | Self::AudioDataCtor
                | Self::VideoDecoderCtor
                | Self::AudioDecoderCtor
                | Self::VideoEncoderCtor
                | Self::AudioEncoderCtor
                | Self::ImageDecoderCtor
        )
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        match self {
            Self::CompleteVideoDecodeFlush(p) if tracer.visit_rc(p) => {
                p.codec.trace(tracer);
                tracer.trace_promise(&p.promise);
            }
            Self::CompleteAudioDecodeFlush(p) if tracer.visit_rc(p) => {
                p.codec.trace(tracer);
                tracer.trace_promise(&p.promise);
            }
            Self::CompleteVideoEncodeFlush(p) if tracer.visit_rc(p) => {
                p.codec.trace(tracer);
                tracer.trace_promise(&p.promise);
            }
            Self::CompleteAudioEncodeFlush(p) if tracer.visit_rc(p) => {
                p.codec.trace(tracer);
                tracer.trace_promise(&p.promise);
            }
            _ => {}
        }
    }
}

pub(super) struct PendingFlush<T> {
    codec: Rc<T>,
    token: u64,
    generation: u64,
    promise: PromiseHandle,
}

#[derive(Clone)]
pub(super) struct EncodedChunkState {
    is_video: bool,
    kind: EncodedChunkKind,
    timestamp_us: i64,
    duration_us: Option<u64>,
    data: MediaBytes,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VideoPixelFormat {
    Rgba,
    Rgbx,
    Bgra,
    Bgrx,
}

impl VideoPixelFormat {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "RGBA" => Some(Self::Rgba),
            "RGBX" => Some(Self::Rgbx),
            "BGRA" => Some(Self::Bgra),
            "BGRX" => Some(Self::Bgrx),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Rgba => "RGBA",
            Self::Rgbx => "RGBX",
            Self::Bgra => "BGRA",
            Self::Bgrx => "BGRX",
        }
    }
}

struct VideoFrameInner {
    closed: bool,
    format: VideoPixelFormat,
    coded_width: u32,
    coded_height: u32,
    display_width: u32,
    display_height: u32,
    timestamp_us: i64,
    duration_us: Option<u64>,
    pixels: Vec<u8>,
}

pub(super) struct VideoFrameState {
    inner: RefCell<VideoFrameInner>,
}

struct AudioDataInner {
    closed: bool,
    data: DecodedAudioData,
}

pub(super) struct AudioDataState {
    inner: RefCell<AudioDataInner>,
}

struct VideoDecoderInner {
    queue: Option<VideoDecoderQueue>,
    closed: bool,
    generation: u64,
}

pub(super) struct VideoDecoderState {
    output: Value,
    error: Value,
    inner: RefCell<VideoDecoderInner>,
}

impl VideoDecoderState {
    fn trace(self: &Rc<Self>, tracer: &mut super::heap::Tracer) {
        if !tracer.visit_rc(self) {
            return;
        }
        tracer.trace_value(&self.output);
        tracer.trace_value(&self.error);
    }
}

struct AudioDecoderInner {
    queue: Option<AudioDecoderQueue>,
    closed: bool,
    generation: u64,
}

pub(super) struct AudioDecoderState {
    output: Value,
    error: Value,
    inner: RefCell<AudioDecoderInner>,
}

impl AudioDecoderState {
    fn trace(self: &Rc<Self>, tracer: &mut super::heap::Tracer) {
        if !tracer.visit_rc(self) {
            return;
        }
        tracer.trace_value(&self.output);
        tracer.trace_value(&self.error);
    }
}

struct VideoEncoderInner {
    host: Option<VideoEncoderHost>,
    closed: bool,
    generation: u64,
}

pub(super) struct VideoEncoderState {
    output: Value,
    error: Value,
    inner: RefCell<VideoEncoderInner>,
}

impl VideoEncoderState {
    fn trace(self: &Rc<Self>, tracer: &mut super::heap::Tracer) {
        if !tracer.visit_rc(self) {
            return;
        }
        tracer.trace_value(&self.output);
        tracer.trace_value(&self.error);
    }
}

struct AudioEncoderInner {
    host: Option<AudioEncoderHost>,
    closed: bool,
    generation: u64,
}

pub(super) struct AudioEncoderState {
    output: Value,
    error: Value,
    inner: RefCell<AudioEncoderInner>,
}

impl AudioEncoderState {
    fn trace(self: &Rc<Self>, tracer: &mut super::heap::Tracer) {
        if !tracer.visit_rc(self) {
            return;
        }
        tracer.trace_value(&self.output);
        tracer.trace_value(&self.error);
    }
}

pub(super) struct ImageDecoderState {
    mime_type: String,
    completed: PromiseHandle,
    tracks_obj: ObjectHandle,
    decoder: RefCell<HostImageDecoder>,
}

impl ImageDecoderState {
    fn trace(self: &Rc<Self>, tracer: &mut super::heap::Tracer) {
        if !tracer.visit_rc(self) {
            return;
        }
        tracer.trace_promise(&self.completed);
        tracer.mark_object(self.tracks_obj.clone());
    }
}

pub(super) struct ImageTrackListState {
    ready: PromiseHandle,
    track_obj: ObjectHandle,
}

impl ImageTrackListState {
    fn trace(self: &Rc<Self>, tracer: &mut super::heap::Tracer) {
        if !tracer.visit_rc(self) {
            return;
        }
        tracer.trace_promise(&self.ready);
        tracer.mark_object(self.track_obj.clone());
    }
}

pub(super) struct ImageTrackState {
    animated: bool,
    frame_count: u32,
    repetition_count: Option<u32>,
    selected: Cell<bool>,
}

#[derive(Clone)]
pub(super) enum WebCodecsObject {
    EncodedChunk(Rc<EncodedChunkState>),
    VideoFrame(Rc<VideoFrameState>),
    AudioData(Rc<AudioDataState>),
    VideoDecoder(Rc<VideoDecoderState>),
    AudioDecoder(Rc<AudioDecoderState>),
    VideoEncoder(Rc<VideoEncoderState>),
    AudioEncoder(Rc<AudioEncoderState>),
    ImageDecoder(Rc<ImageDecoderState>),
    ImageTrackList(Rc<ImageTrackListState>),
    ImageTrack(Rc<ImageTrackState>),
}

impl WebCodecsObject {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        match self {
            Self::EncodedChunk(_)
            | Self::VideoFrame(_)
            | Self::AudioData(_)
            | Self::ImageTrack(_) => {}
            Self::VideoDecoder(d) => d.trace(tracer),
            Self::AudioDecoder(d) => d.trace(tracer),
            Self::VideoEncoder(e) => e.trace(tracer),
            Self::AudioEncoder(e) => e.trace(tracer),
            Self::ImageDecoder(d) => d.trace(tracer),
            Self::ImageTrackList(l) => l.trace(tracer),
        }
    }
}

// deterministic lossless packet codec fallback when the embedder installs no host media codec
struct SoftwarePacketCodec;

fn software_caps() -> CodecCapabilityMatrix {
    CodecCapabilityMatrix::from_software(CodecCapabilities {
        h264: true,
        hevc: true,
        vp9: true,
        av1: true,
        opus: true,
        aac: true,
        ..Default::default()
    })
}

fn codec_tag(codec: MediaCodec) -> u8 {
    match codec {
        MediaCodec::H264 => 1,
        MediaCodec::Hevc => 2,
        MediaCodec::Vp9 => 3,
        MediaCodec::Av1 => 4,
        MediaCodec::Opus => 5,
        MediaCodec::Aac => 6,
        MediaCodec::Vp8 => 7,
        MediaCodec::Vorbis => 8,
    }
}

fn inflate_zlib_checked(data: &[u8], max_out: usize) -> Result<Vec<u8>, String> {
    if data.len() < 6 {
        return Err("truncated zlib payload".to_string());
    }
    let [method, flags, ..] = *data else {
        return Err("truncated zlib payload".to_string());
    };
    if method & 0x0f != 8
        || method >> 4 > 7
        || (u16::from(method) << 8 | u16::from(flags)) % 31 != 0
        || flags & 0x20 != 0
    {
        return Err("invalid zlib header".to_string());
    }
    let (out, used) = crate::inflate::inflate(&data[2..], max_out)
        .map_err(|_| "zlib inflate failed".to_string())?;
    let trailer_end = 2usize
        .checked_add(used)
        .and_then(|n| n.checked_add(4))
        .ok_or_else(|| "zlib trailer overflow".to_string())?;
    if trailer_end != data.len() {
        return Err("unexpected trailing bytes in zlib payload".to_string());
    }
    let trailer = &data[2 + used..trailer_end];
    let expected = u32::from_be_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
    if crate::inflate::adler32(&out) != expected {
        return Err("zlib adler32 checksum mismatch".to_string());
    }
    Ok(out)
}

struct SwVideoEncoder {
    config: VideoEncoderConfig,
    codec: MediaCodec,
    emitted_any: bool,
}

impl VideoPacketEncoder for SwVideoEncoder {
    fn encode(
        &mut self,
        frame: &HostVideoFrame,
        timestamp_us: i64,
        duration_us: Option<u64>,
        options: VideoEncodeOptions,
    ) -> Result<Vec<EncodedVideoPacket>, String> {
        let compressed = crate::deflate::zlib_compress(&frame.bgra);
        let mut payload = Vec::with_capacity(13 + compressed.len());
        payload.extend_from_slice(SW_VIDEO_MAGIC);
        payload.extend_from_slice(&frame.width.to_le_bytes());
        payload.extend_from_slice(&frame.height.to_le_bytes());
        payload.push(codec_tag(self.codec));
        payload.extend_from_slice(&compressed);
        let is_key = !self.emitted_any || options.key_frame;
        let decoder_config = (!self.emitted_any).then(|| VideoDecoderConfig {
            codec: self.config.codec.clone(),
            coded_width: Some(frame.width),
            coded_height: Some(frame.height),
            description: None,
            hardware_acceleration: HardwareAcceleration::PreferSoftware,
            optimize_for_latency: true,
        });
        self.emitted_any = true;
        Ok(vec![EncodedVideoPacket {
            chunk: EncodedVideoChunk {
                kind: if is_key {
                    EncodedChunkKind::Key
                } else {
                    EncodedChunkKind::Delta
                },
                timestamp_us,
                duration_us,
                data: MediaBytes::from(payload),
            },
            decoder_config,
        }])
    }

    fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>, String> {
        Ok(Vec::new())
    }

    fn reset(&mut self) -> Result<(), String> {
        self.emitted_any = false;
        Ok(())
    }
}

struct SwVideoDecoder {
    codec: MediaCodec,
}

impl VideoPacketDecoder for SwVideoDecoder {
    fn decode(&mut self, chunk: &EncodedVideoChunk) -> Result<Vec<DecodedVideoFrame>, String> {
        let raw = chunk.data.as_ref();
        if raw.len() < 13 || &raw[0..4] != SW_VIDEO_MAGIC {
            return Err("invalid software video chunk header".to_string());
        }
        let width = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        let height = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        if raw[12] != codec_tag(self.codec) {
            return Err("encoded video chunk codec mismatch".to_string());
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "decoded video frame dimensions overflow".to_string())?;
        if expected == 0 || expected > MAX_VIDEO_FRAME_BYTES {
            return Err("decoded video frame dimensions out of range".to_string());
        }
        let bgra = inflate_zlib_checked(&raw[13..], expected)?;
        if bgra.len() != expected {
            return Err(format!(
                "decoded video frame length {} does not match {}x{}x4",
                bgra.len(),
                width,
                height
            ));
        }
        Ok(vec![DecodedVideoFrame {
            timestamp_us: chunk.timestamp_us,
            duration_us: chunk.duration_us,
            frame: HostVideoFrame {
                time: chunk.timestamp_us as f64 / 1_000_000.0,
                width,
                height,
                bgra,
                surface: None,
            },
        }])
    }

    fn flush(&mut self) -> Result<Vec<DecodedVideoFrame>, String> {
        Ok(Vec::new())
    }

    fn reset(&mut self) -> Result<(), String> {
        Ok(())
    }
}

struct SwAudioEncoder {
    config: AudioEncoderConfig,
    codec: MediaCodec,
    emitted_any: bool,
}

impl AudioPacketEncoder for SwAudioEncoder {
    fn encode(&mut self, audio: &DecodedAudioData) -> Result<Vec<EncodedAudioPacket>, String> {
        let mut raw_samples = Vec::with_capacity(audio.samples.len() * 4);
        for &s in &audio.samples {
            raw_samples.extend_from_slice(&s.to_le_bytes());
        }
        let compressed = crate::deflate::zlib_compress(&raw_samples);
        let mut payload = Vec::with_capacity(18 + compressed.len());
        payload.extend_from_slice(SW_AUDIO_MAGIC);
        payload.extend_from_slice(&audio.sample_rate.to_le_bytes());
        payload.extend_from_slice(&audio.number_of_channels.to_le_bytes());
        payload.extend_from_slice(&audio.number_of_frames.to_le_bytes());
        payload.push(codec_tag(self.codec));
        payload.push(u8::from(audio.format == AudioSampleFormat::F32Planar));
        payload.extend_from_slice(&compressed);
        let decoder_config = (!self.emitted_any).then(|| AudioDecoderConfig {
            codec: self.config.codec.clone(),
            sample_rate: audio.sample_rate,
            number_of_channels: audio.number_of_channels,
            description: None,
        });
        self.emitted_any = true;
        Ok(vec![EncodedAudioPacket {
            chunk: EncodedAudioChunk {
                kind: EncodedChunkKind::Key,
                timestamp_us: audio.timestamp_us,
                duration_us: Some(audio.duration_us),
                data: MediaBytes::from(payload),
            },
            decoder_config,
        }])
    }

    fn flush(&mut self) -> Result<Vec<EncodedAudioPacket>, String> {
        Ok(Vec::new())
    }

    fn reset(&mut self) -> Result<(), String> {
        self.emitted_any = false;
        Ok(())
    }
}

struct SwAudioDecoder {
    codec: MediaCodec,
}

impl AudioPacketDecoder for SwAudioDecoder {
    fn decode(&mut self, chunk: &EncodedAudioChunk) -> Result<Vec<DecodedAudioData>, String> {
        let raw = chunk.data.as_ref();
        if raw.len() < 18 || &raw[0..4] != SW_AUDIO_MAGIC {
            return Err("invalid software audio chunk header".to_string());
        }
        let sample_rate = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        let channels = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        let frames = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]);
        if raw[16] != codec_tag(self.codec) {
            return Err("encoded audio chunk codec mismatch".to_string());
        }
        let format = if raw[17] != 0 {
            AudioSampleFormat::F32Planar
        } else {
            AudioSampleFormat::F32
        };
        let total_samples = (frames as usize)
            .checked_mul(channels as usize)
            .ok_or_else(|| "decoded audio sample count overflow".to_string())?;
        let expected_bytes = total_samples
            .checked_mul(4)
            .ok_or_else(|| "decoded audio byte size overflow".to_string())?;
        if expected_bytes == 0 || expected_bytes > MAX_AUDIO_DATA_BYTES {
            return Err("decoded audio size out of range".to_string());
        }
        let buf = inflate_zlib_checked(&raw[18..], expected_bytes)?;
        if buf.len() != expected_bytes {
            return Err("decoded audio sample length mismatch".to_string());
        }
        let mut samples = Vec::with_capacity(total_samples);
        for &bytes in buf.as_chunks::<4>().0 {
            samples.push(f32::from_le_bytes(bytes));
        }
        let duration_us = chunk.duration_us.unwrap_or_else(|| {
            if sample_rate > 0 {
                (u64::from(frames) * 1_000_000) / u64::from(sample_rate)
            } else {
                0
            }
        });
        Ok(vec![DecodedAudioData {
            timestamp_us: chunk.timestamp_us,
            duration_us,
            sample_rate,
            number_of_channels: channels,
            number_of_frames: frames,
            format,
            samples,
        }])
    }

    fn flush(&mut self) -> Result<Vec<DecodedAudioData>, String> {
        Ok(Vec::new())
    }

    fn reset(&mut self) -> Result<(), String> {
        Ok(())
    }
}

impl MediaDecoder for SoftwarePacketCodec {
    fn open(&self, _source: &MediaSource) -> Result<Box<dyn VideoReader>, String> {
        Err("container demuxing is not provided by webcodecs software packet codec".to_string())
    }

    fn codec_capabilities(&self) -> CodecCapabilities {
        software_caps().summary()
    }

    fn codec_capability_matrix(&self) -> CodecCapabilityMatrix {
        software_caps()
    }

    fn open_video_decoder(
        &self,
        config: &VideoDecoderConfig,
    ) -> Result<Box<dyn VideoPacketDecoder>, String> {
        let codec = MediaCodec::from_rfc6381(&config.codec)
            .filter(|c| c.is_video())
            .ok_or_else(|| format!("unsupported video codec '{}'", config.codec))?;
        Ok(Box::new(SwVideoDecoder { codec }))
    }

    fn open_audio_decoder(
        &self,
        config: &AudioDecoderConfig,
    ) -> Result<Box<dyn AudioPacketDecoder>, String> {
        let codec = MediaCodec::from_rfc6381(&config.codec)
            .filter(|c| c.is_audio())
            .ok_or_else(|| format!("unsupported audio codec '{}'", config.codec))?;
        Ok(Box::new(SwAudioDecoder { codec }))
    }
}

impl MediaEncoder for SoftwarePacketCodec {
    fn encoder_capability_matrix(&self) -> CodecCapabilityMatrix {
        software_caps()
    }

    fn open_video_encoder(
        &self,
        config: &VideoEncoderConfig,
    ) -> Result<Box<dyn VideoPacketEncoder>, String> {
        let codec = MediaCodec::from_rfc6381(&config.codec)
            .filter(|c| c.is_video())
            .ok_or_else(|| format!("unsupported video codec '{}'", config.codec))?;
        Ok(Box::new(SwVideoEncoder {
            config: config.clone(),
            codec,
            emitted_any: false,
        }))
    }

    fn open_audio_encoder(
        &self,
        config: &AudioEncoderConfig,
    ) -> Result<Box<dyn AudioPacketEncoder>, String> {
        let codec = MediaCodec::from_rfc6381(&config.codec)
            .filter(|c| c.is_audio())
            .ok_or_else(|| format!("unsupported audio codec '{}'", config.codec))?;
        Ok(Box::new(SwAudioEncoder {
            config: config.clone(),
            codec,
            emitted_any: false,
        }))
    }
}

fn software_decoder() -> Arc<dyn MediaDecoder> {
    static DEC: OnceLock<Arc<dyn MediaDecoder>> = OnceLock::new();
    DEC.get_or_init(|| Arc::new(SoftwarePacketCodec)).clone()
}

fn software_encoder() -> Arc<dyn MediaEncoder> {
    static ENC: OnceLock<Arc<dyn MediaEncoder>> = OnceLock::new();
    ENC.get_or_init(|| Arc::new(SoftwarePacketCodec)).clone()
}

fn tagged_proto(object_prototype: &ObjectHandle, tag: &str) -> ObjectHandle {
    let obj = new_object(JsObject::with_prototype(
        Some(object_prototype.clone()),
        ObjectClass::Ordinary,
    ));
    obj.borrow_mut().define(
        "@@toStringTag".to_string(),
        Property {
            writable: false,
            ..Property::hidden(Value::String(tag.into()))
        },
    );
    obj
}

fn wc_native(member: WebCodecsMember) -> Native {
    Native::WebCodecs(member)
}

fn add_method(
    build: &Builder,
    target: &ObjectHandle,
    name: &str,
    member: WebCodecsMember,
    len: u32,
) {
    let f = build.function(wc_native(member), name, len);
    target
        .borrow_mut()
        .define_key(name, Property::hidden(Value::Object(f)));
}

fn add_getter(
    build: &Builder,
    target: &ObjectHandle,
    name: &str,
    get: WebCodecsMember,
    set: Option<WebCodecsMember>,
) {
    build.getter(target, name, wc_native(get), set.map(wc_native));
}

#[cfg_attr(debug_assertions, inline(never))]
fn init_data_protos(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> (ObjectHandle, ObjectHandle, ObjectHandle, ObjectHandle) {
    use WebCodecsMember as M;

    let encoded_video_chunk = tagged_proto(object_prototype, "EncodedVideoChunk");
    let encoded_audio_chunk = tagged_proto(object_prototype, "EncodedAudioChunk");
    for proto in [&encoded_video_chunk, &encoded_audio_chunk] {
        add_getter(build, proto, "type", M::ChunkType, None);
        add_getter(build, proto, "timestamp", M::ChunkTimestamp, None);
        add_getter(build, proto, "duration", M::ChunkDuration, None);
        add_getter(build, proto, "byteLength", M::ChunkByteLength, None);
        add_method(build, proto, "copyTo", M::ChunkCopyTo, 1);
    }
    let v_chunk_ctor = build.constructor(
        wc_native(M::EncodedVideoChunkCtor),
        "EncodedVideoChunk",
        1,
        &encoded_video_chunk,
    );
    let a_chunk_ctor = build.constructor(
        wc_native(M::EncodedAudioChunkCtor),
        "EncodedAudioChunk",
        1,
        &encoded_audio_chunk,
    );
    globals.push(("EncodedVideoChunk", Value::Object(v_chunk_ctor)));
    globals.push(("EncodedAudioChunk", Value::Object(a_chunk_ctor)));

    let video_frame = tagged_proto(object_prototype, "VideoFrame");
    for (name, m) in [
        ("format", M::VideoFrameFormat),
        ("codedWidth", M::VideoFrameCodedWidth),
        ("codedHeight", M::VideoFrameCodedHeight),
        ("displayWidth", M::VideoFrameDisplayWidth),
        ("displayHeight", M::VideoFrameDisplayHeight),
        ("codedRect", M::VideoFrameCodedRect),
        ("visibleRect", M::VideoFrameVisibleRect),
        ("timestamp", M::VideoFrameTimestamp),
        ("duration", M::VideoFrameDuration),
    ] {
        add_getter(build, &video_frame, name, m, None);
    }
    for (name, m, len) in [
        ("allocationSize", M::VideoFrameAllocationSize, 0),
        ("copyTo", M::VideoFrameCopyTo, 1),
        ("clone", M::VideoFrameClone, 0),
        ("close", M::VideoFrameClose, 0),
    ] {
        add_method(build, &video_frame, name, m, len);
    }
    let vf_ctor = build.constructor(wc_native(M::VideoFrameCtor), "VideoFrame", 1, &video_frame);
    globals.push(("VideoFrame", Value::Object(vf_ctor)));

    let audio_data = tagged_proto(object_prototype, "AudioData");
    for (name, m) in [
        ("format", M::AudioDataFormat),
        ("sampleRate", M::AudioDataSampleRate),
        ("numberOfFrames", M::AudioDataNumberOfFrames),
        ("numberOfChannels", M::AudioDataNumberOfChannels),
        ("duration", M::AudioDataDuration),
        ("timestamp", M::AudioDataTimestamp),
    ] {
        add_getter(build, &audio_data, name, m, None);
    }
    for (name, m, len) in [
        ("allocationSize", M::AudioDataAllocationSize, 1),
        ("copyTo", M::AudioDataCopyTo, 2),
        ("clone", M::AudioDataClone, 0),
        ("close", M::AudioDataClose, 0),
    ] {
        add_method(build, &audio_data, name, m, len);
    }
    let ad_ctor = build.constructor(wc_native(M::AudioDataCtor), "AudioData", 1, &audio_data);
    globals.push(("AudioData", Value::Object(ad_ctor)));

    (
        encoded_video_chunk,
        encoded_audio_chunk,
        video_frame,
        audio_data,
    )
}

#[cfg_attr(debug_assertions, inline(never))]
fn init_codec_protos(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> (
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
) {
    use WebCodecsMember as M;

    let video_decoder = tagged_proto(object_prototype, "VideoDecoder");
    add_getter(build, &video_decoder, "state", M::VideoDecoderState, None);
    add_getter(
        build,
        &video_decoder,
        "decodeQueueSize",
        M::VideoDecoderQueueSize,
        None,
    );
    for (name, m, len) in [
        ("configure", M::VideoDecoderConfigure, 1),
        ("decode", M::VideoDecoderDecode, 1),
        ("flush", M::VideoDecoderFlush, 0),
        ("reset", M::VideoDecoderReset, 0),
        ("close", M::VideoDecoderClose, 0),
    ] {
        add_method(build, &video_decoder, name, m, len);
    }
    let vd_ctor = build.constructor(
        wc_native(M::VideoDecoderCtor),
        "VideoDecoder",
        1,
        &video_decoder,
    );
    add_method(
        build,
        &vd_ctor,
        "isConfigSupported",
        M::VideoDecoderIsConfigSupported,
        1,
    );
    globals.push(("VideoDecoder", Value::Object(vd_ctor)));

    let audio_decoder = tagged_proto(object_prototype, "AudioDecoder");
    add_getter(build, &audio_decoder, "state", M::AudioDecoderState, None);
    add_getter(
        build,
        &audio_decoder,
        "decodeQueueSize",
        M::AudioDecoderQueueSize,
        None,
    );
    for (name, m, len) in [
        ("configure", M::AudioDecoderConfigure, 1),
        ("decode", M::AudioDecoderDecode, 1),
        ("flush", M::AudioDecoderFlush, 0),
        ("reset", M::AudioDecoderReset, 0),
        ("close", M::AudioDecoderClose, 0),
    ] {
        add_method(build, &audio_decoder, name, m, len);
    }
    let ad_ctor = build.constructor(
        wc_native(M::AudioDecoderCtor),
        "AudioDecoder",
        1,
        &audio_decoder,
    );
    add_method(
        build,
        &ad_ctor,
        "isConfigSupported",
        M::AudioDecoderIsConfigSupported,
        1,
    );
    globals.push(("AudioDecoder", Value::Object(ad_ctor)));

    let video_encoder = tagged_proto(object_prototype, "VideoEncoder");
    add_getter(build, &video_encoder, "state", M::VideoEncoderState, None);
    add_getter(
        build,
        &video_encoder,
        "encodeQueueSize",
        M::VideoEncoderQueueSize,
        None,
    );
    for (name, m, len) in [
        ("configure", M::VideoEncoderConfigure, 1),
        ("encode", M::VideoEncoderEncode, 1),
        ("flush", M::VideoEncoderFlush, 0),
        ("reset", M::VideoEncoderReset, 0),
        ("close", M::VideoEncoderClose, 0),
    ] {
        add_method(build, &video_encoder, name, m, len);
    }
    let ve_ctor = build.constructor(
        wc_native(M::VideoEncoderCtor),
        "VideoEncoder",
        1,
        &video_encoder,
    );
    add_method(
        build,
        &ve_ctor,
        "isConfigSupported",
        M::VideoEncoderIsConfigSupported,
        1,
    );
    globals.push(("VideoEncoder", Value::Object(ve_ctor)));

    let audio_encoder = tagged_proto(object_prototype, "AudioEncoder");
    add_getter(build, &audio_encoder, "state", M::AudioEncoderState, None);
    add_getter(
        build,
        &audio_encoder,
        "encodeQueueSize",
        M::AudioEncoderQueueSize,
        None,
    );
    for (name, m, len) in [
        ("configure", M::AudioEncoderConfigure, 1),
        ("encode", M::AudioEncoderEncode, 1),
        ("flush", M::AudioEncoderFlush, 0),
        ("reset", M::AudioEncoderReset, 0),
        ("close", M::AudioEncoderClose, 0),
    ] {
        add_method(build, &audio_encoder, name, m, len);
    }
    let ae_ctor = build.constructor(
        wc_native(M::AudioEncoderCtor),
        "AudioEncoder",
        1,
        &audio_encoder,
    );
    add_method(
        build,
        &ae_ctor,
        "isConfigSupported",
        M::AudioEncoderIsConfigSupported,
        1,
    );
    globals.push(("AudioEncoder", Value::Object(ae_ctor)));

    let image_decoder = tagged_proto(object_prototype, "ImageDecoder");
    for (name, m) in [
        ("type", M::ImageDecoderType),
        ("complete", M::ImageDecoderComplete),
        ("completed", M::ImageDecoderCompleted),
        ("tracks", M::ImageDecoderTracks),
    ] {
        add_getter(build, &image_decoder, name, m, None);
    }
    for (name, m, len) in [
        ("decode", M::ImageDecoderDecode, 0),
        ("reset", M::ImageDecoderReset, 0),
        ("close", M::ImageDecoderClose, 0),
    ] {
        add_method(build, &image_decoder, name, m, len);
    }
    let id_ctor = build.constructor(
        wc_native(M::ImageDecoderCtor),
        "ImageDecoder",
        1,
        &image_decoder,
    );
    add_method(
        build,
        &id_ctor,
        "isTypeSupported",
        M::ImageDecoderIsTypeSupported,
        1,
    );
    globals.push(("ImageDecoder", Value::Object(id_ctor)));

    let image_track_list = tagged_proto(object_prototype, "ImageTrackList");
    add_getter(
        build,
        &image_track_list,
        "ready",
        M::ImageTrackListReady,
        None,
    );
    add_getter(
        build,
        &image_track_list,
        "selectedIndex",
        M::ImageTrackListSelectedIndex,
        None,
    );
    add_getter(
        build,
        &image_track_list,
        "selectedTrack",
        M::ImageTrackListSelectedTrack,
        None,
    );
    add_getter(
        build,
        &image_track_list,
        "length",
        M::ImageTrackListLength,
        None,
    );
    let itl_ctor = build.constructor(
        Native::IllegalConstructor,
        "ImageTrackList",
        0,
        &image_track_list,
    );
    globals.push(("ImageTrackList", Value::Object(itl_ctor)));

    let image_track = tagged_proto(object_prototype, "ImageTrack");
    add_getter(build, &image_track, "animated", M::ImageTrackAnimated, None);
    add_getter(
        build,
        &image_track,
        "frameCount",
        M::ImageTrackFrameCount,
        None,
    );
    add_getter(
        build,
        &image_track,
        "repetitionCount",
        M::ImageTrackRepetitionCount,
        None,
    );
    add_getter(
        build,
        &image_track,
        "selected",
        M::ImageTrackSelectedGet,
        Some(M::ImageTrackSelectedSet),
    );
    let it_ctor = build.constructor(Native::IllegalConstructor, "ImageTrack", 0, &image_track);
    globals.push(("ImageTrack", Value::Object(it_ctor)));

    (
        video_decoder,
        audio_decoder,
        video_encoder,
        audio_encoder,
        image_decoder,
        image_track_list,
        image_track,
    )
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> WebCodecsInterfaces {
    let (encoded_video_chunk, encoded_audio_chunk, video_frame, audio_data) =
        init_data_protos(build, object_prototype, globals);
    let (
        video_decoder,
        audio_decoder,
        video_encoder,
        audio_encoder,
        image_decoder,
        image_track_list,
        image_track,
    ) = init_codec_protos(build, object_prototype, globals);
    WebCodecsInterfaces {
        encoded_video_chunk,
        encoded_audio_chunk,
        video_frame,
        audio_data,
        video_decoder,
        audio_decoder,
        video_encoder,
        audio_encoder,
        image_decoder,
        image_track_list,
        image_track,
    }
}

fn wc_obj(value: &Value) -> Option<WebCodecsObject> {
    let Value::Object(obj) = value else {
        return None;
    };
    match &obj.borrow().class {
        ObjectClass::WebCodecs(wc) => Some((**wc).clone()),
        _ => None,
    }
}

fn rgba_to_bgra(src: &[u8]) -> Vec<u8> {
    let mut out = src.to_vec();
    for px in out.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    out
}

fn bgra_to_rgba(src: &[u8]) -> Vec<u8> {
    rgba_to_bgra(src)
}

fn decoder_state_str(state: DecoderQueueState) -> &'static str {
    match state {
        DecoderQueueState::Unconfigured => "unconfigured",
        DecoderQueueState::Configured => "configured",
        DecoderQueueState::Closed => "closed",
    }
}

fn encoder_state_str(state: EncoderQueueState) -> &'static str {
    match state {
        EncoderQueueState::Unconfigured => "unconfigured",
        EncoderQueueState::Configured => "configured",
        EncoderQueueState::Closed => "closed",
    }
}

fn parse_hw_accel(value: &str) -> HardwareAcceleration {
    match value {
        "prefer-hardware" => HardwareAcceleration::PreferHardware,
        "prefer-software" => HardwareAcceleration::PreferSoftware,
        _ => HardwareAcceleration::NoPreference,
    }
}

fn audio_format_str(format: AudioSampleFormat) -> &'static str {
    match format {
        AudioSampleFormat::F32 => "f32",
        AudioSampleFormat::F32Planar => "f32-planar",
    }
}

impl ScriptRuntime {
    fn active_media_decoder(&self) -> Arc<dyn MediaDecoder> {
        self.media.decoder.clone().unwrap_or_else(software_decoder)
    }

    fn active_media_encoder(&self) -> Arc<dyn MediaEncoder> {
        self.media.encoder.clone().unwrap_or_else(software_encoder)
    }

    // returns ok(some) for an open VideoFrame, ok(none) for non-VideoFrame, err(()) if closed
    pub(super) fn video_frame_rgba(
        &self,
        value: &Value,
    ) -> Result<Option<(u32, u32, Vec<u8>)>, ()> {
        let Some(WebCodecsObject::VideoFrame(vf)) = wc_obj(value) else {
            return Ok(None);
        };
        let inner = vf.inner.borrow();
        if inner.closed {
            return Err(());
        }
        let mut rgba = inner.pixels.clone();
        match inner.format {
            VideoPixelFormat::Rgba => {}
            VideoPixelFormat::Rgbx => {
                for px in rgba.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
            }
            VideoPixelFormat::Bgra => {
                for px in rgba.as_chunks_mut::<4>().0 {
                    px.swap(0, 2);
                }
            }
            VideoPixelFormat::Bgrx => {
                for px in rgba.as_chunks_mut::<4>().0 {
                    px.swap(0, 2);
                    px[3] = 255;
                }
            }
        }
        Ok(Some((inner.coded_width, inner.coded_height, rgba)))
    }

    fn new_wc_object(
        &mut self,
        prototype: ObjectHandle,
        class: WebCodecsObject,
        new_target: Option<&Value>,
    ) -> Result<ObjectHandle, ScriptError> {
        let proto = match new_target {
            Some(target) if matches!(target, Value::Object(_)) => {
                self.prototype_from_constructor(target)?
            }
            _ => prototype,
        };
        let obj = new_object(JsObject::with_prototype(
            Some(proto),
            ObjectClass::WebCodecs(Rc::new(class)),
        ));
        self.tag_object_realm(&obj);
        Ok(obj)
    }

    fn read_buffer_source(&mut self, value: &Value) -> Result<Vec<u8>, ScriptError> {
        match value {
            Value::Bytes(bytes) => {
                let b = bytes.borrow();
                if b.detached {
                    return Err(self.type_error("ArrayBuffer is detached"));
                }
                Ok(b.bytes.clone())
            }
            Value::TypedArray(ta) => {
                let borrowed = ta.borrow();
                let b = borrowed.buffer.borrow();
                if b.detached {
                    return Err(self.type_error("TypedArray buffer is detached"));
                }
                let len = super::typed::element_count(&borrowed) * borrowed.kind.size();
                let end = borrowed
                    .start
                    .checked_add(len)
                    .ok_or_else(|| self.range_error("TypedArray range overflow"))?;
                if end > b.bytes.len() {
                    return Err(self.range_error("TypedArray out of bounds"));
                }
                Ok(b.bytes[borrowed.start..end].to_vec())
            }
            Value::Object(obj) => {
                let slice = match &obj.borrow().class {
                    ObjectClass::DataView(view) => {
                        let b = view.buffer.borrow();
                        if b.detached {
                            return Err(self.type_error("DataView buffer is detached"));
                        }
                        let end = if view.tracking {
                            b.bytes.len()
                        } else {
                            view.end
                        };
                        if view.start > end || end > b.bytes.len() {
                            return Err(self.range_error("DataView out of bounds"));
                        }
                        Some(b.bytes[view.start..end].to_vec())
                    }
                    _ => None,
                };
                slice.ok_or_else(|| self.type_error("Expected an ArrayBuffer or ArrayBufferView"))
            }
            _ => Err(self.type_error("Expected an ArrayBuffer or ArrayBufferView")),
        }
    }

    fn write_buffer_source(&mut self, dest: &Value, src: &[u8]) -> Result<(), ScriptError> {
        match dest {
            Value::Bytes(bytes) => {
                let mut b = bytes.borrow_mut();
                if b.detached {
                    return Err(self.type_error("Destination ArrayBuffer is detached"));
                }
                if b.bytes.len() < src.len() {
                    return Err(self.type_error("Destination buffer is too small"));
                }
                b.bytes[..src.len()].copy_from_slice(src);
                Ok(())
            }
            Value::TypedArray(ta) => {
                let borrowed = ta.borrow();
                let byte_len = super::typed::element_count(&borrowed) * borrowed.kind.size();
                let mut b = borrowed.buffer.borrow_mut();
                if b.detached {
                    return Err(self.type_error("Destination TypedArray buffer is detached"));
                }
                if byte_len < src.len() {
                    return Err(self.type_error("Destination buffer is too small"));
                }
                let start = borrowed.start;
                if start + src.len() > b.bytes.len() {
                    return Err(self.type_error("Destination buffer out of bounds"));
                }
                b.bytes[start..start + src.len()].copy_from_slice(src);
                Ok(())
            }
            Value::Object(obj) => {
                let target = match &obj.borrow().class {
                    ObjectClass::DataView(view) => {
                        let b = view.buffer.borrow();
                        if b.detached {
                            return Err(self.type_error("Destination DataView buffer is detached"));
                        }
                        let end = if view.tracking {
                            b.bytes.len()
                        } else {
                            view.end
                        };
                        let len = end.saturating_sub(view.start);
                        Some((view.buffer.clone(), view.start, len))
                    }
                    _ => None,
                };
                let Some((bytes, start, len)) = target else {
                    return Err(self.type_error("Expected a destination ArrayBuffer or view"));
                };
                if len < src.len() {
                    return Err(self.type_error("Destination buffer is too small"));
                }
                let mut b = bytes.borrow_mut();
                b.bytes[start..start + src.len()].copy_from_slice(src);
                Ok(())
            }
            _ => Err(self.type_error("Expected a destination ArrayBuffer or view")),
        }
    }

    fn require_init_callbacks(&mut self, init: &Value) -> Result<(Value, Value), ScriptError> {
        if is_primitive(init) {
            return Err(self.type_error("WebCodecs init argument must be an object"));
        }
        let output = self.get_property(init, "output")?;
        if !is_callable(&output) {
            return Err(self.type_error("init.output must be a function"));
        }
        let error = self.get_property(init, "error")?;
        if !is_callable(&error) {
            return Err(self.type_error("init.error must be a function"));
        }
        Ok((output, error))
    }

    fn report_codec_error(&mut self, error_cb: &Value, name: &str, msg: &str) {
        let err_val = dom_exception(name, msg);
        let _ = self.call_function(error_cb.clone(), Value::Undefined, vec![err_val]);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn construct_webcodecs(
        &mut self,
        member: &WebCodecsMember,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        use WebCodecsMember as M;
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let second = arguments.get(1).cloned().unwrap_or(Value::Undefined);
        match member {
            M::EncodedVideoChunkCtor => self.construct_encoded_chunk(&first, true, &new_target),
            M::EncodedAudioChunkCtor => self.construct_encoded_chunk(&first, false, &new_target),
            M::VideoFrameCtor => self.construct_video_frame(&first, &second, &new_target),
            M::AudioDataCtor => self.construct_audio_data(&first, &new_target),
            M::VideoDecoderCtor => {
                let (output, error) = self.require_init_callbacks(&first)?;
                let state = Rc::new(VideoDecoderState {
                    output,
                    error,
                    inner: RefCell::new(VideoDecoderInner {
                        queue: None,
                        closed: false,
                        generation: 0,
                    }),
                });
                let obj = self.new_wc_object(
                    self.intrinsics.webcodecs.video_decoder.clone(),
                    WebCodecsObject::VideoDecoder(state),
                    Some(&new_target),
                )?;
                Ok(Value::Object(obj))
            }
            M::AudioDecoderCtor => {
                let (output, error) = self.require_init_callbacks(&first)?;
                let state = Rc::new(AudioDecoderState {
                    output,
                    error,
                    inner: RefCell::new(AudioDecoderInner {
                        queue: None,
                        closed: false,
                        generation: 0,
                    }),
                });
                let obj = self.new_wc_object(
                    self.intrinsics.webcodecs.audio_decoder.clone(),
                    WebCodecsObject::AudioDecoder(state),
                    Some(&new_target),
                )?;
                Ok(Value::Object(obj))
            }
            M::VideoEncoderCtor => {
                let (output, error) = self.require_init_callbacks(&first)?;
                let state = Rc::new(VideoEncoderState {
                    output,
                    error,
                    inner: RefCell::new(VideoEncoderInner {
                        host: None,
                        closed: false,
                        generation: 0,
                    }),
                });
                let obj = self.new_wc_object(
                    self.intrinsics.webcodecs.video_encoder.clone(),
                    WebCodecsObject::VideoEncoder(state),
                    Some(&new_target),
                )?;
                Ok(Value::Object(obj))
            }
            M::AudioEncoderCtor => {
                let (output, error) = self.require_init_callbacks(&first)?;
                let state = Rc::new(AudioEncoderState {
                    output,
                    error,
                    inner: RefCell::new(AudioEncoderInner {
                        host: None,
                        closed: false,
                        generation: 0,
                    }),
                });
                let obj = self.new_wc_object(
                    self.intrinsics.webcodecs.audio_encoder.clone(),
                    WebCodecsObject::AudioEncoder(state),
                    Some(&new_target),
                )?;
                Ok(Value::Object(obj))
            }
            M::ImageDecoderCtor => self.construct_image_decoder(&first, &new_target),
            _ => Err(self.type_error("Illegal constructor")),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn construct_encoded_chunk(
        &mut self,
        init: &Value,
        is_video: bool,
        new_target: &Value,
    ) -> Result<Value, ScriptError> {
        if is_primitive(init) {
            return Err(self.type_error("EncodedChunk init must be an object"));
        }
        let type_val = self.get_property(init, "type")?;
        let type_str = self.coerce_string(type_val)?;
        let kind = match type_str.as_str() {
            "key" => EncodedChunkKind::Key,
            "delta" => EncodedChunkKind::Delta,
            other => return Err(self.type_error(format!("Invalid chunk type '{other}'"))),
        };
        let ts_val = self.get_property(init, "timestamp")?;
        let ts_f = self.coerce_number(ts_val)?;
        if !ts_f.is_finite() {
            return Err(self.type_error("EncodedChunk timestamp must be finite"));
        }
        let timestamp_us = ts_f as i64;
        let duration_us = match self.get_property(init, "duration")? {
            Value::Undefined | Value::Null => None,
            v => {
                let d = self.coerce_number(v)?;
                if !d.is_finite() || d < 0.0 {
                    return Err(self.type_error("EncodedChunk duration must be non-negative"));
                }
                Some(d as u64)
            }
        };
        let data_val = self.get_property(init, "data")?;
        let bytes = self.read_buffer_source(&data_val)?;
        if bytes.len() > MAX_CHUNK_BYTES {
            return Err(self.range_error("EncodedChunk data exceeds size limit"));
        }
        let state = Rc::new(EncodedChunkState {
            is_video,
            kind,
            timestamp_us,
            duration_us,
            data: MediaBytes::from(bytes),
        });
        let proto = if is_video {
            self.intrinsics.webcodecs.encoded_video_chunk.clone()
        } else {
            self.intrinsics.webcodecs.encoded_audio_chunk.clone()
        };
        let obj = self.new_wc_object(
            proto,
            WebCodecsObject::EncodedChunk(state),
            Some(new_target),
        )?;
        Ok(Value::Object(obj))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn construct_video_frame(
        &mut self,
        source: &Value,
        init: &Value,
        new_target: &Value,
    ) -> Result<Value, ScriptError> {
        if let Some(WebCodecsObject::VideoFrame(existing)) = wc_obj(source) {
            let src = existing.inner.borrow();
            if src.closed {
                return Err(self.throw_value(dom_exception(
                    "InvalidStateError",
                    "Source VideoFrame is closed",
                )));
            }
            let mut inner = VideoFrameInner {
                closed: false,
                format: src.format,
                coded_width: src.coded_width,
                coded_height: src.coded_height,
                display_width: src.display_width,
                display_height: src.display_height,
                timestamp_us: src.timestamp_us,
                duration_us: src.duration_us,
                pixels: src.pixels.clone(),
            };
            drop(src);
            if !is_primitive(init) {
                if let Value::Number(ts) = self.get_property(init, "timestamp")? {
                    inner.timestamp_us = ts as i64;
                }
                if let Value::Number(dur) = self.get_property(init, "duration")?
                    && dur >= 0.0
                {
                    inner.duration_us = Some(dur as u64);
                }
            }
            let obj = self.new_wc_object(
                self.intrinsics.webcodecs.video_frame.clone(),
                WebCodecsObject::VideoFrame(Rc::new(VideoFrameState {
                    inner: RefCell::new(inner),
                })),
                Some(new_target),
            )?;
            return Ok(Value::Object(obj));
        }
        if is_primitive(init) {
            return Err(self.type_error("VideoFrame buffer init must be an object"));
        }
        let fmt_val = self.get_property(init, "format")?;
        let fmt_str = self.coerce_string(fmt_val)?;
        let Some(format) = VideoPixelFormat::parse(&fmt_str) else {
            return Err(self.type_error(format!("Unsupported VideoPixelFormat '{fmt_str}'")));
        };
        let cw_val = self.get_property(init, "codedWidth")?;
        let coded_width = self.coerce_uint32(cw_val)?;
        let ch_val = self.get_property(init, "codedHeight")?;
        let coded_height = self.coerce_uint32(ch_val)?;
        if coded_width == 0 || coded_height == 0 {
            return Err(self.type_error("VideoFrame dimensions must be positive"));
        }
        let expected = (coded_width as usize)
            .checked_mul(coded_height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| self.range_error("VideoFrame byte size overflow"))?;
        if expected > MAX_VIDEO_FRAME_BYTES {
            return Err(self.range_error("VideoFrame exceeds maximum size"));
        }
        let bytes = self.read_buffer_source(source)?;
        if bytes.len() < expected {
            return Err(self.type_error("VideoFrame data buffer is too small"));
        }
        let ts_val = self.get_property(init, "timestamp")?;
        let timestamp_us = self.coerce_number(ts_val)? as i64;
        let duration_us = match self.get_property(init, "duration")? {
            Value::Undefined | Value::Null => None,
            v => Some(self.coerce_number(v)?.max(0.0) as u64),
        };
        let display_width = match self.get_property(init, "displayWidth")? {
            Value::Undefined => coded_width,
            v => self.coerce_uint32(v)?.max(1),
        };
        let display_height = match self.get_property(init, "displayHeight")? {
            Value::Undefined => coded_height,
            v => self.coerce_uint32(v)?.max(1),
        };
        let state = Rc::new(VideoFrameState {
            inner: RefCell::new(VideoFrameInner {
                closed: false,
                format,
                coded_width,
                coded_height,
                display_width,
                display_height,
                timestamp_us,
                duration_us,
                pixels: bytes[..expected].to_vec(),
            }),
        });
        let obj = self.new_wc_object(
            self.intrinsics.webcodecs.video_frame.clone(),
            WebCodecsObject::VideoFrame(state),
            Some(new_target),
        )?;
        Ok(Value::Object(obj))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn construct_audio_data(
        &mut self,
        init: &Value,
        new_target: &Value,
    ) -> Result<Value, ScriptError> {
        if is_primitive(init) {
            return Err(self.type_error("AudioData init must be an object"));
        }
        let fmt_val = self.get_property(init, "format")?;
        let fmt_str = self.coerce_string(fmt_val)?;
        let sr_val = self.get_property(init, "sampleRate")?;
        let sample_rate = self.coerce_uint32(sr_val)?;
        let nf_val = self.get_property(init, "numberOfFrames")?;
        let number_of_frames = self.coerce_uint32(nf_val)?;
        let nc_val = self.get_property(init, "numberOfChannels")?;
        let number_of_channels = self.coerce_uint32(nc_val)?;
        let ts_val = self.get_property(init, "timestamp")?;
        let timestamp_us = self.coerce_number(ts_val)? as i64;
        if sample_rate == 0 || number_of_frames == 0 || number_of_channels == 0 {
            return Err(self.type_error("AudioData rate, frames, and channels must be positive"));
        }
        let total_samples = (number_of_frames as usize)
            .checked_mul(number_of_channels as usize)
            .ok_or_else(|| self.range_error("AudioData sample count overflow"))?;
        let data_val = self.get_property(init, "data")?;
        let raw = self.read_buffer_source(&data_val)?;
        let (format, samples) = match fmt_str.as_str() {
            "f32" | "f32-planar" => {
                let need = total_samples
                    .checked_mul(4)
                    .ok_or_else(|| self.range_error("AudioData byte size overflow"))?;
                if need > MAX_AUDIO_DATA_BYTES {
                    return Err(self.range_error("AudioData exceeds maximum size"));
                }
                if raw.len() < need {
                    return Err(self.type_error("AudioData buffer is too small"));
                }
                let mut out = Vec::with_capacity(total_samples);
                for &bytes in raw[..need].as_chunks::<4>().0 {
                    out.push(f32::from_le_bytes(bytes));
                }
                let fmt = if fmt_str == "f32-planar" {
                    AudioSampleFormat::F32Planar
                } else {
                    AudioSampleFormat::F32
                };
                (fmt, out)
            }
            "s16" | "s16-planar" => {
                let need = total_samples
                    .checked_mul(2)
                    .ok_or_else(|| self.range_error("AudioData byte size overflow"))?;
                if need
                    .checked_mul(2)
                    .is_none_or(|decoded| decoded > MAX_AUDIO_DATA_BYTES)
                {
                    return Err(self.range_error("AudioData exceeds maximum size"));
                }
                if raw.len() < need {
                    return Err(self.type_error("AudioData buffer is too small"));
                }
                let mut out = Vec::with_capacity(total_samples);
                for &bytes in raw[..need].as_chunks::<2>().0 {
                    out.push(f32::from(i16::from_le_bytes(bytes)) / 32768.0);
                }
                let fmt = if fmt_str == "s16-planar" {
                    AudioSampleFormat::F32Planar
                } else {
                    AudioSampleFormat::F32
                };
                (fmt, out)
            }
            other => {
                return Err(self.type_error(format!("Unsupported AudioSampleFormat '{other}'")));
            }
        };
        let duration_us = (u64::from(number_of_frames) * 1_000_000) / u64::from(sample_rate);
        let state = Rc::new(AudioDataState {
            inner: RefCell::new(AudioDataInner {
                closed: false,
                data: DecodedAudioData {
                    timestamp_us,
                    duration_us,
                    sample_rate,
                    number_of_channels,
                    number_of_frames,
                    format,
                    samples,
                },
            }),
        });
        let obj = self.new_wc_object(
            self.intrinsics.webcodecs.audio_data.clone(),
            WebCodecsObject::AudioData(state),
            Some(new_target),
        )?;
        Ok(Value::Object(obj))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn construct_image_decoder(
        &mut self,
        init: &Value,
        new_target: &Value,
    ) -> Result<Value, ScriptError> {
        if is_primitive(init) {
            return Err(self.type_error("ImageDecoder init must be an object"));
        }
        let type_val = self.get_property(init, "type")?;
        let mime_type = self.coerce_string(type_val)?;
        let data_val = self.get_property(init, "data")?;
        let bytes = self.read_buffer_source(&data_val)?;
        let prefer_animation = match self.get_property(init, "preferAnimation")? {
            Value::Undefined => None,
            v => Some(v.truthy()),
        };
        let host = HostImageDecoder::new(ImageDecoderConfig {
            mime_type: mime_type.clone(),
            data: MediaBytes::from(bytes),
            prefer_animation,
        })
        .map_err(|msg| self.throw_value(dom_exception("NotSupportedError", &msg)))?;
        let info = host.track().clone();
        let track_state = Rc::new(ImageTrackState {
            animated: info.animated,
            frame_count: info.frame_count,
            repetition_count: info.repetition_count,
            selected: Cell::new(true),
        });
        let track_obj = self.new_wc_object(
            self.intrinsics.webcodecs.image_track.clone(),
            WebCodecsObject::ImageTrack(track_state),
            None,
        )?;
        let ready = self.fulfilled_promise(Value::Undefined);
        let tracks_state = Rc::new(ImageTrackListState {
            ready,
            track_obj: track_obj.clone(),
        });
        let tracks_obj = self.new_wc_object(
            self.intrinsics.webcodecs.image_track_list.clone(),
            WebCodecsObject::ImageTrackList(tracks_state),
            None,
        )?;
        tracks_obj
            .borrow_mut()
            .define("0".to_string(), Property::data(Value::Object(track_obj)));
        let completed = self.fulfilled_promise(Value::Undefined);
        let state = Rc::new(ImageDecoderState {
            mime_type: info.mime_type,
            completed,
            tracks_obj,
            decoder: RefCell::new(host),
        });
        let obj = self.new_wc_object(
            self.intrinsics.webcodecs.image_decoder.clone(),
            WebCodecsObject::ImageDecoder(state),
            Some(new_target),
        )?;
        Ok(Value::Object(obj))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn call_webcodecs(
        &mut self,
        member: &WebCodecsMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        use WebCodecsMember as M;
        match member {
            M::EncodedVideoChunkCtor
            | M::EncodedAudioChunkCtor
            | M::VideoFrameCtor
            | M::AudioDataCtor
            | M::VideoDecoderCtor
            | M::AudioDecoderCtor
            | M::VideoEncoderCtor
            | M::AudioEncoderCtor
            | M::ImageDecoderCtor => Err(self.type_error("WebCodecs constructor requires 'new'")),
            M::ChunkType
            | M::ChunkTimestamp
            | M::ChunkDuration
            | M::ChunkByteLength
            | M::ChunkCopyTo
            | M::VideoFrameFormat
            | M::VideoFrameCodedWidth
            | M::VideoFrameCodedHeight
            | M::VideoFrameDisplayWidth
            | M::VideoFrameDisplayHeight
            | M::VideoFrameCodedRect
            | M::VideoFrameVisibleRect
            | M::VideoFrameTimestamp
            | M::VideoFrameDuration
            | M::VideoFrameAllocationSize
            | M::VideoFrameCopyTo
            | M::VideoFrameClone
            | M::VideoFrameClose
            | M::AudioDataFormat
            | M::AudioDataSampleRate
            | M::AudioDataNumberOfFrames
            | M::AudioDataNumberOfChannels
            | M::AudioDataDuration
            | M::AudioDataTimestamp
            | M::AudioDataAllocationSize
            | M::AudioDataCopyTo
            | M::AudioDataClone
            | M::AudioDataClose => self.call_webcodecs_data(member, this, &arguments),
            M::VideoDecoderIsConfigSupported
            | M::VideoDecoderState
            | M::VideoDecoderQueueSize
            | M::VideoDecoderConfigure
            | M::VideoDecoderDecode
            | M::VideoDecoderFlush
            | M::VideoDecoderReset
            | M::VideoDecoderClose
            | M::CompleteVideoDecodeFlush(_)
            | M::AudioDecoderIsConfigSupported
            | M::AudioDecoderState
            | M::AudioDecoderQueueSize
            | M::AudioDecoderConfigure
            | M::AudioDecoderDecode
            | M::AudioDecoderFlush
            | M::AudioDecoderReset
            | M::AudioDecoderClose
            | M::CompleteAudioDecodeFlush(_) => {
                self.call_webcodecs_decoders(member, this, &arguments)
            }
            M::VideoEncoderIsConfigSupported
            | M::VideoEncoderState
            | M::VideoEncoderQueueSize
            | M::VideoEncoderConfigure
            | M::VideoEncoderEncode
            | M::VideoEncoderFlush
            | M::VideoEncoderReset
            | M::VideoEncoderClose
            | M::CompleteVideoEncodeFlush(_)
            | M::AudioEncoderIsConfigSupported
            | M::AudioEncoderState
            | M::AudioEncoderQueueSize
            | M::AudioEncoderConfigure
            | M::AudioEncoderEncode
            | M::AudioEncoderFlush
            | M::AudioEncoderReset
            | M::AudioEncoderClose
            | M::CompleteAudioEncodeFlush(_) => {
                self.call_webcodecs_encoders(member, this, &arguments)
            }
            M::ImageDecoderIsTypeSupported
            | M::ImageDecoderType
            | M::ImageDecoderComplete
            | M::ImageDecoderCompleted
            | M::ImageDecoderTracks
            | M::ImageDecoderDecode
            | M::ImageDecoderReset
            | M::ImageDecoderClose
            | M::ImageTrackListReady
            | M::ImageTrackListSelectedIndex
            | M::ImageTrackListSelectedTrack
            | M::ImageTrackListLength
            | M::ImageTrackAnimated
            | M::ImageTrackFrameCount
            | M::ImageTrackRepetitionCount
            | M::ImageTrackSelectedGet
            | M::ImageTrackSelectedSet => self.call_webcodecs_image(member, this, &arguments),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_webcodecs_data(
        &mut self,
        member: &WebCodecsMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use WebCodecsMember as M;
        let Some(obj) = wc_obj(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        match (member, obj) {
            (M::ChunkType, WebCodecsObject::EncodedChunk(c)) => Ok(Value::String(
                match c.kind {
                    EncodedChunkKind::Key => "key",
                    EncodedChunkKind::Delta => "delta",
                }
                .into(),
            )),
            (M::ChunkTimestamp, WebCodecsObject::EncodedChunk(c)) => {
                Ok(Value::Number(c.timestamp_us as f64))
            }
            (M::ChunkDuration, WebCodecsObject::EncodedChunk(c)) => Ok(c
                .duration_us
                .map_or(Value::Null, |d| Value::Number(d as f64))),
            (M::ChunkByteLength, WebCodecsObject::EncodedChunk(c)) => {
                Ok(Value::Number(c.data.len() as f64))
            }
            (M::ChunkCopyTo, WebCodecsObject::EncodedChunk(c)) => {
                let dest = arguments.first().cloned().unwrap_or(Value::Undefined);
                self.write_buffer_source(&dest, c.data.as_ref())?;
                Ok(Value::Undefined)
            }
            (M::VideoFrameFormat, WebCodecsObject::VideoFrame(f)) => {
                let inner = f.inner.borrow();
                if inner.closed {
                    Ok(Value::Null)
                } else {
                    Ok(Value::String(inner.format.as_str().into()))
                }
            }
            (M::VideoFrameCodedWidth, WebCodecsObject::VideoFrame(f)) => {
                let inner = f.inner.borrow();
                Ok(Value::Number(if inner.closed {
                    0.0
                } else {
                    f64::from(inner.coded_width)
                }))
            }
            (M::VideoFrameCodedHeight, WebCodecsObject::VideoFrame(f)) => {
                let inner = f.inner.borrow();
                Ok(Value::Number(if inner.closed {
                    0.0
                } else {
                    f64::from(inner.coded_height)
                }))
            }
            (M::VideoFrameDisplayWidth, WebCodecsObject::VideoFrame(f)) => {
                let inner = f.inner.borrow();
                Ok(Value::Number(if inner.closed {
                    0.0
                } else {
                    f64::from(inner.display_width)
                }))
            }
            (M::VideoFrameDisplayHeight, WebCodecsObject::VideoFrame(f)) => {
                let inner = f.inner.borrow();
                Ok(Value::Number(if inner.closed {
                    0.0
                } else {
                    f64::from(inner.display_height)
                }))
            }
            (M::VideoFrameCodedRect | M::VideoFrameVisibleRect, WebCodecsObject::VideoFrame(f)) => {
                let inner = f.inner.borrow();
                if inner.closed {
                    return Ok(Value::Null);
                }
                Ok(plain_object([
                    ("x".to_string(), Value::Number(0.0)),
                    ("y".to_string(), Value::Number(0.0)),
                    (
                        "width".to_string(),
                        Value::Number(f64::from(inner.coded_width)),
                    ),
                    (
                        "height".to_string(),
                        Value::Number(f64::from(inner.coded_height)),
                    ),
                ]))
            }
            (M::VideoFrameTimestamp, WebCodecsObject::VideoFrame(f)) => {
                Ok(Value::Number(f.inner.borrow().timestamp_us as f64))
            }
            (M::VideoFrameDuration, WebCodecsObject::VideoFrame(f)) => Ok(f
                .inner
                .borrow()
                .duration_us
                .map_or(Value::Null, |d| Value::Number(d as f64))),
            (M::VideoFrameAllocationSize, WebCodecsObject::VideoFrame(f)) => {
                let inner = f.inner.borrow();
                if inner.closed {
                    return Err(self
                        .throw_value(dom_exception("InvalidStateError", "VideoFrame is closed")));
                }
                Ok(Value::Number(inner.pixels.len() as f64))
            }
            (M::VideoFrameCopyTo, WebCodecsObject::VideoFrame(f)) => {
                let dest = arguments.first().cloned().unwrap_or(Value::Undefined);
                let opts = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let inner = f.inner.borrow();
                if inner.closed {
                    return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                        "InvalidStateError",
                        "VideoFrame is closed",
                    ))));
                }
                let src_fmt = inner.format;
                let width = inner.coded_width;
                let pixels = inner.pixels.clone();
                drop(inner);
                let desired_fmt = if !is_primitive(&opts) {
                    match self.get_property(&opts, "format")? {
                        Value::Undefined => src_fmt,
                        v => {
                            let s = self.coerce_string(v)?;
                            VideoPixelFormat::parse(&s).unwrap_or(src_fmt)
                        }
                    }
                } else {
                    src_fmt
                };
                let converted = match (src_fmt, desired_fmt) {
                    (
                        VideoPixelFormat::Rgba | VideoPixelFormat::Rgbx,
                        VideoPixelFormat::Bgra | VideoPixelFormat::Bgrx,
                    )
                    | (
                        VideoPixelFormat::Bgra | VideoPixelFormat::Bgrx,
                        VideoPixelFormat::Rgba | VideoPixelFormat::Rgbx,
                    ) => rgba_to_bgra(&pixels),
                    _ => pixels,
                };
                if let Err(e) = self.write_buffer_source(&dest, &converted) {
                    let reason = self.take_thrown(e);
                    return Ok(Value::Promise(self.rejected_promise_value(reason)));
                }
                let layout = plain_object([
                    ("offset".to_string(), Value::Number(0.0)),
                    ("stride".to_string(), Value::Number(f64::from(width * 4))),
                ]);
                Ok(Value::Promise(
                    self.fulfilled_promise(Self::new_array(vec![layout])),
                ))
            }
            (M::VideoFrameClone, WebCodecsObject::VideoFrame(f)) => {
                let src = f.inner.borrow();
                if src.closed {
                    return Err(self
                        .throw_value(dom_exception("InvalidStateError", "VideoFrame is closed")));
                }
                let cloned = VideoFrameInner {
                    closed: false,
                    format: src.format,
                    coded_width: src.coded_width,
                    coded_height: src.coded_height,
                    display_width: src.display_width,
                    display_height: src.display_height,
                    timestamp_us: src.timestamp_us,
                    duration_us: src.duration_us,
                    pixels: src.pixels.clone(),
                };
                drop(src);
                let obj = self.new_wc_object(
                    self.intrinsics.webcodecs.video_frame.clone(),
                    WebCodecsObject::VideoFrame(Rc::new(VideoFrameState {
                        inner: RefCell::new(cloned),
                    })),
                    None,
                )?;
                Ok(Value::Object(obj))
            }
            (M::VideoFrameClose, WebCodecsObject::VideoFrame(f)) => {
                let mut inner = f.inner.borrow_mut();
                inner.closed = true;
                inner.pixels.clear();
                inner.pixels.shrink_to_fit();
                Ok(Value::Undefined)
            }
            (M::AudioDataFormat, WebCodecsObject::AudioData(a)) => {
                let inner = a.inner.borrow();
                if inner.closed {
                    Ok(Value::Null)
                } else {
                    Ok(Value::String(audio_format_str(inner.data.format).into()))
                }
            }
            (M::AudioDataSampleRate, WebCodecsObject::AudioData(a)) => {
                let inner = a.inner.borrow();
                Ok(Value::Number(if inner.closed {
                    0.0
                } else {
                    f64::from(inner.data.sample_rate)
                }))
            }
            (M::AudioDataNumberOfFrames, WebCodecsObject::AudioData(a)) => {
                let inner = a.inner.borrow();
                Ok(Value::Number(if inner.closed {
                    0.0
                } else {
                    f64::from(inner.data.number_of_frames)
                }))
            }
            (M::AudioDataNumberOfChannels, WebCodecsObject::AudioData(a)) => {
                let inner = a.inner.borrow();
                Ok(Value::Number(if inner.closed {
                    0.0
                } else {
                    f64::from(inner.data.number_of_channels)
                }))
            }
            (M::AudioDataDuration, WebCodecsObject::AudioData(a)) => {
                let inner = a.inner.borrow();
                Ok(Value::Number(if inner.closed {
                    0.0
                } else {
                    inner.data.duration_us as f64
                }))
            }
            (M::AudioDataTimestamp, WebCodecsObject::AudioData(a)) => {
                Ok(Value::Number(a.inner.borrow().data.timestamp_us as f64))
            }
            (M::AudioDataAllocationSize, WebCodecsObject::AudioData(a)) => {
                let opts = arguments.first().cloned().unwrap_or(Value::Undefined);
                let inner = a.inner.borrow();
                if inner.closed {
                    return Err(
                        self.throw_value(dom_exception("InvalidStateError", "AudioData is closed"))
                    );
                }
                let frames = inner.data.number_of_frames as usize;
                let channels = inner.data.number_of_channels as usize;
                let planar = inner.data.format == AudioSampleFormat::F32Planar;
                drop(inner);
                let (frame_off, frame_cnt) =
                    self.parse_audio_copy_opts(&opts, frames, channels, planar)?;
                let sample_count = if planar {
                    frame_cnt
                } else {
                    frame_cnt * channels
                };
                let _ = frame_off;
                Ok(Value::Number((sample_count * 4) as f64))
            }
            (M::AudioDataCopyTo, WebCodecsObject::AudioData(a)) => {
                let dest = arguments.first().cloned().unwrap_or(Value::Undefined);
                let opts = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let inner = a.inner.borrow();
                if inner.closed {
                    return Err(
                        self.throw_value(dom_exception("InvalidStateError", "AudioData is closed"))
                    );
                }
                let data = inner.data.clone();
                drop(inner);
                let frames = data.number_of_frames as usize;
                let channels = data.number_of_channels as usize;
                let planar = data.format == AudioSampleFormat::F32Planar;
                let plane_idx = if is_primitive(&opts) {
                    0
                } else {
                    let pv = self.get_property(&opts, "planeIndex")?;
                    self.coerce_uint32(pv)? as usize
                };
                let (frame_off, frame_cnt) =
                    self.parse_audio_copy_opts(&opts, frames, channels, planar)?;
                let mut bytes = Vec::new();
                if planar {
                    if plane_idx >= channels {
                        return Err(self.range_error("planeIndex out of bounds"));
                    }
                    let mut chan_buf = vec![0.0f32; frames];
                    data.copy_to_channel(plane_idx, &mut chan_buf)
                        .map_err(|msg| self.range_error(msg))?;
                    bytes.reserve(frame_cnt * 4);
                    for &s in &chan_buf[frame_off..frame_off + frame_cnt] {
                        bytes.extend_from_slice(&s.to_le_bytes());
                    }
                } else {
                    if plane_idx != 0 {
                        return Err(self.range_error("interleaved AudioData only has planeIndex 0"));
                    }
                    let start = frame_off * channels;
                    let end = (frame_off + frame_cnt) * channels;
                    bytes.reserve((end - start) * 4);
                    for &s in &data.samples[start..end] {
                        bytes.extend_from_slice(&s.to_le_bytes());
                    }
                }
                self.write_buffer_source(&dest, &bytes)?;
                Ok(Value::Undefined)
            }
            (M::AudioDataClone, WebCodecsObject::AudioData(a)) => {
                let inner = a.inner.borrow();
                if inner.closed {
                    return Err(
                        self.throw_value(dom_exception("InvalidStateError", "AudioData is closed"))
                    );
                }
                let cloned = inner.data.clone();
                drop(inner);
                let obj = self.new_wc_object(
                    self.intrinsics.webcodecs.audio_data.clone(),
                    WebCodecsObject::AudioData(Rc::new(AudioDataState {
                        inner: RefCell::new(AudioDataInner {
                            closed: false,
                            data: cloned,
                        }),
                    })),
                    None,
                )?;
                Ok(Value::Object(obj))
            }
            (M::AudioDataClose, WebCodecsObject::AudioData(a)) => {
                let mut inner = a.inner.borrow_mut();
                inner.closed = true;
                inner.data.samples.clear();
                inner.data.samples.shrink_to_fit();
                Ok(Value::Undefined)
            }
            _ => Err(self.type_error("Illegal invocation")),
        }
    }

    fn parse_audio_copy_opts(
        &mut self,
        opts: &Value,
        total_frames: usize,
        channels: usize,
        planar: bool,
    ) -> Result<(usize, usize), ScriptError> {
        if is_primitive(opts) {
            return Err(self.type_error("AudioDataCopyToOptions must be an object"));
        }
        let pv = self.get_property(opts, "planeIndex")?;
        let plane = self.coerce_uint32(pv)? as usize;
        let max_planes = if planar { channels } else { 1 };
        if plane >= max_planes {
            return Err(self.range_error("planeIndex out of bounds"));
        }
        let frame_off = match self.get_property(opts, "frameOffset")? {
            Value::Undefined => 0,
            v => self.coerce_uint32(v)? as usize,
        };
        if frame_off > total_frames {
            return Err(self.range_error("frameOffset exceeds numberOfFrames"));
        }
        let remaining = total_frames - frame_off;
        let frame_cnt = match self.get_property(opts, "frameCount")? {
            Value::Undefined => remaining,
            v => self.coerce_uint32(v)? as usize,
        };
        if frame_cnt > remaining {
            return Err(self.range_error("frameCount exceeds available frames"));
        }
        Ok((frame_off, frame_cnt))
    }

    fn parse_video_decoder_config(
        &mut self,
        value: &Value,
    ) -> Result<VideoDecoderConfig, ScriptError> {
        if is_primitive(value) {
            return Err(self.type_error("VideoDecoderConfig must be an object"));
        }
        let codec_val = self.get_property(value, "codec")?;
        let codec = self.coerce_string(codec_val)?;
        let coded_width = match self.get_property(value, "codedWidth")? {
            Value::Undefined => None,
            v => Some(self.coerce_uint32(v)?),
        };
        let coded_height = match self.get_property(value, "codedHeight")? {
            Value::Undefined => None,
            v => Some(self.coerce_uint32(v)?),
        };
        let description = match self.get_property(value, "description")? {
            Value::Undefined | Value::Null => None,
            v => Some(MediaBytes::from(self.read_buffer_source(&v)?)),
        };
        let hardware_acceleration = match self.get_property(value, "hardwareAcceleration")? {
            Value::Undefined => HardwareAcceleration::NoPreference,
            v => {
                let s = self.coerce_string(v)?;
                parse_hw_accel(&s)
            }
        };
        let optimize_for_latency = self.get_property(value, "optimizeForLatency")?.truthy();
        Ok(VideoDecoderConfig {
            codec,
            coded_width,
            coded_height,
            description,
            hardware_acceleration,
            optimize_for_latency,
        })
    }

    fn parse_audio_decoder_config(
        &mut self,
        value: &Value,
    ) -> Result<AudioDecoderConfig, ScriptError> {
        if is_primitive(value) {
            return Err(self.type_error("AudioDecoderConfig must be an object"));
        }
        let codec_val = self.get_property(value, "codec")?;
        let codec = self.coerce_string(codec_val)?;
        let sr_val = self.get_property(value, "sampleRate")?;
        let sample_rate = self.coerce_uint32(sr_val)?;
        let ch_val = self.get_property(value, "numberOfChannels")?;
        let number_of_channels = self.coerce_uint32(ch_val)?;
        let description = match self.get_property(value, "description")? {
            Value::Undefined | Value::Null => None,
            v => Some(MediaBytes::from(self.read_buffer_source(&v)?)),
        };
        Ok(AudioDecoderConfig {
            codec,
            sample_rate,
            number_of_channels,
            description,
        })
    }

    fn parse_video_encoder_config(
        &mut self,
        value: &Value,
    ) -> Result<VideoEncoderConfig, ScriptError> {
        if is_primitive(value) {
            return Err(self.type_error("VideoEncoderConfig must be an object"));
        }
        let codec_val = self.get_property(value, "codec")?;
        let codec = self.coerce_string(codec_val)?;
        let w_val = self.get_property(value, "width")?;
        let width = self.coerce_uint32(w_val)?;
        let h_val = self.get_property(value, "height")?;
        let height = self.coerce_uint32(h_val)?;
        let bitrate = match self.get_property(value, "bitrate")? {
            Value::Undefined => None,
            v => Some(self.coerce_number(v)?.max(0.0) as u64),
        };
        let framerate = match self.get_property(value, "framerate")? {
            Value::Undefined => None,
            v => Some(self.coerce_number(v)?),
        };
        let hardware_acceleration = match self.get_property(value, "hardwareAcceleration")? {
            Value::Undefined => HardwareAcceleration::NoPreference,
            v => {
                let s = self.coerce_string(v)?;
                parse_hw_accel(&s)
            }
        };
        let latency_mode_realtime = match self.get_property(value, "latencyMode")? {
            Value::Undefined => true,
            v => self.coerce_string(v)? != "quality",
        };
        Ok(VideoEncoderConfig {
            codec,
            width,
            height,
            bitrate,
            framerate,
            hardware_acceleration,
            latency_mode_realtime,
        })
    }

    fn parse_audio_encoder_config(
        &mut self,
        value: &Value,
    ) -> Result<AudioEncoderConfig, ScriptError> {
        if is_primitive(value) {
            return Err(self.type_error("AudioEncoderConfig must be an object"));
        }
        let codec_val = self.get_property(value, "codec")?;
        let codec = self.coerce_string(codec_val)?;
        let sr_val = self.get_property(value, "sampleRate")?;
        let sample_rate = self.coerce_uint32(sr_val)?;
        let ch_val = self.get_property(value, "numberOfChannels")?;
        let number_of_channels = self.coerce_uint32(ch_val)?;
        let bitrate = match self.get_property(value, "bitrate")? {
            Value::Undefined => None,
            v => Some(self.coerce_number(v)?.max(0.0) as u64),
        };
        Ok(AudioEncoderConfig {
            codec,
            sample_rate,
            number_of_channels,
            bitrate,
        })
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_webcodecs_decoders(
        &mut self,
        member: &WebCodecsMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use WebCodecsMember as M;
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        match member {
            M::VideoDecoderIsConfigSupported => {
                let cfg = self.parse_video_decoder_config(&first)?;
                let support = self.active_media_decoder().is_video_config_supported(&cfg);
                let out_cfg = plain_object([
                    (
                        "codec".to_string(),
                        Value::String(support.config.codec.into()),
                    ),
                    (
                        "optimizeForLatency".to_string(),
                        Value::Bool(support.config.optimize_for_latency),
                    ),
                ]);
                let res = plain_object([
                    ("supported".to_string(), Value::Bool(support.supported)),
                    ("config".to_string(), out_cfg),
                ]);
                return Ok(Value::Promise(self.fulfilled_promise(res)));
            }
            M::AudioDecoderIsConfigSupported => {
                let cfg = self.parse_audio_decoder_config(&first)?;
                let support = self.active_media_decoder().is_audio_config_supported(&cfg);
                let out_cfg = plain_object([
                    (
                        "codec".to_string(),
                        Value::String(support.config.codec.into()),
                    ),
                    (
                        "sampleRate".to_string(),
                        Value::Number(f64::from(support.config.sample_rate)),
                    ),
                    (
                        "numberOfChannels".to_string(),
                        Value::Number(f64::from(support.config.number_of_channels)),
                    ),
                ]);
                let res = plain_object([
                    ("supported".to_string(), Value::Bool(support.supported)),
                    ("config".to_string(), out_cfg),
                ]);
                return Ok(Value::Promise(self.fulfilled_promise(res)));
            }
            M::CompleteVideoDecodeFlush(pending) => {
                return self.complete_video_decode_flush(pending);
            }
            M::CompleteAudioDecodeFlush(pending) => {
                return self.complete_audio_decode_flush(pending);
            }
            _ => {}
        }
        let Some(obj) = wc_obj(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        match (member, obj) {
            (M::VideoDecoderState, WebCodecsObject::VideoDecoder(dec)) => {
                let inner = dec.inner.borrow();
                let st = if inner.closed {
                    "closed"
                } else {
                    inner
                        .queue
                        .as_ref()
                        .map_or("unconfigured", |q| decoder_state_str(q.state()))
                };
                Ok(Value::String(st.into()))
            }
            (M::VideoDecoderQueueSize, WebCodecsObject::VideoDecoder(dec)) => {
                let n = dec
                    .inner
                    .borrow()
                    .queue
                    .as_ref()
                    .map_or(0, |q| q.decode_queue_size());
                Ok(Value::Number(n as f64))
            }
            (M::VideoDecoderConfigure, WebCodecsObject::VideoDecoder(dec)) => {
                let cfg = self.parse_video_decoder_config(&first)?;
                let mut inner = dec.inner.borrow_mut();
                if inner.closed {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "VideoDecoder is closed",
                    )));
                }
                if inner.queue.is_none() {
                    inner.queue = Some(VideoDecoderQueue::new(
                        self.active_media_decoder(),
                        self.media.waker.clone(),
                    ));
                }
                if let Err(msg) = inner.queue.as_ref().expect("queue").configure(cfg) {
                    return Err(self.throw_value(dom_exception("NotSupportedError", &msg)));
                }
                Ok(Value::Undefined)
            }
            (M::VideoDecoderDecode, WebCodecsObject::VideoDecoder(dec)) => {
                let Some(WebCodecsObject::EncodedChunk(chunk)) = wc_obj(&first) else {
                    return Err(
                        self.type_error("VideoDecoder.decode requires an EncodedVideoChunk")
                    );
                };
                if !chunk.is_video {
                    return Err(self.type_error("Expected an EncodedVideoChunk"));
                }
                let inner = dec.inner.borrow();
                if inner.closed {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "VideoDecoder is closed",
                    )));
                }
                let Some(queue) = inner.queue.as_ref() else {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "VideoDecoder is not configured",
                    )));
                };
                if let Err(msg) = queue.decode(EncodedVideoChunk {
                    kind: chunk.kind,
                    timestamp_us: chunk.timestamp_us,
                    duration_us: chunk.duration_us,
                    data: chunk.data.clone(),
                }) {
                    return Err(self.throw_value(dom_exception("DataError", &msg)));
                }
                Ok(Value::Undefined)
            }
            (M::VideoDecoderFlush, WebCodecsObject::VideoDecoder(dec)) => {
                let (token, generation) = {
                    let inner = dec.inner.borrow();
                    if inner.closed {
                        return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                            "InvalidStateError",
                            "VideoDecoder is closed",
                        ))));
                    }
                    let Some(queue) = inner.queue.as_ref() else {
                        return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                            "InvalidStateError",
                            "VideoDecoder is not configured",
                        ))));
                    };
                    match queue.flush() {
                        Ok(token) => (token, inner.generation),
                        Err(msg) => {
                            return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                                "InvalidStateError",
                                &msg,
                            ))));
                        }
                    }
                };
                let promise = Self::pending_promise();
                let pending = Rc::new(PendingFlush {
                    codec: dec,
                    token,
                    generation,
                    promise: promise.clone(),
                });
                let cb =
                    self.native_function(wc_native(M::CompleteVideoDecodeFlush(pending)), "", 0);
                self.microtasks.push_back(Microtask {
                    callback: cb,
                    this: Value::Undefined,
                    arguments: Vec::new(),
                    kind: MicrotaskKind::Plain,
                });
                Ok(Value::Promise(promise))
            }
            (M::VideoDecoderReset, WebCodecsObject::VideoDecoder(dec)) => {
                let mut inner = dec.inner.borrow_mut();
                if inner.closed {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "VideoDecoder is closed",
                    )));
                }
                inner.generation = inner.generation.wrapping_add(1);
                if let Some(q) = inner.queue.as_ref() {
                    let _ = q.reset();
                }
                Ok(Value::Undefined)
            }
            (M::VideoDecoderClose, WebCodecsObject::VideoDecoder(dec)) => {
                let mut inner = dec.inner.borrow_mut();
                inner.closed = true;
                inner.generation = inner.generation.wrapping_add(1);
                if let Some(q) = inner.queue.take() {
                    q.close();
                }
                Ok(Value::Undefined)
            }
            (M::AudioDecoderState, WebCodecsObject::AudioDecoder(dec)) => {
                let inner = dec.inner.borrow();
                let st = if inner.closed {
                    "closed"
                } else {
                    inner
                        .queue
                        .as_ref()
                        .map_or("unconfigured", |q| decoder_state_str(q.state()))
                };
                Ok(Value::String(st.into()))
            }
            (M::AudioDecoderQueueSize, WebCodecsObject::AudioDecoder(dec)) => {
                let n = dec
                    .inner
                    .borrow()
                    .queue
                    .as_ref()
                    .map_or(0, |q| q.decode_queue_size());
                Ok(Value::Number(n as f64))
            }
            (M::AudioDecoderConfigure, WebCodecsObject::AudioDecoder(dec)) => {
                let cfg = self.parse_audio_decoder_config(&first)?;
                let mut inner = dec.inner.borrow_mut();
                if inner.closed {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "AudioDecoder is closed",
                    )));
                }
                if inner.queue.is_none() {
                    inner.queue = Some(AudioDecoderQueue::new(
                        self.active_media_decoder(),
                        self.media.waker.clone(),
                    ));
                }
                if let Err(msg) = inner.queue.as_ref().expect("queue").configure(cfg) {
                    return Err(self.throw_value(dom_exception("NotSupportedError", &msg)));
                }
                Ok(Value::Undefined)
            }
            (M::AudioDecoderDecode, WebCodecsObject::AudioDecoder(dec)) => {
                let Some(WebCodecsObject::EncodedChunk(chunk)) = wc_obj(&first) else {
                    return Err(
                        self.type_error("AudioDecoder.decode requires an EncodedAudioChunk")
                    );
                };
                if chunk.is_video {
                    return Err(self.type_error("Expected an EncodedAudioChunk"));
                }
                let inner = dec.inner.borrow();
                if inner.closed {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "AudioDecoder is closed",
                    )));
                }
                let Some(queue) = inner.queue.as_ref() else {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "AudioDecoder is not configured",
                    )));
                };
                if let Err(msg) = queue.decode(EncodedAudioChunk {
                    kind: chunk.kind,
                    timestamp_us: chunk.timestamp_us,
                    duration_us: chunk.duration_us,
                    data: chunk.data.clone(),
                }) {
                    return Err(self.throw_value(dom_exception("DataError", &msg)));
                }
                Ok(Value::Undefined)
            }
            (M::AudioDecoderFlush, WebCodecsObject::AudioDecoder(dec)) => {
                let (token, generation) = {
                    let inner = dec.inner.borrow();
                    if inner.closed {
                        return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                            "InvalidStateError",
                            "AudioDecoder is closed",
                        ))));
                    }
                    let Some(queue) = inner.queue.as_ref() else {
                        return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                            "InvalidStateError",
                            "AudioDecoder is not configured",
                        ))));
                    };
                    match queue.flush() {
                        Ok(token) => (token, inner.generation),
                        Err(msg) => {
                            return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                                "InvalidStateError",
                                &msg,
                            ))));
                        }
                    }
                };
                let promise = Self::pending_promise();
                let pending = Rc::new(PendingFlush {
                    codec: dec,
                    token,
                    generation,
                    promise: promise.clone(),
                });
                let cb =
                    self.native_function(wc_native(M::CompleteAudioDecodeFlush(pending)), "", 0);
                self.microtasks.push_back(Microtask {
                    callback: cb,
                    this: Value::Undefined,
                    arguments: Vec::new(),
                    kind: MicrotaskKind::Plain,
                });
                Ok(Value::Promise(promise))
            }
            (M::AudioDecoderReset, WebCodecsObject::AudioDecoder(dec)) => {
                let mut inner = dec.inner.borrow_mut();
                if inner.closed {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "AudioDecoder is closed",
                    )));
                }
                inner.generation = inner.generation.wrapping_add(1);
                if let Some(q) = inner.queue.as_ref() {
                    let _ = q.reset();
                }
                Ok(Value::Undefined)
            }
            (M::AudioDecoderClose, WebCodecsObject::AudioDecoder(dec)) => {
                let mut inner = dec.inner.borrow_mut();
                inner.closed = true;
                inner.generation = inner.generation.wrapping_add(1);
                if let Some(q) = inner.queue.take() {
                    q.close();
                }
                Ok(Value::Undefined)
            }
            _ => Err(self.type_error("Illegal invocation")),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn complete_video_decode_flush(
        &mut self,
        pending: &Rc<PendingFlush<VideoDecoderState>>,
    ) -> Result<Value, ScriptError> {
        let (wait_res, frames, err_msg) = {
            let inner = pending.codec.inner.borrow();
            if inner.closed || inner.generation != pending.generation {
                drop(inner);
                self.settle_promise(
                    &pending.promise,
                    PromiseOutcome::Rejected(dom_exception(
                        "AbortError",
                        "VideoDecoder reset or closed",
                    )),
                );
                return Ok(Value::Undefined);
            }
            let Some(queue) = inner.queue.as_ref() else {
                drop(inner);
                self.settle_promise(
                    &pending.promise,
                    PromiseOutcome::Rejected(dom_exception("AbortError", "VideoDecoder closed")),
                );
                return Ok(Value::Undefined);
            };
            let wait_res = queue.wait_flush(pending.token, FLUSH_WAIT_TIMEOUT);
            let frames = queue.drain_frames();
            let err_msg = queue.take_error();
            (wait_res, frames, err_msg)
        };
        for decoded in frames {
            let rgba = bgra_to_rgba(&decoded.frame.bgra);
            let vf_state = Rc::new(VideoFrameState {
                inner: RefCell::new(VideoFrameInner {
                    closed: false,
                    format: VideoPixelFormat::Rgba,
                    coded_width: decoded.frame.width,
                    coded_height: decoded.frame.height,
                    display_width: decoded.frame.width,
                    display_height: decoded.frame.height,
                    timestamp_us: decoded.timestamp_us,
                    duration_us: decoded.duration_us,
                    pixels: rgba,
                }),
            });
            let vf_obj = self.new_wc_object(
                self.intrinsics.webcodecs.video_frame.clone(),
                WebCodecsObject::VideoFrame(vf_state),
                None,
            )?;
            let _ = self.call_function(
                pending.codec.output.clone(),
                Value::Undefined,
                vec![Value::Object(vf_obj)],
            );
        }
        if let Err(msg) = wait_res {
            let final_msg = err_msg.unwrap_or(msg);
            self.report_codec_error(&pending.codec.error, "EncodingError", &final_msg);
            self.settle_promise(
                &pending.promise,
                PromiseOutcome::Rejected(dom_exception("EncodingError", &final_msg)),
            );
        } else {
            self.settle_promise(
                &pending.promise,
                PromiseOutcome::Fulfilled(Value::Undefined),
            );
        }
        Ok(Value::Undefined)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn complete_audio_decode_flush(
        &mut self,
        pending: &Rc<PendingFlush<AudioDecoderState>>,
    ) -> Result<Value, ScriptError> {
        let (wait_res, items, err_msg) = {
            let inner = pending.codec.inner.borrow();
            if inner.closed || inner.generation != pending.generation {
                drop(inner);
                self.settle_promise(
                    &pending.promise,
                    PromiseOutcome::Rejected(dom_exception(
                        "AbortError",
                        "AudioDecoder reset or closed",
                    )),
                );
                return Ok(Value::Undefined);
            }
            let Some(queue) = inner.queue.as_ref() else {
                drop(inner);
                self.settle_promise(
                    &pending.promise,
                    PromiseOutcome::Rejected(dom_exception("AbortError", "AudioDecoder closed")),
                );
                return Ok(Value::Undefined);
            };
            let wait_res = queue.wait_flush(pending.token, FLUSH_WAIT_TIMEOUT);
            let items = queue.drain_data();
            let err_msg = queue.take_error();
            (wait_res, items, err_msg)
        };
        for decoded in items {
            let ad_state = Rc::new(AudioDataState {
                inner: RefCell::new(AudioDataInner {
                    closed: false,
                    data: decoded,
                }),
            });
            let ad_obj = self.new_wc_object(
                self.intrinsics.webcodecs.audio_data.clone(),
                WebCodecsObject::AudioData(ad_state),
                None,
            )?;
            let _ = self.call_function(
                pending.codec.output.clone(),
                Value::Undefined,
                vec![Value::Object(ad_obj)],
            );
        }
        if let Err(msg) = wait_res {
            let final_msg = err_msg.unwrap_or(msg);
            self.report_codec_error(&pending.codec.error, "EncodingError", &final_msg);
            self.settle_promise(
                &pending.promise,
                PromiseOutcome::Rejected(dom_exception("EncodingError", &final_msg)),
            );
        } else {
            self.settle_promise(
                &pending.promise,
                PromiseOutcome::Fulfilled(Value::Undefined),
            );
        }
        Ok(Value::Undefined)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_webcodecs_encoders(
        &mut self,
        member: &WebCodecsMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use WebCodecsMember as M;
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let second = arguments.get(1).cloned().unwrap_or(Value::Undefined);
        match member {
            M::VideoEncoderIsConfigSupported => {
                let cfg = self.parse_video_encoder_config(&first)?;
                let support = self
                    .active_media_encoder()
                    .is_video_encoder_config_supported(&cfg);
                let out_cfg = plain_object([
                    (
                        "codec".to_string(),
                        Value::String(support.config.codec.into()),
                    ),
                    (
                        "width".to_string(),
                        Value::Number(f64::from(support.config.width)),
                    ),
                    (
                        "height".to_string(),
                        Value::Number(f64::from(support.config.height)),
                    ),
                ]);
                let res = plain_object([
                    ("supported".to_string(), Value::Bool(support.supported)),
                    ("config".to_string(), out_cfg),
                ]);
                return Ok(Value::Promise(self.fulfilled_promise(res)));
            }
            M::AudioEncoderIsConfigSupported => {
                let cfg = self.parse_audio_encoder_config(&first)?;
                let support = self
                    .active_media_encoder()
                    .is_audio_encoder_config_supported(&cfg);
                let out_cfg = plain_object([
                    (
                        "codec".to_string(),
                        Value::String(support.config.codec.into()),
                    ),
                    (
                        "sampleRate".to_string(),
                        Value::Number(f64::from(support.config.sample_rate)),
                    ),
                    (
                        "numberOfChannels".to_string(),
                        Value::Number(f64::from(support.config.number_of_channels)),
                    ),
                ]);
                let res = plain_object([
                    ("supported".to_string(), Value::Bool(support.supported)),
                    ("config".to_string(), out_cfg),
                ]);
                return Ok(Value::Promise(self.fulfilled_promise(res)));
            }
            M::CompleteVideoEncodeFlush(pending) => {
                return self.complete_video_encode_flush(pending);
            }
            M::CompleteAudioEncodeFlush(pending) => {
                return self.complete_audio_encode_flush(pending);
            }
            _ => {}
        }
        let Some(obj) = wc_obj(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        match (member, obj) {
            (M::VideoEncoderState, WebCodecsObject::VideoEncoder(enc)) => {
                let inner = enc.inner.borrow();
                let st = if inner.closed {
                    "closed"
                } else {
                    inner
                        .host
                        .as_ref()
                        .map_or("unconfigured", |h| encoder_state_str(h.state()))
                };
                Ok(Value::String(st.into()))
            }
            (M::VideoEncoderQueueSize, WebCodecsObject::VideoEncoder(enc)) => {
                let n = enc
                    .inner
                    .borrow()
                    .host
                    .as_ref()
                    .map_or(0, |h| h.encode_queue_size());
                Ok(Value::Number(n as f64))
            }
            (M::VideoEncoderConfigure, WebCodecsObject::VideoEncoder(enc)) => {
                let cfg = self.parse_video_encoder_config(&first)?;
                let mut inner = enc.inner.borrow_mut();
                if inner.closed {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "VideoEncoder is closed",
                    )));
                }
                if inner.host.is_none() {
                    inner.host = Some(VideoEncoderHost::new(
                        self.active_media_encoder(),
                        self.media.waker.clone(),
                    ));
                }
                if let Err(msg) = inner.host.as_ref().expect("host").configure(cfg) {
                    return Err(self.throw_value(dom_exception("NotSupportedError", &msg)));
                }
                Ok(Value::Undefined)
            }
            (M::VideoEncoderEncode, WebCodecsObject::VideoEncoder(enc)) => {
                let Some(WebCodecsObject::VideoFrame(vf)) = wc_obj(&first) else {
                    return Err(self.type_error("VideoEncoder.encode requires a VideoFrame"));
                };
                let key_frame = if is_primitive(&second) {
                    false
                } else {
                    self.get_property(&second, "keyFrame")?.truthy()
                };
                let (host_frame, ts_us, dur_us) = {
                    let f = vf.inner.borrow();
                    if f.closed {
                        return Err(self.throw_value(dom_exception(
                            "InvalidStateError",
                            "VideoFrame is closed",
                        )));
                    }
                    let bgra = match f.format {
                        VideoPixelFormat::Rgba | VideoPixelFormat::Rgbx => rgba_to_bgra(&f.pixels),
                        VideoPixelFormat::Bgra | VideoPixelFormat::Bgrx => f.pixels.clone(),
                    };
                    (
                        HostVideoFrame {
                            time: f.timestamp_us as f64 / 1_000_000.0,
                            width: f.coded_width,
                            height: f.coded_height,
                            bgra,
                            surface: None,
                        },
                        f.timestamp_us,
                        f.duration_us,
                    )
                };
                let inner = enc.inner.borrow();
                if inner.closed {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "VideoEncoder is closed",
                    )));
                }
                let Some(host) = inner.host.as_ref() else {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "VideoEncoder is not configured",
                    )));
                };
                if let Err(msg) =
                    host.encode(host_frame, ts_us, dur_us, VideoEncodeOptions { key_frame })
                {
                    return Err(self.throw_value(dom_exception("OperationError", &msg)));
                }
                Ok(Value::Undefined)
            }
            (M::VideoEncoderFlush, WebCodecsObject::VideoEncoder(enc)) => {
                let (token, generation) = {
                    let inner = enc.inner.borrow();
                    if inner.closed {
                        return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                            "InvalidStateError",
                            "VideoEncoder is closed",
                        ))));
                    }
                    let Some(host) = inner.host.as_ref() else {
                        return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                            "InvalidStateError",
                            "VideoEncoder is not configured",
                        ))));
                    };
                    match host.flush() {
                        Ok(token) => (token, inner.generation),
                        Err(msg) => {
                            return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                                "InvalidStateError",
                                &msg,
                            ))));
                        }
                    }
                };
                let promise = Self::pending_promise();
                let pending = Rc::new(PendingFlush {
                    codec: enc,
                    token,
                    generation,
                    promise: promise.clone(),
                });
                let cb =
                    self.native_function(wc_native(M::CompleteVideoEncodeFlush(pending)), "", 0);
                self.microtasks.push_back(Microtask {
                    callback: cb,
                    this: Value::Undefined,
                    arguments: Vec::new(),
                    kind: MicrotaskKind::Plain,
                });
                Ok(Value::Promise(promise))
            }
            (M::VideoEncoderReset, WebCodecsObject::VideoEncoder(enc)) => {
                let mut inner = enc.inner.borrow_mut();
                if inner.closed {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "VideoEncoder is closed",
                    )));
                }
                inner.generation = inner.generation.wrapping_add(1);
                if let Some(h) = inner.host.as_ref() {
                    let _ = h.reset();
                }
                Ok(Value::Undefined)
            }
            (M::VideoEncoderClose, WebCodecsObject::VideoEncoder(enc)) => {
                let mut inner = enc.inner.borrow_mut();
                inner.closed = true;
                inner.generation = inner.generation.wrapping_add(1);
                if let Some(h) = inner.host.take() {
                    h.close();
                }
                Ok(Value::Undefined)
            }
            (M::AudioEncoderState, WebCodecsObject::AudioEncoder(enc)) => {
                let inner = enc.inner.borrow();
                let st = if inner.closed {
                    "closed"
                } else {
                    inner
                        .host
                        .as_ref()
                        .map_or("unconfigured", |h| encoder_state_str(h.state()))
                };
                Ok(Value::String(st.into()))
            }
            (M::AudioEncoderQueueSize, WebCodecsObject::AudioEncoder(enc)) => {
                let n = enc
                    .inner
                    .borrow()
                    .host
                    .as_ref()
                    .map_or(0, |h| h.encode_queue_size());
                Ok(Value::Number(n as f64))
            }
            (M::AudioEncoderConfigure, WebCodecsObject::AudioEncoder(enc)) => {
                let cfg = self.parse_audio_encoder_config(&first)?;
                let mut inner = enc.inner.borrow_mut();
                if inner.closed {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "AudioEncoder is closed",
                    )));
                }
                if inner.host.is_none() {
                    inner.host = Some(AudioEncoderHost::new(
                        self.active_media_encoder(),
                        self.media.waker.clone(),
                    ));
                }
                if let Err(msg) = inner.host.as_ref().expect("host").configure(cfg) {
                    return Err(self.throw_value(dom_exception("NotSupportedError", &msg)));
                }
                Ok(Value::Undefined)
            }
            (M::AudioEncoderEncode, WebCodecsObject::AudioEncoder(enc)) => {
                let Some(WebCodecsObject::AudioData(ad)) = wc_obj(&first) else {
                    return Err(self.type_error("AudioEncoder.encode requires an AudioData"));
                };
                let data = {
                    let a = ad.inner.borrow();
                    if a.closed {
                        return Err(self.throw_value(dom_exception(
                            "InvalidStateError",
                            "AudioData is closed",
                        )));
                    }
                    a.data.clone()
                };
                let inner = enc.inner.borrow();
                if inner.closed {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "AudioEncoder is closed",
                    )));
                }
                let Some(host) = inner.host.as_ref() else {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "AudioEncoder is not configured",
                    )));
                };
                if let Err(msg) = host.encode(data) {
                    return Err(self.throw_value(dom_exception("OperationError", &msg)));
                }
                Ok(Value::Undefined)
            }
            (M::AudioEncoderFlush, WebCodecsObject::AudioEncoder(enc)) => {
                let (token, generation) = {
                    let inner = enc.inner.borrow();
                    if inner.closed {
                        return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                            "InvalidStateError",
                            "AudioEncoder is closed",
                        ))));
                    }
                    let Some(host) = inner.host.as_ref() else {
                        return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                            "InvalidStateError",
                            "AudioEncoder is not configured",
                        ))));
                    };
                    match host.flush() {
                        Ok(token) => (token, inner.generation),
                        Err(msg) => {
                            return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                                "InvalidStateError",
                                &msg,
                            ))));
                        }
                    }
                };
                let promise = Self::pending_promise();
                let pending = Rc::new(PendingFlush {
                    codec: enc,
                    token,
                    generation,
                    promise: promise.clone(),
                });
                let cb =
                    self.native_function(wc_native(M::CompleteAudioEncodeFlush(pending)), "", 0);
                self.microtasks.push_back(Microtask {
                    callback: cb,
                    this: Value::Undefined,
                    arguments: Vec::new(),
                    kind: MicrotaskKind::Plain,
                });
                Ok(Value::Promise(promise))
            }
            (M::AudioEncoderReset, WebCodecsObject::AudioEncoder(enc)) => {
                let mut inner = enc.inner.borrow_mut();
                if inner.closed {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "AudioEncoder is closed",
                    )));
                }
                inner.generation = inner.generation.wrapping_add(1);
                if let Some(h) = inner.host.as_ref() {
                    let _ = h.reset();
                }
                Ok(Value::Undefined)
            }
            (M::AudioEncoderClose, WebCodecsObject::AudioEncoder(enc)) => {
                let mut inner = enc.inner.borrow_mut();
                inner.closed = true;
                inner.generation = inner.generation.wrapping_add(1);
                if let Some(h) = inner.host.take() {
                    h.close();
                }
                Ok(Value::Undefined)
            }
            _ => Err(self.type_error("Illegal invocation")),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn complete_video_encode_flush(
        &mut self,
        pending: &Rc<PendingFlush<VideoEncoderState>>,
    ) -> Result<Value, ScriptError> {
        let (wait_res, packets, err_msg) = {
            let inner = pending.codec.inner.borrow();
            if inner.closed || inner.generation != pending.generation {
                drop(inner);
                self.settle_promise(
                    &pending.promise,
                    PromiseOutcome::Rejected(dom_exception(
                        "AbortError",
                        "VideoEncoder reset or closed",
                    )),
                );
                return Ok(Value::Undefined);
            }
            let Some(host) = inner.host.as_ref() else {
                drop(inner);
                self.settle_promise(
                    &pending.promise,
                    PromiseOutcome::Rejected(dom_exception("AbortError", "VideoEncoder closed")),
                );
                return Ok(Value::Undefined);
            };
            let wait_res = host.wait_flush(pending.token, FLUSH_WAIT_TIMEOUT);
            let packets = host.drain_packets();
            let err_msg = host.take_error();
            (wait_res, packets, err_msg)
        };
        for packet in packets {
            let chunk_state = Rc::new(EncodedChunkState {
                is_video: true,
                kind: packet.chunk.kind,
                timestamp_us: packet.chunk.timestamp_us,
                duration_us: packet.chunk.duration_us,
                data: packet.chunk.data,
            });
            let chunk_obj = self.new_wc_object(
                self.intrinsics.webcodecs.encoded_video_chunk.clone(),
                WebCodecsObject::EncodedChunk(chunk_state),
                None,
            )?;
            let meta = if let Some(dc) = packet.decoder_config {
                let mut entries = vec![("codec".to_string(), Value::String(dc.codec.into()))];
                if let Some(w) = dc.coded_width {
                    entries.push(("codedWidth".to_string(), Value::Number(f64::from(w))));
                }
                if let Some(h) = dc.coded_height {
                    entries.push(("codedHeight".to_string(), Value::Number(f64::from(h))));
                }
                if let Some(desc) = dc.description {
                    entries.push((
                        "description".to_string(),
                        Value::Bytes(Rc::new(RefCell::new(ByteBuffer::from(desc.to_vec())))),
                    ));
                }
                plain_object([("decoderConfig".to_string(), plain_object(entries))])
            } else {
                plain_object(Vec::new())
            };
            let _ = self.call_function(
                pending.codec.output.clone(),
                Value::Undefined,
                vec![Value::Object(chunk_obj), meta],
            );
        }
        if let Err(msg) = wait_res {
            let final_msg = err_msg.unwrap_or(msg);
            self.report_codec_error(&pending.codec.error, "EncodingError", &final_msg);
            self.settle_promise(
                &pending.promise,
                PromiseOutcome::Rejected(dom_exception("EncodingError", &final_msg)),
            );
        } else {
            self.settle_promise(
                &pending.promise,
                PromiseOutcome::Fulfilled(Value::Undefined),
            );
        }
        Ok(Value::Undefined)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn complete_audio_encode_flush(
        &mut self,
        pending: &Rc<PendingFlush<AudioEncoderState>>,
    ) -> Result<Value, ScriptError> {
        let (wait_res, packets, err_msg) = {
            let inner = pending.codec.inner.borrow();
            if inner.closed || inner.generation != pending.generation {
                drop(inner);
                self.settle_promise(
                    &pending.promise,
                    PromiseOutcome::Rejected(dom_exception(
                        "AbortError",
                        "AudioEncoder reset or closed",
                    )),
                );
                return Ok(Value::Undefined);
            }
            let Some(host) = inner.host.as_ref() else {
                drop(inner);
                self.settle_promise(
                    &pending.promise,
                    PromiseOutcome::Rejected(dom_exception("AbortError", "AudioEncoder closed")),
                );
                return Ok(Value::Undefined);
            };
            let wait_res = host.wait_flush(pending.token, FLUSH_WAIT_TIMEOUT);
            let packets = host.drain_packets();
            let err_msg = host.take_error();
            (wait_res, packets, err_msg)
        };
        for packet in packets {
            let chunk_state = Rc::new(EncodedChunkState {
                is_video: false,
                kind: packet.chunk.kind,
                timestamp_us: packet.chunk.timestamp_us,
                duration_us: packet.chunk.duration_us,
                data: packet.chunk.data,
            });
            let chunk_obj = self.new_wc_object(
                self.intrinsics.webcodecs.encoded_audio_chunk.clone(),
                WebCodecsObject::EncodedChunk(chunk_state),
                None,
            )?;
            let meta = if let Some(dc) = packet.decoder_config {
                let mut entries = vec![
                    ("codec".to_string(), Value::String(dc.codec.into())),
                    (
                        "sampleRate".to_string(),
                        Value::Number(f64::from(dc.sample_rate)),
                    ),
                    (
                        "numberOfChannels".to_string(),
                        Value::Number(f64::from(dc.number_of_channels)),
                    ),
                ];
                if let Some(desc) = dc.description {
                    entries.push((
                        "description".to_string(),
                        Value::Bytes(Rc::new(RefCell::new(ByteBuffer::from(desc.to_vec())))),
                    ));
                }
                plain_object([("decoderConfig".to_string(), plain_object(entries))])
            } else {
                plain_object(Vec::new())
            };
            let _ = self.call_function(
                pending.codec.output.clone(),
                Value::Undefined,
                vec![Value::Object(chunk_obj), meta],
            );
        }
        if let Err(msg) = wait_res {
            let final_msg = err_msg.unwrap_or(msg);
            self.report_codec_error(&pending.codec.error, "EncodingError", &final_msg);
            self.settle_promise(
                &pending.promise,
                PromiseOutcome::Rejected(dom_exception("EncodingError", &final_msg)),
            );
        } else {
            self.settle_promise(
                &pending.promise,
                PromiseOutcome::Fulfilled(Value::Undefined),
            );
        }
        Ok(Value::Undefined)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_webcodecs_image(
        &mut self,
        member: &WebCodecsMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use WebCodecsMember as M;
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        if matches!(member, M::ImageDecoderIsTypeSupported) {
            let mime = self.coerce_string(first)?;
            let ok = HostImageDecoder::is_type_supported(&mime);
            return Ok(Value::Promise(self.fulfilled_promise(Value::Bool(ok))));
        }
        let Some(obj) = wc_obj(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        match (member, obj) {
            (M::ImageDecoderType, WebCodecsObject::ImageDecoder(d)) => {
                Ok(Value::String(d.mime_type.clone().into()))
            }
            (M::ImageDecoderComplete, WebCodecsObject::ImageDecoder(_)) => Ok(Value::Bool(true)),
            (M::ImageDecoderCompleted, WebCodecsObject::ImageDecoder(d)) => {
                Ok(Value::Promise(d.completed.clone()))
            }
            (M::ImageDecoderTracks, WebCodecsObject::ImageDecoder(d)) => {
                Ok(Value::Object(d.tracks_obj.clone()))
            }
            (M::ImageDecoderDecode, WebCodecsObject::ImageDecoder(d)) => {
                let mut opts = ImageDecodeOptions::default();
                if !is_primitive(&first) {
                    if let Some(v) = match self.get_property(&first, "frameIndex")? {
                        Value::Undefined => None,
                        v => Some(v),
                    } {
                        opts.frame_index = self.coerce_uint32(v)?;
                    }
                    if let Some(v) = match self.get_property(&first, "completeFramesOnly")? {
                        Value::Undefined => None,
                        v => Some(v),
                    } {
                        opts.complete_frames_only = v.truthy();
                    }
                }
                let decode_res = d.decoder.borrow_mut().decode(opts);
                let decoded = match decode_res {
                    Ok(frame) => frame,
                    Err(msg) => {
                        let closed = d.decoder.borrow().is_closed();
                        let err = if closed {
                            dom_exception("InvalidStateError", &msg)
                        } else {
                            self.make_error("RangeError", &msg)
                        };
                        return Ok(Value::Promise(self.rejected_promise_value(err)));
                    }
                };
                let vf_state = Rc::new(VideoFrameState {
                    inner: RefCell::new(VideoFrameInner {
                        closed: false,
                        format: VideoPixelFormat::Rgba,
                        coded_width: decoded.width,
                        coded_height: decoded.height,
                        display_width: decoded.width,
                        display_height: decoded.height,
                        timestamp_us: decoded.timestamp_us,
                        duration_us: Some(decoded.duration_us),
                        pixels: decoded.rgba,
                    }),
                });
                let vf_obj = self.new_wc_object(
                    self.intrinsics.webcodecs.video_frame.clone(),
                    WebCodecsObject::VideoFrame(vf_state),
                    None,
                )?;
                let result = plain_object([
                    ("image".to_string(), Value::Object(vf_obj)),
                    ("complete".to_string(), Value::Bool(true)),
                ]);
                Ok(Value::Promise(self.fulfilled_promise(result)))
            }
            (M::ImageDecoderReset, WebCodecsObject::ImageDecoder(d)) => {
                d.decoder.borrow_mut().reset();
                Ok(Value::Undefined)
            }
            (M::ImageDecoderClose, WebCodecsObject::ImageDecoder(d)) => {
                d.decoder.borrow_mut().close();
                Ok(Value::Undefined)
            }
            (M::ImageTrackListReady, WebCodecsObject::ImageTrackList(l)) => {
                Ok(Value::Promise(l.ready.clone()))
            }
            (M::ImageTrackListSelectedIndex, WebCodecsObject::ImageTrackList(_)) => {
                Ok(Value::Number(0.0))
            }
            (M::ImageTrackListSelectedTrack, WebCodecsObject::ImageTrackList(l)) => {
                Ok(Value::Object(l.track_obj.clone()))
            }
            (M::ImageTrackListLength, WebCodecsObject::ImageTrackList(_)) => Ok(Value::Number(1.0)),
            (M::ImageTrackAnimated, WebCodecsObject::ImageTrack(t)) => Ok(Value::Bool(t.animated)),
            (M::ImageTrackFrameCount, WebCodecsObject::ImageTrack(t)) => {
                Ok(Value::Number(f64::from(t.frame_count)))
            }
            (M::ImageTrackRepetitionCount, WebCodecsObject::ImageTrack(t)) => Ok(Value::Number(
                t.repetition_count.map_or(f64::INFINITY, f64::from),
            )),
            (M::ImageTrackSelectedGet, WebCodecsObject::ImageTrack(t)) => {
                Ok(Value::Bool(t.selected.get()))
            }
            (M::ImageTrackSelectedSet, WebCodecsObject::ImageTrack(t)) => {
                t.selected.set(first.truthy());
                Ok(Value::Undefined)
            }
            _ => Err(self.type_error("Illegal invocation")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webcodecs_png_image_decoder_and_gc_tracing() {
        let rgba = vec![
            220, 40, 20, 255, 20, 200, 60, 255, 30, 80, 230, 255, 240, 220, 10, 255,
        ];
        let png = crate::png::encode_png(2, 2, 4, &rgba);
        let bytes_csv = png
            .iter()
            .map(|b| b.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let document =
            crate::dom::Document::parse("<p id='out'></p>").expect("document should parse");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .execute(&format!(
                r#"
                globalThis.out = [];
                (async () => {{
                  const data = new Uint8Array([{bytes_csv}]);
                  const dec = new ImageDecoder({{ type: "image/png", data }});
                  await dec.completed;
                  await dec.tracks.ready;
                  globalThis.dec = dec;
                  const res = await dec.decode();
                  const buf = new Uint8Array(res.image.allocationSize());
                  await res.image.copyTo(buf);
                  out.push(
                    dec.type,
                    dec.tracks.length,
                    dec.tracks[0].frameCount,
                    dec.tracks[0].animated,
                    res.complete,
                    res.image.codedWidth + "x" + res.image.codedHeight,
                    Array.from(buf).slice(0, 8).join(",")
                  );
                  res.image.close();
                  dec.close();
                  let closedErr = "";
                  try {{ await dec.decode(); }} catch (e) {{ closedErr = e.name; }}
                  out.push(closedErr);
                  console.log(out.join("|"));
                }})();
                "#
            ))
            .expect("png image decoder executes");
        runtime.collect_garbage();
        runtime
            .advance_time(1000)
            .expect("webcodecs microtasks drain");
        assert_eq!(
            runtime.logs().join("\n"),
            "image/png|1|1|false|true|2x2|220,40,20,255,20,200,60,255|InvalidStateError"
        );
    }
}
