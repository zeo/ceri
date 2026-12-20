use super::*;
use crate::sound::{AudioInfo, Sound};
use std::collections::HashMap;

const LIMIT: usize = 64 * 1024 * 1024;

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
pub(crate) struct Segments {
    pending: Vec<u8>,
    ftyp: bool,
    tracks: HashMap<u32, Mp4FragmentTrackState>,
    media: Option<Arc<Mutex<DemuxedMedia>>>,
    stored: usize,
    pub(crate) start: f64,
    pub(crate) end: f64,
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
    pub(crate) fn initialized(&self) -> bool {
        self.media.is_some()
    }

    pub(crate) fn tracks(&self) -> Option<Tracks> {
        let video = self.tracks.values().any(|t| t.is_video);
        let audio = self.tracks.values().any(|t| !t.is_video);
        match (video, audio) {
            (true, true) => Some(Tracks::Both),
            (true, false) => Some(Tracks::Video),
            (false, true) => Some(Tracks::Audio),
            _ => None,
        }
    }

    pub(crate) fn fits(&self, len: usize) -> bool {
        self.stored + self.pending.len() + len <= LIMIT
    }

    pub(crate) fn abort(&mut self) {
        self.pending.clear();
        self.ftyp = false;
    }

    pub(crate) fn append(&mut self, data: &[u8]) -> Result<(), String> {
        self.pending.extend_from_slice(data);
        let mut pos = 0;
        while let Some((tag, header, size)) = next_box(&self.pending[pos..])? {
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
                    let media = mp4_header(body, &[], &mut tracks)?;
                    if let Some(old) = &self.media {
                        let old = old.lock().unwrap_or_else(PoisonError::into_inner);
                        if old.video_config != media.video_config
                            || old.audio_config != media.audio_config
                        {
                            return Err("segment changed decoder configuration".into());
                        }
                    } else {
                        self.media = Some(Arc::new(Mutex::new(media)));
                    }
                    self.tracks = tracks;
                    self.ftyp = false;
                }
                b"moof" if !self.ftyp => {
                    let Some(media) = &self.media else {
                        return Err("fragment before initialization segment".into());
                    };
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
                    parse_mp4_moof(
                        0,
                        body,
                        &bytes[..size + len],
                        &mut self.tracks,
                        &mut video,
                        &mut audio,
                        &mut end,
                    )?;
                    if video
                        .first()
                        .is_some_and(|c| c.kind != EncodedChunkKind::Key)
                    {
                        return Err("fragment must start at a video keyframe".into());
                    }
                    let Some(start) = video
                        .iter()
                        .map(|c| c.timestamp_us)
                        .chain(audio.iter().map(|c| c.timestamp_us))
                        .min()
                    else {
                        return Err("fragment contains no samples".into());
                    };
                    let start = start.max(0) as f64 / 1e6;
                    let end = end as f64 / 1e6;
                    if end <= start || (self.end > 0.0 && (start - self.end).abs() > 0.05) {
                        return Err("expected consecutive media fragments".into());
                    }
                    let mut media = media.lock().unwrap_or_else(PoisonError::into_inner);
                    if media.video_chunks.len()
                        + media.audio_chunks.len()
                        + video.len()
                        + audio.len()
                        > MAX_DEMUX_SAMPLES
                    {
                        return Err("too many buffered samples".into());
                    }
                    if self.end == 0.0 {
                        self.start = start;
                    }
                    self.end = end;
                    self.stored += size + len;
                    media.video_chunks.extend(video);
                    media.audio_chunks.extend(audio);
                    pos += len;
                }
                _ => return Err("unexpected segment box".into()),
            }
            pos += size;
        }
        self.pending.drain(..pos);
        Ok(())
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
                Track::from_reader(waker.clone(), move || {
                    let info = MediaInfo {
                        width: config.coded_width.unwrap_or(0),
                        height: config.coded_height.unwrap_or(0),
                        duration: f64::INFINITY,
                    };
                    Ok(Box::new(Packets::new(
                        media,
                        info,
                        decoder.open_video_decoder(&config)?,
                    )))
                })
            });
        let sound = configs.audio_config.clone().map(|config| {
            let media = media.clone();
            Sound::from_reader(waker, move || {
                let info = AudioInfo {
                    rate: config.sample_rate,
                    channels: config.number_of_channels as u16,
                    duration: f64::INFINITY,
                };
                Ok(Box::new(Packets::new(
                    media,
                    info,
                    decoder.open_audio_decoder(&config)?,
                )))
            })
        });
        (track, sound)
    }
}

struct Packets<I, D: ?Sized, F> {
    media: Arc<Mutex<DemuxedMedia>>,
    info: I,
    decoder: Box<D>,
    next: usize,
    output: VecDeque<F>,
}

impl<I, D: ?Sized, F> Packets<I, D, F> {
    fn new(media: Arc<Mutex<DemuxedMedia>>, info: I, decoder: Box<D>) -> Self {
        Self {
            media,
            info,
            decoder,
            next: 0,
            output: VecDeque::new(),
        }
    }

    fn media(&self) -> MutexGuard<'_, DemuxedMedia> {
        self.media.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl VideoReader for Packets<MediaInfo, dyn VideoPacketDecoder, DecodedVideoFrame> {
    fn info(&self) -> MediaInfo {
        self.info
    }

    fn seek(&mut self, seconds: f64) -> Result<(), String> {
        let index = self
            .media()
            .seek_video_keyframe_index((seconds * 1e6) as i64);
        self.next = index.unwrap_or(0);
        self.output.clear();
        self.decoder.reset()
    }

    fn read(&mut self) -> Result<Option<VideoFrame>, String> {
        while self.output.is_empty() {
            let Some(chunk) = self.media().video_chunks.get(self.next).cloned() else {
                self.output.extend(self.decoder.flush()?);
                break;
            };
            self.next += 1;
            self.output.extend(self.decoder.decode(&chunk)?);
        }
        Ok(self.output.pop_front().map(|decoded| {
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
        let index = self.media().seek_audio_chunk_index((seconds * 1e6) as i64);
        self.next = index.unwrap_or(0);
        self.output.clear();
        self.decoder.reset()
    }

    fn read(&mut self) -> Result<Option<AudioChunk>, String> {
        while self.output.is_empty() {
            let Some(chunk) = self.media().audio_chunks.get(self.next).cloned() else {
                self.output.extend(self.decoder.flush()?);
                break;
            };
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
        assert_eq!(segments.end, 0.0);
        segments.append(&CLIP[1856..1857]).unwrap();
        assert_eq!(segments.end, 0.4);
        segments.append(&CLIP[1857..]).unwrap();
        assert_eq!(segments.end, 1.0);
        assert_eq!(
            segments.media.unwrap().lock().unwrap().video_chunks.len(),
            10
        );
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
        assert_eq!(segments.end, 0.4);
        assert!(segments.append(&CLIP[742..1857]).is_err());
    }
}
