use super::*;
use crate::sound::{AudioInfo, Sound};
use std::collections::HashMap;

mod transport;
mod webm;

pub(crate) use transport::Transport;

const LIMIT: usize = 64 * 1024 * 1024;
// timestamps and durations round independently to microseconds before conversion to seconds
const TICK: f64 = 1.5 / 1e6;

pub(crate) type Ranges = Vec<(f64, f64)>;

pub(crate) fn intersect(a: &[(f64, f64)], b: &[(f64, f64)], ended: bool) -> Ranges {
    let mut ranges = Vec::new();
    let (Some(last_a), Some(last_b)) = (a.last(), b.last()) else {
        return ranges;
    };
    let last = last_a.1.max(last_b.1);
    let (mut i, mut j) = (0, 0);
    while let (Some(&(a_start, mut a_end)), Some(&(b_start, mut b_end))) = (a.get(i), b.get(j)) {
        if ended {
            if i + 1 == a.len() {
                a_end = last;
            }
            if j + 1 == b.len() {
                b_end = last;
            }
        }
        let start = a_start.max(b_start);
        let end = a_end.min(b_end);
        if start < end {
            ranges.push((start, end));
        }
        if a_end <= b_end {
            i += 1;
        }
        if b_end <= a_end {
            j += 1;
        }
    }
    ranges
}

struct Sample {
    start: f64,
    end: f64,
    key: bool,
    bytes: usize,
}

fn video_sample(c: &EncodedVideoChunk) -> Sample {
    Sample::new(c.timestamp_us, c.duration_us, c.kind, c.data.len())
}

fn audio_sample(c: &EncodedAudioChunk) -> Sample {
    Sample::new(c.timestamp_us, c.duration_us, c.kind, c.data.len())
}

impl Sample {
    fn new(pts: i64, duration: Option<u64>, kind: EncodedChunkKind, bytes: usize) -> Self {
        Self {
            start: pts as f64 / 1e6,
            end: (pts as f64 + duration.unwrap_or_default() as f64) / 1e6,
            key: kind == EncodedChunkKind::Key,
            bytes,
        }
    }
}

#[derive(Default)]
struct Timeline {
    ranges: Ranges,
    bytes: usize,
    last_decode: Option<(i64, u64)>,
    group_end: i64,
}

impl Timeline {
    fn end(&self) -> f64 {
        self.ranges.last().map_or(0.0, |r| r.1)
    }

    fn record(&mut self, sample: Sample) {
        self.bytes += sample.bytes;
        let start = sample.start.max(0.0);
        if sample.end <= start {
            return;
        }
        // files cut from one stream leave a sliver between them, which chromium counts as buffered
        // up to two frames long
        let slack = 2.0 * (sample.end - sample.start) + TICK;
        // presentation order can differ from decode order
        let first = self.ranges.partition_point(|r| r.1 + slack < start);
        let after = self.ranges.partition_point(|r| r.0 <= sample.end + slack);
        if first == after {
            self.ranges.insert(first, (start, sample.end));
        } else {
            self.ranges[first] = (
                start.min(self.ranges[first].0),
                sample.end.max(self.ranges[after - 1].1),
            );
            self.ranges.drain(first + 1..after);
        }
    }

    fn remove<T>(
        &mut self,
        chunks: &mut Vec<T>,
        start: f64,
        end: f64,
        sample: fn(&T) -> Sample,
    ) -> bool {
        let until = chunks
            .iter()
            .map(sample)
            .filter(|s| s.key && s.start >= end)
            .map(|s| s.start)
            .fold(f64::INFINITY, f64::min);
        let before = chunks.len();
        let mut dependent = false;
        chunks.retain(|c| {
            let s = sample(c);
            if s.key {
                dependent = false;
            }
            dependent |= s.start >= start && s.start < until;
            !dependent
        });
        if before == chunks.len() {
            return false;
        }
        self.ranges.clear();
        self.bytes = 0;
        for c in chunks.iter() {
            self.record(sample(c));
        }
        true
    }

    fn insert<T>(
        &mut self,
        chunks: &mut Vec<T>,
        incoming: Vec<T>,
        sample: fn(&T) -> Sample,
    ) -> bool {
        if incoming.is_empty() {
            return false;
        }
        let start = incoming
            .iter()
            .map(|c| sample(c).start)
            .fold(f64::INFINITY, f64::min);
        let before_tail = start + TICK < self.end();
        let mut index = chunks.len();
        if before_tail {
            let end = incoming.iter().map(|c| sample(c).end).fold(start, f64::max);
            self.remove(chunks, start, end - TICK, sample);
            index = chunks
                .iter()
                .position(|c| {
                    let s = sample(c);
                    s.key && s.start >= start
                })
                .unwrap_or(chunks.len());
        }
        for c in &incoming {
            self.record(sample(c));
        }
        chunks.splice(index..index, incoming);
        before_tail
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tracks {
    Audio,
    Video,
    Both,
}

impl Tracks {
    pub(crate) fn declared(mime: &str) -> Self {
        let Some(codecs) = mime_codecs(mime) else {
            return if mime.trim().to_ascii_lowercase().starts_with("audio/") {
                Self::Audio
            } else {
                Self::Video
            };
        };
        let mut codecs = codecs.split(',').filter_map(MediaCodec::from_rfc6381);
        match (
            codecs.clone().any(MediaCodec::is_video),
            codecs.any(MediaCodec::is_audio),
        ) {
            (true, true) => Self::Both,
            (false, true) => Self::Audio,
            _ => Self::Video,
        }
    }

    pub(crate) fn overlaps(self, other: Self) -> bool {
        self == other || self == Self::Both || other == Self::Both
    }

    pub(crate) fn accepts(self, actual: Self, only_buffer: bool) -> bool {
        self == actual || (only_buffer && self == Self::Video && actual == Self::Both)
    }
}

#[derive(Default)]
struct SampleBuffer {
    video_config: Option<VideoDecoderConfig>,
    video_chunks: Vec<EncodedVideoChunk>,
    // each initialization segment's video configuration, and which one each keyframe starts
    video_configs: Vec<VideoDecoderConfig>,
    key_configs: HashMap<i64, usize>,
    audio_config: Option<AudioDecoderConfig>,
    audio_chunks: Vec<EncodedAudioChunk>,
    // the same for audio, where a chunk not listed has the first configuration
    audio_configs: Vec<AudioDecoderConfig>,
    chunk_configs: HashMap<i64, usize>,
}

#[derive(Default)]
pub(crate) struct Segments {
    pending: Vec<u8>,
    timestamps: Timestamps,
    webm: Option<Box<webm::Stream>>,
    selection: Option<Tracks>,
    layout: Option<Tracks>,
    ftyp: bool,
    tracks: HashMap<u32, Mp4FragmentTrackState>,
    media: Option<Arc<Mutex<SampleBuffer>>>,
    video: Timeline,
    audio: Timeline,
    window: Window,
    sequence: bool,
    group_start: Option<i64>,
    group_end: i64,
}

// what an append keeps: only frames that fit between start and end, in microseconds
struct Window {
    start: i64,
    end: i64,
    // a dropped frame takes those up to the next keyframe with it
    need_key: bool,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            start: 0,
            end: i64::MAX,
            need_key: true,
        }
    }
}

impl Window {
    fn fits(&self, start: i64, duration: Option<u64>, offset: i64) -> bool {
        // keep decoder preroll before zero unless the append deliberately shifts it there
        (start >= self.start || (self.start == 0 && offset == 0))
            && start.saturating_add_unsigned(duration.unwrap_or(0)) <= self.end
    }
}

#[derive(Default)]
enum Timestamps {
    #[default]
    Original,
    Align(i64),
    Offset(i64),
}

fn next_box(bytes: &[u8]) -> Result<Option<([u8; 4], usize, usize)>, String> {
    if bytes.len() < 8 {
        return Ok(None);
    }
    let (header, size) = match read_be_u32(bytes, 0)? {
        1 if bytes.len() < 16 => return Ok(None),
        1 => (16, read_be_u64(bytes, 8)?),
        n => (8, u64::from(n)),
    };
    if size < header || size > LIMIT as u64 {
        return Err("invalid segment box size".into());
    }
    Ok((bytes.len() >= size as usize).then(|| {
        (
            bytes[4..8].try_into().unwrap(),
            header as usize,
            size as usize,
        )
    }))
}

impl Segments {
    pub(crate) fn for_tracks(selection: Option<Tracks>) -> Self {
        Self {
            selection,
            ..Self::default()
        }
    }

    pub(crate) fn for_mime(mime: &str) -> Self {
        let essence = mime.split(';').next().unwrap_or_default().trim();
        let webm = essence.eq_ignore_ascii_case("video/webm")
            || essence.eq_ignore_ascii_case("audio/webm");
        Self {
            webm: webm.then(Box::default),
            ..Self::default()
        }
    }

    pub(crate) fn initialized(&self) -> bool {
        self.media.is_some()
    }

    pub(crate) fn tracks(&self) -> Option<Tracks> {
        self.layout
    }

    pub(crate) fn fits(&self, len: usize) -> bool {
        let held = self.webm.as_deref().map_or(0, webm::Stream::pending_bytes);
        self.video.bytes + self.audio.bytes + self.pending.len() + held + len <= LIMIT
    }

    pub(crate) fn evict(&mut self, len: usize, position: f64) -> bool {
        if self.fits(len) || self.pending.len() + len > LIMIT {
            return false;
        }
        let Some(media) = &self.media else {
            return false;
        };
        let media = media.lock().unwrap_or_else(PoisonError::into_inner);
        // keep the current video keyframe and the audio packet covering the playhead
        let time = (position * 1e6) as i64;
        let video = video_keyframe_index(&media.video_chunks, time)
            .map(|i| media.video_chunks[i].timestamp_us);
        let audio = audio_chunk_index(&media.audio_chunks, time)
            .map(|i| media.audio_chunks[i].timestamp_us);
        let keep = video.into_iter().chain(audio).fold(time, i64::min);
        drop(media);
        keep > 0 && self.remove(0.0, keep as f64 / 1e6)
    }

    pub(crate) fn start(&self) -> f64 {
        self.video
            .ranges
            .first()
            .into_iter()
            .chain(self.audio.ranges.first())
            .map(|r| r.0)
            .fold(f64::INFINITY, f64::min)
    }

    pub(crate) fn end(&self) -> f64 {
        self.video.end().max(self.audio.end())
    }

    pub(crate) fn track_ends(&self) -> (f64, f64) {
        (self.video.end(), self.audio.end())
    }

    pub(crate) fn buffered(&self, ended: bool) -> Ranges {
        match self.tracks() {
            Some(Tracks::Video) => self.video.ranges.clone(),
            Some(Tracks::Audio) => self.audio.ranges.clone(),
            Some(Tracks::Both) => intersect(&self.video.ranges, &self.audio.ranges, ended),
            None => Vec::new(),
        }
    }

    pub(crate) fn remove(&mut self, start: f64, end: f64) -> bool {
        let Some(media) = &self.media else {
            return false;
        };
        let mut media = media.lock().unwrap_or_else(PoisonError::into_inner);
        let video = self
            .video
            .remove(&mut media.video_chunks, start, end, video_sample);
        if video {
            let media = &mut *media;
            let keys = media
                .video_chunks
                .iter()
                .filter(|c| c.kind == EncodedChunkKind::Key)
                .map(|c| c.timestamp_us)
                .collect::<std::collections::HashSet<_>>();
            media.key_configs.retain(|time, _| keys.contains(time));
        }
        let audio = self
            .audio
            .remove(&mut media.audio_chunks, start, end, audio_sample);
        // a removal that takes the last appended frame breaks the run that later appends continue
        if video && self.video.end() + TICK < self.video.group_end as f64 / 1e6 {
            self.video.last_decode = None;
            self.window.need_key = true;
        }
        if audio && self.audio.end() + TICK < self.audio.group_end as f64 / 1e6 {
            self.audio.last_decode = None;
        }
        video || audio
    }

    pub(crate) fn abort(&mut self) {
        self.pending.clear();
        self.ftyp = false;
        self.reset_tracks();
        self.group_start = self.sequence.then_some(self.group_end);
        if let Some(webm) = &mut self.webm {
            webm.abort();
        }
    }

    // reads what follows as another type, from a new initialization segment on
    pub(crate) fn change_type(&mut self, mime: &str) {
        self.abort();
        self.webm = Self::for_mime(mime).webm;
        self.tracks.clear();
    }

    // whether an append stopped inside a segment
    pub(crate) fn mid_segment(&self) -> bool {
        !self.pending.is_empty() || self.webm.as_ref().is_some_and(|webm| webm.mid_cluster())
    }

    pub(crate) fn sequence(&self) -> bool {
        self.sequence
    }

    pub(crate) fn set_sequence(&mut self, on: bool) {
        self.sequence = on;
        self.group_start = on.then_some(self.group_end);
    }

    pub(crate) fn offset(&self) -> f64 {
        match self.timestamps {
            Timestamps::Offset(offset) => offset as f64 / 1e6,
            _ => 0.0,
        }
    }

    pub(crate) fn set_offset(&mut self, seconds: f64) {
        let offset = (seconds * 1e6).round() as i64;
        self.timestamps = Timestamps::Offset(offset);
        if self.sequence {
            self.group_start = Some(offset);
        }
    }

    pub(crate) fn set_window(&mut self, start: f64, end: f64) {
        self.window.start = (start * 1e6).round() as i64;
        self.window.end = (end * 1e6).round() as i64;
    }

    // moves an append's frames to where the page wants them
    fn reset_tracks(&mut self) {
        self.window.need_key = true;
        self.video.last_decode = None;
        self.audio.last_decode = None;
    }

    fn place_frame(
        &mut self,
        time: &mut i64,
        decode: i64,
        duration: Option<u64>,
        kind: EncodedChunkKind,
        video: bool,
    ) -> Result<bool, String> {
        loop {
            if let Some(at) = self.group_start.take() {
                let offset = at.checked_sub(*time).ok_or("invalid fragment offset")?;
                self.timestamps = Timestamps::Offset(offset);
                self.group_end = at;
                self.window.need_key = true;
            }
            let offset = match self.timestamps {
                Timestamps::Offset(offset) => offset,
                _ => 0,
            };
            let pts = time
                .checked_add(offset)
                .ok_or("invalid fragment timestamp")?;
            let dts = decode
                .checked_add(offset)
                .ok_or("invalid fragment timestamp")?;
            let track = if video {
                &mut self.video
            } else {
                &mut self.audio
            };
            if track.last_decode.is_some_and(|(last, frame)| {
                dts < last || (frame != 0 && dts.abs_diff(last) > frame.saturating_mul(2))
            }) {
                self.reset_tracks();
                if self.sequence {
                    self.group_start = Some(self.group_end);
                } else {
                    self.group_end = pts;
                }
                continue;
            }
            if !self.window.fits(pts, duration, offset) {
                if video {
                    self.window.need_key = true;
                }
                return Ok(false);
            }
            if video {
                if self.window.need_key && kind != EncodedChunkKind::Key {
                    return Ok(false);
                }
                self.window.need_key = false;
            }
            *time = pts;
            let duration = duration.unwrap_or(0);
            let end = pts.saturating_add_unsigned(duration);
            track.group_end = if track.last_decode.is_some() {
                track.group_end.max(end)
            } else {
                end
            };
            track.last_decode = Some((dts, duration));
            self.group_end = self.group_end.max(end);
            return Ok(true);
        }
    }

    fn place(
        &mut self,
        video: &mut Vec<EncodedVideoChunk>,
        audio: &mut Vec<EncodedAudioChunk>,
        times: &DecodeTimes,
    ) -> Result<(), String> {
        if let Timestamps::Align(at) = self.timestamps
            && let Some(start) = video
                .iter()
                .map(|c| c.timestamp_us)
                .chain(audio.iter().map(|c| c.timestamp_us))
                .min()
        {
            self.timestamps =
                Timestamps::Offset(at.checked_sub(start).ok_or("invalid fragment offset")?);
        }
        // a discontinuity on either track changes the offset for both
        let (mut vi, mut ai) = (0, 0);
        let (mut pictures, mut sounds) = (0, 0);
        while vi < video.len() || ai < audio.len() {
            let picture = video
                .get(vi)
                .map(|c| times.video.get(vi).copied().unwrap_or(c.timestamp_us));
            let sound = audio
                .get(ai)
                .map(|c| times.audio.get(ai).copied().unwrap_or(c.timestamp_us));
            if let Some(dts) = picture.filter(|t| sound.is_none_or(|a| *t <= a)) {
                let c = &mut video[vi];
                if self.place_frame(&mut c.timestamp_us, dts, c.duration_us, c.kind, true)? {
                    video.swap(vi, pictures);
                    pictures += 1;
                }
                vi += 1;
            } else if let Some(dts) = sound {
                let c = &mut audio[ai];
                if self.place_frame(&mut c.timestamp_us, dts, c.duration_us, c.kind, false)? {
                    audio.swap(ai, sounds);
                    sounds += 1;
                }
                ai += 1;
            }
        }
        video.truncate(pictures);
        audio.truncate(sounds);
        Ok(())
    }

    fn configure(
        &mut self,
        video: Option<VideoDecoderConfig>,
        audio: Option<AudioDecoderConfig>,
    ) -> Result<(), String> {
        let layout = match (video.is_some(), audio.is_some()) {
            (true, true) => Tracks::Both,
            (true, false) => Tracks::Video,
            (false, true) => Tracks::Audio,
            (false, false) => {
                return Err("no supported tracks in initialization segment".into());
            }
        };
        if let Some(old) = &self.media {
            let mut old = old.lock().unwrap_or_else(PoisonError::into_inner);
            if old.audio_config.is_some() != audio.is_some()
                || old.video_config.is_some() != video.is_some()
            {
                return Err("segment changed its tracks".into());
            }
            if let Some(audio) = audio.filter(|audio| old.audio_config.as_ref() != Some(audio)) {
                if !old.audio_configs.contains(&audio) {
                    old.audio_configs.push(audio.clone());
                }
                old.audio_config = Some(audio);
            }
            // a quality switch: the next keyframe starts a decoder for the new configuration
            if let Some(video) = video.filter(|video| old.video_config.as_ref() != Some(video)) {
                if !old.video_configs.contains(&video) {
                    old.video_configs.push(video.clone());
                }
                old.video_config = Some(video);
                self.window.need_key = true;
                self.video.last_decode = None;
            }
        } else {
            self.layout = Some(layout);
            self.media = Some(Arc::new(Mutex::new(SampleBuffer {
                video_configs: video.clone().into_iter().collect(),
                video_config: video,
                audio_configs: audio.clone().into_iter().collect(),
                audio_config: audio,
                ..SampleBuffer::default()
            })));
        }
        Ok(())
    }

    // as media source's coded frame processing does, frames that continue the last append may
    // start between keyframes, as low latency chunks do, and after a gap or an abort the frames
    // before the next keyframe are dropped
    fn insert(
        &mut self,
        video: Vec<EncodedVideoChunk>,
        audio: Vec<EncodedAudioChunk>,
    ) -> Result<bool, String> {
        let media = self
            .media
            .as_ref()
            .ok_or("media before initialization segment")?;
        let mut media = media.lock().unwrap_or_else(PoisonError::into_inner);
        if media.video_chunks.len() + media.audio_chunks.len() + video.len() + audio.len()
            > MAX_DEMUX_SAMPLES
        {
            return Err("too many buffered samples".into());
        }
        if let Some(config) = media.current_config() {
            for chunk in video.iter().filter(|c| c.kind == EncodedChunkKind::Key) {
                media.key_configs.insert(chunk.timestamp_us, config);
            }
        }
        if media.audio_configs.len() > 1
            && let Some(config) = media.current_audio_config()
        {
            for chunk in &audio {
                media.chunk_configs.insert(chunk.timestamp_us, config);
            }
        }
        let picture = self
            .video
            .insert(&mut media.video_chunks, video, video_sample);
        let sound = self
            .audio
            .insert(&mut media.audio_chunks, audio, audio_sample);
        if self.video.bytes + self.audio.bytes > LIMIT {
            return Err("too much buffered media".into());
        }
        Ok(picture || sound)
    }

    pub(crate) fn finish(&mut self) -> Result<(), String> {
        if let Some(audio) = self.webm.as_mut().and_then(|stream| stream.take_vorbis()) {
            let mut chunks = vec![audio];
            self.place(&mut Vec::new(), &mut chunks, &DecodeTimes::default())?;
            self.insert(Vec::new(), chunks)?;
        }
        Ok(())
    }

    pub(crate) fn align_to(&mut self, time: f64) {
        self.timestamps = Timestamps::Align((time * 1e6).round() as i64);
    }

    pub(crate) fn append_complete(&mut self, data: &[u8]) -> Result<bool, String> {
        let changed = self.append(data)?;
        if !self.pending.is_empty() || self.ftyp {
            return Err("incomplete mp4 segment".into());
        }
        Ok(changed)
    }

    pub(crate) fn append(&mut self, data: &[u8]) -> Result<bool, String> {
        self.pending.extend_from_slice(data);
        let mut reindexed = false;
        let mut pos = 0;
        while pos < self.pending.len() {
            if let Some(webm) = &mut self.webm {
                let part = webm.read(&self.pending[pos..])?;
                if part.consumed == 0 {
                    break;
                }
                pos += part.consumed;
                if let Some(init) = part.init {
                    self.configure(init.video_config, init.audio_config)?;
                }
                let (mut video, mut audio) = (part.video, part.audio);
                self.place(&mut video, &mut audio, &DecodeTimes::default())?;
                if !video.is_empty() || !audio.is_empty() {
                    reindexed |= self.insert(video, audio)?;
                }
                continue;
            }
            let Some((tag, header, size)) = next_box(&self.pending[pos..])? else {
                break;
            };
            let bytes = &self.pending[pos..];
            let body = &bytes[header..size];
            match &tag {
                b"free" | b"skip" | b"sidx" | b"styp" | b"mfra" | b"emsg" | b"prft" => {}
                b"ftyp" if body.len() >= 8 => self.ftyp = true,
                b"moov" if self.ftyp => {
                    if !iter_mp4_boxes(body)?.iter().any(|b| &b.tag == b"mvex") {
                        return Err("initialization segment requires mvex".into());
                    }
                    let mut tracks = HashMap::new();
                    let mut media = mp4_header(body, &[], &mut tracks)?;
                    match self.selection {
                        Some(Tracks::Video) => media.audio_config = None,
                        Some(Tracks::Audio) => media.video_config = None,
                        _ => {}
                    }
                    self.configure(media.video_config, media.audio_config)?;
                    self.tracks = tracks;
                    self.ftyp = false;
                }
                b"moof" if !self.ftyp => {
                    if self.media.is_none() || self.tracks.is_empty() {
                        return Err("fragment before initialization segment".into());
                    }
                    let Some((payload, _, len)) = next_box(&bytes[size..])? else {
                        break;
                    };
                    if &payload != b"mdat" {
                        return Err("fragment missing media data".into());
                    }
                    for traf in iter_mp4_boxes(body)?.iter().filter(|b| &b.tag == b"traf") {
                        if !iter_mp4_boxes(traf.body)?.iter().any(|b| &b.tag == b"tfdt") {
                            return Err("fragment missing decode time".into());
                        }
                    }
                    let (mut video, mut audio, mut end) = (Vec::new(), Vec::new(), 0);
                    let mut decode = DecodeTimes::default();
                    parse_mp4_moof(
                        0,
                        body,
                        &bytes[..size + len],
                        &mut self.tracks,
                        Mp4Fragment {
                            video: &mut video,
                            audio: &mut audio,
                            duration: &mut end,
                            decode: Some(&mut decode),
                        },
                    )?;
                    let Some(start) = video
                        .iter()
                        .map(|c| c.timestamp_us)
                        .chain(audio.iter().map(|c| c.timestamp_us))
                        .min()
                    else {
                        return Err("fragment contains no samples".into());
                    };
                    if end <= start.max(0) as u64 {
                        return Err("invalid fragment duration".into());
                    }
                    match self.selection {
                        Some(Tracks::Video) => audio.clear(),
                        Some(Tracks::Audio) => video.clear(),
                        _ => {}
                    }
                    self.place(&mut video, &mut audio, &decode)?;
                    reindexed |= self.insert(video, audio)?;
                    pos += len;
                }
                _ => return Err("unexpected segment box".into()),
            }
            pos += size;
        }
        self.pending.drain(..pos);
        Ok(reindexed)
    }

    pub(crate) fn readers(
        &self,
        decoder: Arc<dyn MediaDecoder>,
        pictures: bool,
        waker: Option<Waker>,
    ) -> (Option<Track>, Option<Sound>) {
        let Some(media) = &self.media else {
            return (None, None);
        };
        let configs = media.lock().unwrap_or_else(PoisonError::into_inner);
        let track = configs
            .video_config
            .clone()
            .filter(|_| pictures)
            .map(|config| {
                let decoder = decoder.clone();
                let media = media.clone();
                let index = configs.current_config().unwrap_or(0);
                Track::from_reader(waker.clone(), move || {
                    let info = MediaInfo {
                        width: config.coded_width.unwrap_or(0),
                        height: config.coded_height.unwrap_or(0),
                        duration: f64::INFINITY,
                    };
                    let mut packets =
                        Packets::new(media, info, decoder.open_playback_decoder(&config)?);
                    packets.opener = Some(decoder);
                    packets.config = index;
                    Ok(Box::new(packets))
                })
            });
        let sound = configs.audio_config.clone().map(|config| {
            let media = media.clone();
            let index = configs.current_audio_config().unwrap_or(0);
            Sound::from_reader(waker, move || {
                let info = AudioInfo {
                    rate: config.sample_rate,
                    channels: config.number_of_channels as u16,
                    duration: f64::INFINITY,
                };
                let mut packets = Packets::new(media, info, decoder.open_audio_decoder(&config)?);
                packets.opener = Some(decoder);
                packets.config = index;
                Ok(Box::new(packets))
            })
        });
        (track, sound)
    }
}

struct Packets<I, D: ?Sized, F> {
    media: Arc<Mutex<SampleBuffer>>,
    info: I,
    decoder: Box<D>,
    next: usize,
    audio_end: Option<f64>,
    output: VecDeque<F>,
    // reopens the decoder where a keyframe or an audio chunk has another configuration
    opener: Option<Arc<dyn MediaDecoder>>,
    config: usize,
    // a flushed decoder starts at a keyframe again
    flushed: bool,
    // a decoder that failed was replaced with a plain one, which is not replaced again
    replaced: bool,
    // presentation time in microseconds of the last frame given out, and of the last one to
    // leave out where decoding starts over at an earlier keyframe
    given: Option<i64>,
    skip: Option<i64>,
}

impl SampleBuffer {
    fn current_config(&self) -> Option<usize> {
        let current = self.video_config.as_ref()?;
        self.video_configs.iter().position(|c| c == current)
    }

    fn current_audio_config(&self) -> Option<usize> {
        let current = self.audio_config.as_ref()?;
        self.audio_configs.iter().position(|c| c == current)
    }
}

impl<I, D: ?Sized, F> Packets<I, D, F> {
    fn new(media: Arc<Mutex<SampleBuffer>>, info: I, decoder: Box<D>) -> Self {
        Self {
            media,
            info,
            decoder,
            next: 0,
            audio_end: None,
            output: VecDeque::new(),
            opener: None,
            config: 0,
            flushed: false,
            replaced: false,
            given: None,
            skip: None,
        }
    }

    fn media(&self) -> MutexGuard<'_, SampleBuffer> {
        self.media.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Packets<MediaInfo, dyn VideoPacketDecoder, DecodedVideoFrame> {
    // goes back to the keyframe that chunk needs, if there is one before it
    fn rewind(&mut self, timestamp_us: i64) -> bool {
        let key = {
            let media = self.media();
            video_keyframe_index(&media.video_chunks, timestamp_us)
                .filter(|&key| media.video_chunks[key].timestamp_us <= timestamp_us)
        };
        let Some(key) = key.filter(|&key| key < self.next) else {
            return false;
        };
        self.next = key;
        self.skip = self.given;
        true
    }

    fn take(&mut self, frames: Vec<DecodedVideoFrame>) {
        let skip = self.skip;
        self.output.extend(
            frames
                .into_iter()
                .filter(|frame| skip.is_none_or(|skip| frame.timestamp_us > skip)),
        );
    }

    // a decoder may fail in the middle of a stream, as one on a gpu that went away does
    fn replace_decoder(&mut self, timestamp_us: i64) -> Result<bool, String> {
        let Some(opener) = self.opener.clone().filter(|_| !self.replaced) else {
            return Ok(false);
        };
        let config = self.media().video_configs.get(self.config).cloned();
        let Some(config) = config else {
            return Ok(false);
        };
        self.replaced = true;
        self.decoder = opener.open_video_decoder(&config)?;
        self.output.clear();
        Ok(self.rewind(timestamp_us))
    }
}

impl VideoReader for Packets<MediaInfo, dyn VideoPacketDecoder, DecodedVideoFrame> {
    fn info(&self) -> MediaInfo {
        self.info
    }

    fn seek(&mut self, seconds: f64) -> Result<(), String> {
        let index = video_keyframe_index(&self.media().video_chunks, (seconds * 1e6) as i64);
        self.next = index.unwrap_or(0);
        self.output.clear();
        self.flushed = false;
        self.given = None;
        self.skip = None;
        self.decoder.reset()
    }

    fn read(&mut self) -> Result<Option<VideoFrame>, String> {
        while self.output.is_empty() {
            let Some(chunk) = self.media().video_chunks.get(self.next).cloned() else {
                let frames = self.decoder.flush()?;
                self.flushed = true;
                self.take(frames);
                break;
            };
            if std::mem::take(&mut self.flushed)
                && chunk.kind != EncodedChunkKind::Key
                && self.rewind(chunk.timestamp_us)
            {
                continue;
            }
            if chunk.kind == EncodedChunkKind::Key
                && let Some(opener) = &self.opener
            {
                let switch = {
                    let media = self.media();
                    media
                        .key_configs
                        .get(&chunk.timestamp_us)
                        .filter(|&&config| config != self.config)
                        .map(|&config| (config, media.video_configs[config].clone()))
                };
                if let Some((index, config)) = switch {
                    let opener = opener.clone();
                    let frames = self.decoder.flush()?;
                    self.take(frames);
                    self.decoder = if self.replaced {
                        opener.open_video_decoder(&config)?
                    } else {
                        opener.open_playback_decoder(&config)?
                    };
                    self.info.width = config.coded_width.unwrap_or(self.info.width);
                    self.info.height = config.coded_height.unwrap_or(self.info.height);
                    self.config = index;
                }
            }
            self.next += 1;
            match self.decoder.decode(&chunk) {
                Ok(frames) => self.take(frames),
                Err(error) => {
                    if !self.replace_decoder(chunk.timestamp_us)? {
                        return Err(error);
                    }
                }
            }
        }
        Ok(self.output.pop_front().map(|decoded| {
            self.given = Some(decoded.timestamp_us);
            let mut frame = decoded.frame;
            frame.time = decoded.timestamp_us as f64 / 1e6;
            frame
        }))
    }
}

impl AudioReader for Packets<AudioInfo, dyn AudioPacketDecoder, DecodedAudioData> {
    fn info(&self) -> AudioInfo {
        self.info
    }

    fn seek(&mut self, seconds: f64) -> Result<(), String> {
        self.next = {
            let media = self.media();
            let index = audio_chunk_index(&media.audio_chunks, (seconds * 1e6) as i64).unwrap_or(0);
            // a vorbis decoder needs the preceding window for overlap-add after a seek
            if media
                .audio_config
                .as_ref()
                .is_some_and(|c| c.codec == "vorbis")
            {
                index.saturating_sub(1)
            } else {
                index
            }
        };
        self.audio_end = None;
        self.output.clear();
        self.decoder.reset()
    }

    fn read(&mut self) -> Result<Option<AudioChunk>, String> {
        while self.output.is_empty() {
            let Some(chunk) = self.media().audio_chunks.get(self.next).cloned() else {
                self.output.extend(self.decoder.flush()?);
                break;
            };
            // the audio queue holds consecutive samples without timestamps
            let sample = audio_sample(&chunk);
            if self.audio_end.is_some_and(|end| sample.start > end + TICK) {
                self.output.extend(self.decoder.flush()?);
                break;
            }
            let switch = {
                let media = self.media();
                let index = media.chunk_configs.get(&chunk.timestamp_us).copied();
                Some(index.unwrap_or(0))
                    .filter(|&index| index != self.config)
                    .and_then(|index| Some((index, media.audio_configs.get(index)?.clone())))
            };
            if let Some((index, config)) = switch
                && let Some(opener) = self.opener.clone()
            {
                self.output.extend(self.decoder.flush()?);
                self.decoder = opener.open_audio_decoder(&config)?;
                self.config = index;
            }
            self.audio_end = Some(sample.end);
            self.next += 1;
            self.output.extend(self.decoder.decode(&chunk)?);
        }
        let Some(data) = self.output.pop_front() else {
            return Ok(None);
        };
        if data.sample_rate != self.info.rate
            || data.number_of_channels != u32::from(self.info.channels)
        {
            return Err("fragment changed audio layout".into());
        }
        let samples = match data.format {
            AudioSampleFormat::F32 => data.samples,
            AudioSampleFormat::F32Planar => {
                let frames = data.number_of_frames as usize;
                let channels = usize::from(self.info.channels);
                (0..frames)
                    .flat_map(|i| (0..channels).map(move |ch| ch * frames + i))
                    .map(|index| data.samples[index])
                    .collect()
            }
        };
        Ok(Some(AudioChunk {
            time: data.timestamp_us as f64 / 1e6,
            samples,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const CLIP: &[u8] = include_bytes!("../../../tests/fixtures/fragmented.mp4");

    #[test]
    fn media_source_accepts_split_headers_and_payloads() {
        let mut segments = Segments::default();
        for byte in &CLIP[..1856] {
            segments.append(&[*byte]).unwrap();
        }
        assert_eq!(segments.end(), 0.0);
        segments.append(&CLIP[1856..1857]).unwrap();
        assert_eq!(segments.end(), 0.4);
        segments.append(&CLIP[1857..]).unwrap();
        assert_eq!(segments.end(), 1.0);
        assert_eq!(
            segments.media.unwrap().lock().unwrap().video_chunks.len(),
            10
        );
    }

    // gives one frame per chunk, and like a real decoder needs a keyframe first
    struct Strict {
        ready: bool,
        fails_at: Option<i64>,
    }

    impl VideoPacketDecoder for Strict {
        fn decode(&mut self, chunk: &EncodedVideoChunk) -> Result<Vec<DecodedVideoFrame>, String> {
            self.ready |= chunk.kind == EncodedChunkKind::Key;
            if !self.ready || self.fails_at == Some(chunk.timestamp_us) {
                return Err("no picture to build on".into());
            }
            Ok(vec![DecodedVideoFrame {
                timestamp_us: chunk.timestamp_us,
                duration_us: None,
                frame: VideoFrame {
                    time: 0.0,
                    width: 1,
                    height: 1,
                    bgra: vec![255; 4],
                    surface: None,
                },
            }])
        }

        fn flush(&mut self) -> Result<Vec<DecodedVideoFrame>, String> {
            self.reset().map(|()| Vec::new())
        }

        fn reset(&mut self) -> Result<(), String> {
            self.ready = false;
            Ok(())
        }
    }

    struct StrictHost;

    impl MediaDecoder for StrictHost {
        fn open(&self, _: &MediaSource) -> Result<Box<dyn VideoReader>, String> {
            Err("only packets".into())
        }

        fn open_video_decoder(
            &self,
            _: &VideoDecoderConfig,
        ) -> Result<Box<dyn VideoPacketDecoder>, String> {
            Ok(Box::new(Strict {
                ready: false,
                fails_at: None,
            }))
        }
    }

    fn strict_packets(
        chunks: usize,
        fails_at: Option<i64>,
    ) -> Packets<MediaInfo, dyn VideoPacketDecoder, DecodedVideoFrame> {
        let mut segments = Segments::default();
        segments.append(CLIP).unwrap();
        let media = segments.media.unwrap();
        media.lock().unwrap().video_chunks.truncate(chunks);
        let info = MediaInfo {
            duration: f64::INFINITY,
            width: 1,
            height: 1,
        };
        let decoder: Box<dyn VideoPacketDecoder> = Box::new(Strict {
            ready: false,
            fails_at,
        });
        let mut packets = Packets::new(media, info, decoder);
        packets.opener = Some(Arc::new(StrictHost));
        packets
    }

    fn times(
        packets: &mut Packets<MediaInfo, dyn VideoPacketDecoder, DecodedVideoFrame>,
    ) -> Vec<f64> {
        std::iter::from_fn(|| packets.read().unwrap())
            .map(|frame| frame.time)
            .collect()
    }

    #[test]
    fn video_that_ran_out_between_keyframes_goes_on_with_what_is_appended() {
        let expected = times(&mut strict_packets(10, None));
        assert_eq!(expected.len(), 10);
        let mut packets = strict_packets(2, None);
        assert_ne!(
            strict_packets(10, None).media().video_chunks[2].kind,
            EncodedChunkKind::Key
        );
        let mut read = times(&mut packets);
        assert_eq!(read, expected[..2]);
        let rest = strict_packets(10, None).media().video_chunks[2..].to_vec();
        packets.media().video_chunks.extend(rest);
        read.extend(times(&mut packets));
        assert_eq!(read, expected);
    }

    #[test]
    fn a_decoder_that_fails_mid_stream_is_replaced_without_losing_or_repeating_frames() {
        let expected = times(&mut strict_packets(10, None));
        let at = strict_packets(10, None).media().video_chunks[2].timestamp_us;
        assert_eq!(times(&mut strict_packets(10, Some(at))), expected);
    }

    #[test]
    fn a_sliver_between_files_counts_as_buffered_but_a_missing_frame_run_does_not() {
        let mut timeline = Timeline::default();
        let mut record = |start: f64, end: f64| {
            timeline.record(Sample {
                start,
                end,
                key: true,
                bytes: 1,
            });
            timeline.ranges.clone()
        };
        assert_eq!(record(0.0, 0.02), [(0.0, 0.02)]);
        assert_eq!(record(0.028, 0.048), [(0.0, 0.048)]);
        assert_eq!(record(0.2, 0.22), [(0.0, 0.048), (0.2, 0.22)]);
    }

    #[test]
    fn media_source_removes_dependencies_and_restores_quota() {
        let mut segments = Segments::default();
        segments.append(CLIP).unwrap();
        let bytes = segments.video.bytes;
        assert!(bytes > 0 && !segments.fits(LIMIT - bytes + 1));
        assert!(segments.remove(0.25, 0.6));
        assert_eq!(segments.buffered(false), [(0.0, 0.3), (0.8, 1.0)]);
        assert!(segments.fits(LIMIT - bytes + 1));
        assert!(!segments.remove(0.3, 0.8));
        assert!(segments.append(&CLIP[742..2367]).unwrap());
        assert_eq!(segments.buffered(false), [(0.0, 1.0)]);
        assert_eq!(segments.video.bytes, bytes);
        assert!(segments.remove(0.0, f64::INFINITY));
        assert!(segments.buffered(false).is_empty());
        assert_eq!(segments.video.bytes, 0);
        assert!(segments.fits(LIMIT));
        assert!(segments.initialized());
        segments.append(&CLIP[2367..]).unwrap();
        segments.append(&CLIP[742..1857]).unwrap();
        assert_eq!(segments.buffered(true), [(0.0, 0.4), (0.8, 1.0)]);
        segments.append(&CLIP[1857..2367]).unwrap();
        let media = segments.media.unwrap();
        let packets = media.lock().unwrap();
        assert_eq!(packets.video_chunks.len(), 10);
        for (i, packet) in packets.video_chunks.iter().enumerate() {
            assert_eq!(packet.timestamp_us, i as i64 * 100_000);
        }
    }

    #[test]
    fn media_source_evicts_only_played_groups_when_space_is_short() {
        let mut segments = Segments::default();
        segments.append(CLIP).unwrap();
        let len = LIMIT - segments.video.bytes + 1;
        assert!(!segments.evict(len - 1, 0.65));
        assert!(!segments.evict(LIMIT + 1, 0.65));
        assert!(!segments.evict(len, 0.3));
        assert_eq!(segments.buffered(false), [(0.0, 1.0)]);
        assert!(segments.evict(len, 0.65));
        assert!(segments.fits(len));
        assert_eq!(segments.buffered(false), [(0.4, 1.0)]);
        let mut audio = Segments::default();
        audio
            .append(include_bytes!(
                "../../../tests/fixtures/fragmented-audio.mp4"
            ))
            .unwrap();
        let len = LIMIT - audio.audio.bytes + 1;
        assert!(audio.evict(len, 0.41));
        assert!(audio.fits(len));
        assert!((audio.buffered(false)[0].0 - 0.405333).abs() <= TICK);
    }

    #[test]
    fn media_source_continues_a_fragment_that_starts_between_keyframes() {
        // the 0.4 s fragment's first sample flagged as depending on earlier frames
        let mut clip = CLIP.to_vec();
        clip[1957..1961].copy_from_slice(&[1, 1, 0, 0]);
        let mut segments = Segments::default();
        segments.append(&clip[..1857]).unwrap();
        segments.append(&clip[1857..2367]).unwrap();
        assert_eq!(segments.buffered(false), [(0.0, 0.8)]);
        let mut fresh = Segments::default();
        fresh.append(&clip[..742]).unwrap();
        fresh.append(&clip[1857..2367]).unwrap();
        assert!(fresh.buffered(false).is_empty());
        fresh.append(&clip[2367..]).unwrap();
        assert_eq!(fresh.buffered(false), [(0.8, 1.0)]);
        let mut aborted = Segments::default();
        aborted.append(&clip[..1857]).unwrap();
        aborted.abort();
        aborted.append(&clip[1857..2367]).unwrap();
        assert_eq!(aborted.buffered(false), [(0.0, 0.4)]);
        // trimming played media keeps the run, removing its last frame does not
        let mut clip = CLIP.to_vec();
        clip[2467..2471].copy_from_slice(&[1, 1, 0, 0]);
        let mut trimmed = Segments::default();
        trimmed.append(&clip[..2367]).unwrap();
        assert!(trimmed.remove(0.0, 0.4));
        trimmed.append(&clip[2367..]).unwrap();
        assert_eq!(trimmed.buffered(false), [(0.4, 1.0)]);
        let mut cut = Segments::default();
        cut.append(&clip[..2367]).unwrap();
        assert!(cut.remove(0.6, 0.8));
        cut.append(&clip[2367..]).unwrap();
        assert_eq!(cut.buffered(false), [(0.0, 0.6)]);
    }

    #[test]
    fn media_source_keeps_each_initialization_segments_configuration_for_its_keyframes() {
        let clip = include_bytes!("../../../tests/fixtures/switch.mp4");
        let mut segments = Segments::default();
        segments.append(&clip[..1587]).unwrap();
        segments.append(&clip[1587..]).unwrap();
        assert_eq!(segments.buffered(false), [(0.0, 0.8)]);
        let media = segments.media.unwrap();
        let media = media.lock().unwrap();
        let sizes = media
            .video_configs
            .iter()
            .map(|c| (c.coded_width, c.coded_height))
            .collect::<Vec<_>>();
        assert_eq!(sizes, [(Some(64), Some(48)), (Some(96), Some(54))]);
        let mut starts = media
            .key_configs
            .iter()
            .map(|(&t, &c)| (t, c))
            .collect::<Vec<_>>();
        starts.sort();
        assert_eq!(starts, [(0, 0), (400_000, 1)]);
    }

    #[test]
    fn media_source_intersects_tracks_across_holes() {
        let mut audio = Segments::default();
        audio
            .append(include_bytes!(
                "../../../tests/fixtures/fragmented-audio.mp4"
            ))
            .unwrap();
        let end = audio.end();
        assert_eq!(audio.buffered(false), [(0.0, end)]);
        assert!(audio.remove(0.4, 0.6));
        let a = audio.buffered(false);
        assert_eq!(a.len(), 2);
        assert!((a[0].1 - 0.405333).abs() <= TICK);
        assert!((a[1].0 - 0.618667).abs() <= TICK);
        let v = [(0.0, 0.2), (0.4, 1.0)];
        assert_eq!(
            intersect(&v, &a, false),
            [(0.0, 0.2), (0.4, a[0].1), (a[1].0, 1.0)]
        );
        assert_eq!(
            intersect(&a, &v, true),
            [(0.0, 0.2), (0.4, a[0].1), (a[1].0, end)]
        );
        assert!(intersect(&a, &[], true).is_empty());
    }

    #[test]
    fn media_source_rejects_bad_boxes_and_recovers_partial_appends_on_abort() {
        let mut segments = Segments::default();
        assert!(!segments.fits(LIMIT + 1));
        assert!(segments.append(&CLIP[742..1857]).is_err());
        segments.abort();
        assert!(segments.append(&[0; 8]).is_err());
        segments.abort();
        segments.append(&CLIP[..1000]).unwrap();
        segments.abort();
        segments.append(&CLIP[742..1857]).unwrap();
        assert_eq!(segments.end(), 0.4);
        assert!(segments.append(&CLIP[742..1857]).unwrap());
        assert_eq!(segments.end(), 0.4);
        assert_eq!(
            segments.media.unwrap().lock().unwrap().video_chunks.len(),
            4
        );
    }

    const VIDEO: &[u8] = include_bytes!("../../../tests/fixtures/stream-video.webm");

    fn near(ranges: &Ranges, expected: &[(f64, f64)]) {
        let close = ranges.len() == expected.len()
            && (ranges.iter().zip(expected))
                .all(|(a, b)| (a.0 - b.0).abs() <= TICK && (a.1 - b.1).abs() <= TICK);
        assert!(close, "{ranges:?} is not {expected:?}");
    }

    #[test]
    fn an_offset_moves_what_is_appended_after_it() {
        for (mime, bytes) in [("video/mp4", CLIP), ("video/webm", VIDEO)] {
            let mut segments = Segments::for_mime(mime);
            segments.append(bytes).unwrap();
            segments.set_offset(4.0);
            segments.append(bytes).unwrap();
            assert_eq!(segments.offset(), 4.0);
            near(&segments.buffered(false), &[(0.0, 1.0), (4.0, 5.0)]);
        }
    }

    #[test]
    fn a_sequence_puts_each_group_after_the_last() {
        for (mime, bytes) in [("video/mp4", CLIP), ("video/webm", VIDEO)] {
            let mut segments = Segments::for_mime(mime);
            segments.set_sequence(true);
            for _ in 0..3 {
                segments.append(bytes).unwrap();
            }
            near(&segments.buffered(false), &[(0.0, 3.0)]);
            segments.set_offset(9.0);
            segments.append(bytes).unwrap();
            near(&segments.buffered(false), &[(0.0, 3.0), (9.0, 10.0)]);
        }
    }

    #[test]
    fn switching_to_sequence_continues_the_last_coded_frame_group() {
        for (mime, bytes) in [("video/mp4", CLIP), ("video/webm", VIDEO)] {
            let mut segments = Segments::for_mime(mime);
            segments.append(bytes).unwrap();
            segments.set_sequence(true);
            segments.append(bytes).unwrap();
            near(&segments.buffered(false), &[(0.0, 2.0)]);
            assert_eq!(segments.offset(), 1.0);
            segments.set_sequence(false);
            segments.set_offset(4.0);
            segments.append(bytes).unwrap();
            segments.abort();
            segments.set_sequence(true);
            segments.append(bytes).unwrap();
            near(&segments.buffered(false), &[(0.0, 2.0), (4.0, 6.0)]);
            assert_eq!(segments.offset(), 5.0);
        }
    }

    #[test]
    fn moving_a_sequence_back_starts_a_new_group() {
        for (mime, bytes) in [("video/mp4", CLIP), ("video/webm", VIDEO)] {
            let mut segments = Segments::for_mime(mime);
            segments.set_sequence(true);
            segments.set_offset(3.0);
            segments.append(bytes).unwrap();
            segments.set_offset(0.0);
            segments.append(bytes).unwrap();
            segments.append(bytes).unwrap();
            near(&segments.buffered(false), &[(0.0, 2.0), (3.0, 4.0)]);
            assert_eq!(segments.offset(), 1.0);
        }
    }

    #[test]
    fn frames_outside_the_window_do_not_extend_a_sequence() {
        for (mime, bytes) in [("video/mp4", CLIP), ("video/webm", VIDEO)] {
            let mut segments = Segments::for_mime(mime);
            segments.set_sequence(true);
            segments.set_window(0.0, 0.02);
            segments.append(bytes).unwrap();
            near(&segments.buffered(false), &[]);
            segments.set_window(0.0, 0.5);
            segments.append(bytes).unwrap();
            near(&segments.buffered(false), &[(0.0, 0.5)]);
            segments.abort();
            segments.set_window(0.0, f64::INFINITY);
            segments.append(bytes).unwrap();
            near(&segments.buffered(false), &[(0.0, 1.5)]);
            assert_eq!(segments.offset(), 0.5);
        }
    }

    #[test]
    fn reordered_video_and_interleaved_sound_follow_their_own_decode_times() {
        let mut segments = Segments::default();
        segments.set_sequence(true);
        let mut video: Vec<_> = [0, 300, 100, 200]
            .into_iter()
            .map(|t| EncodedVideoChunk {
                kind: if t == 0 {
                    EncodedChunkKind::Key
                } else {
                    EncodedChunkKind::Delta
                },
                timestamp_us: t,
                duration_us: Some(100),
                data: Vec::new().into(),
            })
            .collect();
        let mut audio: Vec<_> = (0..20)
            .map(|i| EncodedAudioChunk {
                kind: EncodedChunkKind::Key,
                timestamp_us: i * 20,
                duration_us: Some(20),
                data: Vec::new().into(),
            })
            .collect();
        let decode = DecodeTimes {
            video: vec![0, 100, 200, 300],
            audio: Vec::new(),
        };
        segments.place(&mut video, &mut audio, &decode).unwrap();
        assert_eq!(
            video.iter().map(|c| c.timestamp_us).collect::<Vec<_>>(),
            [0, 300, 100, 200]
        );
        assert_eq!(audio.len(), 20);
        assert_eq!(segments.group_end, 400);
        assert_eq!(segments.offset(), 0.0);
    }

    #[test]
    fn a_gap_after_trimmed_frames_can_start_inside_a_fragment() {
        for (mime, bytes) in [("video/mp4", CLIP), ("video/webm", VIDEO)] {
            let mut segments = Segments::for_mime(mime);
            segments.set_sequence(true);
            segments.set_window(0.0, 0.5);
            segments.append(bytes).unwrap();
            near(&segments.buffered(false), &[(0.0, 0.5)]);
            assert_eq!(segments.offset(), -0.2);
            segments.set_window(0.0, f64::INFINITY);
            segments.append(bytes).unwrap();
            near(&segments.buffered(false), &[(0.0, 0.8)]);
            assert_eq!(segments.offset(), -0.2);
        }
    }

    #[test]
    fn a_window_keeps_whole_frames_from_the_next_keyframe_on() {
        for (mime, bytes) in [("video/mp4", CLIP), ("video/webm", VIDEO)] {
            let mut segments = Segments::for_mime(mime);
            segments.set_window(0.15, 0.95);
            segments.append(bytes).unwrap();
            near(&segments.buffered(false), &[(0.4, 0.9)]);
        }
    }

    #[test]
    fn another_type_needs_its_own_initialization_segment() {
        let mut segments = Segments::for_mime("video/mp4");
        segments.append(CLIP).unwrap();
        segments.change_type("video/webm");
        segments.set_offset(1.0);
        segments.append(VIDEO).unwrap();
        near(&segments.buffered(false), &[(0.0, 2.0)]);
        {
            let media = segments.media.as_ref().unwrap().lock().unwrap();
            assert_eq!(media.video_configs.len(), 2);
            assert_eq!(media.key_configs[&0], 0);
            assert_eq!(media.key_configs[&1_000_000], 1);
        }
        segments.change_type("video/webm");
        assert!(segments.append(&VIDEO[553..]).is_err());
    }

    #[test]
    fn audio_that_changes_codec_reopens_its_decoder() {
        const MP4: &[u8] = include_bytes!("../../../tests/fixtures/fragmented-audio.mp4");
        const WEBM: &[u8] = include_bytes!("../../../tests/fixtures/stream-audio.webm");
        let mut segments = Segments::for_mime("audio/mp4");
        segments.append(MP4).unwrap();
        let end = segments.end();
        segments.change_type("audio/webm");
        segments.set_offset(end + 1.0);
        segments.append(WEBM).unwrap();
        let media = segments.media.as_ref().unwrap().lock().unwrap();
        assert_eq!(media.audio_configs.len(), 2);
        let last = media.audio_chunks.last().unwrap().timestamp_us;
        assert_eq!(media.chunk_configs.get(&last), Some(&1));
        assert_eq!(
            media.chunk_configs.get(&media.audio_chunks[0].timestamp_us),
            None
        );
    }
}
