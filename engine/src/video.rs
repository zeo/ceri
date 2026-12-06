// a media element's decoding, on a thread of its own: the decoder an embedder supplies opens
// the source and reads frames a little ahead of the playback clock, so script never waits on
// a codec and a long video is never held whole

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

use crate::bridge::Waker;
use crate::css::Color;
use crate::image::Image;
use crate::sound::AudioReader;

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
    Vp9,
    Av1,
    Opus,
    Aac,
}

impl MediaCodec {
    // maps rfc 6381 codec strings (e.g. avc1.42e01e, vp09.00.10.08, av01.0.04m.08, opus, mp4a.40.2)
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
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CodecCapabilities {
    pub h264: bool,
    pub vp9: bool,
    pub av1: bool,
    pub opus: bool,
    pub aac: bool,
}

impl CodecCapabilities {
    pub fn supports(self, codec: MediaCodec) -> bool {
        match codec {
            MediaCodec::H264 => self.h264,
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

    // "probably", "maybe" or "", as canPlayType answers for a MIME type
    fn can_play(&self, _mime_type: &str) -> &'static str {
        ""
    }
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
}
