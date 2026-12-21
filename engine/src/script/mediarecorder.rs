// w3c mediarecorder, mediastream, mediastreamtrack, and blobevent over crate::video::MediaRecorderHost

use super::events::{EventRecord, ListenerTarget};
use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::operations::is_primitive;
use super::realm::{Builder, Native};
use super::*;
use crate::audio::AudioRender;
use crate::video::{
    AudioDecoderConfig, ContainerKind, DecodedAudioData, EncodedAudioChunk, EncodedAudioPacket,
    EncodedChunkKind, EncodedVideoChunk, EncodedVideoPacket, MediaCodec, MediaRecorderHost,
    VideoDecoderConfig,
};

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
        render: AudioRender,
        sample_rate: u32,
        channels: u16,
    },
}

struct MediaStreamTrackState {
    track_id: String,
    kind: &'static str,
    label: String,
    enabled: bool,
    muted: bool,
    ended: bool,
    source: TrackSource,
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
    container: ContainerKind,
    video_codec: Option<MediaCodec>,
    audio_codec: Option<MediaCodec>,
    state: JsRecorderState,
    video_bps: u32,
    audio_bps: u32,
    timeslice_ms: Option<u64>,
    since_flush_ms: u64,
    recorded_us: i64,
    video_configured: bool,
    audio_configured: bool,
    segment_packets: usize,
    host: Option<MediaRecorderHost>,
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
        "@@toStringTag".to_string(),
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
    media_stream_track.borrow_mut().define(
        "@@toStringTag".to_string(),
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
        "@@toStringTag".to_string(),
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
        "@@toStringTag".to_string(),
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

pub(super) fn is_type_supported(mime: &str) -> bool {
    mime.trim().is_empty() || parse_recorder_mime(mime).is_some()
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

// minimal annex-b sps/pps/idr wrapper so mp4 h264 muxing builds valid avcc and sample boxes
fn wrap_h264_annex_b(payload: &[u8], is_key: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 32);
    if is_key {
        out.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xE0, 0x1E, 0x8D, 0x68, 0x05, 0x00]);
        out.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]);
        out.extend_from_slice(&[0, 0, 0, 1, 0x65]);
    } else {
        out.extend_from_slice(&[0, 0, 0, 1, 0x41]);
    }
    for &b in payload {
        out.push(b);
        if b == 0 {
            out.push(0x03);
        }
    }
    out
}

fn summarize_bitmap_payload(width: u32, height: u32, pixels: &[[u8; 4]], is_key: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(b"CMR1");
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.push(u8::from(is_key));
    let stride = (pixels.len() / 12).max(1);
    for px in pixels.iter().step_by(stride).take(12) {
        out.extend_from_slice(px);
    }
    if out.len() < 16 {
        out.resize(16, 0);
    }
    out
}

impl ScriptRuntime {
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
            },
        );
        self.new_media_stream_with_tracks(vec![(track_id, track_obj)])
    }

    pub(super) fn new_audio_media_stream(
        &mut self,
        _context: u32,
        render: AudioRender,
        sample_rate: u32,
    ) -> ObjectHandle {
        let track_proto = self.intrinsics.media_recorder.media_stream_track.clone();
        let track_obj = self.new_event_target(track_proto);
        let track_id = target_id(&Value::Object(track_obj.clone())).expect("track id");
        let uuid = self.media_recorder.next_id("audio-track");
        self.media_recorder.tracks.insert(
            track_id,
            MediaStreamTrackState {
                track_id: uuid,
                kind: "audio",
                label: "AudioContext Destination".to_string(),
                enabled: true,
                muted: false,
                ended: false,
                source: TrackSource::Audio {
                    render,
                    sample_rate,
                    channels: 2,
                },
            },
        );
        self.new_media_stream_with_tracks(vec![(track_id, track_obj)])
    }

    fn new_media_stream_with_tracks(&mut self, tracks: Vec<(u32, ObjectHandle)>) -> ObjectHandle {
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

    fn open_recorder_segment(entry: &mut MediaRecorderEntry) -> Result<(), String> {
        let mut host = MediaRecorderHost::new(&entry.mime_type)?;
        host.start()?;
        if entry.state == JsRecorderState::Paused {
            host.pause()?;
        }
        entry.host = Some(host);
        entry.video_configured = false;
        entry.audio_configured = false;
        entry.segment_packets = 0;
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn capture_recorder_slice(&mut self, recorder_id: u32, delta_ms: u64) -> Result<(), String> {
        let Some(rec) = self.media_recorder.recorders.get(&recorder_id) else {
            return Ok(());
        };
        if rec.state != JsRecorderState::Recording {
            return Ok(());
        }
        let stream_id = rec.stream_id;
        let container = rec.container;
        let video_codec = rec.video_codec;
        let audio_codec = rec.audio_codec;
        let ts_us = rec.recorded_us;
        let dur_ms = delta_ms.max(20);
        let dur_us = dur_ms.saturating_mul(1000);

        let track_ids: Vec<u32> = self
            .media_recorder
            .streams
            .get(&stream_id)
            .map(|s| s.tracks.iter().map(|(id, _)| *id).collect())
            .unwrap_or_default();

        let mut video_canvas: Option<NodeId> = None;
        let mut audio_src: Option<(AudioRender, u32, u16)> = None;
        let mut any_video_enabled = false;
        let mut any_audio_enabled = false;
        for tid in track_ids {
            if let Some(tr) = self.media_recorder.tracks.get(&tid) {
                if tr.ended {
                    continue;
                }
                match &tr.source {
                    TrackSource::Canvas(node)
                        if tr.kind == "video" && tr.enabled && video_canvas.is_none() =>
                    {
                        video_canvas = Some(*node);
                        any_video_enabled = true;
                    }
                    TrackSource::Audio {
                        render,
                        sample_rate,
                        channels,
                    } if tr.kind == "audio" && tr.enabled && audio_src.is_none() => {
                        audio_src = Some((render.clone(), *sample_rate, *channels));
                        any_audio_enabled = true;
                    }
                    _ => {}
                }
            }
        }

        let bitmap = video_canvas.and_then(|node| self.canvas_bitmap(node));

        let Some(rec) = self.media_recorder.recorders.get_mut(&recorder_id) else {
            return Ok(());
        };
        let Some(host) = rec.host.as_mut() else {
            return Ok(());
        };

        if container == ContainerKind::Wav {
            let (sr, ch, samples) = if let Some((render, sr, ch)) = audio_src {
                let frames = ((u64::from(sr) * dur_ms) / 1000).clamp(128, 48_000) as usize;
                let mut pcm = vec![0.0f32; frames * usize::from(ch)];
                render.render(&mut pcm, usize::from(ch));
                (sr, ch, pcm)
            } else {
                let sr = 48_000u32;
                let ch = 2u16;
                let frames = ((u64::from(sr) * dur_ms) / 1000).clamp(128, 48_000) as usize;
                (sr, ch, vec![0.0f32; frames * usize::from(ch)])
            };
            let decoded = DecodedAudioData::from_interleaved(ts_us, sr, u32::from(ch), samples);
            host.push_pcm_audio(&decoded)?;
            rec.audio_configured = true;
            rec.segment_packets += 1;
            rec.recorded_us = rec.recorded_us.saturating_add(dur_us as i64);
            return Ok(());
        }

        let want_video = container != ContainerKind::Wav
            && (bitmap.is_some()
                || any_video_enabled
                || (!any_audio_enabled
                    && !rec.mime_type.to_ascii_lowercase().starts_with("audio/")));
        if want_video {
            let vcodec = video_codec.unwrap_or(match container {
                ContainerKind::Webm => MediaCodec::Vp9,
                ContainerKind::Mp4 => MediaCodec::H264,
                ContainerKind::Wav => unreachable!(),
            });
            let (w, h, raw_payload) = if let Some(bmp) = bitmap {
                let w = bmp.width.max(2);
                let h = bmp.height.max(2);
                let p = summarize_bitmap_payload(w, h, &bmp.pixels, !rec.video_configured);
                (w, h, p)
            } else {
                (
                    2u32,
                    2u32,
                    summarize_bitmap_payload(2, 2, &[[0, 0, 0, 255]; 4], !rec.video_configured),
                )
            };
            let is_key = !rec.video_configured;
            let mut cfg = VideoDecoderConfig::new(codec_rfc6381(vcodec));
            cfg.coded_width = Some(w);
            cfg.coded_height = Some(h);
            if !rec.video_configured {
                host.configure_video(&cfg)?;
                rec.video_configured = true;
            }
            let data = if vcodec == MediaCodec::H264 {
                wrap_h264_annex_b(&raw_payload, is_key)
            } else {
                raw_payload
            };
            let pkt = EncodedVideoPacket {
                chunk: EncodedVideoChunk {
                    kind: if is_key {
                        EncodedChunkKind::Key
                    } else {
                        EncodedChunkKind::Delta
                    },
                    timestamp_us: ts_us,
                    duration_us: Some(dur_us),
                    data: data.into(),
                },
                decoder_config: if is_key { Some(cfg) } else { None },
            };
            host.push_video_packet(&pkt)?;
            rec.segment_packets += 1;
        }

        let want_audio = audio_src.is_some()
            || any_audio_enabled
            || rec.mime_type.to_ascii_lowercase().starts_with("audio/");
        if want_audio {
            let acodec = audio_codec.unwrap_or(match container {
                ContainerKind::Webm => MediaCodec::Opus,
                ContainerKind::Mp4 => MediaCodec::Aac,
                ContainerKind::Wav => unreachable!(),
            });
            let (sr, ch, pcm) = if let Some((render, sr, ch)) = audio_src {
                let frames = ((u64::from(sr) * dur_ms) / 1000).clamp(128, 4096) as usize;
                let mut buf = vec![0.0f32; frames * usize::from(ch)];
                render.render(&mut buf, usize::from(ch));
                (sr, u32::from(ch), buf)
            } else {
                (48_000u32, 2u32, vec![0.0f32; 256])
            };
            let cfg = AudioDecoderConfig::new(codec_rfc6381(acodec), sr, ch);
            if !rec.audio_configured {
                host.configure_audio(&cfg)?;
                rec.audio_configured = true;
            }
            let mut payload = Vec::with_capacity(64);
            payload.extend_from_slice(b"CMA1");
            for &s in pcm.iter().take(16) {
                let q = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                payload.extend_from_slice(&q.to_le_bytes());
            }
            let pkt = EncodedAudioPacket {
                chunk: EncodedAudioChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: ts_us,
                    duration_us: Some(dur_us),
                    data: payload.into(),
                },
                decoder_config: None,
            };
            host.push_audio_packet(&pkt)?;
            rec.segment_packets += 1;
        }

        rec.recorded_us = rec.recorded_us.saturating_add(dur_us as i64);
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn flush_recorder_segment(
        &mut self,
        recorder_id: u32,
        stopping: bool,
    ) -> Result<(), ScriptError> {
        let should_capture = self
            .media_recorder
            .recorders
            .get(&recorder_id)
            .is_some_and(|r| r.state == JsRecorderState::Recording && r.segment_packets == 0);
        if should_capture {
            let _ = self.capture_recorder_slice(recorder_id, 20);
        }
        let (bytes, mime_type, timecode) = {
            let Some(rec) = self.media_recorder.recorders.get_mut(&recorder_id) else {
                return Ok(());
            };
            let mime = rec.mime_type.clone();
            let tc = self.clock as f64;
            let bytes = if rec.segment_packets == 0 {
                if stopping {
                    rec.host = None;
                }
                Vec::new()
            } else if let Some(mut host) = rec.host.take() {
                let out = host.stop().unwrap_or_default();
                rec.segment_packets = 0;
                rec.since_flush_ms = 0;
                if !stopping {
                    let _ = Self::open_recorder_segment(rec);
                }
                out
            } else {
                Vec::new()
            };
            if stopping {
                rec.state = JsRecorderState::Inactive;
                rec.host = None;
                rec.timeslice_ms = None;
                rec.since_flush_ms = 0;
            }
            (bytes, mime, tc)
        };
        let blob = Value::Blob(Rc::new(BlobData { bytes, mime_type }));
        let data_event = self.make_blob_event("dataavailable".to_string(), blob, timecode);
        self.dispatch(&data_event, ListenerTarget::Object(recorder_id))?;
        if stopping {
            let stop_event = self.new_event("Event", "stop".to_string(), false, false, false, true);
            self.dispatch(&stop_event, ListenerTarget::Object(recorder_id))?;
            self.held_targets.remove(&recorder_id);
        }
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn pump_media_recorders(&mut self, delta_ms: u64) -> Result<(), ScriptError> {
        if delta_ms == 0 || self.media_recorder.recorders.is_empty() {
            return Ok(());
        }
        let active_ids: Vec<u32> = self
            .media_recorder
            .recorders
            .iter()
            .filter_map(|(&id, rec)| (rec.state == JsRecorderState::Recording).then_some(id))
            .collect();
        for id in active_ids {
            let _ = self.capture_recorder_slice(id, delta_ms);
            let due = self.media_recorder.recorders.get_mut(&id).is_some_and(|r| {
                r.since_flush_ms = r.since_flush_ms.saturating_add(delta_ms);
                r.timeslice_ms
                    .is_some_and(|slice| r.since_flush_ms >= slice)
            });
            if due {
                self.flush_recorder_segment(id, false)?;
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
            MediaRecorderMember::TrackCtor => Err(self.type_error("Illegal constructor")),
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
                let parsed = if requested_mime.trim().is_empty() {
                    let has_video = self
                        .media_recorder
                        .streams
                        .get(&stream_id)
                        .is_some_and(|s| {
                            s.tracks.iter().any(|(tid, _)| {
                                self.media_recorder
                                    .tracks
                                    .get(tid)
                                    .is_some_and(|t| t.kind == "video")
                            })
                        });
                    let has_audio = self
                        .media_recorder
                        .streams
                        .get(&stream_id)
                        .is_some_and(|s| {
                            s.tracks.iter().any(|(tid, _)| {
                                self.media_recorder
                                    .tracks
                                    .get(tid)
                                    .is_some_and(|t| t.kind == "audio")
                            })
                        });
                    let default_mime = if has_video {
                        "video/webm"
                    } else if has_audio {
                        "audio/wav"
                    } else {
                        "video/webm"
                    };
                    parse_recorder_mime(default_mime).expect("default mime is supported")
                } else {
                    let Some(p) = parse_recorder_mime(&requested_mime) else {
                        return Err(self.throw_value(dom_exception(
                            "NotSupportedError",
                            &format!(
                                "Failed to construct 'MediaRecorder': Failed to initialize native MediaRecorder the type provided ({requested_mime}) is not supported."
                            ),
                        )));
                    };
                    p
                };
                let proto = match &new_target {
                    Value::Object(_) => self.prototype_from_constructor(&new_target)?,
                    _ => self.intrinsics.media_recorder.media_recorder.clone(),
                };
                let obj = self.new_event_target(proto);
                {
                    let mut b = obj.borrow_mut();
                    for handler in [
                        "ondataavailable",
                        "onstop",
                        "onstart",
                        "onpause",
                        "onresume",
                        "onerror",
                    ] {
                        b.insert(handler.to_string(), Value::Null);
                    }
                }
                let rec_id = target_id(&Value::Object(obj.clone())).expect("recorder id");
                self.media_recorder.recorders.insert(
                    rec_id,
                    MediaRecorderEntry {
                        stream: stream_obj,
                        stream_id,
                        mime_type: parsed.canonical,
                        container: parsed.container,
                        video_codec: parsed.video_codec,
                        audio_codec: parsed.audio_codec,
                        state: JsRecorderState::Inactive,
                        video_bps,
                        audio_bps,
                        timeslice_ms: None,
                        since_flush_ms: 0,
                        recorded_us: 0,
                        video_configured: false,
                        audio_configured: false,
                        segment_packets: 0,
                        host: None,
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
            MediaRecorderMember::RecorderIsTypeSupported => {
                let mime = self.coerce_string(arg(0))?;
                Ok(Value::Bool(is_type_supported(&mime)))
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
                Ok(Value::Undefined)
            }
            MediaRecorderMember::MediaStreamClone => {
                let orig_tracks = self.media_recorder.streams[&id].tracks.clone();
                let mut cloned = Vec::with_capacity(orig_tracks.len());
                for (tid, _) in orig_tracks {
                    let copied = self.media_recorder.tracks.get(&tid).map(|t| {
                        (
                            t.kind,
                            t.label.clone(),
                            t.enabled,
                            t.muted,
                            t.ended,
                            t.source.clone(),
                        )
                    });
                    if let Some((kind, label, enabled, muted, ended, source)) = copied {
                        let new_state = MediaStreamTrackState {
                            track_id: self.media_recorder.next_id("track"),
                            kind,
                            label,
                            enabled,
                            muted,
                            ended,
                            source,
                        };
                        let proto = self.intrinsics.media_recorder.media_stream_track.clone();
                        let obj = self.new_event_target(proto);
                        let new_tid = target_id(&Value::Object(obj.clone())).expect("track id");
                        self.media_recorder.tracks.insert(new_tid, new_state);
                        cloned.push((new_tid, obj));
                    }
                }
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
                if let Some(t) = self.media_recorder.tracks.get_mut(&id) {
                    t.ended = true;
                }
                Ok(Value::Undefined)
            }
            MediaRecorderMember::TrackClone => {
                let (kind, label, enabled, muted, ended, source) = {
                    let t = &self.media_recorder.tracks[&id];
                    (
                        t.kind,
                        t.label.clone(),
                        t.enabled,
                        t.muted,
                        t.ended,
                        t.source.clone(),
                    )
                };
                let proto = self.intrinsics.media_recorder.media_stream_track.clone();
                let obj = self.new_event_target(proto);
                let new_tid = target_id(&Value::Object(obj.clone())).expect("track id");
                let track_id = self.media_recorder.next_id("track");
                self.media_recorder.tracks.insert(
                    new_tid,
                    MediaStreamTrackState {
                        track_id,
                        kind,
                        label,
                        enabled,
                        muted,
                        ended,
                        source,
                    },
                );
                Ok(Value::Object(obj))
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
                {
                    let rec = self.media_recorder.recorders.get_mut(&id).expect("checked");
                    rec.state = JsRecorderState::Recording;
                    rec.timeslice_ms = timeslice_ms;
                    rec.since_flush_ms = 0;
                    rec.recorded_us = 0;
                    if let Err(err) = Self::open_recorder_segment(rec) {
                        rec.state = JsRecorderState::Inactive;
                        return Err(self.throw_value(dom_exception("NotSupportedError", &err)));
                    }
                }
                self.held_targets.insert(id, rec_handle);
                let start_event =
                    self.new_event("Event", "start".to_string(), false, false, false, true);
                self.dispatch(&start_event, ListenerTarget::Object(id))?;
                let _ = self.capture_recorder_slice(id, 20);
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
                {
                    let rec = self.media_recorder.recorders.get_mut(&id).expect("checked");
                    rec.state = JsRecorderState::Paused;
                    if let Some(host) = rec.host.as_mut() {
                        let _ = host.pause();
                    }
                }
                let pause_event =
                    self.new_event("Event", "pause".to_string(), false, false, false, true);
                self.dispatch(&pause_event, ListenerTarget::Object(id))?;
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
                {
                    let rec = self.media_recorder.recorders.get_mut(&id).expect("checked");
                    rec.state = JsRecorderState::Recording;
                    if let Some(host) = rec.host.as_mut() {
                        let _ = host.resume();
                    }
                }
                let resume_event =
                    self.new_event("Event", "resume".to_string(), false, false, false, true);
                self.dispatch(&resume_event, ListenerTarget::Object(id))?;
                Ok(Value::Undefined)
            }
            MediaRecorderMember::RecorderRequestData => {
                if self.media_recorder.recorders[&id].state == JsRecorderState::Inactive {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "Failed to execute 'requestData' on 'MediaRecorder': The MediaRecorder's state is 'inactive'.",
                    )));
                }
                self.flush_recorder_segment(id, false)?;
                Ok(Value::Undefined)
            }
            MediaRecorderMember::RecorderStop => {
                if self.media_recorder.recorders[&id].state == JsRecorderState::Inactive {
                    return Ok(Value::Undefined);
                }
                self.flush_recorder_segment(id, true)?;
                Ok(Value::Undefined)
            }
            _ => unreachable!(),
        }
    }
}
