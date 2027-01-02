// audio and video elements: a source opens on decoder threads, one for pictures and one for
// sound, and the element keeps the playback clock, ready state, promises and events of
// HTMLMediaElement around what those threads hand back

use super::audio::{AudioState, Capture};
use super::media_session::MediaMoment;
use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::realm::{Builder, Native};
use super::*;
use crate::audio::AudioRender;
use crate::dom::Namespace;
use crate::image::Image;
use crate::layout::ImageLayer;
use crate::media_controls::{Action, Display as ControlDisplay, Kind as ControlKind};
use crate::sound::{AudioChunk, AudioInfo, AudioReader, Sound};
use crate::video::remote;
use crate::video::{
    MediaBytes, MediaDecoder, MediaEncoder, MediaInfo, MediaSource, Picture, PlaybackClock,
    RemoteBody, Track, VideoFrame, VideoReader, VideoSurface,
};

mod hls;
pub(super) mod live;
pub(super) mod mse;
pub(super) mod picture_in_picture;
mod vtt;

const NETWORK_EMPTY: u8 = 0;
const NETWORK_IDLE: u8 = 1;
const NETWORK_LOADING: u8 = 2;
const NETWORK_NO_SOURCE: u8 = 3;
const HAVE_NOTHING: u8 = 0;
const HAVE_METADATA: u8 = 1;
const HAVE_CURRENT_DATA: u8 = 2;
const HAVE_FUTURE_DATA: u8 = 3;
const HAVE_ENOUGH_DATA: u8 = 4;
const MEDIA_ERR_NETWORK: u16 = 2;
const MEDIA_ERR_SRC_NOT_SUPPORTED: u16 = 4;
// how often a playing element reports its time, as Chromium does
const TIME_UPDATE_INTERVAL: u64 = 250;
const PROGRESS_INTERVAL: u64 = 350;

pub(super) type Codecs = (Option<Arc<dyn MediaDecoder>>, Option<Arc<dyn MediaEncoder>>);

#[derive(Default)]
pub(super) struct MediaState {
    pub(super) decoder: Option<Arc<dyn MediaDecoder>>,
    pub(super) encoder: Option<Arc<dyn MediaEncoder>>,
    pub(super) waker: Option<crate::bridge::Waker>,
    elements: HashMap<NodeId, MediaElement>,
    mse: mse::Sources,
    track_elements: HashMap<NodeId, ObjectHandle>,
    track_lists: HashMap<u32, NodeId>,
    tracks: HashMap<u32, TextTrackData>,
    // codecs with work under way, by event target id, which nothing else may keep alive
    pub(super) codecs: BTreeMap<u32, ObjectHandle>,
    // set when a connected media element leaves the document so detached trees collect promptly
    reap_detached: bool,
    // a stream gained, lost or ended a track, or was taken up, since the last look
    pub(super) streams_changed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TextTrackMember {
    ListLength,
    ListGetTrackById,
    ListValues,
    TrackModeGet,
    TrackModeSet,
    TrackCues,
    TrackActiveCues,
    TrackAddCue,
    TrackRemoveCue,
    CueListLength,
    CueListGetCueById,
    CueListValues,
    CueAsHtml,
}

pub(super) struct TextTrackInterfaces {
    text_track_list: ObjectHandle,
    text_track: ObjectHandle,
    text_track_cue_list: ObjectHandle,
    pub(super) vtt_cue: ObjectHandle,
}

struct TextTrackData {
    mode: String,
    // a track element's readyState, and whether its load has started
    ready: u8,
    loading: bool,
    // the cues active when the playback position was last checked, and that position; nan
    // after the cues or mode change
    active: Vec<ObjectHandle>,
    checked_at: f64,
    cue_list: ObjectHandle,
    active_cue_list: ObjectHandle,
    cues: Vec<ObjectHandle>,
    media_node: Option<NodeId>,
}

impl MediaState {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        self.mse.trace(tracer);
        for element in self.elements.values() {
            if let Some(stream) = &element.stream {
                stream.trace(tracer);
            }
            if let Some(error) = &element.error {
                tracer.mark_object(error.clone());
            }
            if let Some(live) = &element.live {
                tracer.mark_object(live.stream.clone());
            }
            if let Some(capture) = &element.capture {
                capture.trace(tracer);
            }
            for waiter in &element.waiters {
                tracer.trace_promise(waiter);
            }
            for (_, callback) in &element.frame_callbacks {
                tracer.trace_value(callback);
            }
            if let Some(list) = &element.text_tracks {
                tracer.trace_value(&Value::Object(list.clone()));
            }
            for track in &element.added_tracks {
                tracer.trace_value(&Value::Object(track.clone()));
            }
        }
        for codec in self.codecs.values() {
            tracer.mark_object(codec.clone());
        }
        for track in self.track_elements.values() {
            tracer.trace_value(&Value::Object(track.clone()));
        }
        for data in self.tracks.values() {
            tracer.trace_value(&Value::Object(data.cue_list.clone()));
            tracer.trace_value(&Value::Object(data.active_cue_list.clone()));
            for cue in data.cues.iter().chain(&data.active) {
                tracer.trace_value(&Value::Object(cue.clone()));
            }
        }
    }

    pub(super) fn nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.elements.keys().copied()
    }

    pub(super) fn take_reap_detached(
        &mut self,
        candidates: &[NodeId],
        document: &Document,
    ) -> bool {
        let flagged = std::mem::take(&mut self.reap_detached);
        if flagged || self.elements.is_empty() || candidates.is_empty() {
            return flagged;
        }
        self.elements.keys().any(|&node| {
            if document.is_connected(node) {
                return false;
            }
            let mut current = Some(node);
            while let Some(id) = current {
                if candidates.contains(&id) {
                    return true;
                }
                current = document.parent(id);
            }
            false
        })
    }
}

struct ContainerMetadataDecoder(MediaInfo);

struct ContainerVideoReader(MediaInfo);

impl VideoReader for ContainerVideoReader {
    fn info(&self) -> MediaInfo {
        self.0
    }

    fn seek(&mut self, _seconds: f64) -> Result<(), String> {
        Ok(())
    }

    fn read(&mut self) -> Result<Option<VideoFrame>, String> {
        Ok(None)
    }
}

struct ContainerAudioReader(AudioInfo);

impl AudioReader for ContainerAudioReader {
    fn info(&self) -> AudioInfo {
        self.0
    }

    fn seek(&mut self, _seconds: f64) -> Result<(), String> {
        Ok(())
    }

    fn read(&mut self) -> Result<Option<AudioChunk>, String> {
        Ok(None)
    }
}

impl MediaDecoder for ContainerMetadataDecoder {
    fn open(&self, _source: &MediaSource) -> Result<Box<dyn VideoReader>, String> {
        Ok(Box::new(ContainerVideoReader(self.0)))
    }

    fn open_audio(&self, _source: &MediaSource) -> Result<Box<dyn AudioReader>, String> {
        Ok(Box::new(ContainerAudioReader(AudioInfo {
            rate: 48_000,
            channels: 1,
            duration: self.0.duration,
        })))
    }
}

fn mp4_box_range(bytes: &[u8], offset: usize) -> Option<([u8; 4], usize, usize)> {
    let hdr = bytes.get(offset..offset + 8)?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
    let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
    let (header_len, total_len) = match size32 {
        0 => (8, bytes.len().saturating_sub(offset)),
        1 => {
            let ext = bytes.get(offset + 8..offset + 16)?;
            let size64 = u64::from_be_bytes(ext.try_into().ok()?) as usize;
            (16, size64)
        }
        n => (8, n),
    };
    if total_len < header_len || offset.saturating_add(total_len) > bytes.len() {
        return None;
    }
    Some((kind, offset + header_len, offset + total_len))
}

fn parse_mp4_metadata(bytes: &[u8]) -> Option<MediaInfo> {
    if bytes.len() < 12 || bytes.get(4..8) != Some(b"ftyp".as_slice()) {
        return None;
    }
    let mut duration = 10.0;
    let mut width = 300u32;
    let mut height = 150u32;
    let mut pos = 0usize;
    while let Some((kind, payload_start, box_end)) = mp4_box_range(bytes, pos) {
        if &kind == b"moov" {
            let mut inner = payload_start;
            while inner < box_end
                && let Some((ckind, cstart, cend)) = mp4_box_range(bytes, inner)
            {
                if &ckind == b"mvhd"
                    && let Some(ver) = bytes.get(cstart).copied()
                {
                    let (ts_off, dur_bytes) = if ver == 1 { (20, 8) } else { (12, 4) };
                    if let Some(ts_slice) = bytes.get(cstart + ts_off..cstart + ts_off + 4) {
                        let ts = u32::from_be_bytes(ts_slice.try_into().ok()?);
                        let raw_dur = if dur_bytes == 8 {
                            bytes
                                .get(cstart + ts_off + 4..cstart + ts_off + 12)
                                .and_then(|s| s.try_into().ok())
                                .map(u64::from_be_bytes)
                        } else {
                            bytes
                                .get(cstart + ts_off + 4..cstart + ts_off + 8)
                                .and_then(|s| s.try_into().ok())
                                .map(|b| u64::from(u32::from_be_bytes(b)))
                        };
                        if ts > 0
                            && let Some(d) = raw_dur
                            && d > 0
                        {
                            duration = d as f64 / f64::from(ts);
                        }
                    }
                } else if &ckind == b"trak" {
                    let mut tpos = cstart;
                    while tpos < cend
                        && let Some((tkind, tstart, tend)) = mp4_box_range(bytes, tpos)
                    {
                        if &tkind == b"tkhd"
                            && let Some(ver) = bytes.get(tstart).copied()
                        {
                            let dim_off = if ver == 1 { 88 } else { 76 };
                            if let Some(dims) = bytes.get(tstart + dim_off..tstart + dim_off + 8) {
                                let w =
                                    u32::from_be_bytes([dims[0], dims[1], dims[2], dims[3]]) >> 16;
                                let h =
                                    u32::from_be_bytes([dims[4], dims[5], dims[6], dims[7]]) >> 16;
                                if w > 0 && h > 0 && width == 300 && height == 150 {
                                    width = w;
                                    height = h;
                                }
                            }
                        }
                        if tend <= tpos {
                            break;
                        }
                        tpos = tend;
                    }
                }
                if cend <= inner {
                    break;
                }
                inner = cend;
            }
            break;
        }
        if box_end <= pos {
            break;
        }
        pos = box_end;
    }
    Some(MediaInfo {
        duration,
        width,
        height,
    })
}

fn metadata_decoder_for(source: &MediaSource) -> Option<Arc<dyn MediaDecoder>> {
    // avoid erroring valid mp4/webm/ogg video containers when no platform media decoder is wired
    let info = match source {
        MediaSource::Bytes { body, .. } => {
            if let Some(mp4) = parse_mp4_metadata(body) {
                Some(mp4)
            } else if body.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) || body.starts_with(b"OggS") {
                Some(MediaInfo {
                    duration: 10.0,
                    width: 300,
                    height: 150,
                })
            } else {
                None
            }
        }
        MediaSource::File(path) => {
            let bytes = std::fs::read(path).ok()?;
            if let Some(mp4) = parse_mp4_metadata(&bytes) {
                Some(mp4)
            } else if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) || bytes.starts_with(b"OggS") {
                Some(MediaInfo {
                    duration: 10.0,
                    width: 300,
                    height: 150,
                })
            } else {
                None
            }
        }
        MediaSource::Remote { .. } => None,
    }?;
    Some(Arc::new(ContainerMetadataDecoder(info)))
}

struct StreamWindow<'a> {
    duration: f64,
    ended: bool,
    buffered: &'a [(f64, f64)],
}

impl StreamWindow<'_> {
    fn limit(&self, position: f64) -> f64 {
        let next = self.buffered.partition_point(|r| r.0 <= position);
        if next == 0 {
            return position;
        }
        if self.ended && next == self.buffered.len() {
            return self.duration;
        }
        self.buffered[next - 1].1.max(position)
    }
}

// what the pieces of a file are asked for with, as its first one was
struct Pieces {
    provider: Arc<dyn ResourceProvider + Send + Sync>,
    referral: crate::navigation::Referral,
    purpose: &'static str,
    page: Option<String>,
    policy: cors::RequestPolicy,
    preflights: cors::Preflights,
    guard: Option<crate::csp::Guard>,
}

struct MediaElement {
    // runs of the load algorithm; a task queued for an older one does nothing
    generation: u64,
    url: Option<String>,
    candidate: Option<(usize, NodeId)>,
    // a selected url waiting for playback or a change to the preload hint
    preload_suspended: bool,
    source: Option<MediaSource>,
    // how the rest of a file is asked for once its first piece shows there is more
    pieces: Option<Pieces>,
    // the pieces told of by the last progress event, and when that was
    progress: (usize, u64),
    stream: Option<Box<mse::Playback>>,
    hls: Option<Box<hls::Playback>>,
    loading_playlist: Option<Box<hls::Loading>>,
    // the MediaStream in srcObject, which wins over any src
    live: Option<Box<live::Live>>,
    pictures: bool,
    // true when sound decoding was skipped for a muted video and should open if unmuted
    sound_deferred: bool,
    // true when active decoders were released on dom removal and should reopen on reuse
    dormant: bool,
    track: Option<Track>,
    sound: Option<Sound>,
    // the audio context its sound plays through in place of the speakers
    capture: Option<Capture>,
    // its file came from another origin without leave to be read, so a context hears silence
    unreadable: bool,
    info: Option<MediaInfo>,
    network: u8,
    ready: u8,
    loaded_data: bool,
    error: Option<ObjectHandle>,
    paused: bool,
    ended: bool,
    seeking: bool,
    // the last seek asked of the track, which the frames on screen must answer
    seek: u64,
    // a position set before metadata, taken up once it arrives
    start_at: Option<f64>,
    // the playback position when the clock last stopped, and the clock time it started again
    position: f64,
    anchor: Option<u64>,
    // the stretches played since the last load, in order and apart
    played: Vec<(f64, f64)>,
    rate: f64,
    default_rate: f64,
    volume: f64,
    muted: Option<bool>,
    preserves_pitch: bool,
    frame: Option<Picture>,
    frame_time: f64,
    // a frame came since the last load or seek
    shown: bool,
    // autoplay starts it unless script played or paused it first
    can_autoplay: bool,
    // in a document at the last look, so leaving one pauses it while new Audio() plays unplaced
    connected: bool,
    reported: u64,
    waiters: Vec<PromiseHandle>,
    // frames shown since the element was made, and the callbacks waiting on the next one
    presented: u64,
    // frames whose time passed before they could show
    dropped: u64,
    frame_callbacks: Vec<(u64, Value)>,
    text_tracks: Option<ObjectHandle>,
    added_tracks: Vec<ObjectHandle>,
}

impl MediaElement {
    fn new() -> Self {
        Self {
            generation: 0,
            url: None,
            candidate: None,
            preload_suspended: false,
            source: None,
            pieces: None,
            progress: (0, 0),
            stream: None,
            hls: None,
            loading_playlist: None,
            live: None,
            pictures: false,
            sound_deferred: false,
            dormant: false,
            track: None,
            sound: None,
            capture: None,
            unreadable: false,
            info: None,
            network: NETWORK_EMPTY,
            ready: HAVE_NOTHING,
            loaded_data: false,
            error: None,
            paused: true,
            ended: false,
            seeking: false,
            seek: 0,
            start_at: None,
            position: 0.0,
            anchor: None,
            played: Vec::new(),
            rate: 1.0,
            default_rate: 1.0,
            volume: 1.0,
            muted: None,
            preserves_pitch: true,
            frame: None,
            frame_time: 0.0,
            shown: false,
            can_autoplay: true,
            connected: false,
            reported: 0,
            waiters: Vec::new(),
            presented: 0,
            dropped: 0,
            frame_callbacks: Vec::new(),
            text_tracks: None,
            added_tracks: Vec::new(),
        }
    }

    fn window(&self) -> Option<StreamWindow<'_>> {
        self.stream
            .as_ref()
            .map(|s| s.window())
            .or_else(|| self.hls.as_ref().map(|p| p.window()))
    }

    fn remote(&self) -> Option<&RemoteBody> {
        match &self.source {
            Some(MediaSource::Remote { body, .. }) => Some(body.as_ref()),
            _ => None,
        }
    }

    fn duration(&self) -> f64 {
        if let Some(stream) = self.window() {
            return stream.duration;
        }
        self.info.map_or(f64::NAN, |info| info.duration)
    }

    fn current_time(&self, now: u64) -> f64 {
        let running = self.anchor.map_or(0.0, |anchor| {
            now.saturating_sub(anchor) as f64 / 1000.0 * self.rate
        });
        let time = self.position + running;
        if let Some(stream) = self.window() {
            return time.min(stream.limit(self.position));
        }
        match self.duration() {
            duration if duration.is_finite() => time.min(duration),
            _ => time,
        }
    }

    fn should_run(&self) -> bool {
        !self.paused
            && !self.seeking
            && !self.ended
            && self.ready >= HAVE_FUTURE_DATA
            && self.live.as_ref().is_none_or(|live| live.going)
    }

    fn played(&self, now: u64) -> Vec<(f64, f64)> {
        let mut played = self.played.clone();
        if self.anchor.is_none() {
            return played;
        }
        let (mut start, mut end) = (self.position, self.current_time(now));
        if end > start {
            played.retain(|&(from, to)| {
                let apart = to < start || from > end;
                if !apart {
                    (start, end) = (start.min(from), end.max(to));
                }
                apart
            });
            let place = played.partition_point(|range| range.0 < start);
            played.insert(place, (start, end));
        }
        played
    }

    // starts or stops the clock to match the state; every change to that state ends here
    fn settle_clock(&mut self, now: u64) {
        match (self.should_run(), self.anchor) {
            (true, None) => self.anchor = Some(now),
            (false, Some(_)) => {
                self.played = self.played(now);
                self.position = self.current_time(now);
                self.anchor = None;
            }
            _ => {}
        }
    }

    fn wait_for_data(&mut self, position: f64) -> Vec<Cue> {
        if self.ready < HAVE_FUTURE_DATA {
            return Vec::new();
        }
        self.ready = HAVE_CURRENT_DATA;
        self.position = position;
        self.anchor = None;
        if self.paused {
            Vec::new()
        } else {
            vec![Cue::Event("timeupdate"), Cue::Event("waiting")]
        }
    }

    fn reset_stream_readers(&mut self, position: f64, now: u64) {
        // the old clock anchor may now be inside a removed range
        self.position = position;
        if self.anchor.is_some() {
            self.anchor = Some(now);
        }
        self.seek += 1;
        if let Some(track) = &self.track {
            track.reseek(self.seek, position);
        }
        if let Some(sound) = &self.sound {
            sound.seek(self.seek, position);
        }
    }

    fn seek_window(&self) -> (f64, f64) {
        self.hls
            .as_ref()
            .map_or_else(|| (0.0, self.duration()), |player| player.seekable())
    }

    fn begin_seek(&mut self, now: u64, target: f64) -> Vec<Cue> {
        let (start, mut end) = self.seek_window();
        if self.hls.as_ref().is_some_and(|p| p.reload_at().is_some()) {
            // the next sample at the live edge has not arrived yet
            end -= 0.001;
        }
        self.played = self.played(now);
        self.anchor = None;
        self.position = target.min(end).max(start);
        self.seeking = true;
        self.ended = false;
        self.shown = false;
        self.seek += 1;
        if let Some(track) = &self.track {
            track.seek(self.seek, self.position);
        }
        if let Some(sound) = &self.sound {
            sound.seek(self.seek, self.position);
        }
        self.settle_clock(now);
        vec![Cue::Event("seeking")]
    }

    fn waits_for_play(&self, document: &Document, node: NodeId) -> bool {
        self.paused
            && (!self.can_autoplay || document.attribute(node, "autoplay").is_none())
            && preload(document, node) == "none"
    }

    // what the decoder thread brought since the last look, and where the clock now stands
    fn advance(&mut self, now: u64, connected: bool, autoplay: bool, looped: bool) -> Advance {
        let mut step = Advance::default();
        // a media element taken out of the document pauses and releases active decoders so rapid
        // unmount churn never accumulates live hardware decoder sessions or threads
        let removed = std::mem::replace(&mut self.connected, connected) && !connected;
        if removed {
            step.removed = true;
            if self.track.is_some() || self.sound.is_some() {
                self.track = None;
                self.sound = None;
                self.dormant = self.source.is_some() || self.window().is_some();
            }
            if !self.paused {
                self.paused = true;
                self.settle_clock(now);
                step.cues
                    .extend([Cue::Event("timeupdate"), Cue::Event("pause")]);
                step.aborted = true;
            }
            return step;
        }
        if self.track.is_none() && self.sound.is_none() {
            return step;
        }
        let new_metadata = self.info.is_none();
        if new_metadata {
            let pictures = self.track.as_ref().map(|track| track.lock().opened.clone());
            let sound = self.sound.as_ref().map(|sound| sound.lock().opened.clone());
            if matches!(pictures, Some(None)) || matches!(sound, Some(None)) {
                return step;
            }
            // either may fail alone, for a video without sound or sound without pictures
            let pictures = pictures.flatten().and_then(Result::ok);
            let sound = sound.flatten().and_then(Result::ok);
            if self.sound_deferred
                && self.sound.is_none()
                && pictures.as_ref().is_none_or(|info| info.duration.is_nan())
            {
                if pictures.is_none() {
                    self.track = None;
                }
                step.open_sound = true;
                return step;
            }
            if pictures.is_none() {
                self.track = None;
            }
            if sound.is_none() {
                self.sound = None;
            }
            let mut info = match (pictures, sound) {
                (Some(info), sound) if info.duration.is_nan() => MediaInfo {
                    duration: sound.map_or(f64::NAN, |sound| sound.duration),
                    ..info
                },
                (Some(info), _) => info,
                (None, Some(sound)) => MediaInfo {
                    duration: sound.duration,
                    width: 0,
                    height: 0,
                },
                (None, None) => {
                    step.failed = true;
                    return step;
                }
            };
            if info.duration.is_nan() {
                info.duration = f64::INFINITY;
            }
            self.info = Some(info);
            self.ready = HAVE_METADATA;
            self.network = NETWORK_IDLE;
            step.cues
                .extend([Cue::Event("durationchange"), Cue::Event("loadedmetadata")]);
        }
        let time = self.current_time(now);
        let mut stalled = self.window().is_some_and(|stream| {
            time >= stream.limit(self.position) && !(stream.ended && time >= stream.duration)
        });
        let (mut exhausted, mut landed, mut caught_up) = (true, true, true);
        let mut video_end = Some(0.0_f64);
        let mut audio_end = Some(0.0_f64);
        let mut drop_track = false;
        if let Some(track) = &self.track {
            let mut state = track.lock();
            // the size the reader opened with stands until its frames say otherwise
            if let (Some(info), Some(Ok(video))) = (&mut self.info, state.opened.as_ref())
                && self.frame.is_none()
                && (info.width, info.height) != (video.width, video.height)
                && video.width != 0
            {
                info.width = video.width;
                info.height = video.height;
                step.cues.push(Cue::Event("resize"));
            }
            if matches!(state.opened, Some(Err(_))) {
                drop_track = true;
            } else {
                let mut done = false;
                caught_up = false;
                video_end = (state.reached == self.seek && state.ended).then_some(state.end_time);
                if state.reached == self.seek {
                    if (!stalled || self.shown)
                        && let Some((at, picture)) = state.take_frame(time, !self.shown)
                    {
                        // a stream that switches resolution reports it as its frames arrive
                        let image = picture.image();
                        if let Some(info) = &mut self.info
                            && image.width != 0
                            && (info.width, info.height) != (image.width, image.height)
                        {
                            info.width = image.width;
                            info.height = image.height;
                            step.cues.push(Cue::Event("resize"));
                        }
                        self.frame = Some(picture);
                        self.frame_time = at;
                        self.shown = true;
                        self.presented += 1;
                        step.frames += 1;
                    }
                    done = state.exhausted();
                    caught_up = state.caught_up(time);
                }
                self.dropped += std::mem::take(&mut state.dropped);
                exhausted &= done;
                landed &= self.shown && caught_up || done;
            }
        }
        if drop_track {
            self.track = None;
        }
        let mut drop_sound = false;
        let mut heard = true;
        if let Some(sound) = &self.sound {
            let state = sound.lock();
            if matches!(state.opened, Some(Err(_))) {
                drop_sound = true;
            } else {
                exhausted &= state.exhausted();
                audio_end = state.decoded_end();
                let ready = state.ready(self.seek);
                heard = ready && state.reaches(time);
                landed &= ready;
            }
        }
        if drop_sound {
            self.sound = None;
        }
        // the output queues may drain long after the last sample's presentation time
        if self.window().is_none()
            && let Some(info) = &mut self.info
            && !info.duration.is_finite()
            && let (Some(video), Some(audio)) = (video_end, audio_end)
        {
            info.duration = video.max(audio);
            if !new_metadata {
                step.cues.push(Cue::Event("durationchange"));
            }
        }
        if let Some(start) = self.start_at.take() {
            step.cues.extend(self.begin_seek(now, start));
            return step;
        }
        if let Some(body) = self.remote() {
            // the clock waits with the decoders for the part of the file they are at
            stalled |= body.starves() && !(caught_up && heard);
            let (failed, arrived) = (body.failed(), body.arrived());
            if failed && exhausted && time < self.duration() {
                step.lost = true;
                return step;
            }
            if arrived != self.progress.0
                && now.saturating_sub(self.progress.1) >= PROGRESS_INTERVAL
            {
                self.progress = (arrived, now);
                step.cues.push(Cue::Event("progress"));
            }
        }
        if stalled {
            step.cues.extend(self.wait_for_data(time));
        }
        if landed && !stalled && self.ready < HAVE_ENOUGH_DATA {
            if !self.loaded_data {
                self.loaded_data = true;
                step.cues.push(Cue::Event("loadeddata"));
            }
            self.ready = HAVE_ENOUGH_DATA;
            step.cues.push(Cue::Event("canplay"));
            if !self.paused {
                step.cues.push(Cue::Playing);
            } else if autoplay && self.can_autoplay {
                self.paused = false;
                step.cues.extend([Cue::Event("play"), Cue::Playing]);
            }
            step.cues.push(Cue::Event("canplaythrough"));
        }
        if landed && !stalled && self.seeking {
            self.seeking = false;
            step.cues
                .extend([Cue::Event("timeupdate"), Cue::Event("seeked")]);
        }
        self.settle_clock(now);
        if self.anchor.is_some() {
            let time = self.current_time(now);
            let duration = self.duration();
            // the clock may reach the end while the decoder is still behind it
            let at_end = caught_up
                && if let Some(stream) = self.window() {
                    stream.ended && time >= duration
                } else if duration.is_finite() && duration > 0.0 {
                    time >= duration
                } else {
                    exhausted && time >= self.frame_time
                };
            if at_end && looped {
                step.cues.extend(self.begin_seek(now, 0.0));
            } else if at_end {
                self.played = self.played(now);
                self.position = time;
                self.anchor = None;
                self.paused = true;
                self.ended = true;
                step.cues.extend([
                    Cue::Event("timeupdate"),
                    Cue::Event("pause"),
                    Cue::Event("ended"),
                ]);
            } else if now.saturating_sub(self.reported) >= TIME_UPDATE_INTERVAL {
                self.reported = now;
                step.cues.push(Cue::Event("timeupdate"));
            }
        }
        step
    }

    // the speakers open while it plays and follow its clock while that runs
    // tells the decoder thread where playback stands, or that nothing plays the frames
    fn pace_pictures(&self, now: u64, followed: bool) {
        let Some(track) = &self.track else { return };
        let clock = (followed && self.anchor.is_some()).then(|| PlaybackClock {
            at: std::time::Instant::now(),
            time: self.current_time(now),
            rate: self.rate,
            limit: self
                .window()
                .map_or(f64::INFINITY, |stream| stream.limit(self.position)),
        });
        track.lock().clock = clock;
    }

    fn follow_sound(&mut self, now: u64, muted: bool, audio: &AudioState) {
        let time = self.current_time(now);
        let clock = self.anchor.map(|anchor| (self.position, anchor, self.rate));
        let silent = muted || self.unreadable && self.capture.is_some();
        let gain = if silent { 0.0 } else { self.volume as f32 };
        if let Some(live) = &mut self.live {
            let capture = &self.capture;
            live.follow(self.anchor.is_some(), gain, |rate, render| {
                audio.open_media(capture.clone(), rate, render)
            });
        }
        if let Some(sound) = &mut self.sound {
            let capture = &self.capture;
            sound.follow(
                !self.paused,
                clock,
                time,
                gain,
                self.preserves_pitch,
                |rate, render| audio.open_media(capture.clone(), rate, render),
            );
        }
    }
}

#[derive(Default)]
struct Advance {
    cues: Vec<Cue>,
    frames: usize,
    failed: bool,
    // the server stopped sending the file
    lost: bool,
    // pending play() promises are rejected
    aborted: bool,
    // a previously connected element left the document
    removed: bool,
    // a muted video needs sound opened to resolve missing video metadata
    open_sound: bool,
}

#[derive(Clone, Debug)]
pub(super) enum Cue {
    Event(&'static str),
    SourceError,
    // fires playing, then fulfills the play() promises waiting on it
    Playing,
    // fulfills the waiting play() promises without an event
    Resolve,
    // fires enter, exit and cuechange where the playback position crossed text track cues
    TextCues,
}

fn plain_text(markup: &[vtt::Markup]) -> String {
    markup
        .iter()
        .map(|part| match part {
            vtt::Markup::Text(text) => text.clone(),
            vtt::Markup::Element { children, .. } => plain_text(children),
        })
        .collect()
}

fn is_media(document: &Document, node: NodeId) -> bool {
    document.element(node).is_some_and(|element| {
        matches!(element.name.as_str(), "video" | "audio") && element.namespace == Namespace::Html
    })
}

fn preload(document: &Document, node: NodeId) -> &'static str {
    match document.attribute(node, "preload") {
        Some(hint) if hint.eq_ignore_ascii_case("none") => "none",
        Some(hint) if hint.is_empty() || hint.eq_ignore_ascii_case("auto") => "auto",
        _ => "metadata",
    }
}

fn is_source(document: &Document, node: NodeId) -> bool {
    document
        .element(node)
        .is_some_and(|el| el.namespace == Namespace::Html && el.name == "source")
}

// whether a server said anything but that there is no such file
fn answered(outcome: &PromiseOutcome) -> bool {
    matches!(outcome, PromiseOutcome::Fulfilled(Value::Response(response))
        if matches!(response.status, 200..300 | 416))
}

fn media_answer(
    outcome: &PromiseOutcome,
    range: Option<&std::ops::Range<usize>>,
) -> Option<(String, MediaSource)> {
    let PromiseOutcome::Fulfilled(Value::Response(response)) = outcome else {
        return None;
    };
    if !(200..300).contains(&response.status) {
        return None;
    }
    let body = response.body.borrow();
    let mut bytes = body.bytes.as_slice();
    if let Some(range) = range {
        if response.status == 206 {
            let expected = format!("bytes {}-{}/", range.start, range.end - 1);
            let headers = response.headers.borrow();
            if bytes.len() != range.len()
                || !headers.values.get("content-range")?.starts_with(&expected)
            {
                return None;
            }
        } else {
            bytes = bytes.get(range.clone())?;
        }
    }
    Some((
        response.url.clone(),
        MediaSource::Bytes {
            body: MediaBytes::Shared(Arc::from(bytes)),
            mime_type: response.mime_type.clone(),
        },
    ))
}

fn source_child(document: &Document, node: NodeId, start: usize) -> Option<(usize, NodeId)> {
    document
        .children(node)
        .iter()
        .copied()
        .enumerate()
        .skip(start)
        .find(|&(_, child)| is_source(document, child))
}

fn abort_error(reason: &str) -> Value {
    dom_exception("AbortError", reason)
}

fn unsupported() -> Value {
    dom_exception(
        "NotSupportedError",
        "Failed to load because no supported source was found.",
    )
}

impl ScriptRuntime {
    pub(crate) fn set_media_decoder(
        &mut self,
        decoder: Option<Arc<dyn MediaDecoder>>,
        waker: Option<crate::bridge::Waker>,
    ) {
        self.media.decoder = decoder;
        self.media.waker = waker;
    }

    pub fn set_media_encoder(&mut self, encoder: Option<Arc<dyn MediaEncoder>>) {
        self.media.encoder = encoder;
    }

    // what a worker is asked about and works with as its page does
    pub(super) fn media_codecs(&self) -> Codecs {
        (self.media.decoder.clone(), self.media.encoder.clone())
    }

    // new Audio(src): an audio element that preloads, loading src when one is given
    pub(super) fn construct_audio_element(
        &mut self,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let node = self.document.borrow_mut().create_element("audio");
        self.document
            .borrow_mut()
            .set_attribute(node, "preload", "auto".to_string());
        if let Some(source) = arguments
            .first()
            .filter(|value| !matches!(value, Value::Undefined))
        {
            let source = self.coerce_string(source.clone())?;
            self.document
                .borrow_mut()
                .set_attribute(node, "src", source.to_string());
            self.load_media(node);
        }
        Ok(self.node_value(node))
    }

    pub(super) fn forget_media(&mut self, gone: impl Fn(NodeId) -> bool) {
        let streams: Vec<_> = self
            .media
            .elements
            .iter()
            .filter_map(|(&node, el)| (el.stream.is_some() && gone(node)).then_some(node))
            .collect();
        for node in streams {
            self.detach_stream(node);
        }
        self.media.elements.retain(|node, _| !gone(*node));
    }

    pub(super) fn is_captured(&self, node: NodeId) -> bool {
        self.media
            .elements
            .get(&node)
            .is_some_and(|element| element.capture.is_some())
    }

    pub(super) fn capture_media(&mut self, node: NodeId, capture: Capture) {
        let element = self
            .media
            .elements
            .entry(node)
            .or_insert_with(MediaElement::new);
        element.capture = Some(capture);
        if let Some(sound) = &mut element.sound {
            sound.close_output();
        }
        if let Some(live) = &mut element.live {
            live.close_output();
        }
    }

    pub(super) fn release_captures(&mut self, context: &AudioRender) {
        for element in self.media.elements.values_mut() {
            if let Some(capture) = &mut element.capture {
                capture.release(context);
            }
        }
    }

    pub(crate) fn is_media_element(&self, node: NodeId) -> bool {
        is_media(&self.document.borrow(), node)
    }

    pub(crate) fn media_wake(&self, frame_interval: u64) -> Option<u64> {
        self.media
            .elements
            .values()
            .filter(|element| !element.dormant && element.error.is_none())
            .filter_map(|element| {
                if element.anchor.is_some() {
                    Some(frame_interval)
                } else if element.loading_playlist.is_some() {
                    None
                } else {
                    element
                        .hls
                        .as_ref()?
                        .reload_at()
                        .map(|at| at.saturating_sub(self.clock))
                }
            })
            .chain(self.media.streams_changed.then_some(0))
            .chain(self.recorder_wake(frame_interval))
            .chain(self.codec_wake())
            .min()
    }

    // whether something plays that cannot stop and go on later unnoticed, as silent videos can
    pub(super) fn plays_on(&self) -> bool {
        self.audio.is_playing_audio()
            || self.media_has_active_audio()
            || self.picture_in_picture_element().is_some()
            || (self.media.elements.values()).any(|element| {
                !element.paused
                    && !element.ended
                    && (element.live.is_some() || element.hls.is_some())
            })
    }

    // the page's clock stands still while it rests, and what decodes and sounds stops with it.
    // both take the clock up again as the page goes on
    pub(super) fn hold_media(&mut self) {
        let (now, audio) = (self.clock, &self.audio);
        for element in self.media.elements.values_mut() {
            element.pace_pictures(now, false);
            if let Some(sound) = &mut element.sound {
                let time = element.position;
                sound.follow(
                    false,
                    None,
                    time,
                    0.0,
                    element.preserves_pitch,
                    |rate, render| audio.open_media(None, rate, render),
                );
            }
        }
    }

    pub(super) fn media_has_active_audio(&self) -> bool {
        let document = self.document.borrow();
        self.media.elements.iter().any(|(node, element)| {
            element.anchor.is_some()
                && element.sound.is_some()
                && element.volume > 0.0
                && !element.paused
                && !element
                    .muted
                    .unwrap_or_else(|| document.attribute(*node, "muted").is_some())
        })
    }

    // whether the audio and video elements play and whether they are muted, as selectors ask it
    pub(super) fn media_states(&self) -> crate::css::Shared<BTreeMap<NodeId, (bool, bool)>> {
        if self.media.elements.is_empty() {
            return Default::default();
        }
        let document = self.document.borrow();
        let states = self.media.elements.iter().map(|(&node, element)| {
            let muted =
                (element.muted).unwrap_or_else(|| document.attribute(node, "muted").is_some());
            (node, (!element.paused, muted))
        });
        crate::css::Shared::new(states.collect())
    }

    // the elements whose sound can be heard, but for short effects
    pub(super) fn audible_media(&self) -> Vec<NodeId> {
        let document = self.document.borrow();
        self.media
            .elements
            .iter()
            .filter(|(node, element)| {
                element.anchor.is_some()
                    && element.sound.is_some()
                    && element.volume > 0.0
                    && Self::is_long_media(element.duration())
                    && !element
                        .muted
                        .unwrap_or_else(|| document.attribute(**node, "muted").is_some())
            })
            .map(|(node, _)| *node)
            .collect()
    }

    // none once the element has nothing to play
    pub(super) fn media_moment(&self, node: NodeId) -> Option<MediaMoment> {
        let element = self.media.elements.get(&node)?;
        let plays = element.error.is_none() && element.network != NETWORK_EMPTY && !element.dormant;
        plays.then(|| MediaMoment {
            playing: !element.paused && !element.ended,
            duration: element.duration(),
            position: element.current_time(self.clock),
            rate: element.rate,
        })
    }

    pub(super) fn steer_media(&mut self, node: NodeId, play: bool) {
        match play {
            true => {
                self.play_media(node).borrow_mut().handled = true;
            }
            false => self.pause_media(node),
        }
    }

    pub(super) fn move_media(&mut self, node: NodeId, time: f64) {
        let now = self.clock;
        if let Some(element) = self.media.elements.get_mut(&node) {
            let cues = element.begin_seek(now, time);
            self.queue_cues(node, cues);
        }
    }

    pub(super) fn sync_media_mute(&mut self) {
        let now = self.clock;
        let nodes: Vec<NodeId> = self.media.elements.keys().copied().collect();
        for node in nodes {
            let muted_attr = self.document.borrow().attribute(node, "muted").is_some();
            let audio = &self.audio;
            if let Some(element) = self.media.elements.get_mut(&node) {
                let effective_muted = self.host_muted || element.muted.unwrap_or(muted_attr);
                element.follow_sound(now, effective_muted, audio);
            }
        }
    }

    pub(crate) fn media_displays(
        &self,
        hovered: Option<NodeId>,
        grabbed: Option<NodeId>,
    ) -> Vec<(NodeId, ControlDisplay)> {
        let document = self.document.borrow();
        self.media
            .elements
            .iter()
            .filter_map(|(&node, element)| {
                let tag = document.element(node)?;
                tag.attr("controls")?;
                if !document.is_connected(node) {
                    return None;
                }
                let kind = ControlKind::of(tag, self.fullscreen_element == Some(node));
                let visible = kind == ControlKind::Audio
                    || element.paused
                    || grabbed == Some(node)
                    || (hovered == Some(node)
                        && self.clock.saturating_sub(self.pointer.moved_at) < 2500)
                    || (self.focused_element == Some(node) && !self.pointer_modality);
                if !visible {
                    return Some((
                        node,
                        ControlDisplay {
                            kind,
                            ..Default::default()
                        },
                    ));
                }
                let time = element.current_time(self.clock);
                let (start, end) = element.seek_window();
                let duration = end - start;
                let live = element
                    .hls
                    .as_ref()
                    .is_some_and(|p| p.reload_at().is_some());
                let seekable = duration.is_finite() && duration > 0.0;
                let muted = element.muted.unwrap_or_else(|| tag.attr("muted").is_some());
                Some((
                    node,
                    ControlDisplay {
                        kind,
                        visible,
                        enabled: element.error.is_none() && element.network != NETWORK_EMPTY,
                        playing: !element.paused,
                        volume: if muted { 0.0 } else { element.volume as f32 },
                        elapsed: if live { end - time } else { time - start } as u32,
                        duration: if live {
                            f32::INFINITY
                        } else if seekable {
                            duration.max(1.0).floor() as f32
                        } else {
                            0.0
                        },
                        progress: if seekable {
                            (((time - start) / duration * 1000.0).round() / 1000.0) as f32
                        } else {
                            0.0
                        },
                    },
                ))
            })
            .collect()
    }

    pub(super) fn media_key(&mut self, node: NodeId, key: &str) -> Result<bool, ScriptError> {
        let Some(element) = self.media.elements.get(&node) else {
            return Ok(false);
        };
        let action = match key {
            " " | "Enter" => Action::TogglePlay,
            "m" | "M" => Action::ToggleMute,
            "f" | "F" => Action::ToggleFullscreen,
            "ArrowUp" => Action::Volume(element.volume + 0.1),
            "ArrowDown" => Action::Volume(element.volume - 0.1),
            "Home" => Action::Seek(0.0),
            "End" => Action::Seek(1.0),
            "ArrowLeft" | "ArrowRight" => {
                let delta = if key == "ArrowRight" { 5.0 } else { -5.0 };
                let (start, end) = element.seek_window();
                Action::Seek((element.current_time(self.clock) + delta - start) / (end - start))
            }
            _ => return Ok(false),
        };
        if matches!(
            action,
            Action::TogglePlay | Action::ToggleMute | Action::ToggleFullscreen
        ) && self.key_detail.as_ref().is_some_and(|(_, repeat)| *repeat)
        {
            return Ok(self.document.borrow().attribute(node, "controls").is_some());
        }
        self.media_action(node, action)
    }

    pub(crate) fn media_action(
        &mut self,
        node: NodeId,
        action: Action,
    ) -> Result<bool, ScriptError> {
        use interfaces::Access::Set;
        let _heap = heap::enter(self.heap_id);
        let Some(element) = self.media.elements.get(&node) else {
            return Ok(false);
        };
        let muted = {
            let document = self.document.borrow();
            if !document.is_connected(node) || document.attribute(node, "controls").is_none() {
                return Ok(false);
            }
            element
                .muted
                .unwrap_or_else(|| document.attribute(node, "muted").is_some())
        };
        match action {
            Action::ToggleFullscreen => {
                let active = self.fullscreen_element == Some(node);
                if !self
                    .document
                    .borrow()
                    .element(node)
                    .is_some_and(|tag| ControlKind::of(tag, active).can_expand())
                {
                    return Ok(false);
                }
                if active {
                    self.leave_fullscreen()?;
                } else {
                    self.note_activation();
                    self.request_fullscreen(node)?;
                }
            }
            Action::TogglePlay if !element.paused => self.pause_media(node),
            Action::TogglePlay => {
                if element.error.is_none() && element.network != NETWORK_EMPTY {
                    self.play_media(node);
                }
            }
            Action::ToggleMute => {
                self.media_member(node, "muted", Set, &[Value::Bool(!muted)])?;
            }
            Action::Volume(volume) => {
                self.media_member(
                    node,
                    "volume",
                    Set,
                    &[Value::Number(volume.clamp(0.0, 1.0))],
                )?;
                if muted {
                    self.media_member(node, "muted", Set, &[Value::Bool(false)])?;
                }
            }
            Action::Seek(fraction) => {
                let (start, end) = element.seek_window();
                let duration = end - start;
                if duration.is_finite() && duration > 0.0 {
                    self.media_member(
                        node,
                        "currentTime",
                        Set,
                        &[Value::Number(start + duration * fraction.clamp(0.0, 1.0))],
                    )?;
                }
            }
        }
        Ok(true)
    }

    // the frames on screen, for paint
    pub(crate) fn video_layers(&self) -> Vec<ImageLayer> {
        let document = self.document.borrow();
        self.media
            .elements
            .keys()
            .filter(|node| document.is_connected(**node))
            .filter_map(|&node| self.video_layer(node))
            .collect()
    }

    pub(super) fn video_layer(&self, node: NodeId) -> Option<ImageLayer> {
        if let Some(layer) = self.picture_in_picture_layer(node) {
            return Some(layer);
        }
        Some(ImageLayer {
            node,
            image: self.media.elements.get(&node)?.frame.as_ref()?.image(),
            background: None,
            captions: self.captions(node),
        })
    }

    // the lines of the active cues of showing subtitles and captions, the first cue lowest
    fn captions(&self, node: NodeId) -> Option<std::sync::Arc<[String]>> {
        let document = self.document.borrow();
        let mut tracks = self
            .media
            .track_elements
            .iter()
            .filter(|(element, _)| document.parent(**element) == Some(node))
            .filter_map(|(element, track)| {
                let ObjectClass::EventTarget(id) = track.borrow().class else {
                    return None;
                };
                let data = self.media.tracks.get(&id)?;
                let kind = document.attribute(*element, "kind").unwrap_or("subtitles");
                let shown = data.mode == "showing"
                    && !matches!(
                        kind.to_ascii_lowercase().as_str(),
                        "chapters" | "metadata" | "descriptions"
                    );
                shown.then(|| (document.index_in_parent(*element), data))
            })
            .collect::<Vec<_>>();
        tracks.sort_by_key(|(index, _)| *index);
        let mut lines = Vec::new();
        for (_, data) in tracks {
            for cue in &data.active {
                let Some(Value::String(text)) = cue.borrow().get("text").cloned() else {
                    continue;
                };
                let mut cue_lines = Vec::new();
                for line in plain_text(&vtt::markup(text.as_ref())).lines() {
                    cue_lines.push(line.to_string());
                }
                cue_lines.extend(lines);
                lines = cue_lines;
            }
        }
        (!lines.is_empty()).then(|| lines.into())
    }

    // the size a video lays out at when CSS gives it none
    pub(crate) fn video_size(&self, node: NodeId) -> (u32, u32) {
        self.media
            .elements
            .get(&node)
            .and_then(|element| element.info)
            .filter(|info| info.width > 0 && info.height > 0)
            .map_or((300, 150), |info| (info.width, info.height))
    }

    // a video without a picture takes the size of one and has no ratio to keep
    pub(crate) fn natural_video(&self, node: NodeId) -> crate::image::Natural {
        let info = (self.media.elements.get(&node)).and_then(|element| element.info);
        let known = info.is_some_and(|info| info.width > 0 && info.height > 0);
        let natural = crate::image::Natural::of(self.video_size(node));
        crate::image::Natural {
            ratio: natural.ratio.filter(|_| known),
            ..natural
        }
    }

    // the frame drawImage reads, None before one arrives
    pub(crate) fn video_content(&self, node: NodeId) -> Option<Arc<Image>> {
        Some(self.media.elements.get(&node)?.frame.as_ref()?.pixels())
    }

    pub(crate) fn video_surface(&self, node: NodeId) -> Option<Arc<dyn VideoSurface>> {
        if self.picture_in_picture_element() == Some(node) {
            return None;
        }
        self.media.elements.get(&node)?.frame.as_ref()?.surface()
    }

    // videos the last paint showed as planes have their surfaces left unread
    pub(crate) fn mark_planes(&self, planes: &[crate::paint::Plane]) {
        for (node, element) in &self.media.elements {
            if let Some(track) = &element.track {
                track.lock().planed = planes.iter().any(|plane| plane.node == *node);
            }
        }
    }

    fn queue_cues(&mut self, node: NodeId, cues: Vec<Cue>) {
        let generation = self
            .media
            .elements
            .get(&node)
            .map_or(0, |element| element.generation);
        for cue in cues {
            self.schedule_native_task(Native::MediaCue(Box::new((node, generation, cue))));
        }
    }

    pub(super) fn deliver_media_cue(
        &mut self,
        node: NodeId,
        generation: u64,
        cue: Cue,
    ) -> Result<Value, ScriptError> {
        if self
            .media
            .elements
            .get(&node)
            .is_none_or(|element| element.generation != generation)
        {
            return Ok(Value::Undefined);
        }
        let name = match cue {
            Cue::Event(name) => Some(name),
            Cue::SourceError => {
                self.retry_media_source(node, generation)?;
                return Ok(Value::Undefined);
            }
            Cue::Playing => Some("playing"),
            Cue::Resolve => None,
            Cue::TextCues => {
                self.update_text_cues(node)?;
                return Ok(Value::Undefined);
            }
        };
        if let Some(name) = name {
            let event = self.new_event("Event", name.to_string(), false, false, false, true);
            self.dispatch(&event, events::ListenerTarget::Node(node))?;
        }
        if matches!(cue, Cue::Playing | Cue::Resolve) {
            let waiters = self
                .media
                .elements
                .get_mut(&node)
                .map(|element| std::mem::take(&mut element.waiters))
                .unwrap_or_default();
            for waiter in waiters {
                self.settle_promise(&waiter, PromiseOutcome::Fulfilled(Value::Undefined));
            }
        }
        Ok(Value::Undefined)
    }

    fn reject_waiters(&mut self, node: NodeId, reason: impl Fn() -> Value) {
        let waiters = self
            .media
            .elements
            .get_mut(&node)
            .map(|element| std::mem::take(&mut element.waiters))
            .unwrap_or_default();
        for waiter in waiters {
            self.settle_promise(&waiter, PromiseOutcome::Rejected(reason()));
        }
    }

    pub(super) fn can_play_type(&self, mime: &str) -> &'static str {
        let essence = mime.split(';').next().unwrap_or_default().trim();
        if ["audio/wav", "audio/x-wav"]
            .iter()
            .any(|t| t.eq_ignore_ascii_case(essence))
        {
            return "maybe";
        }
        // the type names the codec, so a codecs parameter beside it is no known type
        if essence.eq_ignore_ascii_case("audio/flac") {
            return if crate::video::mime_codecs(mime).is_none() {
                "probably"
            } else {
                ""
            };
        }
        let Some(decoder) = &self.media.decoder else {
            return "";
        };
        if hls::is_playlist_type(essence) {
            let codecs = crate::video::mime_codecs(mime);
            return if hls::can_decode(decoder.as_ref(), codecs) {
                "maybe"
            } else {
                ""
            };
        }
        decoder.can_play(mime.trim())
    }

    fn supports_source(&self, node: NodeId, child: NodeId) -> bool {
        let doc = self.document.borrow();
        doc.parent(child) == Some(node)
            && doc.attribute(child, "media").is_none_or(|s| {
                s.trim().is_empty() || self.media_matches(s, self.frame_of_node(node))
            })
            && doc
                .attribute(child, "type")
                .is_none_or(|s| s.trim().is_empty() || !self.can_play_type(s).is_empty())
    }

    pub(super) fn current_media_url(&self, node: NodeId) -> Option<String> {
        self.media.elements.get(&node)?.url.clone()
    }

    fn media_url(&self, node: NodeId) -> Option<String> {
        let doc = self.document.borrow();
        let src = doc.attribute(node, "src")?.trim();
        if src.is_empty() {
            return None;
        }
        images::image_key(&self.node_base(node)?, src)
    }

    fn retry_media_source(&mut self, node: NodeId, generation: u64) -> Result<(), ScriptError> {
        let Some((index, child)) = self.media.elements[&node].candidate else {
            return Ok(());
        };
        if self.document.borrow().parent(child) == Some(node) {
            let event = self.new_event("Event", "error".into(), false, false, false, true);
            self.dispatch(&event, events::ListenerTarget::Node(child))?;
        }
        // the error handler can replace the source or remove the failed child
        let Some(element) = self
            .media
            .elements
            .get_mut(&node)
            .filter(|el| el.generation == generation)
        else {
            return Ok(());
        };
        let doc = self.document.borrow();
        let next = if doc.children(node).get(index) == Some(&child) {
            index + 1
        } else if doc.parent(child) == Some(node) {
            doc.index_in_parent(child).map_or(index, |i| i + 1)
        } else {
            index
        };
        element.candidate = source_child(&doc, node, next);
        drop(doc);
        if element.candidate.is_some() {
            self.schedule_native_task(Native::MediaLoad(node, generation));
        } else {
            element.network = NETWORK_NO_SOURCE;
        }
        Ok(())
    }

    pub(super) fn media_children_inserted(&mut self, node: NodeId, inserted: &[NodeId]) {
        let tracks = {
            let doc = self.document.borrow();
            if !is_media(&doc, node) {
                return;
            }
            inserted
                .iter()
                .copied()
                .filter(|&id| {
                    doc.element(id)
                        .is_some_and(|el| el.name == "track" && el.namespace == Namespace::Html)
                })
                .collect::<Vec<_>>()
        };
        for track in tracks {
            self.start_track_load(track);
        }
        let doc = self.document.borrow();
        if doc.attribute(node, "src").is_some() {
            return;
        }
        let Some(&child) = inserted.iter().find(|&&id| is_source(&doc, id)) else {
            return;
        };
        let element = self
            .media
            .elements
            .entry(node)
            .or_insert_with(MediaElement::new);
        if !matches!(element.network, NETWORK_EMPTY | NETWORK_NO_SOURCE) {
            return;
        }
        let start = element.network == NETWORK_EMPTY;
        let generation = element.generation;
        element.connected = doc.is_connected(node);
        element.candidate = doc.index_in_parent(child).map(|index| (index, child));
        element.network = NETWORK_LOADING;
        drop(doc);
        if start {
            self.queue_cues(node, vec![Cue::Event("loadstart")]);
        }
        self.schedule_native_task(Native::MediaLoad(node, generation));
    }

    pub(super) fn load_media_if_referenced(&mut self, node: NodeId) {
        let should_load = {
            let document = self.document.borrow();
            is_media(&document, node)
                && !self.plays_stream(node)
                && (document.attribute(node, "src").is_some()
                    || source_child(&document, node, 0).is_some())
        };
        if should_load {
            self.load_media(node);
        }
    }

    // the media element load algorithm, run by load(), a new src, or a parsed element with one
    pub(super) fn load_media(&mut self, node: NodeId) {
        if !self.is_media_element(node) {
            return;
        }
        let live = self
            .media
            .elements
            .get_mut(&node)
            .and_then(|element| element.live.take())
            .map(|live| Box::new(live::Live::new(live.stream)));
        let (direct, candidate, connected) = {
            let doc = self.document.borrow();
            let direct = live.is_none() && doc.attribute(node, "src").is_some();
            let candidate = if direct || live.is_some() {
                None
            } else {
                source_child(&doc, node, 0)
            };
            (direct, candidate, doc.is_connected(node))
        };
        let url = if direct { self.media_url(node) } else { None };
        self.detach_stream(node);
        self.forget_media_fetch(node);
        let element = self
            .media
            .elements
            .entry(node)
            .or_insert_with(MediaElement::new);
        let network = element.network;
        let generation = element.generation + 1;
        let idle = !direct && candidate.is_none() && live.is_none();
        let waiters = std::mem::take(&mut element.waiters);
        // what script chose survives a new source; the rest starts over
        *element = MediaElement {
            generation,
            url,
            candidate,
            volume: element.volume,
            muted: element.muted,
            preserves_pitch: element.preserves_pitch,
            default_rate: element.default_rate,
            connected,
            // a stream runs at its own speed
            rate: if live.is_some() {
                1.0
            } else {
                element.default_rate
            },
            live,
            ..MediaElement::new()
        };
        for waiter in waiters {
            self.settle_promise(
                &waiter,
                PromiseOutcome::Rejected(abort_error(
                    "The play() request was interrupted by a new load request.",
                )),
            );
        }
        let mut cues = Vec::new();
        if matches!(network, NETWORK_LOADING | NETWORK_IDLE) {
            cues.push(Cue::Event("abort"));
        }
        if network != NETWORK_EMPTY {
            cues.push(Cue::Event("emptied"));
        }
        if idle {
            self.queue_cues(node, cues);
            return;
        }
        cues.push(Cue::Event("loadstart"));
        self.queue_cues(node, cues);
        let element = self.media.elements.get_mut(&node).expect("inserted above");
        element.network = NETWORK_LOADING;
        self.schedule_native_task(Native::MediaLoad(node, generation));
    }

    pub(super) fn resume_preload(&mut self, node: NodeId) {
        let Some(element) = self.media.elements.get_mut(&node) else {
            return;
        };
        if element.preload_suspended
            && element.network == NETWORK_IDLE
            && !element.waits_for_play(&self.document.borrow(), node)
        {
            element.network = NETWORK_LOADING;
            let generation = element.generation;
            self.schedule_native_task(Native::MediaLoad(node, generation));
        }
    }

    pub(super) fn deliver_media_load(
        &mut self,
        node: NodeId,
        generation: u64,
    ) -> Result<Value, ScriptError> {
        let Some(element) = self
            .media
            .elements
            .get(&node)
            .filter(|element| element.generation == generation)
        else {
            return Ok(Value::Undefined);
        };
        if element.live.is_some() {
            let connected = self.document.borrow().is_connected(node);
            let element = self.media.elements.get_mut(&node).expect("loading");
            element.connected = connected;
            if let Some(live) = &mut element.live {
                live.delivered = true;
            }
            self.media.streams_changed = true;
            return Ok(Value::Undefined);
        }
        // resuming uses the selected url even if the source child was edited since
        let url = if let Some((_, child)) = element.candidate
            && !element.preload_suspended
        {
            let url = self
                .media_url(child)
                .filter(|_| self.supports_source(node, child));
            if url.is_some() {
                self.media.elements.get_mut(&node).expect("loading").url = url.clone();
            }
            url
        } else {
            element.url.clone()
        };
        let element = self.media.elements.get_mut(&node).expect("loading");
        if url
            .as_deref()
            .is_some_and(|url| url.starts_with("https://") || url.starts_with("http://"))
            && element.waits_for_play(&self.document.borrow(), node)
        {
            element.network = NETWORK_IDLE;
            if !std::mem::replace(&mut element.preload_suspended, true) {
                self.queue_cues(node, vec![Cue::Event("suspend")]);
            }
            return Ok(Value::Undefined);
        }
        element.preload_suspended = false;
        let pictures = self.shows_pictures(node);
        let url = url.filter(|url| self.permits_media(url));
        if let Some(url) = &url
            && self.attach_stream(node, url, pictures)
        {
            return Ok(Value::Undefined);
        }
        let source = match &url {
            Some(url) => match self.held_media(url, None) {
                Some(held) => held,
                None => {
                    let pieces = self.pieces_of(node, url);
                    let first = pieces.is_some().then_some(0..remote::PIECE);
                    self.media.elements.get_mut(&node).expect("loading").pieces = pieces;
                    let answer = self.fetch_media(node, url, first.as_ref(), false);
                    if matches!(answer.borrow().outcome, PromiseOutcome::Pending) {
                        return Ok(Value::Undefined);
                    }
                    self.note_media_origin(node, generation, &answer.borrow().outcome);
                    media_answer(&answer.borrow().outcome, None)
                }
            },
            None => None,
        };
        self.open_media(node, generation, source);
        Ok(Value::Undefined)
    }

    // the answer to a load that was sent on another thread, unless a newer one replaced it
    pub(super) fn media_answered(&mut self, node: NodeId, generation: u64, answer: PromiseOutcome) {
        self.note_media_origin(node, generation, &answer);
        let Some(element) = self
            .media
            .elements
            .get_mut(&node)
            .filter(|e| e.generation == generation)
        else {
            return;
        };
        if let Some(load) = element.loading_playlist.take() {
            self.answer_playlist(node, *load, &answer);
            return;
        }
        let source = match element.pieces.take() {
            None => media_answer(&answer, None),
            Some(pieces) => match self.first_piece(&answer, pieces) {
                Some(source) => Some(source),
                None if !answered(&answer) => None,
                None => {
                    // a server that makes nothing of the range sends the whole file
                    let url = self.media.elements[&node].url.clone().unwrap_or_default();
                    let whole = self.fetch_media(node, &url, None, false);
                    if matches!(whole.borrow().outcome, PromiseOutcome::Pending) {
                        return;
                    }
                    media_answer(&whole.borrow().outcome, None)
                }
            },
        };
        self.open_media(node, generation, source);
    }

    // what sends for the pieces of a file, where the page's requests run on other threads
    fn pieces_of(&self, node: NodeId, url: &str) -> Option<Pieces> {
        let web = url.starts_with("https://") || url.starts_with("http://");
        let provider = self
            .provider_in(self.script_frame())
            .filter(|_| web && self.web_mode)?;
        let crossorigin = cors::crossorigin(&self.document.borrow(), node);
        let policy = cors::RequestPolicy::default().for_element(crossorigin);
        Some(Pieces {
            provider: provider.shared()?,
            referral: self.fetch_referral(&policy),
            purpose: match self.shows_pictures(node) {
                true => "video",
                false => "audio",
            },
            page: self.cors_page(),
            policy,
            preflights: self.preflights.clone(),
            guard: (self.content_security_policy()).guard(
                crate::csp::Directive::Media,
                crate::csp::Initiator::default(),
            ),
        })
    }

    // the source behind the answer to a request for a file's first piece, or none where the
    // file has to be asked for as a whole
    fn first_piece(
        &self,
        outcome: &PromiseOutcome,
        pieces: Pieces,
    ) -> Option<(String, MediaSource)> {
        use crate::video::HttpContentRange::Satisfied;
        let PromiseOutcome::Fulfilled(Value::Response(response)) = outcome else {
            return None;
        };
        if response.status != 206 {
            return media_answer(outcome, None);
        }
        let range = response
            .headers
            .borrow()
            .values
            .get("content-range")
            .cloned()?;
        let Ok(Satisfied {
            start: 0, total, ..
        }) = MediaSource::parse_content_range(&range)
        else {
            return None;
        };
        let total = usize::try_from(total?).ok()?;
        let first = response.body.borrow().bytes.to_vec();
        if first.len() == total {
            return media_answer(outcome, None);
        }
        if first.starts_with(b"#EXTM3U") {
            return None;
        }
        let url = AppUrl::parse_web(&response.url).ok()?;
        let came = response.response_type.clone();
        let fetch = move |range: std::ops::Range<usize>| {
            let bytes = format!("bytes={}-{}", range.start, range.end - 1);
            let headers = BTreeMap::from([("range".to_string(), bytes)]);
            let request = ResourceRequest::new(url.clone(), "GET", headers, Vec::<u8>::new())
                .ok()?
                .with_destination(ResourceDestination::Media)
                .meant_for(pieces.purpose)
                .referred_by(pieces.referral.clone())
                .guarded(pieces.guard.clone())
                .accepting("*/*");
            let page = pieces.page.clone();
            let sending = netfetch::Sending {
                resources: ResourceBundle::default(),
                request,
                redirect: FetchRedirectMode::Follow,
                route: Route::new(page.as_deref()),
                web: page.map(|page| {
                    cors::WebFetch::new(page, &pieces.policy, pieces.preflights.clone())
                }),
                kind: "Media",
            };
            let answered = sending.send(Some(&*pieces.provider), None);
            let response = answered.resolved.ok()??.response;
            // one that came by another way may be another site's, for the page to read as its own
            let way = (answered.web.as_ref()).map_or("basic", |web| web.tainting(&response));
            if way != came {
                return None;
            }
            let sent = response.headers().get("content-range")?;
            let Ok(Satisfied {
                start,
                total: Some(size),
                ..
            }) = MediaSource::parse_content_range(sent)
            else {
                return None;
            };
            // another length is another file
            let same = start == range.start as u64 && size == total as u64;
            (response.status() == 206 && same).then(|| response.into_body())
        };
        let waker = self.media.waker.clone();
        let body = RemoteBody::open(first, total, waker, fetch)?;
        Some((
            response.url.clone(),
            MediaSource::Remote {
                body: Arc::new(body),
                mime_type: response.mime_type.clone(),
            },
        ))
    }

    // an element plays another origin's file without cors, but script may only read what the
    // file's server lets this origin read
    fn note_media_origin(&mut self, node: NodeId, generation: u64, outcome: &PromiseOutcome) {
        let PromiseOutcome::Fulfilled(Value::Response(response)) = outcome else {
            return;
        };
        if let Some(element) = self.media.elements.get_mut(&node)
            && element.generation == generation
        {
            element.unreadable |= response.response_type == "opaque";
        }
    }

    // whether an element plays what the page may not read
    pub(super) fn media_unreadable(&self, node: NodeId) -> bool {
        (self.media.elements.get(&node)).is_some_and(|element| element.unreadable)
    }

    fn open_media(&mut self, node: NodeId, generation: u64, source: Option<(String, MediaSource)>) {
        if self
            .media
            .elements
            .get(&node)
            .is_none_or(|element| element.generation != generation)
        {
            return;
        }
        let pictures = self.shows_pictures(node);
        if let Some((base, MediaSource::Bytes { body, mime_type })) = &source
            && (body.starts_with(b"#EXTM3U") || hls::is_playlist_type(mime_type))
        {
            self.open_playlist(node, base.clone(), body.clone(), pictures);
            return;
        }
        let waker = self.media.waker.clone();
        let (connected, muted_attribute) = {
            let document = self.document.borrow();
            (
                document.is_connected(node),
                document.attribute(node, "muted").is_some(),
            )
        };
        let Some(element) = self
            .media
            .elements
            .get_mut(&node)
            .filter(|element| element.generation == generation)
        else {
            return;
        };
        let Some((_, source)) = source else {
            self.fail_media(node);
            return;
        };
        let decoder = self
            .media
            .decoder
            .clone()
            .or_else(|| metadata_decoder_for(&source));
        element.source = Some(source.clone());
        element.pictures = pictures;
        let removed = std::mem::replace(&mut element.connected, connected) && !connected;
        if removed {
            element.dormant = true;
            self.media.reap_detached = true;
            return;
        }
        element.dormant = false;
        let muted = element.muted.unwrap_or(muted_attribute);
        if let Some(decoder) = decoder.clone().filter(|_| pictures) {
            element.track = Some(Track::open(decoder.clone(), source.clone(), waker.clone()));
            if muted {
                element.sound_deferred = true;
            } else {
                element.sound_deferred = false;
                element.sound = Some(Sound::open(Some(decoder), source, waker));
            }
        } else {
            element.sound_deferred = false;
            element.sound = Some(Sound::open(decoder, source, waker));
        }
    }

    fn open_deferred_sound(&mut self, node: NodeId) {
        let now = self.clock;
        let waker = self.media.waker.clone();
        let Some(element) = self.media.elements.get_mut(&node) else {
            return;
        };
        if !element.sound_deferred || element.sound.is_some() || element.dormant {
            return;
        }
        element.sound_deferred = false;
        let Some(source) = element.source.clone() else {
            return;
        };
        let decoder = self
            .media
            .decoder
            .clone()
            .or_else(|| metadata_decoder_for(&source));
        let sound = Sound::open(decoder, source, waker);
        if element.info.is_some() {
            let position = element.current_time(now);
            if element.seek > 0 || position > 0.0 {
                sound.seek(element.seek, position);
            }
        }
        element.sound = Some(sound);
    }

    fn wake_media(&mut self, node: NodeId) {
        let now = self.clock;
        let muted_attribute = self.document.borrow().attribute(node, "muted").is_some();
        let waker = self.media.waker.clone();
        let Some(element) = self.media.elements.get_mut(&node) else {
            return;
        };
        if !element.dormant || element.loading_playlist.is_some() {
            return;
        }
        element.dormant = false;
        if element.window().is_some() {
            self.refresh_stream(node, None);
            return;
        }
        let Some(source) = element.source.clone() else {
            return;
        };
        let decoder = self
            .media
            .decoder
            .clone()
            .or_else(|| metadata_decoder_for(&source));
        let muted = element.muted.unwrap_or(muted_attribute);
        let seek_pos = element.info.is_some().then(|| element.current_time(now));
        if let Some(decoder) = decoder.clone().filter(|_| element.pictures) {
            let track = Track::open(decoder.clone(), source.clone(), waker.clone());
            if let Some(pos) = seek_pos
                && (element.seek > 0 || pos > 0.0)
            {
                track.seek(element.seek, pos);
            }
            element.track = Some(track);
            if muted {
                element.sound_deferred = true;
            } else {
                element.sound_deferred = false;
                let sound = Sound::open(Some(decoder), source, waker);
                if let Some(pos) = seek_pos
                    && (element.seek > 0 || pos > 0.0)
                {
                    sound.seek(element.seek, pos);
                }
                element.sound = Some(sound);
            }
        } else {
            element.sound_deferred = false;
            let sound = Sound::open(decoder, source, waker);
            if let Some(pos) = seek_pos
                && (element.seek > 0 || pos > 0.0)
            {
                sound.seek(element.seek, pos);
            }
            element.sound = Some(sound);
        }
    }

    fn fail_stream(&mut self, node: NodeId, code: u16) {
        let error = self.media_error(code);
        let el = self.media.elements.get_mut(&node).unwrap();
        el.track = None;
        el.sound = None;
        el.error = Some(error);
        el.network = NETWORK_IDLE;
        el.paused = true;
        el.settle_clock(self.clock);
        self.reject_waiters(node, || {
            dom_exception("NotSupportedError", "The stream failed.")
        });
        self.queue_cues(node, vec![Cue::Event("error")]);
    }

    fn fail_media(&mut self, node: NodeId) {
        self.forget_media_fetch(node);
        let error = self.media_error(MEDIA_ERR_SRC_NOT_SUPPORTED);
        let Some(element) = self.media.elements.get_mut(&node) else {
            return;
        };
        element.track = None;
        element.sound = None;
        element.source = None;
        element.unreadable = false;
        element.hls = None;
        element.loading_playlist = None;
        element.sound_deferred = false;
        element.dormant = false;
        if element.candidate.is_some() {
            self.queue_cues(node, vec![Cue::SourceError]);
            return;
        }
        element.error = Some(error);
        element.network = NETWORK_NO_SOURCE;
        self.reject_waiters(node, unsupported);
        self.queue_cues(node, vec![Cue::Event("error")]);
    }

    fn shows_pictures(&self, node: NodeId) -> bool {
        (self.document.borrow().element(node)).is_some_and(|element| element.name == "video")
    }

    fn permits_media(&mut self, url: &str) -> bool {
        let check = self.content_security_policy().url(
            crate::csp::Directive::Media,
            url,
            crate::csp::Initiator::default(),
        );
        self.permits(check)
    }

    // none when it has to be fetched
    fn held_media(
        &self,
        url: &str,
        range: Option<&std::ops::Range<usize>>,
    ) -> Option<Option<(String, MediaSource)>> {
        let sliced = |body, mime_type| {
            let body = hls::slice(body, range)?;
            Some((url.to_owned(), MediaSource::Bytes { body, mime_type }))
        };
        if url
            .get(..5)
            .is_some_and(|s| s.eq_ignore_ascii_case("blob:") || s.eq_ignore_ascii_case("data:"))
        {
            let held = crate::image::decode_data_url(url).or_else(|| self.object_url(url));
            return Some(held.and_then(|(mime_type, bytes)| sliced(bytes.into(), mime_type)));
        }
        let parsed = self
            .base_url
            .as_ref()
            .and_then(|base| base.resolve(url).ok())
            .or_else(|| AppUrl::parse_web(url).ok())
            .or_else(|| AppUrl::parse(url).ok())?;
        match self.resource_provider.as_ref()?.media(&parsed)? {
            MediaSource::Bytes { body, mime_type } => Some(sliced(body, mime_type)),
            file => Some(Some((url.to_owned(), file))),
        }
    }

    fn fetch_media(
        &mut self,
        node: NodeId,
        url: &str,
        range: Option<&std::ops::Range<usize>>,
        reload: bool,
    ) -> PromiseHandle {
        let mut args = vec![Value::String(url.to_string().into())];
        if let Some(range) = range {
            let value = format!("bytes={}-{}", range.start, range.end - 1);
            let headers =
                self.object_from_entries(vec![("range".into(), Value::String(value.into()))]);
            args.push(self.object_from_entries(vec![("headers".into(), headers)]));
        } else if reload {
            args.push(
                self.object_from_entries(vec![("cache".into(), Value::String("reload".into()))]),
            );
        }
        let asker = netfetch::Asker::Media(node, self.media.elements[&node].generation);
        let crossorigin = cors::crossorigin(&self.document.borrow(), node);
        self.fetch_for(
            &args,
            crate::csp::Directive::Media,
            "Media",
            crossorigin,
            Some(asker),
        )
    }

    // takes up what the decoder threads did; the count is of frames that changed what shows
    pub(super) fn pump_media(&mut self) -> usize {
        let now = self.clock;
        self.media.streams_changed = false;
        let nodes = self
            .media
            .elements
            .iter()
            .filter(|(_, element)| {
                element.track.is_some()
                    || element.sound.is_some()
                    || element.dormant
                    || element.live.is_some()
            })
            .map(|(node, _)| *node)
            .collect::<Vec<_>>();
        let windowed = self.picture_in_picture_element();
        let (live, visible) = (self.page_time.live, self.visible);
        let mut frames = 0;
        for node in nodes {
            let (connected, autoplay, looped, muted) = {
                let document = self.document.borrow();
                (
                    document.is_connected(node),
                    document.attribute(node, "autoplay").is_some(),
                    document.attribute(node, "loop").is_some(),
                    document.attribute(node, "muted").is_some(),
                )
            };
            if connected
                && self
                    .media
                    .elements
                    .get(&node)
                    .is_some_and(|element| element.dormant)
            {
                self.wake_media(node);
            }
            if self.media.elements[&node].hls.is_some() {
                self.pump_playlist(node, connected);
            }
            let step = if self.plays_stream(node) {
                self.advance_live(node, connected, autoplay)
            } else {
                let element = self.media.elements.get_mut(&node).expect("listed above");
                element.advance(now, connected, autoplay, looped)
            };
            let element = self.media.elements.get_mut(&node).expect("listed above");
            let muted = element.muted.unwrap_or(muted);
            let need_sound = step.open_sound
                || (!muted
                    && element.sound_deferred
                    && element.sound.is_none()
                    && !element.dormant);
            if step.removed {
                self.media.reap_detached = true;
            }
            if need_sound {
                self.open_deferred_sound(node);
            }
            let element = self.media.elements.get_mut(&node).expect("listed above");
            let audio = &self.audio;
            let effective_muted = self.host_muted || muted;
            element.follow_sound(now, effective_muted, audio);
            // a stepped host decides what time it is, and a hidden page shows no pictures
            element.pace_pictures(now, live && (visible || windowed == Some(node)));
            // one that plays in a window of its own changes nothing on the page
            if windowed != Some(node) {
                frames += step.frames;
            }
            if step.frames > 0 && !element.frame_callbacks.is_empty() {
                self.run_video_frame_callbacks(node);
            }
            if step.failed {
                self.fail_media(node);
            }
            if step.lost {
                self.fail_stream(node, MEDIA_ERR_NETWORK);
            }
            if step.aborted {
                self.reject_waiters(node, || {
                    abort_error("The play() request was interrupted because the media was removed from the document.")
                });
            }
            // cue events come before the timeupdate and seeked of the same step
            let time = self.media.elements[&node].current_time(now);
            if self.media.tracks.values().any(|track| {
                track.media_node == Some(node)
                    && track.checked_at != time
                    && (!track.active.is_empty()
                        || (track.mode != "disabled" && !track.cues.is_empty()))
            }) {
                self.queue_cues(node, vec![Cue::TextCues]);
            }
            self.queue_cues(node, step.cues);
        }
        frames
    }

    fn update_text_cues(&mut self, node: NodeId) -> Result<(), ScriptError> {
        let Some(time) = self
            .media
            .elements
            .get(&node)
            .map(|element| element.current_time(self.clock))
        else {
            return Ok(());
        };
        let tracks = self
            .media
            .tracks
            .iter()
            .filter(|(_, track)| track.media_node == Some(node))
            .map(|(&id, track)| (id, track.mode != "disabled", track.cues.clone()))
            .collect::<Vec<_>>();
        for (id, enabled, cues) in tracks {
            let mut active = Vec::new();
            for cue in cues.into_iter().filter(|_| enabled) {
                let start = self.get_property(&Value::Object(cue.clone()), "startTime")?;
                let end = self.get_property(&Value::Object(cue.clone()), "endTime")?;
                if let (Value::Number(start), Value::Number(end)) = (start, end)
                    && start <= time
                    && time < end
                {
                    active.push(cue);
                }
            }
            let Some(track) = self.media.tracks.get_mut(&id) else {
                continue;
            };
            track.checked_at = time;
            let previous = std::mem::replace(&mut track.active, active.clone());
            let holds = |list: &[ObjectHandle], cue: &ObjectHandle| {
                list.iter().any(|other| ObjectHandle::ptr_eq(other, cue))
            };
            let exits = previous
                .iter()
                .filter(|cue| !holds(&active, cue))
                .map(|cue| (cue.clone(), "exit"));
            let enters = active
                .iter()
                .filter(|cue| !holds(&previous, cue))
                .map(|cue| (cue.clone(), "enter"));
            let changes = exits.chain(enters).collect::<Vec<_>>();
            if changes.is_empty() {
                continue;
            }
            for (cue, name) in changes {
                let ObjectClass::EventTarget(cue_id) = cue.borrow().class else {
                    continue;
                };
                let event = self.new_event("Event", name.to_string(), false, false, false, true);
                self.dispatch(&event, events::ListenerTarget::Object(cue_id))?;
            }
            let event = self.new_event("Event", "cuechange".to_string(), false, false, false, true);
            self.dispatch(&event, events::ListenerTarget::Object(id))?;
            let element = self.media.track_elements.iter().find_map(|(&element, track)| {
                matches!(track.borrow().class, ObjectClass::EventTarget(track_id) if track_id == id)
                    .then_some(element)
            });
            if let Some(element) = element {
                let event =
                    self.new_event("Event", "cuechange".to_string(), false, false, false, true);
                self.dispatch(&event, events::ListenerTarget::Node(element))?;
            }
        }
        Ok(())
    }

    // the HTMLMediaElement, HTMLVideoElement and HTMLTrackElement members, None for any other
    pub(super) fn media_member(
        &mut self,
        node: NodeId,
        name: &str,
        access: interfaces::Access,
        arguments: &[Value],
    ) -> Result<Option<Value>, ScriptError> {
        use interfaces::Access::{Call, Get, Set};
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let is_track = self
            .document
            .borrow()
            .element(node)
            .is_some_and(|el| el.name == "track" && el.namespace == Namespace::Html);
        if is_track {
            let value = match (name, access) {
                ("track", Get) => Value::Object(self.ensure_track_element_track(node)),
                ("readyState", Get) => {
                    let track = self.ensure_track_element_track(node);
                    let ObjectClass::EventTarget(id) = track.borrow().class else {
                        unreachable!("text tracks are event targets");
                    };
                    Value::Number(f64::from(self.media.tracks[&id].ready))
                }
                _ => return Ok(None),
            };
            return Ok(Some(value));
        }
        if !self.is_media_element(node) {
            return Ok(None);
        }
        if name == "preload" {
            if access == Get {
                return Ok(Some(Value::String(
                    preload(&self.document.borrow(), node).into(),
                )));
            }
            let value = self.coerce_string(first)?;
            self.set_element_attribute(&self.node_handle(node), "preload", value);
            return Ok(Some(Value::Undefined));
        }
        if access == Get && name == "textTracks" {
            return Ok(Some(Value::Object(self.ensure_text_track_list(node))));
        }
        if access == Get && matches!(name, "buffered" | "seekable") {
            return Ok(Some(self.media_ranges(node, name == "seekable")));
        }
        if access == Get && name == "played" {
            return Ok(Some(self.played_ranges(node)));
        }
        if access == Get && name == "sinkId" {
            return Ok(Some(Value::String("".into())));
        }
        if access == Call && name == "setSinkId" {
            // the page is told of no speakers beside the default ones
            let answer = if self.coerce_string(first)?.is_empty() {
                self.fulfilled_promise(Value::Undefined)
            } else {
                self.rejected_promise_value(dom_exception(
                    "NotFoundError",
                    "Requested device not found",
                ))
            };
            return Ok(Some(Value::Promise(answer)));
        }
        if access == Call && name == "requestPictureInPicture" {
            return self.request_picture_in_picture(node).map(Some);
        }
        if access == Call && name == "addTextTrack" {
            let kind = match arguments.first() {
                Some(v) => self.coerce_string(v.clone())?,
                None => {
                    return Err(self.type_error(
                        "Failed to execute 'addTextTrack' on 'HTMLMediaElement': 1 argument required, but only 0 present.",
                    ));
                }
            };
            if !matches!(
                kind.as_str(),
                "subtitles" | "captions" | "descriptions" | "chapters" | "metadata"
            ) {
                return Err(self.type_error(format!(
                    "Failed to execute 'addTextTrack' on 'HTMLMediaElement': The provided value '{kind}' is not a valid enum value of type TextTrackKind.",
                )));
            }
            let label = match arguments.get(1) {
                Some(v) if !matches!(v, Value::Undefined) => self.coerce_string(v.clone())?,
                _ => String::new(),
            };
            let language = match arguments.get(2) {
                Some(v) if !matches!(v, Value::Undefined) => self.coerce_string(v.clone())?,
                _ => String::new(),
            };
            let track = self.create_text_track(&kind, &label, &language, "", "hidden", Some(node));
            let element = self
                .media
                .elements
                .entry(node)
                .or_insert_with(MediaElement::new);
            element.added_tracks.push(track.clone());
            self.sync_text_track_list(node);
            return Ok(Some(Value::Object(track)));
        }
        if name == "srcObject" && access == Set {
            let stream = match &first {
                Value::Null | Value::Undefined => None,
                other => Some(self.media_stream(other).ok_or_else(|| {
                    self.type_error("Failed to set the 'srcObject' property on 'HTMLMediaElement': The provided value is not of type '(MediaSourceHandle or MediaStream)'.")
                })?),
            };
            self.media
                .elements
                .entry(node)
                .or_insert_with(MediaElement::new)
                .live = stream.map(|stream| Box::new(live::Live::new(stream)));
            self.load_media(node);
            return Ok(Some(Value::Undefined));
        }
        if access == Set
            && matches!(name, "currentTime" | "playbackRate" | "defaultPlaybackRate")
            && self.plays_stream(node)
        {
            self.media_number(first, name)?;
            return Ok(Some(Value::Undefined));
        }
        let now = self.clock;
        let muted_attribute = self.document.borrow().attribute(node, "muted").is_some();
        let element = self
            .media
            .elements
            .entry(node)
            .or_insert_with(MediaElement::new);
        let value = match (name, access) {
            ("srcObject", Get) => element
                .live
                .as_ref()
                .map_or(Value::Null, |live| Value::Object(live.stream.clone())),
            ("currentSrc", Get) => Value::String(element.url.clone().unwrap_or_default().into()),
            ("networkState", Get) => Value::Number(f64::from(element.network)),
            ("readyState", Get) => Value::Number(f64::from(element.ready)),
            ("paused", Get) => Value::Bool(element.paused),
            ("ended", Get) => Value::Bool(element.ended),
            ("seeking", Get) => Value::Bool(element.seeking),
            ("duration", Get) => Value::Number(element.duration()),
            ("currentTime", Get) => Value::Number(match element.ready {
                HAVE_NOTHING => element.start_at.unwrap_or(0.0),
                _ => element.current_time(now),
            }),
            ("playbackRate", Get) => Value::Number(element.rate),
            ("defaultPlaybackRate", Get) => Value::Number(element.default_rate),
            ("volume", Get) => Value::Number(element.volume),
            ("muted", Get) => Value::Bool(element.muted.unwrap_or(muted_attribute)),
            ("preservesPitch", Get) => Value::Bool(element.preserves_pitch),
            ("videoWidth", Get) => {
                Value::Number(f64::from(element.info.map_or(0, |info| info.width)))
            }
            ("videoHeight", Get) => {
                Value::Number(f64::from(element.info.map_or(0, |info| info.height)))
            }
            ("error", Get) => element.error.clone().map_or(Value::Null, Value::Object),
            ("currentTime", Set) => {
                let time = self.media_number(first, "currentTime")?;
                let ready = self
                    .media
                    .elements
                    .get(&node)
                    .map_or(HAVE_NOTHING, |element| element.ready);
                if ready == HAVE_NOTHING {
                    let element = self.media.elements.get_mut(&node).expect("inserted above");
                    element.start_at = Some(time);
                } else {
                    self.wake_media(node);
                    let element = self.media.elements.get_mut(&node).expect("inserted above");
                    let cues = element.begin_seek(now, time);
                    self.queue_cues(node, cues);
                }
                Value::Undefined
            }
            ("fastSeek", Call) => {
                let time = self.media_number(first, "fastSeek")?;
                return self.media_member(node, "currentTime", Set, &[Value::Number(time)]);
            }
            ("playbackRate" | "defaultPlaybackRate", Set) => {
                let rate = self.media_number(first, name)?;
                if rate != 0.0 && !(0.0625..=16.0).contains(&rate) {
                    return Err(self.throw_value(dom_exception(
                        "NotSupportedError",
                        &format!(
                            "Failed to set the '{name}' property on 'HTMLMediaElement': The provided playback rate ({}) is not in the supported playback range.",
                            number_to_string(rate)
                        ),
                    )));
                }
                let element = self.media.elements.get_mut(&node).expect("inserted above");
                let current = if name == "playbackRate" {
                    &mut element.rate
                } else {
                    &mut element.default_rate
                };
                if *current != rate {
                    if name == "playbackRate" {
                        element.played = element.played(now);
                        element.position = element.current_time(now);
                        element.anchor = element.anchor.map(|_| now);
                        element.rate = rate;
                    } else {
                        element.default_rate = rate;
                    }
                    self.queue_cues(node, vec![Cue::Event("ratechange")]);
                }
                Value::Undefined
            }
            ("volume", Set) => {
                let volume = self.media_number(first, "volume")?;
                if !(0.0..=1.0).contains(&volume) {
                    return Err(self.throw_value(dom_exception(
                        "IndexSizeError",
                        &format!(
                            "Failed to set the 'volume' property on 'HTMLMediaElement': The volume provided ({}) is outside the range [0, 1].",
                            number_to_string(volume)
                        ),
                    )));
                }
                let element = self.media.elements.get_mut(&node).expect("inserted above");
                if element.volume != volume {
                    element.volume = volume;
                    self.queue_cues(node, vec![Cue::Event("volumechange")]);
                }
                Value::Undefined
            }
            ("muted", Set) => {
                let muted = first.truthy();
                let was = element.muted.replace(muted).unwrap_or(muted_attribute);
                if !muted {
                    self.open_deferred_sound(node);
                }
                if was != muted {
                    self.queue_cues(node, vec![Cue::Event("volumechange")]);
                }
                Value::Undefined
            }
            ("preservesPitch", Set) => {
                element.preserves_pitch = first.truthy();
                Value::Undefined
            }
            ("canPlayType", Call) => {
                let mime_type = self.coerce_string(first)?;
                Value::String(self.can_play_type(&mime_type).into())
            }
            ("load", Call) => {
                self.load_media(node);
                Value::Undefined
            }
            ("requestVideoFrameCallback", Call) => {
                if !is_callable(&first) {
                    return Err(self.type_error(
                        "Failed to execute 'requestVideoFrameCallback' on 'HTMLVideoElement': The callback provided as parameter 1 is not a function.",
                    ));
                }
                let id = self.next_task_id;
                self.next_task_id = id.saturating_add(1);
                let element = self.media.elements.get_mut(&node).expect("inserted above");
                element.frame_callbacks.push((id, first));
                Value::Number(id as f64)
            }
            ("cancelVideoFrameCallback", Call) => {
                let id = self.cancel_task(first, TaskHandle::VideoFrame(node))?;
                let element = self.media.elements.get_mut(&node).expect("inserted above");
                element
                    .frame_callbacks
                    .retain(|(waiting, _)| *waiting != id);
                Value::Undefined
            }
            ("getVideoPlaybackQuality", Call) => {
                let dropped = element.dropped as f64;
                let total = element.presented as f64 + dropped;
                self.host_record(
                    "VideoPlaybackQuality",
                    [
                        ("creationTime", Value::Number(now as f64)),
                        ("totalVideoFrames", Value::Number(total)),
                        ("droppedVideoFrames", Value::Number(dropped)),
                        ("corruptedVideoFrames", Value::Number(0.0)),
                    ],
                )
            }
            ("play", Call) => Value::Promise(self.play_media(node)),
            ("pause", Call) => {
                self.pause_media(node);
                Value::Undefined
            }
            _ => return Ok(None),
        };
        Ok(Some(value))
    }

    // the callbacks waiting on a video's next frame run once, with the frame it showed
    fn run_video_frame_callbacks(&mut self, node: NodeId) {
        let now = self.clock;
        let element = self.media.elements.get_mut(&node).expect("pumped above");
        let callbacks = std::mem::take(&mut element.frame_callbacks);
        let (width, height) = element
            .info
            .map_or((0, 0), |info| (info.width, info.height));
        let (media_time, presented) = (element.frame_time, element.presented);
        let metadata = self.object_from_entries(vec![
            ("presentationTime".into(), Value::Number(now as f64)),
            (
                "expectedDisplayTime".into(),
                Value::Number(now.saturating_add(self.frame_interval) as f64),
            ),
            ("width".into(), Value::Number(f64::from(width))),
            ("height".into(), Value::Number(f64::from(height))),
            ("mediaTime".into(), Value::Number(media_time)),
            ("presentedFrames".into(), Value::Number(presented as f64)),
        ]);
        for (id, callback) in callbacks {
            self.tasks.push(ScheduledTask {
                id,
                asked: 0,
                chain: 0,
                due: now,
                callback,
                arguments: vec![Value::Number(now as f64), metadata.clone()],
                kind: TaskKind::Timeout,
                handle: Some(TaskHandle::VideoFrame(node)),
            });
        }
    }

    fn media_number(&mut self, value: Value, name: &str) -> Result<f64, ScriptError> {
        let number = self.coerce_number(value)?;
        if number.is_finite() {
            Ok(number)
        } else {
            Err(self.type_error(format!(
                "Failed to set the '{name}' property on 'HTMLMediaElement': The provided double value is non-finite."
            )))
        }
    }

    fn play_media(&mut self, node: NodeId) -> PromiseHandle {
        let now = self.clock;
        let errored = self
            .media
            .elements
            .get(&node)
            .is_some_and(|element| element.error.is_some());
        if errored {
            return self.rejected_promise_value(dom_exception(
                "NotSupportedError",
                "The element has no supported sources.",
            ));
        }
        if self
            .media
            .elements
            .get(&node)
            .is_none_or(|element| element.network == NETWORK_EMPTY)
        {
            self.load_media(node);
        } else {
            self.wake_media(node);
        }
        let promise = Self::pending_promise();
        let element = self.media.elements.get_mut(&node).expect("loaded above");
        element.can_autoplay = false;
        element.waiters.push(promise.clone());
        let mut cues = Vec::new();
        if element.ended {
            cues.extend(element.begin_seek(now, 0.0));
        }
        if element.paused {
            element.paused = false;
            cues.push(Cue::Event("play"));
            cues.push(match element.ready >= HAVE_FUTURE_DATA {
                true => Cue::Playing,
                false => Cue::Event("waiting"),
            });
        } else if element.ready >= HAVE_FUTURE_DATA {
            cues.push(Cue::Resolve);
        }
        element.reported = now;
        element.settle_clock(now);
        self.queue_cues(node, cues);
        self.resume_preload(node);
        promise
    }

    fn pause_media(&mut self, node: NodeId) {
        let now = self.clock;
        if self
            .media
            .elements
            .get(&node)
            .is_none_or(|element| element.network == NETWORK_EMPTY)
        {
            self.load_media(node);
        }
        let element = self.media.elements.get_mut(&node).expect("loaded above");
        element.can_autoplay = false;
        if element.paused {
            return;
        }
        element.paused = true;
        element.settle_clock(now);
        self.reject_waiters(node, || {
            abort_error("The play() request was interrupted by a call to pause().")
        });
        self.queue_cues(node, vec![Cue::Event("timeupdate"), Cue::Event("pause")]);
    }

    fn ensure_track_element_track(&mut self, track_node: NodeId) -> ObjectHandle {
        if let Some(existing) = self.media.track_elements.get(&track_node) {
            return existing.clone();
        }
        let (kind, label, language, id, default_flag, parent) = {
            let doc = self.document.borrow();
            let raw_kind = doc.attribute(track_node, "kind").unwrap_or("");
            let kind = match raw_kind.to_ascii_lowercase().as_str() {
                "subtitles" | "captions" | "descriptions" | "chapters" | "metadata" => {
                    raw_kind.to_ascii_lowercase()
                }
                _ => "subtitles".to_string(),
            };
            let label = doc.attribute(track_node, "label").unwrap_or("").to_string();
            let language = doc
                .attribute(track_node, "srclang")
                .unwrap_or("")
                .to_string();
            let id = doc.attribute(track_node, "id").unwrap_or("").to_string();
            let default_flag = doc.attribute(track_node, "default").is_some();
            let parent = doc.parent(track_node).filter(|&p| self.is_media_element(p));
            (kind, label, language, id, default_flag, parent)
        };
        // the first default track of each group shows, and default chapters and metadata hide
        let mode = if !default_flag {
            "disabled"
        } else if matches!(kind.as_str(), "chapters" | "metadata") {
            "hidden"
        } else if parent
            .is_some_and(|media| self.earlier_default_in_group(media, track_node, &kind))
        {
            "disabled"
        } else {
            "showing"
        };
        let track = self.create_text_track(&kind, &label, &language, &id, mode, parent);
        self.media.track_elements.insert(track_node, track.clone());
        track
    }

    fn earlier_default_in_group(&self, media: NodeId, track_node: NodeId, kind: &str) -> bool {
        let group = |kind: &str| kind == "descriptions";
        let doc = self.document.borrow();
        doc.children(media)
            .iter()
            .take_while(|&&child| child != track_node)
            .filter(|&&child| {
                doc.element(child)
                    .is_some_and(|el| el.name == "track" && el.namespace == Namespace::Html)
                    && doc.attribute(child, "default").is_some()
            })
            .any(|&child| {
                let other = doc
                    .attribute(child, "kind")
                    .unwrap_or("subtitles")
                    .to_ascii_lowercase();
                let other = match other.as_str() {
                    "captions" | "descriptions" | "chapters" | "metadata" => other.as_str(),
                    _ => "subtitles",
                };
                !matches!(other, "chapters" | "metadata") && group(other) == group(kind)
            })
    }

    // a new src empties the track and loads again when it is shown or hidden
    pub(super) fn track_src_changed(&mut self, track_node: NodeId) {
        let id = self.media.track_elements.get(&track_node).map(|track| {
            let ObjectClass::EventTarget(id) = track.borrow().class else {
                unreachable!("text tracks are event targets");
            };
            id
        });
        if let Some(data) = id.and_then(|id| self.media.tracks.get_mut(&id)) {
            // a fetch still queued reads the new src when it runs
            data.loading &= data.ready == 0;
            data.cues.clear();
            data.active.clear();
            data.ready = 0;
            data.checked_at = f64::NAN;
            sync_indexed_properties(&data.cue_list, &data.cues);
        }
        self.start_track_load(track_node);
    }

    // starts the fetch of a track element whose track is shown or hidden
    pub(super) fn start_track_load(&mut self, track_node: NodeId) {
        let has_media_parent = {
            let doc = self.document.borrow();
            doc.parent(track_node)
                .is_some_and(|parent| is_media(&doc, parent))
        };
        if !has_media_parent {
            return;
        }
        let track = self.ensure_track_element_track(track_node);
        let ObjectClass::EventTarget(id) = track.borrow().class else {
            unreachable!("text tracks are event targets");
        };
        let data = self.media.tracks.get_mut(&id).expect("made above");
        if data.mode == "disabled" || data.loading {
            return;
        }
        data.loading = true;
        self.schedule_native_task(Native::TrackLoad(track_node));
    }

    pub(super) fn deliver_track_load(&mut self, track_node: NodeId) -> Result<Value, ScriptError> {
        let Some(track) = self.media.track_elements.get(&track_node).cloned() else {
            return Ok(Value::Undefined);
        };
        let ObjectClass::EventTarget(id) = track.borrow().class else {
            unreachable!("text tracks are event targets");
        };
        let src = self
            .document
            .borrow()
            .attribute(track_node, "src")
            .map(str::to_owned)
            .filter(|src| !src.trim().is_empty());
        let cues = src
            .and_then(|src| {
                let url = self
                    .base_url
                    .as_ref()
                    .and_then(|base| base.resolve(src.trim()).ok())
                    .map_or(src, |url| url.to_string());
                self.permits_media(&url)
                    .then(|| self.track_bytes(track_node, &url))
                    .flatten()
            })
            .and_then(|body| vtt::parse(&body));
        let loaded = cues.is_some();
        let mut cues = cues.unwrap_or_default();
        // cues sort by start time, then with later end times first
        cues.sort_by(|a, b| a.start.total_cmp(&b.start).then(b.end.total_cmp(&a.end)));
        let objects = cues
            .into_iter()
            .map(|cue| self.vtt_cue_object(cue))
            .collect::<Vec<_>>();
        let data = self
            .media
            .tracks
            .get_mut(&id)
            .expect("tracks outlive their elements");
        data.ready = if loaded { 2 } else { 3 };
        data.checked_at = f64::NAN;
        data.cues.extend(objects);
        sync_indexed_properties(&data.cue_list, &data.cues);
        let event_type = if loaded { "load" } else { "error" };
        let event = self.new_event("Event", event_type.to_string(), false, false, false, true);
        self.dispatch(&event, events::ListenerTarget::Node(track_node))?;
        Ok(Value::Undefined)
    }

    // a track reads another origin's file only through cors, as its media element's crossorigin asks
    fn track_bytes(&mut self, track_node: NodeId, url: &str) -> Option<Vec<u8>> {
        if url
            .get(..5)
            .is_some_and(|s| s.eq_ignore_ascii_case("blob:") || s.eq_ignore_ascii_case("data:"))
        {
            let (_, bytes) = crate::image::decode_data_url(url).or_else(|| self.object_url(url))?;
            return Some(bytes);
        }
        let crossorigin = {
            let document = self.document.borrow();
            (document.parent(track_node)).and_then(|media| cors::crossorigin(&document, media))
        };
        let promise = self.fetch(
            &[Value::String(url.to_string().into())],
            crate::csp::Directive::Media,
            "TextTrack",
            crossorigin,
        );
        match &promise.borrow().outcome {
            PromiseOutcome::Fulfilled(Value::Response(response))
                if (200..300).contains(&response.status) && response.response_type != "opaque" =>
            {
                Some(response.body.borrow().bytes.clone())
            }
            _ => None,
        }
    }

    fn vtt_cue_object(&mut self, cue: vtt::Cue) -> ObjectHandle {
        let object = self.new_vtt_cue(
            self.intrinsics.text_tracks.vtt_cue.clone(),
            cue.start,
            cue.end,
            &cue.text,
        );
        {
            let mut obj = object.borrow_mut();
            obj.define(
                "id".to_string(),
                Property::data(Value::String(cue.id.into())),
            );
            let (line, snap) = match cue.line {
                vtt::Line::Auto => (Value::String("auto".into()), true),
                vtt::Line::Lines(n) => (Value::Number(n), true),
                vtt::Line::Percent(n) => (Value::Number(n), false),
            };
            obj.define("line".to_string(), Property::data(line));
            obj.define("snapToLines".to_string(), Property::data(Value::Bool(snap)));
            if let Some(position) = cue.position {
                obj.define(
                    "position".to_string(),
                    Property::data(Value::Number(position)),
                );
            }
            obj.define("size".to_string(), Property::data(Value::Number(cue.size)));
            obj.define(
                "align".to_string(),
                Property::data(Value::String(cue.align.into())),
            );
            obj.define(
                "vertical".to_string(),
                Property::data(Value::String(cue.vertical.into())),
            );
        }
        object
    }

    fn create_text_track(
        &mut self,
        kind: &str,
        label: &str,
        language: &str,
        id: &str,
        mode: &str,
        media_node: Option<NodeId>,
    ) -> ObjectHandle {
        let track = self.new_event_target(self.intrinsics.text_tracks.text_track.clone());
        let ObjectClass::EventTarget(track_id) = track.borrow().class else {
            unreachable!("new_event_target makes event targets");
        };
        let cue_list = new_object(JsObject::with_prototype(
            Some(self.intrinsics.text_tracks.text_track_cue_list.clone()),
            ObjectClass::Ordinary,
        ));
        let active_cue_list = new_object(JsObject::with_prototype(
            Some(self.intrinsics.text_tracks.text_track_cue_list.clone()),
            ObjectClass::Ordinary,
        ));
        {
            let mut obj = track.borrow_mut();
            obj.define(
                "kind".to_string(),
                Property::hidden(Value::String(kind.into())),
            );
            obj.define(
                "label".to_string(),
                Property::hidden(Value::String(label.into())),
            );
            obj.define(
                "language".to_string(),
                Property::hidden(Value::String(language.into())),
            );
            obj.define("id".to_string(), Property::hidden(Value::String(id.into())));
            obj.define(
                "inBandMetadataTrackDispatchType".to_string(),
                Property::hidden(Value::String("".into())),
            );
        }
        self.media.tracks.insert(
            track_id,
            TextTrackData {
                mode: mode.to_string(),
                ready: 0,
                loading: false,
                active: Vec::new(),
                checked_at: f64::NAN,
                cue_list,
                active_cue_list,
                cues: Vec::new(),
                media_node,
            },
        );
        track
    }

    fn collect_media_tracks(&mut self, node: NodeId) -> Vec<ObjectHandle> {
        let track_nodes: Vec<NodeId> = {
            let doc = self.document.borrow();
            doc.children(node)
                .iter()
                .copied()
                .filter(|&child| {
                    doc.element(child)
                        .is_some_and(|el| el.name == "track" && el.namespace == Namespace::Html)
                })
                .collect()
        };
        let mut tracks = Vec::with_capacity(track_nodes.len());
        for track_node in track_nodes {
            tracks.push(self.ensure_track_element_track(track_node));
        }
        if let Some(element) = self.media.elements.get(&node) {
            tracks.extend(element.added_tracks.iter().cloned());
        }
        tracks
    }

    fn sync_text_track_list(&mut self, node: NodeId) {
        let Some(list) = self
            .media
            .elements
            .get(&node)
            .and_then(|el| el.text_tracks.clone())
        else {
            return;
        };
        let tracks = self.collect_media_tracks(node);
        sync_indexed_properties(&list, &tracks);
    }

    fn ensure_text_track_list(&mut self, node: NodeId) -> ObjectHandle {
        if let Some(existing) = self
            .media
            .elements
            .get(&node)
            .and_then(|el| el.text_tracks.clone())
        {
            self.sync_text_track_list(node);
            return existing;
        }
        let list = self.new_event_target(self.intrinsics.text_tracks.text_track_list.clone());
        let ObjectClass::EventTarget(list_id) = list.borrow().class else {
            unreachable!("new_event_target makes event targets");
        };
        self.media.track_lists.insert(list_id, node);
        let element = self
            .media
            .elements
            .entry(node)
            .or_insert_with(MediaElement::new);
        element.text_tracks = Some(list.clone());
        self.sync_text_track_list(node);
        list
    }

    pub(super) fn construct_vtt_cue(
        &mut self,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        if arguments.len() < 3 {
            return Err(self.type_error(format!(
                "Failed to construct 'VTTCue': 3 arguments required, but only {} present.",
                arguments.len()
            )));
        }
        let start = self.coerce_number(arguments[0].clone())?;
        let end = self.coerce_number(arguments[1].clone())?;
        if !start.is_finite() || !end.is_finite() {
            return Err(self.type_error(
                "Failed to construct 'VTTCue': The provided double value is non-finite.",
            ));
        }
        let text = self.coerce_string(arguments[2].clone())?;
        let prototype = match &new_target {
            Value::Object(_) => self.prototype_from_constructor(&new_target)?,
            _ => self.intrinsics.text_tracks.vtt_cue.clone(),
        };
        Ok(Value::Object(
            self.new_vtt_cue(prototype, start, end, &text),
        ))
    }

    fn new_vtt_cue(
        &mut self,
        prototype: ObjectHandle,
        start: f64,
        end: f64,
        text: &str,
    ) -> ObjectHandle {
        let cue = self.new_event_target(prototype);
        {
            let mut obj = cue.borrow_mut();
            obj.define("id".to_string(), Property::data(Value::String("".into())));
            obj.define(
                "startTime".to_string(),
                Property::data(Value::Number(start)),
            );
            obj.define("endTime".to_string(), Property::data(Value::Number(end)));
            obj.define(
                "pauseOnExit".to_string(),
                Property::data(Value::Bool(false)),
            );
            obj.define(
                "text".to_string(),
                Property::data(Value::String(text.into())),
            );
            obj.define(
                "vertical".to_string(),
                Property::data(Value::String("".into())),
            );
            obj.define("snapToLines".to_string(), Property::data(Value::Bool(true)));
            obj.define(
                "line".to_string(),
                Property::data(Value::String("auto".into())),
            );
            obj.define(
                "lineAlign".to_string(),
                Property::data(Value::String("start".into())),
            );
            obj.define(
                "position".to_string(),
                Property::data(Value::String("auto".into())),
            );
            obj.define(
                "positionAlign".to_string(),
                Property::data(Value::String("auto".into())),
            );
            obj.define("size".to_string(), Property::data(Value::Number(100.0)));
            obj.define(
                "align".to_string(),
                Property::data(Value::String("center".into())),
            );
        }
        cue
    }

    pub(super) fn call_text_track(
        &mut self,
        member: TextTrackMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        use TextTrackMember::*;
        let Value::Object(obj) = &this else {
            return Err(self.type_error("Illegal invocation"));
        };
        match member {
            ListLength | ListGetTrackById | ListValues => {
                let Some(node) = (match obj.borrow().class {
                    ObjectClass::EventTarget(id) => self.media.track_lists.get(&id).copied(),
                    _ => None,
                }) else {
                    return Err(self.type_error("Illegal invocation"));
                };
                let tracks = self.collect_media_tracks(node);
                sync_indexed_properties(obj, &tracks);
                match member {
                    ListLength => Ok(Value::Number(tracks.len() as f64)),
                    ListGetTrackById => {
                        let target = match arguments.first() {
                            Some(v) => self.coerce_string(v.clone())?,
                            None => {
                                return Err(self.type_error(
                                    "Failed to execute 'getTrackById' on 'TextTrackList': 1 argument required, but only 0 present.",
                                ));
                            }
                        };
                        for track in tracks {
                            let id = self.get_property(&Value::Object(track.clone()), "id")?;
                            if self.coerce_string(id)? == target {
                                return Ok(Value::Object(track));
                            }
                        }
                        Ok(Value::Null)
                    }
                    ListValues => {
                        let list = Self::new_array(tracks.into_iter().map(Value::Object).collect());
                        let values = self.get_property(&list, "values")?;
                        self.call_function(values, list, Vec::new())
                    }
                    _ => unreachable!(),
                }
            }
            TrackModeGet | TrackModeSet | TrackCues | TrackActiveCues | TrackAddCue
            | TrackRemoveCue => {
                let ObjectClass::EventTarget(track_id) = obj.borrow().class else {
                    return Err(self.type_error("Illegal invocation"));
                };
                if !self.media.tracks.contains_key(&track_id) {
                    return Err(self.type_error("Illegal invocation"));
                }
                match member {
                    TrackModeGet => {
                        let data = &self.media.tracks[&track_id];
                        Ok(Value::String(data.mode.clone().into()))
                    }
                    TrackModeSet => {
                        let mode = self.coerce_string(
                            arguments.first().cloned().unwrap_or(Value::Undefined),
                        )?;
                        if matches!(mode.as_str(), "disabled" | "hidden" | "showing")
                            && let Some(data) = self.media.tracks.get_mut(&track_id)
                        {
                            data.mode = mode;
                            data.checked_at = f64::NAN;
                            let element = self
                                .media
                                .track_elements
                                .iter()
                                .find(|(_, track)| ObjectHandle::ptr_eq(track, obj))
                                .map(|(&node, _)| node);
                            if let Some(node) = element {
                                self.start_track_load(node);
                            }
                        }
                        Ok(Value::Undefined)
                    }
                    TrackCues => {
                        let data = &self.media.tracks[&track_id];
                        if data.mode == "disabled" {
                            Ok(Value::Null)
                        } else {
                            Ok(Value::Object(data.cue_list.clone()))
                        }
                    }
                    TrackActiveCues => {
                        let (mode, media_node, cues, active_list) = {
                            let data = &self.media.tracks[&track_id];
                            (
                                data.mode.clone(),
                                data.media_node,
                                data.cues.clone(),
                                data.active_cue_list.clone(),
                            )
                        };
                        if mode == "disabled" {
                            return Ok(Value::Null);
                        }
                        let now = self.clock;
                        let current_time = media_node
                            .and_then(|n| self.media.elements.get(&n))
                            .map_or(0.0, |el| el.current_time(now));
                        let mut active = Vec::new();
                        for cue in cues {
                            let start =
                                self.get_property(&Value::Object(cue.clone()), "startTime")?;
                            let end = self.get_property(&Value::Object(cue.clone()), "endTime")?;
                            if let (Value::Number(s), Value::Number(e)) = (start, end)
                                && s <= current_time
                                && current_time < e
                            {
                                active.push(cue);
                            }
                        }
                        sync_indexed_properties(&active_list, &active);
                        Ok(Value::Object(active_list))
                    }
                    TrackAddCue => {
                        let Some(Value::Object(cue)) = arguments.first().cloned() else {
                            return Err(self.type_error(
                                "Failed to execute 'addCue' on 'TextTrack': parameter 1 is not of type 'TextTrackCue'.",
                            ));
                        };
                        let data = self.media.tracks.get_mut(&track_id).expect("checked");
                        if !data.cues.iter().any(|c| ObjectHandle::ptr_eq(c, &cue)) {
                            data.cues.push(cue);
                            data.checked_at = f64::NAN;
                            sync_indexed_properties(&data.cue_list, &data.cues);
                        }
                        Ok(Value::Undefined)
                    }
                    TrackRemoveCue => {
                        let Some(Value::Object(cue)) = arguments.first().cloned() else {
                            return Err(self.type_error(
                                "Failed to execute 'removeCue' on 'TextTrack': parameter 1 is not of type 'TextTrackCue'.",
                            ));
                        };
                        let data = self.media.tracks.get_mut(&track_id).expect("checked");
                        if let Some(pos) =
                            data.cues.iter().position(|c| ObjectHandle::ptr_eq(c, &cue))
                        {
                            data.cues.remove(pos);
                            data.checked_at = f64::NAN;
                            sync_indexed_properties(&data.cue_list, &data.cues);
                            Ok(Value::Undefined)
                        } else {
                            Err(self.throw_value(dom_exception(
                                "NotFoundError",
                                "Failed to execute 'removeCue' on 'TextTrack': The cue was not found in this text track.",
                            )))
                        }
                    }
                    _ => unreachable!(),
                }
            }
            CueListLength | CueListGetCueById | CueListValues => {
                let cues = self.find_cue_list_cues(obj)?;
                match member {
                    CueListLength => Ok(Value::Number(cues.len() as f64)),
                    CueListGetCueById => {
                        let target = match arguments.first() {
                            Some(v) => self.coerce_string(v.clone())?,
                            None => {
                                return Err(self.type_error(
                                    "Failed to execute 'getCueById' on 'TextTrackCueList': 1 argument required, but only 0 present.",
                                ));
                            }
                        };
                        if !target.is_empty() {
                            for cue in cues {
                                let id = self.get_property(&Value::Object(cue.clone()), "id")?;
                                if self.coerce_string(id)? == target {
                                    return Ok(Value::Object(cue));
                                }
                            }
                        }
                        Ok(Value::Null)
                    }
                    CueListValues => {
                        let list = Self::new_array(cues.into_iter().map(Value::Object).collect());
                        let values = self.get_property(&list, "values")?;
                        self.call_function(values, list, Vec::new())
                    }
                    _ => unreachable!(),
                }
            }
            CueAsHtml => {
                let text = self.get_property(&Value::Object(obj.clone()), "text")?;
                let text = self.coerce_string(text)?;
                let fragment = self.document.borrow_mut().create_fragment();
                self.append_cue_markup(fragment, vtt::markup(&text));
                Ok(self.node_value(fragment))
            }
        }
    }

    fn append_cue_markup(&mut self, parent: NodeId, markup: Vec<vtt::Markup>) {
        for part in markup {
            let mut document = self.document.borrow_mut();
            let (node, children) = match part {
                vtt::Markup::Text(text) => (document.create_text(text), Vec::new()),
                vtt::Markup::Element {
                    name,
                    class,
                    title,
                    lang,
                    children,
                } => {
                    let node = document.create_element(name);
                    for (attribute, value) in [
                        ("class", Some(class).filter(|c| !c.is_empty())),
                        ("title", title),
                        ("lang", lang),
                    ] {
                        if let Some(value) = value {
                            document.set_attribute(node, attribute, value);
                        }
                    }
                    (node, children)
                }
            };
            document
                .append_child(parent, node)
                .expect("a new node fits a fresh fragment or element");
            drop(document);
            self.append_cue_markup(node, children);
        }
    }

    fn find_cue_list_cues(
        &mut self,
        cue_list: &ObjectHandle,
    ) -> Result<Vec<ObjectHandle>, ScriptError> {
        let now = self.clock;
        for data in self.media.tracks.values() {
            if ObjectHandle::ptr_eq(&data.cue_list, cue_list) {
                return Ok(data.cues.clone());
            }
            if ObjectHandle::ptr_eq(&data.active_cue_list, cue_list) {
                let current_time = data
                    .media_node
                    .and_then(|n| self.media.elements.get(&n))
                    .map_or(0.0, |el| el.current_time(now));
                let mut active = Vec::new();
                for cue in &data.cues {
                    let cue_ref = cue.borrow();
                    if let (Some(Value::Number(s)), Some(Value::Number(e))) =
                        (cue_ref.get("startTime"), cue_ref.get("endTime"))
                        && *s <= current_time
                        && current_time < *e
                    {
                        active.push(cue.clone());
                    }
                }
                return Ok(active);
            }
        }
        Err(self.type_error("Illegal invocation"))
    }
}

fn sync_indexed_properties(object: &ObjectHandle, items: &[ObjectHandle]) {
    let mut obj = object.borrow_mut();
    let stale: Vec<String> = obj
        .keys()
        .filter(|key| key.parse::<usize>().is_ok_and(|idx| idx >= items.len()))
        .collect();
    for key in stale {
        obj.remove(&key);
    }
    for (idx, item) in items.iter().enumerate() {
        obj.define(
            idx.to_string(),
            Property {
                enumerable: true,
                ..Property::data(Value::Object(item.clone()))
            },
        );
    }
}

pub(super) fn create_text_tracks(
    build: &Builder,
    event_target: &ObjectHandle,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> TextTrackInterfaces {
    let native = |m| Native::TextTrack(m);
    let accessor =
        |proto: &ObjectHandle, name: &str, get: TextTrackMember, set: Option<TextTrackMember>| {
            let getter = Value::Object(build.function(native(get), &format!("get {name}"), 0));
            let setter =
                set.map(|m| Value::Object(build.function(native(m), &format!("set {name}"), 1)));
            proto.borrow_mut().define(
                name.to_string(),
                Property {
                    slot: Slot::accessor(Some(getter), setter),
                    enumerable: true,
                    writable: false,
                    configurable: true,
                },
            );
        };
    let method = |proto: &ObjectHandle, name: &str, member: TextTrackMember, len: u32| {
        let func = build.function(native(member), name, len);
        proto.borrow_mut().define(
            name.to_string(),
            Property {
                enumerable: true,
                ..Property::data(Value::Object(func))
            },
        );
    };
    let tag = |proto: &ObjectHandle, name: &str| {
        proto.borrow_mut().define(
            symbol_key!(toStringTag).to_string(),
            Property::hidden(Value::String(name.into())),
        );
    };

    let text_track_list = new_object(JsObject::with_prototype(
        Some(event_target.clone()),
        ObjectClass::Ordinary,
    ));
    accessor(
        &text_track_list,
        "length",
        TextTrackMember::ListLength,
        None,
    );
    method(
        &text_track_list,
        "getTrackById",
        TextTrackMember::ListGetTrackById,
        1,
    );
    let list_values = build.function(native(TextTrackMember::ListValues), "values", 0);
    for key in ["values", symbol_key!(iterator)] {
        text_track_list.borrow_mut().define(
            key.to_string(),
            Property::hidden(Value::Object(list_values.clone())),
        );
    }
    tag(&text_track_list, "TextTrackList");
    let list_ctor = build.constructor(
        Native::IllegalConstructor,
        "TextTrackList",
        0,
        &text_track_list,
    );
    globals.push(("TextTrackList", Value::Object(list_ctor)));

    let text_track = new_object(JsObject::with_prototype(
        Some(event_target.clone()),
        ObjectClass::Ordinary,
    ));
    accessor(
        &text_track,
        "mode",
        TextTrackMember::TrackModeGet,
        Some(TextTrackMember::TrackModeSet),
    );
    accessor(&text_track, "cues", TextTrackMember::TrackCues, None);
    accessor(
        &text_track,
        "activeCues",
        TextTrackMember::TrackActiveCues,
        None,
    );
    method(&text_track, "addCue", TextTrackMember::TrackAddCue, 1);
    method(&text_track, "removeCue", TextTrackMember::TrackRemoveCue, 1);
    tag(&text_track, "TextTrack");
    let track_ctor = build.constructor(Native::IllegalConstructor, "TextTrack", 0, &text_track);
    globals.push(("TextTrack", Value::Object(track_ctor)));

    let text_track_cue_list = new_object(JsObject::with_prototype(
        Some(object_prototype.clone()),
        ObjectClass::Ordinary,
    ));
    accessor(
        &text_track_cue_list,
        "length",
        TextTrackMember::CueListLength,
        None,
    );
    method(
        &text_track_cue_list,
        "getCueById",
        TextTrackMember::CueListGetCueById,
        1,
    );
    let cue_values = build.function(native(TextTrackMember::CueListValues), "values", 0);
    for key in ["values", symbol_key!(iterator)] {
        text_track_cue_list.borrow_mut().define(
            key.to_string(),
            Property::hidden(Value::Object(cue_values.clone())),
        );
    }
    tag(&text_track_cue_list, "TextTrackCueList");
    let cue_list_ctor = build.constructor(
        Native::IllegalConstructor,
        "TextTrackCueList",
        0,
        &text_track_cue_list,
    );
    globals.push(("TextTrackCueList", Value::Object(cue_list_ctor)));

    let text_track_cue = new_object(JsObject::with_prototype(
        Some(event_target.clone()),
        ObjectClass::Ordinary,
    ));
    tag(&text_track_cue, "TextTrackCue");
    let cue_ctor = build.constructor(
        Native::IllegalConstructor,
        "TextTrackCue",
        0,
        &text_track_cue,
    );
    globals.push(("TextTrackCue", Value::Object(cue_ctor)));

    let vtt_cue = new_object(JsObject::with_prototype(
        Some(text_track_cue.clone()),
        ObjectClass::Ordinary,
    ));
    tag(&vtt_cue, "VTTCue");
    method(&vtt_cue, "getCueAsHTML", TextTrackMember::CueAsHtml, 0);
    let vtt_ctor = build.constructor(Native::VttCueConstructor, "VTTCue", 3, &vtt_cue);
    globals.push(("VTTCue", Value::Object(vtt_ctor)));

    TextTrackInterfaces {
        text_track_list,
        text_track,
        text_track_cue_list,
        vtt_cue,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sound::{AudioChunk, AudioInfo, AudioReader};
    use crate::video::{VideoFrame, VideoReader};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn only_the_requesting_video_can_cancel_a_queued_frame_callback() {
        let document = Document::parse("<video id=a></video><video id=b></video>").unwrap();
        let node = document.find_element_by_id("a").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .execute(
                r#"
            const seen = [];
            const a = document.getElementById("a");
            const b = document.getElementById("b");
            const first = a.requestVideoFrameCallback(() => seen.push("first"));
            const second = a.requestVideoFrameCallback(() => seen.push("second"));
        "#,
            )
            .unwrap();
        runtime.run_video_frame_callbacks(node);
        runtime
            .execute(
                r#"
            clearTimeout(first);
            b.cancelVideoFrameCallback(first);
            a.cancelVideoFrameCallback(2 ** 32 + second);
        "#,
            )
            .unwrap();
        runtime.advance_time(16).unwrap();
        assert_eq!(runtime.evaluate_script("seen.join()").unwrap(), "first");
    }

    struct ChurnDecoder {
        active_video: Arc<AtomicUsize>,
        video_opens: Arc<AtomicUsize>,
        audio_opens: Arc<AtomicUsize>,
    }

    struct ChurnVideo {
        active: Arc<AtomicUsize>,
        index: usize,
    }

    impl Drop for ChurnVideo {
        fn drop(&mut self) {
            self.active.fetch_sub(1, Ordering::Relaxed);
        }
    }

    impl VideoReader for ChurnVideo {
        fn info(&self) -> MediaInfo {
            MediaInfo {
                duration: 1.0,
                width: 4,
                height: 4,
            }
        }

        fn seek(&mut self, seconds: f64) -> Result<(), String> {
            self.index = ((seconds * 60.0).floor().max(0.0) as usize).min(60);
            Ok(())
        }

        fn read(&mut self) -> Result<Option<VideoFrame>, String> {
            if self.index >= 60 {
                return Ok(None);
            }
            let time = self.index as f64 / 60.0;
            self.index += 1;
            Ok(Some(VideoFrame {
                time,
                width: 4,
                height: 4,
                bgra: vec![255; 64],
                surface: None,
            }))
        }
    }

    struct ChurnAudio(bool);

    impl AudioReader for ChurnAudio {
        fn info(&self) -> AudioInfo {
            AudioInfo {
                rate: 48_000,
                channels: 1,
                duration: 1.0,
            }
        }

        fn seek(&mut self, _seconds: f64) -> Result<(), String> {
            self.0 = false;
            Ok(())
        }

        fn read(&mut self) -> Result<Option<AudioChunk>, String> {
            if self.0 {
                return Ok(None);
            }
            self.0 = true;
            Ok(Some(AudioChunk {
                time: 0.0,
                samples: vec![0.0; 480],
            }))
        }
    }

    impl MediaDecoder for ChurnDecoder {
        fn can_play(&self, mime: &str) -> &'static str {
            match mime {
                "video/mp4" | "audio/mp4" | "video/webm" => "maybe",
                _ => "",
            }
        }

        fn open(&self, _source: &MediaSource) -> Result<Box<dyn VideoReader>, String> {
            self.video_opens.fetch_add(1, Ordering::Relaxed);
            self.active_video.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(ChurnVideo {
                active: self.active_video.clone(),
                index: 0,
            }))
        }

        fn open_audio(&self, _source: &MediaSource) -> Result<Box<dyn AudioReader>, String> {
            self.audio_opens.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(ChurnAudio(false)))
        }
    }

    fn pump_until(runtime: &mut ScriptRuntime, mut done: impl FnMut(&mut ScriptRuntime) -> bool) {
        // tolerate below-normal parallel load without starving worker decode threads
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut spins = 0u32;
        while !done(runtime) {
            runtime.pump().expect("pump runtime");
            runtime.advance_time(16).expect("advance runtime clock");
            if done(runtime) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out pumping media"
            );
            spins = spins.saturating_add(1);
            if spins < 16 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }

    // ten frames a second, of which only as many decode as the gate lets through
    #[derive(Clone, Default)]
    struct Gate(Arc<(std::sync::Mutex<Option<usize>>, std::sync::Condvar)>);

    impl Gate {
        fn allow(&self, frames: Option<usize>) {
            *self.0.0.lock().unwrap() = frames;
            self.0.1.notify_all();
        }

        fn pass(&self) {
            let waiting = self.0.0.lock().unwrap();
            let mut left = self
                .0
                .1
                .wait_while(waiting, |left| *left == Some(0))
                .unwrap();
            *left = left.map(|left| left - 1);
        }
    }

    struct GatedVideo(Gate, usize);

    fn gated_frame(time: f64) -> VideoFrame {
        VideoFrame {
            time,
            width: 4,
            height: 4,
            bgra: vec![255; 64],
            surface: None,
        }
    }

    impl VideoReader for GatedVideo {
        fn info(&self) -> MediaInfo {
            MediaInfo {
                duration: 1.0,
                width: 4,
                height: 4,
            }
        }

        fn seek(&mut self, seconds: f64) -> Result<(), String> {
            self.1 = (seconds * 10.0) as usize;
            Ok(())
        }

        fn read(&mut self) -> Result<Option<VideoFrame>, String> {
            if self.1 == 10 {
                return Ok(None);
            }
            self.0.pass();
            self.1 += 1;
            Ok(Some(gated_frame((self.1 - 1) as f64 / 10.0)))
        }
    }

    impl crate::video::VideoPacketDecoder for Gate {
        fn decode(
            &mut self,
            chunk: &crate::video::EncodedVideoChunk,
        ) -> Result<Vec<crate::video::DecodedVideoFrame>, String> {
            self.pass();
            Ok(vec![crate::video::DecodedVideoFrame {
                timestamp_us: chunk.timestamp_us,
                duration_us: chunk.duration_us,
                frame: gated_frame(chunk.timestamp_us as f64 / 1e6),
            }])
        }

        fn flush(&mut self) -> Result<Vec<crate::video::DecodedVideoFrame>, String> {
            Ok(Vec::new())
        }

        fn reset(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    impl MediaDecoder for Gate {
        fn can_play(&self, mime: &str) -> &'static str {
            if mime.starts_with("video/mp4") {
                "probably"
            } else {
                ""
            }
        }

        fn open(&self, _source: &MediaSource) -> Result<Box<dyn VideoReader>, String> {
            Ok(Box::new(GatedVideo(self.clone(), 0)))
        }

        fn open_video_decoder(
            &self,
            _config: &crate::video::VideoDecoderConfig,
        ) -> Result<Box<dyn crate::video::VideoPacketDecoder>, String> {
            Ok(Box::new(self.clone()))
        }
    }

    fn gated_page(script: &str) -> (ScriptRuntime, NodeId, Gate) {
        let document = Document::parse("<video id=v muted></video>").unwrap();
        let node = document.find_element_by_id("v").unwrap();
        let mut resources = ResourceBundle::default();
        resources
            .insert("/clip.mp4", "video/mp4", b"clip".to_vec())
            .unwrap();
        let base = AppUrl::parse("https://app.ceri.invalid/").unwrap();
        let mut rt =
            ScriptRuntime::with_resources(Rc::new(RefCell::new(document)), resources, base);
        let gate = Gate::default();
        rt.set_media_decoder(Some(Arc::new(gate.clone())), None);
        rt.execute(
            "const seen = [], v = document.getElementById('v');
            for (const name of ['loadeddata', 'seeked', 'ended'])
                v.addEventListener(name, () => seen.push(name));",
        )
        .unwrap();
        rt.execute(script).unwrap();
        (rt, node, gate)
    }

    fn seen(rt: &mut ScriptRuntime) -> String {
        rt.evaluate_script("seen.join()").unwrap()
    }

    // lets the page's clock run far past what the decoder was allowed to deliver
    fn run_ahead(rt: &mut ScriptRuntime) {
        for _ in 0..200 {
            rt.pump().unwrap();
            rt.advance_time(16).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn a_video_ends_once_its_last_frame_shows_however_late_it_decodes() {
        let (mut rt, node, gate) = gated_page("v.src = '/clip.mp4'");
        pump_until(&mut rt, |rt| seen(rt) == "loadeddata");
        gate.allow(Some(0));
        rt.execute("v.play()").unwrap();
        run_ahead(&mut rt);
        assert_eq!(rt.evaluate_script("v.currentTime").unwrap(), "1");
        assert!(rt.media.elements[&node].frame_time < 0.8);
        assert_eq!(seen(&mut rt), "loadeddata");
        assert_eq!(rt.evaluate_script("v.ended || v.paused").unwrap(), "false");
        gate.allow(None);
        pump_until(&mut rt, |rt| seen(rt) == "loadeddata,ended");
        assert_eq!(rt.media.elements[&node].frame_time, 0.9);
    }

    #[test]
    fn a_seek_past_the_buffer_lands_on_its_own_frame_and_not_on_the_last_one_decoded() {
        let bytes = include_bytes!("../../../tests/fixtures/fragmented.mp4");
        let (mut rt, node, gate) = gated_page(&format!(
            "const bytes = new Uint8Array({bytes:?}), source = new MediaSource();
            let buffer;
            source.onsourceopen = () => {{
                buffer = source.addSourceBuffer('video/mp4; codecs=\"avc1.42C00A\"');
                buffer.appendBuffer(bytes.subarray(0, 1857));
            }};
            v.src = URL.createObjectURL(source);"
        ));
        pump_until(&mut rt, |rt| seen(rt) == "loadeddata");
        rt.execute("v.currentTime = 0.65").unwrap();
        run_ahead(&mut rt);
        assert_eq!(seen(&mut rt), "loadeddata");
        gate.allow(Some(1));
        rt.execute("buffer.appendBuffer(bytes.subarray(1857))")
            .unwrap();
        run_ahead(&mut rt);
        assert_eq!(seen(&mut rt), "loadeddata");
        gate.allow(None);
        pump_until(&mut rt, |rt| seen(rt) == "loadeddata,seeked");
        let shown = rt.media.elements[&node].frame_time;
        assert!((shown - 0.6).abs() < 0.01, "{shown}");
    }

    fn silent_clip() -> Vec<u8> {
        let mut wave = MediaSource::wav_muxer(8_000, 1, false).unwrap();
        wave.write_interleaved_f32(&[0.0; 800]).unwrap();
        wave.finish().unwrap()
    }

    fn audio_page(markup: &str) -> ScriptRuntime {
        let document = Document::parse(markup).expect("audio page");
        let mut resources = ResourceBundle::default();
        resources
            .insert("/clip.wav", "audio/wav", silent_clip())
            .unwrap();
        resources
            .insert("/bad.wav", "audio/wav", b"broken".to_vec())
            .unwrap();
        let base = AppUrl::parse("https://app.ceri.invalid/").unwrap();
        ScriptRuntime::with_resources(Rc::new(RefCell::new(document)), resources, base)
    }

    fn stream_page() -> ScriptRuntime {
        let mut rt = audio_page(r#"<video id="v" muted></video>"#);
        rt.set_media_decoder(
            Some(Arc::new(ChurnDecoder {
                active_video: Arc::default(),
                video_opens: Arc::default(),
                audio_opens: Arc::default(),
            })),
            None,
        );
        rt
    }

    #[derive(Clone)]
    struct PlaylistProvider {
        page: std::thread::ThreadId,
        paths: Arc<std::sync::Mutex<Vec<String>>>,
    }

    const LIVE_PLAYLIST: &[u8] =
        b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"init\"\n#EXTINF:0.4,\none";

    impl ResourceProvider for PlaylistProvider {
        fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
            Some(Arc::new(self.clone()))
        }

        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            assert_ne!(self.page, std::thread::current().id(), "{}", url.path());
            self.paths.lock().unwrap().push(url.path().to_string());
            let bytes = include_bytes!("../../../tests/fixtures/fragmented.mp4");
            let (mime, data): (&str, &[u8]) = match url.path() {
                "/live" => ("application/vnd.apple.mpegurl", LIVE_PLAYLIST),
                "/list" => ("application/vnd.apple.mpegurl", b"#EXTM3U\n#EXT-X-MAP:URI=\"init\"\n#EXTINF:0.4,\none\n#EXTINF:0.4,\ntwo\n#EXTINF:0.2,\nthree\n#EXT-X-ENDLIST"),
                "/init" => ("video/mp4", &bytes[..742]),
                "/one" => ("video/mp4", &bytes[742..1857]),
                "/two" => ("video/mp4", &bytes[1857..2367]),
                "/three" => ("video/mp4", &bytes[2367..]),
                _ => return Ok(None),
            };
            Ok(Some(Resource::new(mime, data.to_vec())))
        }
    }

    // four seconds of silence in 3 MB, sent in ranges and only as far as the gate is open
    #[derive(Clone)]
    struct LongFile {
        body: Arc<Vec<u8>>,
        asked: Arc<std::sync::Mutex<Vec<String>>>,
        open_to: Arc<AtomicUsize>,
        ranges: bool,
        // where the server sends those who ask for any piece but the first
        rest: Option<&'static str>,
    }

    impl ResourceProvider for LongFile {
        fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
            Some(Arc::new(self.clone()))
        }

        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            let range = request.headers().get("range").cloned().unwrap_or_default();
            self.asked.lock().unwrap().push(range.clone());
            let span = range
                .strip_prefix("bytes=")
                .and_then(|span| span.split_once('-'))
                .filter(|_| self.ranges);
            let Some((start, end)) = span else {
                return ResourceResponse::new(
                    200,
                    "audio/wav",
                    BTreeMap::new(),
                    self.body.to_vec(),
                )
                .map(Some);
            };
            let start: usize = start.parse().unwrap();
            let end = (end.parse::<usize>().unwrap() + 1).min(self.body.len());
            if let Some(rest) = self
                .rest
                .filter(|rest| start > 0 && request.url().to_string() != *rest)
            {
                let headers = BTreeMap::from([("location".to_string(), rest.to_string())]);
                return ResourceResponse::new(302, "text/plain", headers, Vec::new()).map(Some);
            }
            while start >= self.open_to.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let sent = format!("bytes {start}-{}/{}", end - 1, self.body.len());
            let headers = BTreeMap::from([("content-range".to_string(), sent)]);
            ResourceResponse::new(206, "audio/wav", headers, &self.body[start..end]).map(Some)
        }
    }

    // the page's clock keeps the time that sound without speakers goes by
    fn play_until(rt: &mut ScriptRuntime, script: &str) {
        let start = std::time::Instant::now();
        let mut told = 0;
        while rt.evaluate_script(script).as_deref() != Ok("true") {
            let now = start.elapsed().as_millis() as u64;
            assert!(now < 15_000, "timed out waiting for {script}");
            rt.pump().unwrap();
            rt.advance_time(now - told).unwrap();
            told = now;
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
    }

    fn long_page(ranges: bool, rest: Option<&'static str>) -> (ScriptRuntime, LongFile) {
        let mut wave = MediaSource::wav_muxer(48_000, 8, false).unwrap();
        wave.write_interleaved_i16(&vec![0; 48_000 * 8 * 4])
            .unwrap();
        let file = LongFile {
            body: Arc::new(wave.finish().unwrap()),
            asked: Arc::default(),
            open_to: Arc::new(AtomicUsize::new(2 * remote::PIECE)),
            ranges,
            rest,
        };
        let mut rt = audio_page("<audio id=a muted preload=auto></audio>");
        let page = AppUrl::parse_web("https://media.test/").unwrap();
        *rt.location.borrow_mut() = page.clone();
        rt.base_url = Some(page);
        rt.set_web_policy(crate::navigation::isolation::PagePolicy::default(), true);
        rt.resource_provider = Some(Rc::new(file.clone()));
        rt.execute("const a = document.getElementById('a'); a.src = '/long.wav'; a.play()")
            .unwrap();
        (rt, file)
    }

    #[test]
    fn a_long_file_plays_from_its_first_pieces_and_waits_for_the_part_it_seeks_to() {
        let (mut rt, file) = long_page(true, None);
        play_until(&mut rt, "a.currentTime > 0.2");
        let read = "a.duration + ',' + (a.buffered.end(0) < 2)";
        assert_eq!(rt.evaluate_script(read).as_deref(), Ok("4,true"));
        rt.execute("a.currentTime = 3").unwrap();
        play_until(&mut rt, "performance.now() > 700");
        let read = "a.seeking + ',' + a.currentTime";
        assert_eq!(rt.evaluate_script(read).as_deref(), Ok("true,3"));
        file.open_to.store(usize::MAX, Ordering::Relaxed);
        play_until(&mut rt, "a.currentTime > 3.2");
        assert_eq!(file.asked.lock().unwrap()[0], "bytes=0-524287");
    }

    #[test]
    fn a_file_whose_part_does_not_come_holds_the_clock() {
        let (mut rt, file) = long_page(true, None);
        play_until(&mut rt, "a.readyState === 2 && !a.paused");
        let at: f64 = rt
            .evaluate_script("a.currentTime")
            .unwrap()
            .parse()
            .unwrap();
        // two pieces hold just under 1.4 seconds
        assert!((1.1..1.4).contains(&at), "{at}");
        rt.execute("var then = performance.now()").unwrap();
        play_until(&mut rt, "performance.now() > then + 300");
        let still = rt.evaluate_script("a.currentTime").unwrap();
        assert_eq!(still.parse::<f64>(), Ok(at));
        file.open_to.store(usize::MAX, Ordering::Relaxed);
        play_until(&mut rt, "a.currentTime > 1.6");
    }

    #[test]
    fn a_piece_that_came_by_way_of_another_site_does_not_pass_for_the_pages_own() {
        for (rest, plays) in [
            ("https://media.test/2.wav", true),
            ("https://other.test/2.wav", false),
        ] {
            let (mut rt, file) = long_page(true, Some(rest));
            file.open_to.store(usize::MAX, Ordering::Relaxed);
            play_until(&mut rt, "a.currentTime > 0.8 || !!a.error");
            let outcome = "a.error ? 'error ' + a.error.code : 'plays'";
            let outcome = rt.evaluate_script(outcome).unwrap();
            assert_eq!(outcome, if plays { "plays" } else { "error 2" }, "{rest}");
        }
    }

    #[test]
    fn a_server_without_ranges_sends_the_whole_file_once() {
        let (mut rt, file) = long_page(false, None);
        play_until(&mut rt, "a.currentTime > 0.2");
        assert_eq!(rt.evaluate_script("a.buffered.end(0)").as_deref(), Ok("4"));
        assert_eq!(file.asked.lock().unwrap().len(), 1);
    }

    fn playlist_page() -> (ScriptRuntime, NodeId, PlaylistProvider) {
        let mut rt = stream_page();
        let page = AppUrl::parse_web("https://media.test/").unwrap();
        *rt.location.borrow_mut() = page.clone();
        rt.base_url = Some(page);
        rt.set_web_policy(crate::navigation::isolation::PagePolicy::default(), true);
        let provider = PlaylistProvider {
            page: std::thread::current().id(),
            paths: Arc::default(),
        };
        rt.resource_provider = Some(Rc::new(provider.clone()));
        let node = rt.document.borrow().find_element_by_id("v").unwrap();
        rt.load_media(node);
        (rt, node, provider)
    }

    fn finish_requests(rt: &mut ScriptRuntime) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !rt.apart.is_empty() {
            assert!(std::time::Instant::now() < deadline);
            if rt.pump_apart().unwrap() == 0 {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }

    #[test]
    fn playlist_requests_leave_the_page_thread_and_keep_the_last_complete_window() {
        let (mut rt, node, provider) = playlist_page();
        rt.open_playlist(
            node,
            "https://media.test/master".into(),
            MediaBytes::Static(b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=200000\nlist"),
            true,
        );
        finish_requests(&mut rt);
        for end in [0.4, 0.8] {
            rt.pump_playlist(node, true);
            let element = &rt.media.elements[&node];
            assert!(element.loading_playlist.is_some());
            assert_eq!(element.seek_window(), (0.0, 1.0));
            assert_eq!(element.window().unwrap().buffered, &[(0.0, end)]);
            finish_requests(&mut rt);
        }
        let window = rt.media.elements[&node].window().unwrap();
        assert!(window.ended);
        assert_eq!(window.buffered, &[(0.0, 1.0)]);
        assert_eq!(
            &*provider.paths.lock().unwrap(),
            &["/list", "/init", "/one", "/two", "/three"]
        );
    }

    #[test]
    fn a_playlists_parts_from_another_origin_make_its_sound_unreadable() {
        for (host, unreadable) in [("media.test", false), ("other.test", true)] {
            let (mut rt, node, _) = playlist_page();
            let playlist = format!(
                "#EXTM3U\n#EXT-X-MAP:URI=\"https://{host}/init\"\n#EXTINF:0.4,\n\
                 https://{host}/one\n#EXT-X-ENDLIST"
            );
            rt.open_playlist(
                node,
                "https://media.test/list".into(),
                MediaBytes::Static(playlist.leak().as_bytes()),
                true,
            );
            finish_requests(&mut rt);
            let element = &rt.media.elements[&node];
            assert_eq!(element.window().unwrap().buffered, &[(0.0, 0.4)]);
            assert_eq!(element.unreadable, unreadable, "{host}");
        }
    }

    #[test]
    fn playlist_restart_respects_a_new_seek_while_the_segment_is_in_flight() {
        let (mut rt, node, _) = playlist_page();
        rt.open_playlist(node, "https://media.test/list".into(),
            MediaBytes::Static(b"#EXTM3U\n#EXT-X-MAP:URI=\"init\"\n#EXTINF:0.4,\none\n#EXT-X-DISCONTINUITY\n#EXTINF:0.4,\none\n#EXT-X-ENDLIST"), true);
        finish_requests(&mut rt);
        rt.media.elements.get_mut(&node).unwrap().begin_seek(0, 0.6);
        rt.pump_playlist(node, true);
        assert!(rt.media.elements[&node].loading_playlist.is_some());
        rt.media.elements.get_mut(&node).unwrap().begin_seek(0, 0.1);
        finish_requests(&mut rt);
        let element = &rt.media.elements[&node];
        assert_eq!(element.current_time(0), 0.1);
        assert_eq!(element.window().unwrap().buffered, &[(0.0, 0.4)]);
    }

    #[test]
    fn playlist_readers_reopen_after_reattaching_during_a_live_reload() {
        let (mut rt, node, _) = playlist_page();
        rt.open_playlist(
            node,
            "https://media.test/live".into(),
            MediaBytes::Static(LIVE_PLAYLIST),
            true,
        );
        finish_requests(&mut rt);
        rt.clock = 1000;
        rt.pump_playlist(node, true);
        assert!(rt.media.elements[&node].loading_playlist.is_some());
        rt.media
            .elements
            .get_mut(&node)
            .unwrap()
            .advance(1000, false, false, false);
        rt.wake_media(node);
        assert!(rt.media.elements[&node].dormant);
        finish_requests(&mut rt);
        rt.wake_media(node);
        assert!(rt.media.elements[&node].track.is_some());
    }

    #[test]
    fn playlist_failure_forgets_the_outstanding_part() {
        let (mut rt, node, _) = playlist_page();
        rt.open_playlist(
            node,
            "https://media.test/list".into(),
            MediaBytes::Static(
                b"#EXTM3U\n#EXT-X-MAP:URI=\"init\"\n#EXTINF:0.4,\none\n#EXT-X-ENDLIST",
            ),
            true,
        );
        assert_eq!(rt.apart.len(), 1);
        rt.fail_media(node);
        assert!(rt.apart.is_empty());
    }

    #[derive(Default)]
    struct MediaRequests(RefCell<Vec<String>>);

    impl ResourceProvider for MediaRequests {
        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            self.0.borrow_mut().push(url.path().to_string());
            Ok(Some(Resource::new("audio/wav", silent_clip())))
        }
    }

    fn preload_page(markup: &str) -> (ScriptRuntime, Rc<MediaRequests>) {
        let requests = Rc::new(MediaRequests::default());
        let mut rt = ScriptRuntime::with_context(
            Rc::new(RefCell::new(Document::parse(markup).unwrap())),
            Some(ResourceBundle::default()),
            Some(requests.clone()),
            Some(AppUrl::parse_web("https://media.test/").unwrap()),
            None,
            None,
            None,
        );
        rt.load_document_images();
        (rt, requests)
    }

    #[test]
    fn preload_none_waits_for_play_without_restarting_the_load() {
        let (mut rt, requests) =
            preload_page("<audio id=m muted preload=NoNe src=/clip.wav></audio>");
        rt.execute(
            r#"
            const m = document.getElementById('m');
            const events = [];
            m.onloadstart = () => events.push('start');
            m.onsuspend = () => events.push('suspend');
            m.pause();
            "#,
        )
        .unwrap();
        rt.advance_time(16).unwrap();
        assert!(requests.0.borrow().is_empty(), "{:?}", requests.0.borrow());
        assert_eq!(
            rt.evaluate_script(
                "[m.preload, m.networkState, m.readyState, m.currentSrc, m.paused, m.error, events].join('|')",
            )
            .as_deref(),
            Ok("none|1|0|https://media.test/clip.wav|true||start,suspend")
        );
        rt.execute("m.play().then(() => events.push('playing')); m.play()")
            .unwrap();
        pump_until(&mut rt, |rt| {
            rt.evaluate_script("events.includes('playing')").as_deref() == Ok("true")
        });
        assert_eq!(&*requests.0.borrow(), &["/clip.wav"]);
        assert_eq!(
            rt.evaluate_script("events.join(',')").as_deref(),
            Ok("start,suspend,playing")
        );
    }

    #[test]
    fn preload_changes_resume_the_selected_source_only_once() {
        let (mut rt, requests) = preload_page(
            r#"<video id=v muted preload=none>
                <source type="video/x-unknown" src="/skip">
                <source id=clip src="/chosen.wav">
            </video>"#,
        );
        rt.advance_time(16).unwrap();
        assert!(requests.0.borrow().is_empty());
        assert_eq!(
            rt.evaluate_script("const v = document.getElementById('v'); v.currentSrc")
                .as_deref(),
            Ok("https://media.test/chosen.wav")
        );
        rt.execute(
            r#"
            document.getElementById('clip').src = '/changed.wav';
            v.preload = 'METADATA';
            v.setAttribute('preload', 'auto');
            "#,
        )
        .unwrap();
        rt.advance_time(16).unwrap();
        assert_eq!(&*requests.0.borrow(), &["/chosen.wav"]);
        rt.execute("v.preload = 'none'; v.load()").unwrap();
        rt.advance_time(16).unwrap();
        assert_eq!(&*requests.0.borrow(), &["/chosen.wav"]);
        rt.execute("v.removeAttribute('preload')").unwrap();
        rt.advance_time(16).unwrap();
        assert_eq!(&*requests.0.borrow(), &["/chosen.wav", "/changed.wav"]);
    }

    #[test]
    fn preload_none_allows_autoplay_unless_paused() {
        let (mut rt, requests) = preload_page(
            r#"<audio muted preload=none autoplay src="/auto.wav"></audio>
            <audio id=paused muted preload=none autoplay src="/paused.wav"></audio>
            <audio id=later muted preload=none src="/later.wav"></audio>"#,
        );
        rt.execute("document.getElementById('paused').pause()")
            .unwrap();
        rt.advance_time(16).unwrap();
        assert_eq!(&*requests.0.borrow(), &["/auto.wav"]);
        rt.execute("document.getElementById('later').autoplay = true")
            .unwrap();
        rt.advance_time(16).unwrap();
        assert_eq!(&*requests.0.borrow(), &["/auto.wav", "/later.wav"]);
    }

    #[test]
    fn preload_resume_does_not_fetch_a_replaced_or_cancelled_url() {
        let (mut rt, requests) = preload_page("<audio id=m preload=none src=/old.wav></audio>");
        rt.advance_time(16).unwrap();
        rt.execute(
            r#"
            const m = document.getElementById('m');
            const events = [];
            m.onabort = () => events.push('abort');
            m.onemptied = () => events.push('emptied');
            m.onsuspend = () => events.push('suspend');
            m.play().catch(e => events.push(e.name));
            m.src = '/new.wav';
            "#,
        )
        .unwrap();
        rt.advance_time(16).unwrap();
        assert_eq!(
            rt.evaluate_script("events.join(',') + '|' + m.currentSrc")
                .as_deref(),
            Ok("AbortError,abort,emptied,suspend|https://media.test/new.wav")
        );
        rt.execute("m.preload = 'auto'; m.removeAttribute('src'); m.load()")
            .unwrap();
        rt.advance_time(16).unwrap();
        assert!(requests.0.borrow().is_empty());
        assert_eq!(
            rt.evaluate_script("m.networkState + '|' + m.currentSrc")
                .as_deref(),
            Ok("0|")
        );
    }

    #[test]
    fn preload_none_keeps_streams_and_media_source_urls_active() {
        let mut rt = stream_page();
        rt.execute(
            r#"
            const v = document.getElementById('v');
            const ms = new MediaSource();
            v.preload = 'none';
            v.src = URL.createObjectURL(ms);
            const live = document.createElement('video');
            live.preload = 'none';
            live.srcObject = document.createElement('canvas').captureStream();
            "#,
        )
        .unwrap();
        pump_until(&mut rt, |rt| {
            rt.evaluate_script("ms.readyState === 'open' && live.readyState > 0")
                .as_deref()
                == Ok("true")
        });
    }

    #[test]
    fn preload_reflects_known_values_and_preserves_the_attribute() {
        let mut rt = stream_page();
        assert_eq!(
            rt.evaluate_script(
                r#"
                const v = document.getElementById('v');
                const hints = [v.preload];
                for (const hint of ['nOnE', 'AUTO', '', 'invalid', 'METADATA', ' none ']) {
                    v.preload = hint;
                    hints.push(v.preload, v.getAttribute('preload'));
                }
                hints.join('|')
                "#,
            )
            .as_deref(),
            Ok(
                "metadata|none|nOnE|auto|AUTO|auto||metadata|invalid|metadata|METADATA|metadata| none "
            )
        );
    }

    #[test]
    fn media_source_buffers_append_abort_and_detach_independently() {
        let mut rt = stream_page();
        rt.execute(r#"
            const v = document.getElementById('v');
            const ms = new MediaSource();
            const list = ms.sourceBuffers, active = ms.activeSourceBuffers;
            const events = [];
            function check(f) { try { f(); } catch (e) { events.push(e.name); } }
            ms.onsourceopen = () => {
                const a = ms.addSourceBuffer('audio/mp4');
                const b = ms.addSourceBuffer('video/mp4');
                events.push(list !== active, list.length, list[0] === a, list[1] === b, active.length);
                check(() => ms.addSourceBuffer('video/mp4'));
                check(() => ms.addSourceBuffer('audio/mp4'));
                a.onabort = () => events.push('aborted');
                a.onupdate = () => events.push('stale');
                b.onupdate = () => events.push('video');
                b.onupdateend = () => events.push('done');
                a.appendBuffer(new Uint8Array(8));
                b.appendBuffer(new Uint8Array(0));
                events.push(a.updating, b.updating);
                ms.removeSourceBuffer(a);
                events.push(a.updating, b.updating, list.length, list[0] === b, list[1] === undefined);
                check(() => a.abort());
                check(() => ms.endOfStream());
                check(() => { ms.duration = 2; });
            };
            v.src = URL.createObjectURL(ms);
        "#).unwrap();
        pump_until(&mut rt, |rt| {
            rt.evaluate_script("events.includes('done')").as_deref() == Ok("true")
        });
        assert_eq!(
            rt.evaluate_script("events.join(',')").as_deref(),
            Ok(concat!(
                "true,2,true,true,0,QuotaExceededError,QuotaExceededError,true,true,false,true,1,true,true,",
                "InvalidStateError,InvalidStateError,InvalidStateError,aborted,video,done"
            ))
        );
        rt.execute(
            r#"
            const b = list[0];
            ms.addSourceBuffer('audio/mp4');
            b.appendBuffer(new Uint8Array(8));
            v.removeAttribute('src');
            v.load();
        "#,
        )
        .unwrap();
        rt.pump().unwrap();
        assert_eq!(
            rt.evaluate_script(
                "[ms.readyState, list.length, active.length, b.updating, v.error].join(',')"
            )
            .as_deref(),
            Ok("closed,0,0,false,")
        );
    }

    #[test]
    fn source_buffers_keep_their_offset_mode_window_and_type() {
        let mut rt = stream_page();
        rt.execute(
            r#"
            const v = document.getElementById('v'), ms = new MediaSource(), events = [];
            let done = false;
            function check(f) { try { f(); events.push('ok'); } catch (e) { events.push(e.name); } }
            const state = b => events.push([b.mode, b.timestampOffset, b.appendWindowStart, b.appendWindowEnd].join(' '));
            ms.onsourceopen = () => {
                if (ms.sourceBuffers.length) { events.push('reopen'); done = true; return; }
                const b = ms.addSourceBuffer('video/mp4');
                state(b);
                b.mode = 'sequence'; b.mode = 'other'; b.timestampOffset = 2.5;
                b.appendWindowEnd = 9; b.appendWindowStart = 1;
                state(b);
                check(() => { b.timestampOffset = NaN; });
                check(() => { b.appendWindowStart = 9; });
                check(() => { b.appendWindowEnd = NaN; });
                check(() => { b.appendWindowEnd = 0.5; });
                check(() => b.changeType(''));
                check(() => b.changeType('video/unknown'));
                check(() => b.changeType('video/webm'));
                b.abort();
                state(b);
                check(() => ms.setLiveSeekableRange(3, 2));
                check(() => ms.setLiveSeekableRange(2, 8));
                ms.duration = Infinity;
                events.push(v.seekable.start(0) + '-' + v.seekable.end(0));
                ms.clearLiveSeekableRange();
                events.push(v.seekable.length);
                b.appendBuffer(new Uint8Array(0));
                check(() => { b.mode = 'segments'; });
                check(() => { b.timestampOffset = 1; });
                check(() => { b.appendWindowStart = 1; });
                check(() => b.changeType('video/mp4'));
                b.abort();
                ms.endOfStream();
                b.timestampOffset = 1;
                events.push(ms.readyState);
                const gone = ms.addSourceBuffer('audio/mp4');
                ms.removeSourceBuffer(gone);
                check(() => { gone.mode = 'sequence'; });
            };
            v.src = URL.createObjectURL(ms);
        "#,
        )
        .unwrap();
        pump_until(&mut rt, |rt| {
            rt.evaluate_script("done").as_deref() == Ok("true")
        });
        assert_eq!(
            rt.evaluate_script("events.join()").as_deref(),
            Ok(concat!(
                "segments 0 0 Infinity,sequence 2.5 1 9,",
                "TypeError,TypeError,TypeError,TypeError,TypeError,NotSupportedError,ok,",
                "sequence 2.5 0 Infinity,TypeError,ok,2-8,0,",
                "InvalidStateError,InvalidStateError,InvalidStateError,InvalidStateError,",
                "open,InvalidStateError,reopen"
            ))
        );
    }

    #[test]
    fn media_source_removal_is_async_and_exclusive() {
        let mut rt = stream_page();
        rt.execute(
            r#"
            const v = document.getElementById('v'), ms = new MediaSource(), events = [];
            function check(f) { try { f(); } catch (e) { events.push(e.name); } }
            ms.onsourceopen = () => {
                if (ms.sourceBuffers.length) { events.push('reopen'); return; }
                const b = ms.addSourceBuffer('video/mp4');
                check(() => b.remove(0, 1));
                ms.duration = 2;
                for (const [s,e] of [[-1,1], [3,4], [1,1], [0,NaN], [NaN,1]])
                    check(() => b.remove(s,e));
                ms.endOfStream();
                b.onupdatestart = () => events.push('start', b.updating);
                b.onupdate = () => events.push('update', b.updating);
                b.onupdateend = () => {
                    events.push('end', b.updating, b.buffered.length);
                    check(() => b.buffered.start(0));
                    ms.removeSourceBuffer(b);
                    check(() => b.remove(0, 1));
                };
                b.remove(0, Infinity);
                events.push(ms.readyState, b.updating);
                check(() => b.remove(0, 1));
                check(() => b.appendBuffer(new Uint8Array(0)));
                check(() => b.abort());
                check(() => ms.endOfStream());
            };
            v.src = URL.createObjectURL(ms);
        "#,
        )
        .unwrap();
        pump_until(&mut rt, |rt| {
            rt.evaluate_script("events.includes('end')").as_deref() == Ok("true")
        });
        assert_eq!(
            rt.evaluate_script("events.join(',')").as_deref(),
            Ok(concat!(
                "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,open,true,",
                "InvalidStateError,InvalidStateError,InvalidStateError,InvalidStateError,",
                "reopen,start,true,update,false,end,false,0,IndexSizeError,InvalidStateError"
            ))
        );
    }

    #[test]
    fn media_source_queues_events_and_cancels_stale_appends() {
        let mut rt = stream_page();
        rt.execute(
            r#"
            const v = document.getElementById('v');
            const ms = new MediaSource();
            const events = [ms.readyState, MediaSource.isTypeSupported('video/mp4'),
                MediaSource.isTypeSupported('video/webm'), MediaSource.isTypeSupported('video/unknown')];
            function check(f) { try { f(); } catch (e) { events.push(e.name); } }
            check(() => ms.addSourceBuffer('video/mp4'));
            ms.onsourceopen = () => {
                events.push(ms.readyState);
                check(() => ms.addSourceBuffer('video/unknown'));
                const list = ms.sourceBuffers;
                const b = ms.addSourceBuffer('video/mp4');
                events.push(list.length, b === list[0], b instanceof SourceBuffer);
                b.onupdatestart = () => events.push('start');
                b.onabort = () => events.push('abort');
                b.onerror = () => events.push('error');
                b.onupdate = () => events.push('update');
                b.onupdateend = () => events.push('end');
                b.appendBuffer(new Uint8Array(8));
                events.push(b.updating);
                check(() => b.appendBuffer(new Uint8Array(1)));
                check(() => ms.endOfStream());
                b.abort();
                events.push(b.updating);
                b.appendBuffer(new ArrayBuffer(0));
            };
            const url = URL.createObjectURL(ms);
            v.src = url;
            events.push(ms.readyState);
        "#,
        )
        .unwrap();
        pump_until(&mut rt, |rt| {
            rt.evaluate_script("events.filter(x => x === 'end').length === 2")
                .as_deref()
                == Ok("true")
        });
        assert_eq!(
            rt.evaluate_script("events.join(',')").as_deref(),
            Ok(
                "closed,true,true,false,InvalidStateError,closed,open,NotSupportedError,1,true,true,true,InvalidStateError,InvalidStateError,false,start,abort,end,start,update,end"
            )
        );
        rt.execute(
            r#"
            const b = ms.sourceBuffers[0];
            ms.removeSourceBuffer(b);
            events.length = 0;
            events.push(ms.sourceBuffers.length);
            check(() => b.appendBuffer(new Uint8Array(8)));
            const next = ms.addSourceBuffer('video/mp4');
            next.onerror = () => events.push('error');
            next.onupdateend = () => events.push('end');
            ms.onsourceended = () => events.push(ms.readyState);
            next.appendBuffer(new Uint8Array(8));
        "#,
        )
        .unwrap();
        pump_until(&mut rt, |rt| {
            rt.evaluate_script("events.includes('ended')").as_deref() == Ok("true")
        });
        assert_eq!(
            rt.evaluate_script("events.join(',') + '|' + v.error.code")
                .as_deref(),
            Ok("0,InvalidStateError,error,end,ended|3")
        );
    }

    #[test]
    fn media_source_revoked_before_load_cannot_attach() {
        let mut rt = audio_page(r#"<video id="v" muted></video>"#);
        rt.execute(
            r#"
            const ms = new MediaSource();
            const v = document.getElementById('v');
            const url = URL.createObjectURL(ms);
            URL.revokeObjectURL(url);
            v.src = url;
        "#,
        )
        .unwrap();
        pump_until(&mut rt, |rt| {
            rt.evaluate_script("!!v.error").as_deref() == Ok("true")
        });
        assert_eq!(
            rt.evaluate_script("v.error === v.error && v.error instanceof MediaError && ms.readyState + '|' + v.error.code")
                .as_deref(),
            Ok("closed|4")
        );
    }

    #[test]
    fn flac_plays_without_a_platform_decoder() {
        let mut resources = ResourceBundle::default();
        resources
            .insert(
                "/tone.flac",
                "audio/flac",
                include_bytes!("../../tests/fixtures/tone.flac").to_vec(),
            )
            .unwrap();
        let document = Document::parse(r#"<audio id="a" src="/tone.flac" muted></audio>"#).unwrap();
        let base = AppUrl::parse("https://app.ceri.invalid/").unwrap();
        let mut rt =
            ScriptRuntime::with_resources(Rc::new(RefCell::new(document)), resources, base);
        rt.execute("var a = document.getElementById('a'); a.play()")
            .unwrap();
        pump_until(&mut rt, |rt| {
            rt.evaluate_script("a.ended || !!a.error").as_deref() == Ok("true")
        });
        assert_eq!(
            rt.evaluate_script(
                "[a.error, a.duration, a.canPlayType('audio/flac'), a.canPlayType('Audio/FLAC; codecs=flac'), a.canPlayType('audio/x-flac')].join('|')"
            )
            .as_deref(),
            Ok("|0.3|probably||")
        );
    }

    #[test]
    fn media_sources_try_compatible_children_until_one_decodes() {
        let mut runtime = audio_page(
            r#"<audio id="m" muted>
                <source id="empty" src="">
                <source id="format" type="audio/x-unknown" src="/clip.wav">
                <source id="viewport" media="(min-width: 99999px)" src="/clip.wav">
                <source id="missing" src="/404">
                <source id="broken" src="/bad.wav">
                <source type="audio/wav" src="/clip.wav">
            </audio>"#,
        );
        runtime.execute(r#"
            const m = document.getElementById('m');
            const events = [];
            document.querySelectorAll('source').forEach(s => s.addEventListener('error', () => events.push(s.id)));
            m.onloadstart = () => events.push('start');
            m.onerror = () => events.push('failed');
            m.onloadedmetadata = () => events.push('metadata');
            m.play().then(() => events.push('playing'), () => events.push('rejected'));
        "#).unwrap();
        pump_until(&mut runtime, |rt| {
            rt.evaluate_script("events.includes('playing') || events.includes('rejected')")
                .as_deref()
                == Ok("true")
        });
        assert_eq!(
            runtime
                .evaluate_script("events.join(',') + '|' + m.currentSrc + '|' + m.error")
                .as_deref(),
            Ok(
                "start,empty,format,viewport,missing,broken,metadata,playing|https://app.ceri.invalid/clip.wav|null"
            )
        );
    }

    #[test]
    fn media_sources_ignore_old_candidates_after_a_source_error_changes_src() {
        let mut runtime = audio_page(
            r#"<audio id="m" muted><source id="bad" src="/404"><source id="later" src="/bad.wav"></audio>"#,
        );
        runtime.execute(r#"
            const m = document.getElementById('m');
            const events = [];
            document.getElementById('bad').onerror = () => { events.push('changed'); m.src = '/clip.wav'; };
            document.getElementById('later').onerror = () => events.push('later');
            m.onerror = () => events.push('failed');
            m.onloadedmetadata = () => events.push('metadata');
            m.load();
        "#).unwrap();
        pump_until(&mut runtime, |rt| {
            rt.evaluate_script("events.includes('metadata') || events.includes('failed')")
                .as_deref()
                == Ok("true")
        });
        assert_eq!(
            runtime.evaluate_script("events.join(',')").as_deref(),
            Ok("changed,metadata")
        );
    }

    #[test]
    fn media_sources_resume_when_a_child_arrives_after_the_last_error() {
        let mut runtime = audio_page(r#"<audio id="m" muted></audio>"#);
        runtime
            .execute(
                r#"
            const m = document.getElementById('m');
            const events = [];
            m.onloadstart = () => events.push('start');
            m.innerHTML = '<source id="missing" src="/404">';
            m.querySelector('source').onerror = () => events.push('missing');
            m.play().then(() => events.push('playing'), () => events.push('rejected'));
        "#,
            )
            .unwrap();
        pump_until(&mut runtime, |rt| {
            rt.evaluate_script("m.networkState === m.NETWORK_NO_SOURCE")
                .as_deref()
                == Ok("true")
        });
        assert_eq!(
            runtime
                .evaluate_script("events.join(',') + '|' + m.error")
                .as_deref(),
            Ok("start,missing|null")
        );
        runtime
            .execute(
                r#"
            const source = document.createElement('source');
            source.src = '/clip.wav';
            m.appendChild(source);
        "#,
            )
            .unwrap();
        pump_until(&mut runtime, |rt| {
            rt.evaluate_script("events.includes('playing')").as_deref() == Ok("true")
        });
        assert_eq!(
            runtime.evaluate_script("events.join(',')").as_deref(),
            Ok("start,missing,playing")
        );
    }

    #[test]
    fn media_sources_read_data_and_live_blob_urls_only() {
        let mut runtime = audio_page("<body></body>");
        let data = crate::devtools::encode_base64(&silent_clip());
        runtime.execute(&format!(r#"
            const samples = Uint8Array.from(atob('{data}'), c => c.charCodeAt(0));
            const blob = new Blob([samples], {{type: 'audio/wav'}});
            const live = URL.createObjectURL(blob);
            const gone = URL.createObjectURL(blob);
            URL.revokeObjectURL(gone);
            const clips = [new Audio('data:audio/wav;base64,{data}'), new Audio(live), new Audio(gone)];
            for (const clip of clips) clip.preload = 'none';
        "#)).unwrap();
        pump_until(&mut runtime, |rt| {
            rt.evaluate_script("clips.every(c => c.readyState > 0 || c.error)")
                .as_deref()
                == Ok("true")
        });
        assert_eq!(
            runtime
                .evaluate_script("clips.map(c => c.error ? 'error' : c.duration).join(',')")
                .as_deref(),
            Ok("0.1,0.1,error")
        );
    }

    #[test]
    fn muted_video_defers_sound_and_unmount_churn_drops_decoders_immediately() {
        let document = Rc::new(RefCell::new(
            Document::parse("<!doctype html><body><p id='s'></p></body>").expect("html"),
        ));
        let mut resources = ResourceBundle::default();
        resources
            .insert("/clip.mp4", "video/mp4", b"clip".to_vec())
            .expect("clip resource");
        let base = AppUrl::parse("https://app.ceri.invalid/").expect("base url");
        let mut runtime = ScriptRuntime::with_resources(document.clone(), resources, base);
        let active_video = Arc::new(AtomicUsize::new(0));
        let video_opens = Arc::new(AtomicUsize::new(0));
        let audio_opens = Arc::new(AtomicUsize::new(0));
        runtime.set_media_decoder(
            Some(Arc::new(ChurnDecoder {
                active_video: active_video.clone(),
                video_opens: video_opens.clone(),
                audio_opens: audio_opens.clone(),
            })),
            None,
        );

        let status = document
            .borrow()
            .find_element_by_id("s")
            .expect("status element");
        let read_status = || document.borrow().element_text_content(status);

        // 40 rapid open/seek/unmount cycles must never accumulate live decoders or open sound
        for _ in 0..40 {
            runtime
                .execute(
                    "window.v = document.createElement('video'); \
                     window.v.muted = true; \
                     window.v.src = '/clip.mp4'; \
                     window.v.currentTime = 0.0375; \
                     window.v.onseeked = () => { document.getElementById('s').textContent = String(window.v.readyState); }; \
                     document.getElementById('s').textContent = '0'; \
                     document.body.appendChild(window.v);",
                )
                .expect("mount video");
            pump_until(&mut runtime, |_| read_status().as_deref() == Some("4"));
            assert_eq!(audio_opens.load(Ordering::Relaxed), 0);
            runtime
                .execute("window.v.remove();")
                .expect("unmount video");
            pump_until(&mut runtime, |_| active_video.load(Ordering::Relaxed) == 0);
        }
        assert_eq!(video_opens.load(Ordering::Relaxed), 40);
        assert_eq!(audio_opens.load(Ordering::Relaxed), 0);

        // reconnecting a removed video reopens lazily and unmuting opens sound lazily
        runtime
            .execute("document.body.appendChild(window.v); window.v.muted = false;")
            .expect("reconnect and unmute");
        pump_until(&mut runtime, |_| {
            active_video.load(Ordering::Relaxed) == 1 && audio_opens.load(Ordering::Relaxed) == 1
        });
        runtime
            .execute("window.v.remove(); window.v = null;")
            .expect("final remove");
        pump_until(&mut runtime, |rt| {
            active_video.load(Ordering::Relaxed) == 0 && rt.media.elements.is_empty()
        });

        // a never-connected video element still loads and seeks without releasing its decoder
        runtime
            .execute(
                "window.d = document.createElement('video'); \
                 window.d.muted = true; \
                 window.d.src = '/clip.mp4'; \
                 window.d.currentTime = 0.2; \
                 window.d.onseeked = () => { document.getElementById('s').textContent = 'detached:' + window.d.readyState; }; \
                 document.getElementById('s').textContent = '0';",
            )
            .expect("detached video");
        pump_until(&mut runtime, |_| {
            read_status().as_deref() == Some("detached:4")
        });
        assert_eq!(active_video.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn wave8_media_text_tracks_and_vtt_cue() {
        let document = Document::parse(
            "<!doctype html><html><body><video id=\"v\"><track id=\"t1\" kind=\"captions\" label=\"English\" srclang=\"en\" default></video><span id=\"out\"></span></body></html>",
        )
        .expect("parse");
        let dom = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(dom.clone());
        let result = runtime
            .evaluate_script(
                r#"(() => {
                    const v = document.getElementById('v');
                    const elTrack = document.getElementById('t1');
                    if (v.textTracks !== v.textTracks) throw new Error('not cached');
                    if (v.textTracks.length !== 1) throw new Error('len ' + v.textTracks.length);
                    const t0 = v.textTracks[0];
                    if (t0 !== elTrack.track) throw new Error('track mismatch');
                    if (t0.mode !== 'showing') throw new Error('mode ' + t0.mode);
                    if (!(t0.cues instanceof TextTrackCueList)) throw new Error('cues type');
                    if (!(t0 instanceof EventTarget)) throw new Error('TextTrack EventTarget');
                    if (!(v.textTracks instanceof EventTarget)) throw new Error('TextTrackList EventTarget');
                    const cue = new VTTCue(0, 5, 'hello');
                    cue.id = 'c1';
                    t0.addCue(cue);
                    if (t0.cues.length !== 1 || t0.cues.getCueById('c1') !== cue) throw new Error('cue lookup');
                    if (t0.activeCues.length !== 1) throw new Error('activeCues ' + t0.activeCues.length);
                    const added = v.addTextTrack('subtitles', 'FR', 'fr');
                    if (v.textTracks.length !== 2 || added.mode !== 'hidden') throw new Error('addTextTrack');
                    added.mode = 'disabled';
                    if (added.cues !== null || added.activeCues !== null) throw new Error('disabled cues');
                    return Array.from(v.textTracks).map((t) => t.kind + ':' + t.language).join(',');
                })()"#,
            )
            .expect("eval");
        assert_eq!(result, "captions:en,subtitles:fr");
    }

    #[test]
    fn track_elements_load_webvtt_cues_for_shown_and_hidden_tracks() {
        let vtt = "data:text/vtt;base64,V0VCVlRUCgppbnRybwowMDowMC41MDAgLS0+IDAwOjAyLjAwMCBsaW5lOjgwJSBhbGlnbjpzdGFydApIZWxsbyA8Yj50aGVyZTwvYj4KCjAwOjAwOjAzLjAwMCAtLT4gMDA6MDA6MDQuMDAwCmxhdGVyCgowMDowMDowMC4yNTAgLS0+IDAwOjAwOjA5LjAwMApmaXJzdAo=";
        let html = format!(
            "<video id=v><track id=s kind=subtitles src='{vtt}' default><track id=m kind=metadata src='{vtt}' default><track id=h kind=captions src='{vtt}'><track id=x src='{vtt}' default><track id=bad src='data:text/vtt,nope' kind=chapters default></video><p id=out></p>"
        );
        let document = Document::parse(&html).expect("parse");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .evaluate_script(
                "window.events = [];
                 for (const t of document.querySelectorAll('track')) {
                     t.onload = () => events.push('load ' + t.id);
                     t.onerror = () => events.push('error ' + t.id);
                 }
                 window.state = () => [...document.querySelectorAll('track')]
                     .map((t) => t.id + ':' + t.track.mode + ':' + t.readyState + ':' + (t.track.cues ? t.track.cues.length : 'null'))
                     .join(' ');
                 window.before = state();",
            )
            .expect("listeners");
        runtime.load_document_images();
        pump_until(&mut runtime, |runtime| {
            runtime
                .evaluate_script("events.length")
                .is_ok_and(|n| n == "3")
        });
        let result = runtime
            .evaluate_script(
                "const c = document.getElementById('s').track.cues;
                 [before, state(), events.sort().join(','),
                  [...c].map((q) => [q.id, q.startTime, q.endTime, q.text, q.line, q.snapToLines, q.align].join('|')).join(' / ')].join('\\n')",
            )
            .expect("state");
        assert_eq!(
            result,
            "s:showing:0:0 m:hidden:0:0 h:disabled:0:null x:disabled:0:null bad:hidden:0:0\n\
             s:showing:2:3 m:hidden:2:3 h:disabled:0:null x:disabled:0:null bad:hidden:3:0\n\
             error bad,load m,load s\n\
             |0.25|9|first|auto|true|center / intro|0.5|2|Hello <b>there</b>|80|false|start / |3|4|later|auto|true|center"
        );
    }

    #[test]
    fn played_lists_each_stretch_that_played_until_the_next_load() {
        let mut runtime = audio_page("<audio id=m src=/clip.wav muted></audio>");
        runtime
            .execute(
                "window.m = document.getElementById('m'); window.ended = 0; \
                 m.onended = () => ended++; m.play();",
            )
            .expect("play the clip");
        pump_until(&mut runtime, |runtime| {
            runtime.evaluate_script("ended === 1").expect("ended") == "true"
        });
        let seen = runtime
            .evaluate_script(
                "(() => { const p = m.played, fail = run => { try { run() } catch (error) { return error.name } }; \
                 const all = [String(p), p instanceof TimeRanges, p.length, p.start(0), p.end(0) === m.duration, fail(() => p.start(1))]; \
                 m.load(); return all.concat(m.played.length, p.length).join() })()",
            )
            .expect("read what played");
        assert_eq!(seen, "[object TimeRanges],true,1,0,true,IndexSizeError,0,1");
    }

    #[test]
    fn media_constants_reach_subclass_interface_objects() {
        let document = Document::parse("<video id=\"v\"></video>").expect("parse");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        let result = runtime
            .evaluate_script(
                "const v = document.getElementById('v'); [HTMLMediaElement.HAVE_CURRENT_DATA, v.HAVE_ENOUGH_DATA, HTMLVideoElement.NETWORK_NO_SOURCE, v.readyState === v.HAVE_NOTHING, v.networkState === HTMLMediaElement.NETWORK_EMPTY, Object.getPrototypeOf(HTMLVideoElement) === HTMLMediaElement, HTMLElement.ELEMENT_NODE, MouseEvent.AT_TARGET, Object.getPrototypeOf(MouseEvent) === UIEvent].join(',')",
            )
            .expect("eval");
        assert_eq!(result, "2,4,3,true,true,true,1,2,true");
    }

    #[test]
    fn wave11_unconfigured_media_decoder_parses_mp4_metadata_without_error() {
        let mut mp4 = Vec::new();
        let push_box = |dst: &mut Vec<u8>, kind: &[u8; 4], payload: &[u8]| {
            dst.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
            dst.extend_from_slice(kind);
            dst.extend_from_slice(payload);
        };
        push_box(&mut mp4, b"ftyp", b"isom\0\0\x02\0isommp41");

        let mut mvhd = vec![0u8; 100];
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&5000u32.to_be_bytes());
        let mut tkhd = vec![0u8; 84];
        tkhd[76..80].copy_from_slice(&(640u32 << 16).to_be_bytes());
        tkhd[80..84].copy_from_slice(&(360u32 << 16).to_be_bytes());
        let mut trak = Vec::new();
        push_box(&mut trak, b"tkhd", &tkhd);
        let mut moov = Vec::new();
        push_box(&mut moov, b"mvhd", &mvhd);
        push_box(&mut moov, b"trak", &trak);
        push_box(&mut mp4, b"moov", &moov);

        let document = Rc::new(RefCell::new(
            Document::parse(
                "<!doctype html><body><video id='ok' muted></video><video id='bad' muted></video><p id='s'></p></body>",
            )
            .expect("html"),
        ));
        let mut resources = ResourceBundle::default();
        resources
            .insert("/hero.mp4", "video/mp4", mp4)
            .expect("mp4 resource");
        resources
            .insert(
                "/corrupt.mp4",
                "video/mp4",
                b"<html>not-mp4</html>".to_vec(),
            )
            .expect("corrupt resource");
        let base = AppUrl::parse("https://app.ceri.invalid/").expect("base");
        let mut runtime = ScriptRuntime::with_resources(document.clone(), resources, base);
        runtime
            .execute(
                r#"
                const ok = document.getElementById('ok');
                const bad = document.getElementById('bad');
                ok.onloadeddata = () => {
                    window.__okState = [ok.readyState, ok.videoWidth, ok.videoHeight, Math.round(ok.duration), String(ok.error)].join(':');
                };
                bad.onerror = () => {
                    window.__badErr = bad.error ? bad.error.code : 0;
                };
                ok.src = '/hero.mp4';
                bad.src = '/corrupt.mp4';
                "#,
            )
            .expect("run script");
        pump_until(&mut runtime, |rt| {
            rt.evaluate_script("Boolean(window.__okState && window.__badErr)")
                .as_deref()
                == Ok("true")
        });
        assert_eq!(
            runtime
                .evaluate_script("window.__okState + '|' + window.__badErr")
                .as_deref(),
            Ok("4:640:360:5:null|4")
        );
    }
}
