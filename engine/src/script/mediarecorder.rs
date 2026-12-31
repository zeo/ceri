// w3c mediarecorder, mediastream, mediastreamtrack, and blobevent over crate::video::MediaRecorderHost

use super::camera::Camera;
use super::canvas::Bitmap;
use super::events::{EventRecord, ListenerTarget};
use super::microphone::Microphone;
use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::operations::{is_primitive, plain_object};
use super::realm::{Builder, Native};
use super::*;
use crate::CameraPictures;
use crate::video::{
    AudioEncoderConfig, AudioEncoderHost, ContainerKind, DecodedAudioData, MediaCodec,
    MediaRecorderHost, VideoEncodeOptions, VideoEncoderConfig, VideoEncoderHost, VideoFrame,
};
use crate::web_audio::{Heard, lock};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaRecorderMember {
    MediaStreamCtor,
    MediaStreamId,
    MediaStreamActive,
    MediaStreamGetTracks,
    MediaStreamGetAudioTracks,
    MediaStreamGetVideoTracks,
    MediaStreamGetTrackById,
    MediaStreamAddTrack,
    MediaStreamRemoveTrack,
    MediaStreamClone,
    TrackCtor,
    TrackId,
    TrackKind,
    TrackLabel,
    TrackEnabled,
    SetTrackEnabled,
    TrackMuted,
    TrackReadyState,
    TrackStop,
    TrackClone,
    TrackSettings,
    TrackCapabilities,
    TrackConstraints,
    TrackApply,
    TrackHint,
    SetTrackHint,
    BlobEventCtor,
    BlobEventData,
    BlobEventTimecode,
    RecorderCtor,
    RecorderIsTypeSupported,
    RecorderStream,
    RecorderMimeType,
    RecorderState,
    RecorderVideoBps,
    RecorderAudioBps,
    RecorderStart,
    RecorderStop,
    RecorderPause,
    RecorderResume,
    RecorderRequestData,
    // a queued task that tells a recorder about something it did
    RecorderDeliver,
}

impl MediaRecorderMember {
    pub(super) fn is_constructor(self) -> bool {
        matches!(
            self,
            Self::MediaStreamCtor | Self::TrackCtor | Self::BlobEventCtor | Self::RecorderCtor
        )
    }
}

pub(super) struct MediaRecorderInterfaces {
    pub(super) media_stream: ObjectHandle,
    pub(super) media_stream_track: ObjectHandle,
    pub(super) blob_event: ObjectHandle,
    pub(super) media_recorder: ObjectHandle,
}

impl MediaRecorderInterfaces {
    pub(super) fn collect_roots(&self, out: &mut Vec<ObjectHandle>) {
        out.extend([
            self.media_stream.clone(),
            self.media_stream_track.clone(),
            self.blob_event.clone(),
            self.media_recorder.clone(),
        ]);
    }

    pub(super) fn matching_prototype(
        &self,
        proto: &ObjectHandle,
        other: &Self,
    ) -> Option<ObjectHandle> {
        let pairs = [
            (&self.media_stream, &other.media_stream),
            (&self.media_stream_track, &other.media_stream_track),
            (&self.blob_event, &other.blob_event),
            (&self.media_recorder, &other.media_recorder),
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
enum TrackSource {
    Canvas(NodeId),
    Audio {
        heard: Heard,
        sample_rate: u32,
        microphone: Option<Box<Microphone>>,
    },
    Camera(Box<Camera>),
}

impl TrackSource {
    fn is_lost(&self) -> bool {
        match self {
            Self::Audio {
                microphone: Some(microphone),
                ..
            } => microphone.is_lost(),
            Self::Camera(camera) => camera.is_lost(),
            _ => false,
        }
    }

    fn pictures(&self) -> Option<Pictures> {
        match self {
            Self::Canvas(node) => Some(Pictures::Canvas(*node)),
            Self::Camera(camera) => Some(Pictures::Camera {
                pictures: camera.pictures.clone(),
                size: (camera.shape.width, camera.shape.height),
            }),
            Self::Audio { .. } => None,
        }
    }
}

enum Constrained {
    Microphone(Box<Microphone>),
    Camera(Box<Camera>),
}

// where the pictures of a video track come from
#[derive(Clone)]
pub(super) enum Pictures {
    Canvas(NodeId),
    Camera {
        pictures: CameraPictures,
        size: (u32, u32),
    },
}

// what a media element plays of a stream
#[derive(Default)]
pub(super) struct StreamSources {
    pub(super) tracks: bool,
    // it has a video track, live or not
    pub(super) pictures: bool,
    // some track is live
    pub(super) going: bool,
    // the first live video track's and whether the track is enabled
    pub(super) shown: Option<(Pictures, bool)>,
    pub(super) sounds: Vec<(Heard, u32)>,
}

pub(super) struct StreamSound {
    pub(super) track: ObjectHandle,
    pub(super) heard: Heard,
    pub(super) rate: u32,
    pub(super) sounding: Arc<AtomicBool>,
}

#[derive(Clone)]
struct MediaStreamTrackState {
    track_id: String,
    kind: &'static str,
    label: String,
    enabled: bool,
    muted: bool,
    ended: bool,
    source: TrackSource,
    // enabled and live, for the threads that play it
    sounding: Arc<AtomicBool>,
    hint: &'static str,
}

struct MediaStreamState {
    stream_id: String,
    tracks: Vec<(u32, ObjectHandle)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JsRecorderState {
    Inactive,
    Recording,
    Paused,
}

impl JsRecorderState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Inactive => "inactive",
            Self::Recording => "recording",
            Self::Paused => "paused",
        }
    }
}

struct MediaRecorderEntry {
    stream: ObjectHandle,
    stream_id: u32,
    mime_type: String,
    state: JsRecorderState,
    video_bps: u32,
    audio_bps: u32,
    timeslice_ms: Option<u64>,
    since_flush_ms: u64,
    // how much has been recorded, without the pauses
    recorded_us: u64,
    host: Option<MediaRecorderHost>,
    video: Option<RecordedVideo>,
    audio: Option<RecordedAudio>,
}

const FRAME_US: u64 = 33_333;
const KEY_FRAME_US: u64 = 3_000_000;
const FINISH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

struct RecordedVideo {
    track: u32,
    pictures: Pictures,
    encoder: VideoEncoderHost,
    width: u32,
    height: u32,
    frame_due_us: u64,
    key_due_us: u64,
    started: bool,
}

struct RecordedAudio {
    track: u32,
    heard: Heard,
    heard_until: u64,
    rate: u32,
    // none for wav, which keeps the samples
    encoder: Option<AudioEncoderHost>,
    resampler: Option<Resampler>,
    frames: u64,
    started: bool,
}

// linear interpolation that carries on from one buffer to the next
struct Resampler {
    to: u32,
    step: f64,
    at: f64,
    last: [f32; 2],
}

impl Resampler {
    fn run(&mut self, input: &[f32]) -> Vec<f32> {
        let frames = input.len() / 2;
        if frames == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity((frames as f64 / self.step) as usize * 2 + 2);
        while self.at < (frames - 1) as f64 {
            let before = self.at.floor();
            let part = (self.at - before) as f32;
            let next = (before + 1.0) as usize;
            for channel in 0..2 {
                let from = if next == 0 {
                    self.last[channel]
                } else {
                    input[(next - 1) * 2 + channel]
                };
                out.push(from + (input[next * 2 + channel] - from) * part);
            }
            self.at += self.step;
        }
        self.at -= frames as f64;
        self.last = [input[frames * 2 - 2], input[frames * 2 - 1]];
        out
    }
}

impl RecordedAudio {
    // sends on what the track played since the last call, with silence where it fell behind
    fn feed(
        &mut self,
        host: &mut MediaRecorderHost,
        enabled: bool,
        recorded_us: u64,
        closing: bool,
    ) -> Result<(), String> {
        if !closing
            && self
                .encoder
                .as_ref()
                .is_some_and(|encoder| encoder.encode_queue_size() >= 16)
        {
            return Ok(());
        }
        let mut samples = {
            let tape = lock(&self.heard);
            let mut samples = vec![0.0; (tape.end() - self.heard_until) as usize];
            self.heard_until = tape.read(self.heard_until, &mut samples);
            samples
        };
        if !enabled {
            samples.fill(0.0);
        }
        let rate = u64::from(self.rate);
        let due = recorded_us * rate / 1_000_000;
        let have = self.frames + samples.len() as u64 / 2;
        let mut behind = due.saturating_sub(have);
        if closing {
            behind = behind.max((rate / 50).saturating_sub(have));
        } else if behind < rate / 10 {
            behind = 0;
        }
        samples.resize(samples.len() + 2 * behind.min(rate * 10) as usize, 0.0);
        for part in samples.chunks(self.rate as usize * 2) {
            let at = (self.frames * 1_000_000 / rate) as i64;
            self.frames += part.len() as u64 / 2;
            let (rate, part) = match &mut self.resampler {
                Some(resampler) => (resampler.to, resampler.run(part)),
                None => (self.rate, part.to_vec()),
            };
            if part.is_empty() {
                continue;
            }
            let data = DecodedAudioData::from_interleaved(at, rate, 2, part);
            match &self.encoder {
                Some(encoder) => encoder.encode(data)?,
                None => {
                    host.push_pcm_audio(&data)?;
                    self.started = true;
                }
            }
        }
        Ok(())
    }
}

impl MediaRecorderEntry {
    // moves what the encoders have finished into the file
    fn collect(&mut self) -> Result<(), String> {
        let Some(host) = self.host.as_mut() else {
            return Ok(());
        };
        if let Some(video) = &mut self.video {
            for packet in video.encoder.drain_packets() {
                host.push_video_packet(&packet)?;
                video.started = true;
            }
            if let Some(error) = video.encoder.take_error() {
                return Err(error);
            }
        }
        if let Some(audio) = &mut self.audio
            && let Some(encoder) = &audio.encoder
        {
            for packet in encoder.drain_packets() {
                host.push_audio_packet(&packet)?;
                audio.started = true;
            }
            if let Some(error) = encoder.take_error() {
                return Err(error);
            }
        }
        Ok(())
    }

    // the file's headers describe every track, so nothing can be handed out before all have begun
    fn next_piece(&mut self) -> Vec<u8> {
        let begun = self.video.as_ref().is_none_or(|video| video.started)
            && self.audio.as_ref().is_none_or(|audio| audio.started);
        match &mut self.host {
            Some(host) if begun => host.flush().unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    // waits for the encoders and returns the end of the file
    fn finish(&mut self, audible: bool) -> Vec<u8> {
        let Some(mut host) = self.host.take() else {
            return Vec::new();
        };
        if let Some(audio) = &mut self.audio {
            let _ = audio.feed(&mut host, audible, self.recorded_us, true);
        }
        if let Some(video) = &self.video
            && let Ok(token) = video.encoder.flush()
        {
            let _ = video.encoder.wait_flush(token, FINISH_TIMEOUT);
        }
        if let Some(encoder) = self.audio.as_ref().and_then(|audio| audio.encoder.as_ref())
            && let Ok(token) = encoder.flush()
        {
            let _ = encoder.wait_flush(token, FINISH_TIMEOUT);
        }
        self.host = Some(host);
        let _ = self.collect();
        let begun = self.video.as_ref().is_some_and(|video| video.started)
            || self.audio.as_ref().is_some_and(|audio| audio.started);
        let bytes = match self.host.take() {
            Some(mut host) if begun => host.stop().unwrap_or_default(),
            _ => Vec::new(),
        };
        self.video = None;
        self.audio = None;
        self.timeslice_ms = None;
        bytes
    }
}

// a canvas over black at the size the recording began with
fn recorder_frame(shown: Option<&Bitmap>, width: u32, height: u32, at_us: u64) -> VideoFrame {
    let mut bgra = [0, 0, 0, 255].repeat(width as usize * height as usize);
    if let Some(shown) = shown.filter(|shown| shown.width > 0 && shown.height > 0) {
        // an odd canvas loses its last row or column instead of being stretched
        let along = |at: u32, to: u32, from: u32| {
            let from = if from > 1 { from & !1 } else { from };
            (u64::from(at) * u64::from(from) / u64::from(to)) as usize
        };
        let columns: Vec<usize> = (0..width).map(|x| along(x, width, shown.width)).collect();
        for (y, row) in bgra.chunks_exact_mut(width as usize * 4).enumerate() {
            let start = along(y as u32, height, shown.height) * shown.width as usize;
            let source = &shown.pixels[start..start + shown.width as usize];
            for (pixel, column) in row.as_chunks_mut::<4>().0.iter_mut().zip(&columns) {
                let [r, g, b, _] = source[*column];
                *pixel = [b, g, r, 255];
            }
        }
    }
    VideoFrame {
        time: at_us as f64 / 1_000_000.0,
        width,
        height,
        bgra,
        surface: None,
    }
}

#[derive(Default)]
pub(super) struct MediaRecorderRuntimeState {
    next_uuid: u64,
    tracks: HashMap<u32, MediaStreamTrackState>,
    streams: HashMap<u32, MediaStreamState>,
    recorders: HashMap<u32, MediaRecorderEntry>,
    blob_events: HashMap<usize, (Value, f64)>,
}

impl MediaRecorderRuntimeState {
    pub(super) fn is_idle(&self) -> bool {
        self.tracks.is_empty() && self.recorders.is_empty()
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        for stream in self.streams.values() {
            for (_, track) in &stream.tracks {
                tracer.mark_object(track.clone());
            }
        }
        for rec in self.recorders.values() {
            tracer.mark_object(rec.stream.clone());
        }
        for (blob, _) in self.blob_events.values() {
            tracer.trace_value(blob);
        }
    }

    fn next_id(&mut self, prefix: &str) -> String {
        self.next_uuid += 1;
        format!("{prefix}-{}", self.next_uuid)
    }
}

fn define_method(
    build: &Builder,
    proto: &ObjectHandle,
    name: &str,
    member: MediaRecorderMember,
    length: u32,
) {
    let f = Value::Object(build.function(Native::MediaRecorder(member), name, length));
    proto.borrow_mut().define(
        name.to_string(),
        Property {
            enumerable: true,
            ..Property::data(f)
        },
    );
}

fn define_accessor(
    build: &Builder,
    proto: &ObjectHandle,
    name: &str,
    getter: MediaRecorderMember,
    setter: Option<MediaRecorderMember>,
) {
    let get_fn =
        Value::Object(build.function(Native::MediaRecorder(getter), &format!("get {name}"), 0));
    let set_fn = setter.map(|s| {
        Value::Object(build.function(Native::MediaRecorder(s), &format!("set {name}"), 1))
    });
    proto.borrow_mut().define(
        name.to_string(),
        Property {
            slot: Slot::accessor(Some(get_fn), set_fn),
            enumerable: true,
            writable: false,
            configurable: true,
        },
    );
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn create(
    build: &Builder,
    event_target_prototype: &ObjectHandle,
    event_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> MediaRecorderInterfaces {
    use MediaRecorderMember as M;

    let media_stream = new_object(JsObject::with_prototype(
        Some(event_target_prototype.clone()),
        ObjectClass::Ordinary,
    ));
    define_accessor(build, &media_stream, "id", M::MediaStreamId, None);
    define_accessor(build, &media_stream, "active", M::MediaStreamActive, None);
    define_method(
        build,
        &media_stream,
        "getTracks",
        M::MediaStreamGetTracks,
        0,
    );
    define_method(
        build,
        &media_stream,
        "getAudioTracks",
        M::MediaStreamGetAudioTracks,
        0,
    );
    define_method(
        build,
        &media_stream,
        "getVideoTracks",
        M::MediaStreamGetVideoTracks,
        0,
    );
    define_method(
        build,
        &media_stream,
        "getTrackById",
        M::MediaStreamGetTrackById,
        1,
    );
    define_method(build, &media_stream, "addTrack", M::MediaStreamAddTrack, 1);
    define_method(
        build,
        &media_stream,
        "removeTrack",
        M::MediaStreamRemoveTrack,
        1,
    );
    define_method(build, &media_stream, "clone", M::MediaStreamClone, 0);
    media_stream.borrow_mut().define(
        symbol_key!(toStringTag).to_string(),
        Property::hidden(Value::String("MediaStream".into())),
    );
    let ms_ctor = build.constructor(
        Native::MediaRecorder(M::MediaStreamCtor),
        "MediaStream",
        0,
        &media_stream,
    );
    globals.push(("MediaStream", Value::Object(ms_ctor)));

    let media_stream_track = new_object(JsObject::with_prototype(
        Some(event_target_prototype.clone()),
        ObjectClass::Ordinary,
    ));
    define_accessor(build, &media_stream_track, "id", M::TrackId, None);
    define_accessor(build, &media_stream_track, "kind", M::TrackKind, None);
    define_accessor(build, &media_stream_track, "label", M::TrackLabel, None);
    define_accessor(
        build,
        &media_stream_track,
        "enabled",
        M::TrackEnabled,
        Some(M::SetTrackEnabled),
    );
    define_accessor(build, &media_stream_track, "muted", M::TrackMuted, None);
    define_accessor(
        build,
        &media_stream_track,
        "readyState",
        M::TrackReadyState,
        None,
    );
    define_method(build, &media_stream_track, "stop", M::TrackStop, 0);
    define_method(build, &media_stream_track, "clone", M::TrackClone, 0);
    for (name, member) in [
        ("getSettings", M::TrackSettings),
        ("getCapabilities", M::TrackCapabilities),
        ("getConstraints", M::TrackConstraints),
        ("applyConstraints", M::TrackApply),
    ] {
        define_method(build, &media_stream_track, name, member, 0);
    }
    define_accessor(
        build,
        &media_stream_track,
        "contentHint",
        M::TrackHint,
        Some(M::SetTrackHint),
    );
    media_stream_track.borrow_mut().define(
        symbol_key!(toStringTag).to_string(),
        Property::hidden(Value::String("MediaStreamTrack".into())),
    );
    let track_ctor = build.constructor(
        Native::MediaRecorder(M::TrackCtor),
        "MediaStreamTrack",
        0,
        &media_stream_track,
    );
    globals.push(("MediaStreamTrack", Value::Object(track_ctor)));

    let blob_event = new_object(JsObject::with_prototype(
        Some(event_prototype.clone()),
        ObjectClass::Ordinary,
    ));
    define_accessor(build, &blob_event, "data", M::BlobEventData, None);
    define_accessor(build, &blob_event, "timecode", M::BlobEventTimecode, None);
    blob_event.borrow_mut().define(
        symbol_key!(toStringTag).to_string(),
        Property::hidden(Value::String("BlobEvent".into())),
    );
    let blob_event_ctor = build.constructor(
        Native::MediaRecorder(M::BlobEventCtor),
        "BlobEvent",
        2,
        &blob_event,
    );
    globals.push(("BlobEvent", Value::Object(blob_event_ctor)));

    let media_recorder = new_object(JsObject::with_prototype(
        Some(event_target_prototype.clone()),
        ObjectClass::Ordinary,
    ));
    define_accessor(build, &media_recorder, "stream", M::RecorderStream, None);
    define_accessor(
        build,
        &media_recorder,
        "mimeType",
        M::RecorderMimeType,
        None,
    );
    define_accessor(build, &media_recorder, "state", M::RecorderState, None);
    define_accessor(
        build,
        &media_recorder,
        "videoBitsPerSecond",
        M::RecorderVideoBps,
        None,
    );
    define_accessor(
        build,
        &media_recorder,
        "audioBitsPerSecond",
        M::RecorderAudioBps,
        None,
    );
    define_method(build, &media_recorder, "start", M::RecorderStart, 0);
    define_method(build, &media_recorder, "stop", M::RecorderStop, 0);
    define_method(build, &media_recorder, "pause", M::RecorderPause, 0);
    define_method(build, &media_recorder, "resume", M::RecorderResume, 0);
    define_method(
        build,
        &media_recorder,
        "requestData",
        M::RecorderRequestData,
        0,
    );
    media_recorder.borrow_mut().define(
        symbol_key!(toStringTag).to_string(),
        Property::hidden(Value::String("MediaRecorder".into())),
    );
    let rec_ctor = build.constructor(
        Native::MediaRecorder(M::RecorderCtor),
        "MediaRecorder",
        1,
        &media_recorder,
    );
    define_method(
        build,
        &rec_ctor,
        "isTypeSupported",
        M::RecorderIsTypeSupported,
        1,
    );
    globals.push(("MediaRecorder", Value::Object(rec_ctor)));

    MediaRecorderInterfaces {
        media_stream,
        media_stream_track,
        blob_event,
        media_recorder,
    }
}

fn target_id(value: &Value) -> Option<u32> {
    let Value::Object(obj) = value else {
        return None;
    };
    match obj.borrow().class {
        ObjectClass::EventTarget(id) => Some(id),
        _ => None,
    }
}

struct ParsedMime {
    canonical: String,
    container: ContainerKind,
    video_codec: Option<MediaCodec>,
    audio_codec: Option<MediaCodec>,
}

fn parse_recorder_mime(raw: &str) -> Option<ParsedMime> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split(';');
    let essence = parts.next()?.trim().to_ascii_lowercase();
    let container = match essence.as_str() {
        "video/mp4" | "audio/mp4" | "video/quicktime" => ContainerKind::Mp4,
        "video/webm" | "audio/webm" => ContainerKind::Webm,
        "audio/wav" | "audio/wave" | "audio/x-wav" => ContainerKind::Wav,
        _ => return None,
    };
    let audio_only = essence.starts_with("audio/");
    let mut video_codec: Option<MediaCodec> = None;
    let mut audio_codec: Option<MediaCodec> = None;

    for param in parts {
        let param = param.trim();
        if param.is_empty() {
            continue;
        }
        let (k, v) = param.split_once('=')?;
        if !k.trim().eq_ignore_ascii_case("codecs") {
            continue;
        }
        let list = v.trim().trim_matches('"').trim_matches('\'').trim();
        if list.is_empty() {
            return None;
        }
        for tok in list.split(',') {
            let tok = tok.trim();
            if tok.is_empty() {
                return None;
            }
            if container == ContainerKind::Wav {
                let lower = tok.to_ascii_lowercase();
                if matches!(lower.as_str(), "pcm" | "pcm16" | "1") {
                    continue;
                }
                return None;
            }
            let codec = MediaCodec::from_rfc6381(tok)?;
            if codec.is_video() {
                if audio_only {
                    return None;
                }
                let ok = match container {
                    ContainerKind::Webm => matches!(codec, MediaCodec::Vp9 | MediaCodec::Av1),
                    ContainerKind::Mp4 => matches!(
                        codec,
                        MediaCodec::H264 | MediaCodec::Hevc | MediaCodec::Vp9 | MediaCodec::Av1
                    ),
                    ContainerKind::Wav => false,
                };
                if !ok {
                    return None;
                }
                video_codec = Some(codec);
            } else {
                let ok = match container {
                    ContainerKind::Webm => codec == MediaCodec::Opus,
                    ContainerKind::Mp4 => matches!(codec, MediaCodec::Aac | MediaCodec::Opus),
                    ContainerKind::Wav => false,
                };
                if !ok {
                    return None;
                }
                audio_codec = Some(codec);
            }
        }
    }
    Some(ParsedMime {
        canonical: trimmed.to_string(),
        container,
        video_codec,
        audio_codec,
    })
}

struct RecorderFormat {
    mime_type: String,
    container: ContainerKind,
    video: Option<MediaCodec>,
    audio: Option<MediaCodec>,
}

fn codec_rfc6381(codec: MediaCodec) -> &'static str {
    match codec {
        MediaCodec::H264 => "avc1.42E01E",
        MediaCodec::Hevc => "hvc1.1.6.L93.B0",
        MediaCodec::Vp8 => "vp8",
        MediaCodec::Vorbis => "vorbis",
        MediaCodec::Vp9 => "vp09.00.10.08",
        MediaCodec::Av1 => "av01.0.04M.08",
        MediaCodec::Opus => "opus",
        MediaCodec::Aac => "mp4a.40.2",
    }
}

impl ScriptRuntime {
    pub(super) fn recorder_wake(&self, frame_interval: u64) -> Option<u64> {
        self.media_recorder
            .recorders
            .values()
            .any(|rec| rec.state == JsRecorderState::Recording)
            .then_some(frame_interval)
    }

    // the named codec, or the container's usual one, when there is an encoder for it
    fn recorder_codec(
        &self,
        container: ContainerKind,
        named: Option<MediaCodec>,
        video: bool,
    ) -> Option<MediaCodec> {
        let matrix = self.media.encoder.as_ref()?.encoder_capability_matrix();
        let usual: &[MediaCodec] = match (container, video) {
            (ContainerKind::Webm, true) => &[MediaCodec::Vp9, MediaCodec::Av1],
            (ContainerKind::Webm, false) => &[MediaCodec::Opus],
            (ContainerKind::Mp4, true) => &[MediaCodec::H264, MediaCodec::Vp9, MediaCodec::Av1],
            (ContainerKind::Mp4, false) => &[MediaCodec::Aac, MediaCodec::Opus],
            (ContainerKind::Wav, _) => &[],
        };
        named
            .as_ref()
            .map_or(usual, std::slice::from_ref)
            .iter()
            .copied()
            .find(|codec| matrix.detail(*codec).available())
    }

    fn is_recorder_type_supported(&self, mime: &str) -> bool {
        if mime.trim().is_empty() {
            return true;
        }
        let Some(parsed) = parse_recorder_mime(mime) else {
            return false;
        };
        if parsed.container == ContainerKind::Wav {
            return true;
        }
        let audio_only = parsed.canonical.to_ascii_lowercase().starts_with("audio/");
        let encodes = |named, video| {
            self.recorder_codec(parsed.container, named, video)
                .is_some()
        };
        if audio_only {
            return encodes(parsed.audio_codec, false);
        }
        encodes(parsed.video_codec, true)
            && (parsed.audio_codec.is_none() || encodes(parsed.audio_codec, false))
    }

    fn recorder_format(
        &self,
        requested: &str,
        has_video: bool,
        has_audio: bool,
    ) -> Option<RecorderFormat> {
        let candidates: &[&str] = if !requested.trim().is_empty() {
            &[requested]
        } else if has_video {
            &["video/webm", "video/mp4"]
        } else {
            &["audio/webm", "audio/mp4", "audio/wav"]
        };
        candidates.iter().find_map(|candidate| {
            let parsed = parse_recorder_mime(candidate)?;
            let container = parsed.container;
            let mut format = RecorderFormat {
                mime_type: parsed.canonical,
                container,
                video: None,
                audio: None,
            };
            if container == ContainerKind::Wav {
                return has_audio.then_some(format);
            }
            let audio_only = format.mime_type.to_ascii_lowercase().starts_with("audio/");
            if has_video && !audio_only {
                format.video = Some(self.recorder_codec(container, parsed.video_codec, true)?);
            }
            if has_audio {
                format.audio = Some(self.recorder_codec(container, parsed.audio_codec, false)?);
            }
            if format.video.is_none() && format.audio.is_none() {
                return None;
            }
            if format.video != parsed.video_codec || format.audio != parsed.audio_codec {
                let essence = format.mime_type.split(';').next().unwrap_or_default();
                let codecs: Vec<&str> = format
                    .video
                    .into_iter()
                    .chain(format.audio)
                    .map(codec_rfc6381)
                    .collect();
                format.mime_type = format!("{};codecs={}", essence.trim(), codecs.join(","));
            }
            Some(format)
        })
    }

    pub(super) fn prune_media_recorder(&mut self) {
        let live = &self.event_targets;
        self.media_recorder
            .tracks
            .retain(|id, _| live.contains_key(id));
        self.media_recorder
            .streams
            .retain(|id, _| live.contains_key(id));
        self.media_recorder
            .recorders
            .retain(|id, _| live.contains_key(id));
        let objs = &self.media_recorder.blob_events;
        if objs.len() > 256 {
            self.media_recorder.blob_events.clear();
        }
    }

    pub(super) fn new_canvas_media_stream(&mut self, canvas_node: NodeId) -> ObjectHandle {
        let track_proto = self.intrinsics.media_recorder.media_stream_track.clone();
        let track_obj = self.new_event_target(track_proto);
        let track_id = target_id(&Value::Object(track_obj.clone())).expect("track id");
        let uuid = self.media_recorder.next_id("canvas-track");
        self.media_recorder.tracks.insert(
            track_id,
            MediaStreamTrackState {
                track_id: uuid,
                kind: "video",
                label: "Canvas Capture".to_string(),
                enabled: true,
                muted: false,
                ended: false,
                source: TrackSource::Canvas(canvas_node),
                sounding: Arc::new(AtomicBool::new(true)),
                hint: "",
            },
        );
        self.new_media_stream_with_tracks(vec![(track_id, track_obj)])
    }

    pub(super) fn new_camera_track(
        &mut self,
        label: String,
        camera: Camera,
    ) -> (u32, ObjectHandle) {
        let object =
            self.new_event_target(self.intrinsics.media_recorder.media_stream_track.clone());
        let id = target_id(&Value::Object(object.clone())).expect("track id");
        let track_id = self.media_recorder.next_id("camera-track");
        self.media_recorder.tracks.insert(
            id,
            MediaStreamTrackState {
                track_id,
                kind: "video",
                label,
                enabled: true,
                muted: false,
                ended: false,
                source: TrackSource::Camera(Box::new(camera)),
                sounding: Arc::new(AtomicBool::new(true)),
                hint: "",
            },
        );
        (id, object)
    }

    pub(super) fn new_audio_track(
        &mut self,
        heard: Heard,
        sample_rate: u32,
        label: String,
        microphone: Option<Microphone>,
    ) -> (u32, ObjectHandle) {
        let track_proto = self.intrinsics.media_recorder.media_stream_track.clone();
        let track_obj = self.new_event_target(track_proto);
        let track_id = target_id(&Value::Object(track_obj.clone())).expect("track id");
        let uuid = self.media_recorder.next_id("audio-track");
        self.media_recorder.tracks.insert(
            track_id,
            MediaStreamTrackState {
                track_id: uuid,
                kind: "audio",
                label,
                enabled: true,
                muted: false,
                ended: false,
                source: TrackSource::Audio {
                    heard,
                    sample_rate,
                    microphone: microphone.map(Box::new),
                },
                sounding: Arc::new(AtomicBool::new(true)),
                hint: "",
            },
        );
        (track_id, track_obj)
    }

    fn clone_track(&mut self, track: u32) -> (u32, ObjectHandle) {
        let track_id = self.media_recorder.next_id("track");
        let original = &self.media_recorder.tracks[&track];
        let copy = MediaStreamTrackState {
            track_id,
            sounding: Arc::new(AtomicBool::new(original.sounding.load(Ordering::Acquire))),
            ..original.clone()
        };
        let object =
            self.new_event_target(self.intrinsics.media_recorder.media_stream_track.clone());
        let id = target_id(&Value::Object(object.clone())).expect("track id");
        self.media_recorder.tracks.insert(id, copy);
        (id, object)
    }

    fn track_microphone(&self, track: u32) -> Option<Microphone> {
        match &self.media_recorder.tracks[&track].source {
            TrackSource::Audio { microphone, .. } => microphone.as_deref().cloned(),
            TrackSource::Canvas(_) | TrackSource::Camera(_) => None,
        }
    }

    fn track_camera(&self, track: u32) -> Option<Camera> {
        match &self.media_recorder.tracks[&track].source {
            TrackSource::Camera(camera) => Some((**camera).clone()),
            _ => None,
        }
    }

    fn end_track(&mut self, track: u32) {
        if let Some(state) = self.media_recorder.tracks.get_mut(&track) {
            state.ended = true;
            state.sounding.store(false, Ordering::Release);
            match &mut state.source {
                TrackSource::Audio {
                    microphone: Some(microphone),
                    ..
                } => microphone.close(),
                TrackSource::Camera(camera) => camera.close(),
                _ => {}
            }
        }
        self.media.streams_changed = true;
        self.release_stream_sources();
    }

    pub(super) fn end_lost_tracks(&mut self) -> Result<(), ScriptError> {
        let mut lost: Vec<u32> = self
            .media_recorder
            .tracks
            .iter()
            .filter(|(_, track)| !track.ended && track.source.is_lost())
            .map(|(id, _)| *id)
            .collect();
        lost.sort_unstable();
        for track in &lost {
            self.end_track(*track);
        }
        for track in lost {
            let ended = self.new_event("Event", "ended".to_string(), false, false, false, true);
            self.dispatch(&ended, events::ListenerTarget::Object(track))?;
        }
        Ok(())
    }

    // the first sounding track of a stream, for the node that plays it into a graph
    pub(super) fn stream_sound(&self, stream: &ObjectHandle) -> Option<StreamSound> {
        let id = target_id(&Value::Object(stream.clone()))?;
        let stream = self.media_recorder.streams.get(&id)?;
        stream.tracks.iter().find_map(|(id, object)| {
            let track = &self.media_recorder.tracks[id];
            match &track.source {
                TrackSource::Audio {
                    heard, sample_rate, ..
                } => Some(StreamSound {
                    track: object.clone(),
                    heard: heard.clone(),
                    rate: *sample_rate,
                    sounding: track.sounding.clone(),
                }),
                TrackSource::Canvas(_) | TrackSource::Camera(_) => None,
            }
        })
    }

    pub(super) fn new_media_stream_with_tracks(
        &mut self,
        tracks: Vec<(u32, ObjectHandle)>,
    ) -> ObjectHandle {
        let proto = self.intrinsics.media_recorder.media_stream.clone();
        let stream_obj = self.new_event_target(proto);
        let id = target_id(&Value::Object(stream_obj.clone())).expect("stream id");
        let stream_id = self.media_recorder.next_id("stream");
        self.media_recorder
            .streams
            .insert(id, MediaStreamState { stream_id, tracks });
        stream_obj
    }

    fn make_blob_event(
        &mut self,
        event_type: String,
        blob: Value,
        timecode: f64,
    ) -> Rc<EventRecord> {
        let proto = self.intrinsics.media_recorder.blob_event.clone();
        let rec = self.new_event_with_prototype(proto, event_type, true);
        let obj_id = rec.object.id();
        self.media_recorder
            .blob_events
            .insert(obj_id, (blob, timecode));
        rec
    }

    pub(super) fn media_stream(&self, value: &Value) -> Option<ObjectHandle> {
        let id = target_id(value)?;
        match value {
            Value::Object(object) if self.media_recorder.streams.contains_key(&id) => {
                Some(object.clone())
            }
            _ => None,
        }
    }

    pub(super) fn stream_sources(&self, stream: &ObjectHandle) -> StreamSources {
        let mut sources = StreamSources::default();
        let tracks = target_id(&Value::Object(stream.clone()))
            .and_then(|id| self.media_recorder.streams.get(&id))
            .map_or(&[][..], |stream| &stream.tracks);
        for track in tracks
            .iter()
            .filter_map(|(id, _)| self.media_recorder.tracks.get(id))
        {
            sources.tracks = true;
            sources.going |= !track.ended;
            match &track.source {
                TrackSource::Canvas(_) | TrackSource::Camera(_) => {
                    sources.pictures = true;
                    if !track.ended {
                        let pictures = track.source.pictures();
                        sources.shown = sources.shown.or_else(|| Some((pictures?, track.enabled)));
                    }
                }
                TrackSource::Audio {
                    heard, sample_rate, ..
                } if track.enabled && !track.ended => {
                    sources.sounds.push((heard.clone(), *sample_rate));
                }
                TrackSource::Audio { .. } => {}
            }
        }
        sources
    }

    pub(super) fn track_is_live(&self, track: u32) -> bool {
        self.media_recorder
            .tracks
            .get(&track)
            .is_some_and(|track| !track.ended)
    }

    fn track_is_enabled(&self, track: u32) -> bool {
        self.track_is_live(track) && self.media_recorder.tracks[&track].enabled
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn begin_recording(&mut self, id: u32) -> Result<(), String> {
        let rec = &self.media_recorder.recorders[&id];
        let mut shown = None;
        let mut sound = None;
        for (track, _) in self
            .media_recorder
            .streams
            .get(&rec.stream_id)
            .map_or(&[][..], |stream| &stream.tracks)
        {
            match self.media_recorder.tracks.get(track) {
                Some(state) if !state.ended => match &state.source {
                    source @ (TrackSource::Canvas(_) | TrackSource::Camera(_)) => {
                        shown = shown.or_else(|| Some((*track, source.pictures()?)));
                    }
                    TrackSource::Audio {
                        heard, sample_rate, ..
                    } => {
                        sound = sound.or_else(|| Some((*track, heard.clone(), *sample_rate)));
                    }
                },
                _ => {}
            }
        }
        if shown.is_none() && sound.is_none() {
            return Err("there are no audio or video tracks to record".to_string());
        }
        let format = self
            .recorder_format(&rec.mime_type, shown.is_some(), sound.is_some())
            .ok_or_else(|| "no encoder can record this stream".to_string())?;
        let mut host = MediaRecorderHost::new(&format.mime_type)?;
        host.start()?;

        let encoder = self.media.encoder.as_ref();
        let waker = &self.media.waker;
        let mut video = None;
        if let Some(((track, pictures), codec)) = shown.zip(format.video)
            && let Some(encoder) = encoder
        {
            let (width, height) = match &pictures {
                Pictures::Canvas(node) => canvas::canvas_size(&self.document.borrow(), *node),
                Pictures::Camera { size, .. } => *size,
            };
            let (width, height) = ((width & !1).max(2), (height & !1).max(2));
            let mut config = VideoEncoderConfig::new(codec_rfc6381(codec), width, height);
            config.bitrate = Some(u64::from(rec.video_bps.max(50_000)));
            config.framerate = Some(30.0);
            config.latency_mode_realtime = true;
            let encoder = VideoEncoderHost::new(encoder.clone(), waker.clone());
            encoder.configure(config)?;
            video = Some(RecordedVideo {
                track,
                pictures,
                encoder,
                width,
                height,
                frame_due_us: 0,
                key_due_us: 0,
                started: false,
            });
        }
        let mut audio = None;
        if let Some((track, heard, rate)) = sound
            && (format.audio.is_some() || format.container == ContainerKind::Wav)
        {
            let mut resampler = None;
            let mut audio_encoder = None;
            if let Some((codec, encoder)) = format.audio.zip(encoder) {
                let to = match (codec, rate) {
                    (MediaCodec::Aac, 44_100) => rate,
                    _ => 48_000,
                };
                resampler = (to != rate).then(|| Resampler {
                    to,
                    step: f64::from(rate) / f64::from(to),
                    at: 0.0,
                    last: [0.0; 2],
                });
                let mut config = AudioEncoderConfig::new(codec_rfc6381(codec), to, 2);
                config.bitrate = Some(u64::from(rec.audio_bps.max(6_000)));
                let encoder = AudioEncoderHost::new(encoder.clone(), waker.clone());
                encoder.configure(config)?;
                audio_encoder = Some(encoder);
            }
            let heard_until = lock(&heard).end();
            audio = Some(RecordedAudio {
                track,
                heard,
                heard_until,
                rate,
                encoder: audio_encoder,
                resampler,
                frames: 0,
                started: false,
            });
        }

        let rec = self
            .media_recorder
            .recorders
            .get_mut(&id)
            .expect("a known recorder");
        rec.mime_type = format.mime_type;
        rec.state = JsRecorderState::Recording;
        rec.since_flush_ms = 0;
        rec.recorded_us = 0;
        rec.host = Some(host);
        rec.video = video;
        rec.audio = audio;
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn record_until_now(&mut self, id: u32) -> Result<(), String> {
        let Some(rec) = self.media_recorder.recorders.get(&id) else {
            return Ok(());
        };
        let now = rec.recorded_us;
        let audible = rec
            .audio
            .as_ref()
            .is_some_and(|audio| self.track_is_enabled(audio.track));
        // a slow encoder skips frames instead of falling further behind
        let frame = rec
            .video
            .as_ref()
            .filter(|video| video.frame_due_us <= now && video.encoder.encode_queue_size() < 8)
            .map(|video| {
                let shown = self
                    .track_is_enabled(video.track)
                    .then(|| match &video.pictures {
                        Pictures::Canvas(node) => self.recordable_picture(*node),
                        Pictures::Camera { pictures, .. } => {
                            pictures.latest().map(|image| Bitmap::from_image(&image))
                        }
                    })
                    .flatten();
                recorder_frame(shown.as_ref(), video.width, video.height, now)
            });
        let Some(rec) = self.media_recorder.recorders.get_mut(&id) else {
            return Ok(());
        };
        if let Some((frame, video)) = frame.zip(rec.video.as_mut()) {
            let key_frame = video.key_due_us <= now;
            if key_frame {
                video.key_due_us = now + KEY_FRAME_US;
            }
            video.frame_due_us = (now / FRAME_US + 1) * FRAME_US;
            video.encoder.encode(
                frame,
                now as i64,
                Some(FRAME_US),
                VideoEncodeOptions { key_frame },
            )?;
        }
        if let Some((audio, host)) = rec.audio.as_mut().zip(rec.host.as_mut()) {
            audio.feed(host, audible, now, false)?;
        }
        rec.collect()
    }

    fn dispatch_recorder_data(&mut self, id: u32, bytes: Vec<u8>) -> Result<(), ScriptError> {
        let Some(rec) = self.media_recorder.recorders.get(&id) else {
            return Ok(());
        };
        let blob = Value::Blob(Rc::new(BlobData {
            bytes,
            mime_type: rec.mime_type.clone(),
        }));
        let timecode = self.clock as f64;
        let event = self.make_blob_event("dataavailable".to_string(), blob, timecode);
        self.dispatch(&event, ListenerTarget::Object(id))?;
        Ok(())
    }

    fn dispatch_recorder_event(&mut self, id: u32, name: &str) -> Result<(), ScriptError> {
        let event = self.new_event("Event", name.to_string(), false, false, false, true);
        self.dispatch(&event, ListenerTarget::Object(id))?;
        Ok(())
    }

    fn finish_recording(&mut self, id: u32) -> Result<(), ScriptError> {
        let audible = self
            .media_recorder
            .recorders
            .get(&id)
            .and_then(|rec| rec.audio.as_ref())
            .is_some_and(|audio| self.track_is_enabled(audio.track));
        let Some(rec) = self
            .media_recorder
            .recorders
            .get_mut(&id)
            .filter(|rec| rec.host.is_some())
        else {
            return Ok(());
        };
        rec.state = JsRecorderState::Inactive;
        let bytes = rec.finish(audible);
        self.dispatch_recorder_data(id, bytes)?;
        self.dispatch_recorder_event(id, "stop")?;
        if self
            .media_recorder
            .recorders
            .get(&id)
            .is_none_or(|rec| rec.host.is_none())
        {
            self.held_targets.remove(&id);
        }
        Ok(())
    }

    fn queue_recorder_task(&mut self, recorder: &Value, name: &str) {
        self.schedule_callback(
            Value::builtin(Builtin::native(Native::MediaRecorder(
                MediaRecorderMember::RecorderDeliver,
            ))),
            vec![recorder.clone(), Value::String(name.into())],
        );
    }

    fn deliver_to_recorder(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let [recorder, Value::String(name)] = arguments else {
            return Ok(Value::Undefined);
        };
        let Some(id) = target_id(recorder) else {
            return Ok(Value::Undefined);
        };
        let Some(rec) = self.media_recorder.recorders.get_mut(&id) else {
            return Ok(Value::Undefined);
        };
        match &*name.to_string() {
            // the file's end already went out if the recording has stopped since
            "dataavailable" if rec.host.is_none() => {}
            "dataavailable" => {
                // a failed encoder is reported by the next tick
                let _ = rec.collect();
                rec.since_flush_ms = 0;
                let piece = rec.next_piece();
                self.dispatch_recorder_data(id, piece)?;
            }
            "stop" if rec.state == JsRecorderState::Inactive => self.finish_recording(id)?,
            "stop" => {}
            other => self.dispatch_recorder_event(id, other)?,
        }
        Ok(Value::Undefined)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn pump_media_recorders(&mut self, delta_ms: u64) -> Result<(), ScriptError> {
        let mut active: Vec<u32> = self
            .media_recorder
            .recorders
            .iter()
            .filter_map(|(&id, rec)| (rec.state == JsRecorderState::Recording).then_some(id))
            .collect();
        active.sort_unstable();
        for id in active {
            let Some(rec) = self.media_recorder.recorders.get_mut(&id) else {
                continue;
            };
            rec.recorded_us += delta_ms.saturating_mul(1000);
            rec.since_flush_ms = rec.since_flush_ms.saturating_add(delta_ms);
            if let Err(message) = self.record_until_now(id) {
                if let Some(rec) = self.media_recorder.recorders.get_mut(&id) {
                    rec.state = JsRecorderState::Inactive;
                }
                let event =
                    self.new_event("ErrorEvent", "error".to_string(), false, false, false, true);
                event.set_field("message", Value::String(message.as_str().into()));
                event.set_field("error", dom_exception("EncodingError", &message));
                self.dispatch(&event, ListenerTarget::Object(id))?;
                self.finish_recording(id)?;
                continue;
            }
            let Some(rec) = self.media_recorder.recorders.get(&id) else {
                continue;
            };
            let video = rec.video.as_ref().map(|video| video.track);
            let audio = rec.audio.as_ref().map(|audio| audio.track);
            if !video
                .into_iter()
                .chain(audio)
                .any(|track| self.track_is_live(track))
            {
                self.finish_recording(id)?;
                continue;
            }
            if rec
                .timeslice_ms
                .is_some_and(|slice| rec.since_flush_ms >= slice)
                && let Some(rec) = self.media_recorder.recorders.get_mut(&id)
            {
                let piece = rec.next_piece();
                if !piece.is_empty() {
                    rec.since_flush_ms = 0;
                    self.dispatch_recorder_data(id, piece)?;
                }
            }
        }
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn construct_media_recorder(
        &mut self,
        member: MediaRecorderMember,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        let arg = |i: usize| arguments.get(i).cloned().unwrap_or(Value::Undefined);
        match member {
            MediaRecorderMember::MediaStreamCtor => {
                let proto = match &new_target {
                    Value::Object(_) => self.prototype_from_constructor(&new_target)?,
                    _ => self.intrinsics.media_recorder.media_stream.clone(),
                };
                let mut tracks = Vec::new();
                let first = arg(0);
                if !matches!(first, Value::Undefined) {
                    if let Some(sid) = target_id(&first)
                        && let Some(existing) = self.media_recorder.streams.get(&sid)
                    {
                        tracks = existing.tracks.clone();
                    } else if !is_primitive(&first) {
                        let items = self.iterate_to_vec(first)?;
                        for item in items {
                            let Some(tid) = target_id(&item) else {
                                return Err(self.type_error(
                                    "MediaStream constructor elements must be MediaStreamTrack instances",
                                ));
                            };
                            if !self.media_recorder.tracks.contains_key(&tid) {
                                return Err(self.type_error(
                                    "MediaStream constructor elements must be MediaStreamTrack instances",
                                ));
                            }
                            if let Value::Object(obj) = item
                                && !tracks.iter().any(|(id, _)| *id == tid)
                            {
                                tracks.push((tid, obj));
                            }
                        }
                    } else {
                        return Err(self.type_error(
                            "Failed to construct 'MediaStream': parameter 1 is not a MediaStream or track sequence",
                        ));
                    }
                }
                let obj = self.new_event_target(proto);
                let id = target_id(&Value::Object(obj.clone())).expect("stream id");
                let stream_id = self.media_recorder.next_id("stream");
                self.media_recorder
                    .streams
                    .insert(id, MediaStreamState { stream_id, tracks });
                Ok(Value::Object(obj))
            }
            MediaRecorderMember::TrackCtor => {
                Err(self.type_error("Failed to construct 'MediaStreamTrack': Illegal constructor"))
            }
            MediaRecorderMember::BlobEventCtor => {
                let event_type = self.coerce_string(arg(0))?;
                let init = arg(1);
                if is_primitive(&init) {
                    return Err(self.type_error(
                        "Failed to construct 'BlobEvent': parameter 2 is not of type 'BlobEventInit'",
                    ));
                }
                let data = self.get_property(&init, "data")?;
                if !matches!(data, Value::Blob(_) | Value::File(_)) {
                    return Err(self.type_error(
                        "Failed to construct 'BlobEvent': required member data is not a Blob",
                    ));
                }
                let tc_val = self.get_property(&init, "timecode")?;
                let timecode = if matches!(tc_val, Value::Undefined) {
                    self.clock as f64
                } else {
                    self.coerce_number(tc_val)?
                };
                let rec = self.make_blob_event(event_type, data, timecode);
                Ok(Value::Event(rec))
            }
            MediaRecorderMember::RecorderCtor => {
                let stream_val = arg(0);
                let Some(stream_id) = target_id(&stream_val)
                    .filter(|id| self.media_recorder.streams.contains_key(id))
                else {
                    return Err(self.type_error(
                        "Failed to construct 'MediaRecorder': parameter 1 is not of type 'MediaStream'.",
                    ));
                };
                let Value::Object(stream_obj) = stream_val else {
                    unreachable!();
                };
                let options = arg(1);
                let mut requested_mime = String::new();
                let mut video_bps = 2_500_000u32;
                let mut audio_bps = 128_000u32;
                if !matches!(options, Value::Undefined | Value::Null) {
                    if is_primitive(&options) {
                        return Err(self.type_error(
                            "Failed to construct 'MediaRecorder': parameter 2 is not an object.",
                        ));
                    }
                    let mt = self.get_property(&options, "mimeType")?;
                    if !matches!(mt, Value::Undefined) {
                        requested_mime = self.coerce_string(mt)?;
                    }
                    let vbps = self.get_property(&options, "videoBitsPerSecond")?;
                    if !matches!(vbps, Value::Undefined) {
                        video_bps = self.coerce_uint32(vbps)?;
                    }
                    let abps = self.get_property(&options, "audioBitsPerSecond")?;
                    if !matches!(abps, Value::Undefined) {
                        audio_bps = self.coerce_uint32(abps)?;
                    }
                    let bps = self.get_property(&options, "bitsPerSecond")?;
                    if !matches!(bps, Value::Undefined) {
                        let total = self.coerce_uint32(bps)?;
                        if matches!(
                            self.get_property(&options, "videoBitsPerSecond")?,
                            Value::Undefined
                        ) {
                            video_bps = total;
                        }
                        if matches!(
                            self.get_property(&options, "audioBitsPerSecond")?,
                            Value::Undefined
                        ) {
                            audio_bps = total.min(256_000);
                        }
                    }
                }
                if !self.is_recorder_type_supported(&requested_mime) {
                    return Err(self.throw_value(dom_exception(
                        "NotSupportedError",
                        &format!(
                            "Failed to construct 'MediaRecorder': the mimeType provided ({requested_mime}) is not supported"
                        ),
                    )));
                }
                let proto = match &new_target {
                    Value::Object(_) => self.prototype_from_constructor(&new_target)?,
                    _ => self.intrinsics.media_recorder.media_recorder.clone(),
                };
                let obj = self.new_event_target(proto);
                let rec_id = target_id(&Value::Object(obj.clone())).expect("recorder id");
                self.media_recorder.recorders.insert(
                    rec_id,
                    MediaRecorderEntry {
                        stream: stream_obj,
                        stream_id,
                        mime_type: requested_mime.trim().to_string(),
                        state: JsRecorderState::Inactive,
                        video_bps,
                        audio_bps,
                        timeslice_ms: None,
                        since_flush_ms: 0,
                        recorded_us: 0,
                        host: None,
                        video: None,
                        audio: None,
                    },
                );
                Ok(Value::Object(obj))
            }
            _ => Err(self.type_error("Illegal constructor")),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn call_media_recorder(
        &mut self,
        member: MediaRecorderMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let arg = |i: usize| arguments.get(i).cloned().unwrap_or(Value::Undefined);
        match member {
            MediaRecorderMember::RecorderDeliver => self.deliver_to_recorder(&arguments),
            MediaRecorderMember::RecorderIsTypeSupported => {
                let mime = self.coerce_string(arg(0))?;
                Ok(Value::Bool(self.is_recorder_type_supported(&mime)))
            }
            MediaRecorderMember::BlobEventData | MediaRecorderMember::BlobEventTimecode => {
                let obj_id = match this.resolve() {
                    Value::Event(ev) => ev.object.id(),
                    Value::Object(obj) => obj.id(),
                    _ => return Err(self.type_error("Illegal invocation")),
                };
                let Some((blob, tc)) = self.media_recorder.blob_events.get(&obj_id) else {
                    return Err(self.type_error("Illegal invocation"));
                };
                if member == MediaRecorderMember::BlobEventData {
                    Ok(blob.clone())
                } else {
                    Ok(Value::Number(*tc))
                }
            }
            MediaRecorderMember::MediaStreamId
            | MediaRecorderMember::MediaStreamActive
            | MediaRecorderMember::MediaStreamGetTracks
            | MediaRecorderMember::MediaStreamGetAudioTracks
            | MediaRecorderMember::MediaStreamGetVideoTracks
            | MediaRecorderMember::MediaStreamGetTrackById
            | MediaRecorderMember::MediaStreamAddTrack
            | MediaRecorderMember::MediaStreamRemoveTrack
            | MediaRecorderMember::MediaStreamClone => {
                self.call_media_stream(member, this, &arguments)
            }
            MediaRecorderMember::TrackId
            | MediaRecorderMember::TrackKind
            | MediaRecorderMember::TrackLabel
            | MediaRecorderMember::TrackEnabled
            | MediaRecorderMember::SetTrackEnabled
            | MediaRecorderMember::TrackMuted
            | MediaRecorderMember::TrackReadyState
            | MediaRecorderMember::TrackStop
            | MediaRecorderMember::TrackSettings
            | MediaRecorderMember::TrackCapabilities
            | MediaRecorderMember::TrackConstraints
            | MediaRecorderMember::TrackApply
            | MediaRecorderMember::TrackHint
            | MediaRecorderMember::SetTrackHint
            | MediaRecorderMember::TrackClone => self.call_media_track(member, this, &arguments),
            _ => self.call_recorder_instance(member, this, &arguments),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_media_stream(
        &mut self,
        member: MediaRecorderMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let arg = |i: usize| arguments.get(i).cloned().unwrap_or(Value::Undefined);
        let Some(id) = target_id(&this).filter(|id| self.media_recorder.streams.contains_key(id))
        else {
            return Err(self.type_error("Illegal invocation"));
        };
        match member {
            MediaRecorderMember::MediaStreamId => Ok(Value::String(
                self.media_recorder.streams[&id].stream_id.clone().into(),
            )),
            MediaRecorderMember::MediaStreamActive => {
                let active = self.media_recorder.streams[&id]
                    .tracks
                    .iter()
                    .any(|(tid, _)| {
                        self.media_recorder
                            .tracks
                            .get(tid)
                            .is_some_and(|t| !t.ended)
                    });
                Ok(Value::Bool(active))
            }
            MediaRecorderMember::MediaStreamGetTracks => {
                let items = self.media_recorder.streams[&id]
                    .tracks
                    .iter()
                    .map(|(_, obj)| Value::Object(obj.clone()))
                    .collect();
                Ok(Self::new_array(items))
            }
            MediaRecorderMember::MediaStreamGetAudioTracks
            | MediaRecorderMember::MediaStreamGetVideoTracks => {
                let want = if member == MediaRecorderMember::MediaStreamGetAudioTracks {
                    "audio"
                } else {
                    "video"
                };
                let items = self.media_recorder.streams[&id]
                    .tracks
                    .iter()
                    .filter(|(tid, _)| {
                        self.media_recorder
                            .tracks
                            .get(tid)
                            .is_some_and(|t| t.kind == want)
                    })
                    .map(|(_, obj)| Value::Object(obj.clone()))
                    .collect();
                Ok(Self::new_array(items))
            }
            MediaRecorderMember::MediaStreamGetTrackById => {
                let want = self.coerce_string(arg(0))?;
                let found = self.media_recorder.streams[&id]
                    .tracks
                    .iter()
                    .find(|(tid, _)| {
                        self.media_recorder
                            .tracks
                            .get(tid)
                            .is_some_and(|t| t.track_id == want)
                    })
                    .map(|(_, obj)| Value::Object(obj.clone()));
                Ok(found.unwrap_or(Value::Null))
            }
            MediaRecorderMember::MediaStreamAddTrack => {
                let val = arg(0);
                let Some(tid) =
                    target_id(&val).filter(|t| self.media_recorder.tracks.contains_key(t))
                else {
                    return Err(self.type_error(
                        "Failed to execute 'addTrack' on 'MediaStream': parameter 1 is not of type 'MediaStreamTrack'.",
                    ));
                };
                if let Value::Object(obj) = val
                    && let Some(s) = self.media_recorder.streams.get_mut(&id)
                    && !s.tracks.iter().any(|(existing, _)| *existing == tid)
                {
                    s.tracks.push((tid, obj));
                }
                self.media.streams_changed = true;
                Ok(Value::Undefined)
            }
            MediaRecorderMember::MediaStreamRemoveTrack => {
                let val = arg(0);
                let Some(tid) =
                    target_id(&val).filter(|t| self.media_recorder.tracks.contains_key(t))
                else {
                    return Err(self.type_error(
                        "Failed to execute 'removeTrack' on 'MediaStream': parameter 1 is not of type 'MediaStreamTrack'.",
                    ));
                };
                if let Some(s) = self.media_recorder.streams.get_mut(&id) {
                    s.tracks.retain(|(existing, _)| *existing != tid);
                }
                self.media.streams_changed = true;
                Ok(Value::Undefined)
            }
            MediaRecorderMember::MediaStreamClone => {
                let orig_tracks = self.media_recorder.streams[&id].tracks.clone();
                let mut cloned = Vec::with_capacity(orig_tracks.len());
                cloned.extend(
                    orig_tracks
                        .iter()
                        .map(|(track, _)| self.clone_track(*track)),
                );
                Ok(Value::Object(self.new_media_stream_with_tracks(cloned)))
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_media_track(
        &mut self,
        member: MediaRecorderMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let arg = |i: usize| arguments.get(i).cloned().unwrap_or(Value::Undefined);
        let Some(id) = target_id(&this).filter(|id| self.media_recorder.tracks.contains_key(id))
        else {
            return Err(self.type_error("Illegal invocation"));
        };
        match member {
            MediaRecorderMember::TrackId => Ok(Value::String(
                self.media_recorder.tracks[&id].track_id.clone().into(),
            )),
            MediaRecorderMember::TrackKind => {
                Ok(Value::String(self.media_recorder.tracks[&id].kind.into()))
            }
            MediaRecorderMember::TrackLabel => Ok(Value::String(
                self.media_recorder.tracks[&id].label.clone().into(),
            )),
            MediaRecorderMember::TrackEnabled => {
                Ok(Value::Bool(self.media_recorder.tracks[&id].enabled))
            }
            MediaRecorderMember::SetTrackEnabled => {
                let enabled = arg(0).truthy();
                if let Some(t) = self.media_recorder.tracks.get_mut(&id) {
                    t.enabled = enabled;
                    t.sounding.store(enabled && !t.ended, Ordering::Release);
                }
                Ok(Value::Undefined)
            }
            MediaRecorderMember::TrackMuted => {
                Ok(Value::Bool(self.media_recorder.tracks[&id].muted))
            }
            MediaRecorderMember::TrackReadyState => Ok(Value::String(
                if self.media_recorder.tracks[&id].ended {
                    "ended"
                } else {
                    "live"
                }
                .into(),
            )),
            MediaRecorderMember::TrackStop => {
                self.end_track(id);
                Ok(Value::Undefined)
            }
            MediaRecorderMember::TrackClone => Ok(Value::Object(self.clone_track(id).1)),
            MediaRecorderMember::TrackSettings => {
                Ok(match &self.media_recorder.tracks[&id].source {
                    TrackSource::Audio {
                        microphone: Some(microphone),
                        ..
                    } => Self::microphone_settings(microphone),
                    TrackSource::Audio { sample_rate, .. } => plain_object([
                        ("channelCount".to_string(), Value::Number(2.0)),
                        (
                            "sampleRate".to_string(),
                            Value::Number(f64::from(*sample_rate)),
                        ),
                    ]),
                    TrackSource::Camera(camera) => Self::camera_settings(camera),
                    TrackSource::Canvas(_) => plain_object([]),
                })
            }
            MediaRecorderMember::TrackCapabilities => {
                Ok(match (self.track_microphone(id), self.track_camera(id)) {
                    (Some(microphone), _) => Self::microphone_capabilities(&microphone),
                    (_, Some(camera)) => Self::camera_capabilities(&camera),
                    _ => plain_object([]),
                })
            }
            MediaRecorderMember::TrackConstraints => {
                match (self.track_microphone(id), self.track_camera(id)) {
                    (Some(microphone), _) => self.microphone_constraints(&microphone),
                    (_, Some(camera)) => self.camera_constraints(&camera),
                    _ => Ok(plain_object([])),
                }
            }
            MediaRecorderMember::TrackApply => {
                if self.media_recorder.tracks[&id].ended {
                    return Ok(Value::Promise(self.fulfilled_promise(Value::Undefined)));
                }
                let constrained = if let Some(current) = self.track_microphone(id) {
                    (self.constrain_microphone(&current, &arg(0)))
                        .map(|met| met.map(|now| Constrained::Microphone(Box::new(now))))
                } else if let Some(current) = self.track_camera(id) {
                    (self.constrain_camera(&current, &arg(0)))
                        .map(|met| met.map(|now| Constrained::Camera(Box::new(now))))
                } else {
                    return Ok(Value::Promise(self.fulfilled_promise(Value::Undefined)));
                };
                let constrained = match constrained {
                    Ok(constrained) => constrained,
                    Err(error) => {
                        let reason = self.take_thrown(error);
                        return Ok(Value::Promise(self.rejected_promise_value(reason)));
                    }
                };
                let constrained = match constrained {
                    Ok(constrained) => constrained,
                    Err(name) => {
                        let error = self.overconstrained(name, "Cannot satisfy constraints");
                        return Ok(Value::Promise(self.rejected_promise_value(error)));
                    }
                };
                let source =
                    (self.media_recorder.tracks.get_mut(&id)).map(|track| &mut track.source);
                match (source, constrained) {
                    (Some(TrackSource::Audio { microphone, .. }), Constrained::Microphone(now)) => {
                        *microphone = Some(now);
                    }
                    (Some(TrackSource::Camera(camera)), Constrained::Camera(now)) => *camera = now,
                    _ => {}
                }
                Ok(Value::Promise(self.fulfilled_promise(Value::Undefined)))
            }
            MediaRecorderMember::TrackHint => {
                Ok(Value::String(self.media_recorder.tracks[&id].hint.into()))
            }
            MediaRecorderMember::SetTrackHint => {
                let hint = self.coerce_string(arg(0))?;
                if let Some(track) = self.media_recorder.tracks.get_mut(&id) {
                    let known: &[&str] = if track.kind == "audio" {
                        &["", "speech", "speech-recognition", "music"]
                    } else {
                        &["", "motion", "detail", "text"]
                    };
                    if let Some(known) = known.iter().find(|known| **known == hint) {
                        track.hint = known;
                    }
                }
                Ok(Value::Undefined)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_recorder_instance(
        &mut self,
        member: MediaRecorderMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let arg = |i: usize| arguments.get(i).cloned().unwrap_or(Value::Undefined);
        let Some(id) = target_id(&this).filter(|id| self.media_recorder.recorders.contains_key(id))
        else {
            return Err(self.type_error("Illegal invocation"));
        };
        let Value::Object(rec_handle) = this else {
            unreachable!();
        };
        match member {
            MediaRecorderMember::RecorderStream => Ok(Value::Object(
                self.media_recorder.recorders[&id].stream.clone(),
            )),
            MediaRecorderMember::RecorderMimeType => Ok(Value::String(
                self.media_recorder.recorders[&id].mime_type.clone().into(),
            )),
            MediaRecorderMember::RecorderState => Ok(Value::String(
                self.media_recorder.recorders[&id].state.as_str().into(),
            )),
            MediaRecorderMember::RecorderVideoBps => Ok(Value::Number(f64::from(
                self.media_recorder.recorders[&id].video_bps,
            ))),
            MediaRecorderMember::RecorderAudioBps => Ok(Value::Number(f64::from(
                self.media_recorder.recorders[&id].audio_bps,
            ))),
            MediaRecorderMember::RecorderStart => {
                if self.media_recorder.recorders[&id].state != JsRecorderState::Inactive {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "Failed to execute 'start' on 'MediaRecorder': The MediaRecorder's state is not 'inactive'.",
                    )));
                }
                let slice_val = arg(0);
                let timeslice_ms = if matches!(slice_val, Value::Undefined) {
                    None
                } else {
                    let n = self.coerce_number(slice_val)?;
                    if !n.is_finite() || n < 0.0 {
                        return Err(self.throw_value(dom_exception(
                            "InvalidStateError",
                            "MediaRecorder timeslice must be a positive finite number",
                        )));
                    }
                    let ms = n.trunc() as u64;
                    (ms > 0).then_some(ms)
                };
                // a recording stopped just now may still have its file to hand over
                self.finish_recording(id)?;
                if let Err(reason) = self.begin_recording(id) {
                    return Err(self.throw_value(dom_exception(
                        "NotSupportedError",
                        &format!("Failed to execute 'start' on 'MediaRecorder': {reason}"),
                    )));
                }
                let rec = self.media_recorder.recorders.get_mut(&id).expect("checked");
                rec.timeslice_ms = timeslice_ms;
                self.held_targets.insert(id, rec_handle.clone());
                self.queue_recorder_task(&Value::Object(rec_handle), "start");
                // a failed encoder is reported by the next tick
                let _ = self.record_until_now(id);
                Ok(Value::Undefined)
            }
            MediaRecorderMember::RecorderPause => {
                let state = self.media_recorder.recorders[&id].state;
                if state == JsRecorderState::Inactive {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "Failed to execute 'pause' on 'MediaRecorder': The MediaRecorder's state is 'inactive'.",
                    )));
                }
                if state == JsRecorderState::Paused {
                    return Ok(Value::Undefined);
                }
                let rec = self.media_recorder.recorders.get_mut(&id).expect("checked");
                rec.state = JsRecorderState::Paused;
                self.queue_recorder_task(&Value::Object(rec_handle), "pause");
                Ok(Value::Undefined)
            }
            MediaRecorderMember::RecorderResume => {
                let state = self.media_recorder.recorders[&id].state;
                if state == JsRecorderState::Inactive {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "Failed to execute 'resume' on 'MediaRecorder': The MediaRecorder's state is 'inactive'.",
                    )));
                }
                if state == JsRecorderState::Recording {
                    return Ok(Value::Undefined);
                }
                let rec = self.media_recorder.recorders.get_mut(&id).expect("checked");
                rec.state = JsRecorderState::Recording;
                if let Some(audio) = &mut rec.audio {
                    audio.heard_until = lock(&audio.heard).end();
                }
                self.queue_recorder_task(&Value::Object(rec_handle), "resume");
                Ok(Value::Undefined)
            }
            MediaRecorderMember::RecorderRequestData => {
                if self.media_recorder.recorders[&id].state == JsRecorderState::Inactive {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "Failed to execute 'requestData' on 'MediaRecorder': The MediaRecorder's state is 'inactive'.",
                    )));
                }
                self.queue_recorder_task(&Value::Object(rec_handle), "dataavailable");
                Ok(Value::Undefined)
            }
            MediaRecorderMember::RecorderStop => {
                if self.media_recorder.recorders[&id].state == JsRecorderState::Inactive {
                    return Ok(Value::Undefined);
                }
                let rec = self.media_recorder.recorders.get_mut(&id).expect("checked");
                // what played since the last tick belongs to the recording, unless it was paused
                if rec.state == JsRecorderState::Paused
                    && let Some(audio) = &mut rec.audio
                {
                    audio.heard_until = lock(&audio.heard).end();
                }
                rec.state = JsRecorderState::Inactive;
                self.queue_recorder_task(&Value::Object(rec_handle), "stop");
                Ok(Value::Undefined)
            }
            _ => unreachable!(),
        }
    }
}
