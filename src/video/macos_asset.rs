// files avfoundation opens: mp4, quicktime, mp3, aac and wave

use super::{AudioChunk, AudioInfo, MediaInfo, MediaSource, VideoFrame};
use crate::objc::{Id, Size, array, class, msg, pool, string, text};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Time {
    pub(super) value: i64,
    pub(super) scale: i32,
    pub(super) flags: u32,
    pub(super) epoch: i64,
}

const VALID: u32 = 1;
const POSITIVE_INFINITY: u32 = 4;

impl Time {
    pub(super) fn microseconds(value: i64) -> Self {
        Self {
            value,
            scale: 1_000_000,
            flags: VALID,
            epoch: 0,
        }
    }

    // none for an invalid, infinite or indefinite time
    pub(super) fn seconds(self) -> Option<f64> {
        (self.flags & 0x1d == VALID && self.scale > 0)
            .then(|| self.value as f64 / f64::from(self.scale))
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TimeRange {
    start: Time,
    duration: Time,
}

#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMSampleBufferGetImageBuffer(sample: Id) -> Id;
    fn CMSampleBufferGetPresentationTimeStamp(sample: Id) -> Time;
    fn CMSampleBufferGetDuration(sample: Id) -> Time;
    fn CMSampleBufferGetDataBuffer(sample: Id) -> Id;
    fn CMBlockBufferGetDataLength(block: Id) -> usize;
    fn CMBlockBufferCopyDataBytes(block: Id, at: usize, size: usize, to: *mut c_void) -> i32;
    fn CMAudioFormatDescriptionGetStreamBasicDescription(format: Id) -> *const f64;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferLockBaseAddress(pixels: Id, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pixels: Id, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pixels: Id) -> *mut u8;
    fn CVPixelBufferGetBytesPerRow(pixels: Id) -> usize;
    fn CVPixelBufferGetWidth(pixels: Id) -> usize;
    fn CVPixelBufferGetHeight(pixels: Id) -> usize;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(object: Id);
}

pub(super) const BGRA: u32 = u32::from_be_bytes(*b"BGRA");
const LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
const READ_ONLY: u64 = 1;
const COMPLETED: isize = 2;

// SAFETY: the buffer is a live CVPixelBuffer of BGRA pixels
pub(super) unsafe fn bgra(pixels: Id) -> Result<(u32, u32, Vec<u8>), String> {
    // SAFETY: the pixels stay in place while they are locked, each row its stride from the last
    unsafe {
        if CVPixelBufferLockBaseAddress(pixels, READ_ONLY) != 0 {
            return Err("a decoded picture could not be read".to_string());
        }
        let (width, height) = (
            CVPixelBufferGetWidth(pixels),
            CVPixelBufferGetHeight(pixels),
        );
        let (base, stride) = (
            CVPixelBufferGetBaseAddress(pixels),
            CVPixelBufferGetBytesPerRow(pixels),
        );
        let mut rows = Vec::with_capacity(width * height * 4);
        if !base.is_null() {
            for row in 0..height {
                rows.extend_from_slice(std::slice::from_raw_parts(
                    base.add(row * stride),
                    width * 4,
                ));
            }
        }
        CVPixelBufferUnlockBaseAddress(pixels, READ_ONLY);
        match rows.is_empty() {
            true => Err("a decoded picture has no pixels".to_string()),
            false => Ok((width as u32, height as u32, rows)),
        }
    }
}

// media held in memory goes through a file, which is the only place avfoundation reads from
struct Input {
    path: PathBuf,
    temporary: bool,
}

impl Drop for Input {
    fn drop(&mut self) {
        if self.temporary {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Input {
    fn new(source: &MediaSource) -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (body, mime_type) = match source {
            MediaSource::File(path) => {
                return Ok(Self {
                    path: path.clone(),
                    temporary: false,
                });
            }
            MediaSource::Bytes { body, mime_type } => (body, mime_type),
            MediaSource::Remote { .. } => return Err("the source has not settled".to_string()),
        };
        // the name says the type, which avfoundation asks for before it looks inside
        let extension = match mime_type.split(';').next().unwrap_or_default().trim() {
            "audio/mpeg" => "mp3",
            "audio/aac" => "aac",
            "audio/mp4" => "m4a",
            "audio/wav" | "audio/wave" | "audio/x-wav" => "wav",
            "video/quicktime" => "mov",
            _ => "mp4",
        };
        let path = std::env::temp_dir().join(format!(
            "ceri-media-{}-{}.{extension}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let input = Self {
            path,
            temporary: true,
        };
        std::fs::write(&input.path, &body[..])
            .map_err(|error| format!("could not hold the media in a file: {error}"))?;
        Ok(input)
    }
}

pub(super) fn number(value: f64) -> Id {
    // SAFETY: the class method copies the number
    unsafe { msg!(class(c"NSNumber"), c"numberWithDouble:", value => f64; Id) }
}

pub(super) fn release_cf(object: Id) {
    if !object.is_null() {
        // SAFETY: the caller owns the reference it gives up
        unsafe { CFRelease(object) };
    }
}

pub(super) fn settings(pairs: &[(&str, f64)]) -> Id {
    let pairs: Vec<(Id, Id)> = pairs
        .iter()
        .map(|(key, value)| (string(key), number(*value)))
        .collect();
    dictionary(&pairs)
}

pub(super) fn dictionary(pairs: &[(Id, Id)]) -> Id {
    let (keys, values): (Vec<Id>, Vec<Id>) = pairs.iter().copied().unzip();
    // SAFETY: both arrays are live and as long as each other
    unsafe {
        msg!(
            class(c"NSDictionary"),
            c"dictionaryWithObjects:forKeys:",
            array(&values) => Id,
            array(&keys) => Id;
            Id
        )
    }
}

// a struct property read as an NSValue, which needs no struct return
// SAFETY: the object is live and the property a CMTime
unsafe fn time_of(object: Id, property: &str) -> Time {
    let mut time = Time::default();
    // SAFETY: the value holds a CMTime, the size given
    unsafe {
        let value = msg!(object, c"valueForKey:", string(property) => Id; Id);
        msg!(
            value,
            c"getValue:size:",
            (&raw mut time).cast() => *mut c_void,
            size_of::<Time>() => usize;
            ()
        );
    }
    time
}

struct Track {
    asset: Id,
    track: Id,
    settings: Id,
    reader: Id,
    output: Id,
    duration: f64,
    _input: Input,
}

// SAFETY: a reader's objects are used from one thread at a time, as the readers take &mut self
unsafe impl Send for Track {}

impl Drop for Track {
    fn drop(&mut self) {
        // SAFETY: each object was retained once, and a message to nil does nothing
        unsafe {
            msg!(self.reader, c"cancelReading"; ());
            for object in [
                self.output,
                self.reader,
                self.settings,
                self.track,
                self.asset,
            ] {
                msg!(object, c"release"; ());
            }
        }
    }
}

impl Track {
    fn open(source: &MediaSource, kind: &str) -> Result<Self, String> {
        let input = Input::new(source)?;
        // SAFETY: the objects are live in the pool, and what is kept is retained
        pool(|| unsafe {
            let url = msg!(
                class(c"NSURL"),
                c"fileURLWithPath:",
                string(&input.path.to_string_lossy()) => Id;
                Id
            );
            let asset = msg!(
                class(c"AVURLAsset"),
                c"URLAssetWithURL:options:",
                url => Id,
                std::ptr::null_mut() => Id;
                Id
            );
            let tracks = msg!(asset, c"tracksWithMediaType:", string(kind) => Id; Id);
            let track = msg!(tracks, c"firstObject"; Id);
            if track.is_null() {
                return Err("macOS found no track it can play in the media".to_string());
            }
            Ok(Self {
                asset: msg!(asset, c"retain"; Id),
                track: msg!(track, c"retain"; Id),
                settings: std::ptr::null_mut(),
                reader: std::ptr::null_mut(),
                output: std::ptr::null_mut(),
                duration: time_of(asset, "duration").seconds().unwrap_or(f64::NAN),
                _input: input,
            })
        })
    }

    // a reader goes forward once, so a seek takes a new one
    fn start(&mut self, seconds: f64) -> Result<(), String> {
        // SAFETY: the asset, track and settings are retained by self
        pool(|| unsafe {
            let mut error: Id = std::ptr::null_mut();
            let reader = msg!(
                class(c"AVAssetReader"),
                c"assetReaderWithAsset:error:",
                self.asset => Id,
                &raw mut error => *mut Id;
                Id
            );
            if reader.is_null() {
                return Err(reason(error));
            }
            let output = msg!(
                class(c"AVAssetReaderTrackOutput"),
                c"assetReaderTrackOutputWithTrack:outputSettings:",
                self.track => Id,
                self.settings => Id;
                Id
            );
            msg!(output, c"setAlwaysCopiesSampleData:", 0 => i8; ());
            if msg!(reader, c"canAddOutput:", output => Id; i8) == 0 {
                return Err("macOS cannot decode the media's track".to_string());
            }
            msg!(reader, c"addOutput:", output => Id; ());
            let range = TimeRange {
                start: Time::microseconds((seconds.max(0.0) * 1e6) as i64),
                duration: Time {
                    flags: VALID | POSITIVE_INFINITY,
                    ..Time::default()
                },
            };
            msg!(reader, c"setTimeRange:", range => TimeRange; ());
            if msg!(reader, c"startReading"; i8) == 0 {
                return Err(reason(msg!(reader, c"error"; Id)));
            }
            msg!(self.reader, c"cancelReading"; ());
            msg!(self.reader, c"release"; ());
            msg!(self.output, c"release"; ());
            self.reader = msg!(reader, c"retain"; Id);
            self.output = msg!(output, c"retain"; Id);
            Ok(())
        })
    }

    // what a function makes of the next sample; none at the end
    fn next<T>(&mut self, take: impl FnOnce(Id) -> Result<T, String>) -> Result<Option<T>, String> {
        // SAFETY: the sample is owned here and released after it is read
        pool(|| unsafe {
            let sample = msg!(self.output, c"copyNextSampleBuffer"; Id);
            if sample.is_null() {
                return match msg!(self.reader, c"status"; isize) {
                    COMPLETED => Ok(None),
                    _ => Err(reason(msg!(self.reader, c"error"; Id))),
                };
            }
            let taken = take(sample);
            CFRelease(sample);
            taken.map(Some)
        })
    }
}

// SAFETY: the error is nil or a live NSError
unsafe fn reason(error: Id) -> String {
    // SAFETY: as the caller's
    unsafe { text(msg!(error, c"localizedDescription"; Id)) }
        .unwrap_or_else(|| "macOS could not read the media".to_string())
}

pub(in crate::video) struct AssetVideo {
    track: Track,
    info: MediaInfo,
    last: Option<f64>,
}

impl AssetVideo {
    pub(super) fn open(source: &MediaSource) -> Result<Self, String> {
        let mut track = Track::open(source, "vide")?;
        // SAFETY: the track is live, and its size comes back in registers
        let size = unsafe { msg!(track.track, c"naturalSize"; Size) };
        let (width, height) = (size.width.round(), size.height.round());
        if !(1.0..=16_384.0).contains(&width) || !(1.0..=16_384.0).contains(&height) {
            return Err("the video has no size".to_string());
        }
        // the natural size has square pixels, so an anamorphic picture is stretched to it
        track.settings = pool(|| {
            let settings = settings(&[
                ("PixelFormatType", f64::from(BGRA)),
                ("Width", width),
                ("Height", height),
            ]);
            // SAFETY: the dictionary is live
            unsafe { msg!(settings, c"retain"; Id) }
        });
        track.start(0.0)?;
        let info = MediaInfo {
            duration: track.duration,
            width: width as u32,
            height: height as u32,
        };
        Ok(Self {
            track,
            info,
            last: None,
        })
    }

    pub(super) fn info(&self) -> MediaInfo {
        MediaInfo { ..self.info }
    }

    pub(super) fn last_frame_duration(&self) -> Option<f64> {
        self.last
    }

    pub(super) fn seek(&mut self, seconds: f64) -> Result<(), String> {
        self.last = None;
        self.track.start(seconds)
    }

    pub(super) fn read(&mut self) -> Result<Option<VideoFrame>, String> {
        loop {
            // SAFETY: the sample is live for the call
            let read = self.track.next(|sample| unsafe {
                let pixels = CMSampleBufferGetImageBuffer(sample);
                if pixels.is_null() {
                    return Ok(None);
                }
                let time = CMSampleBufferGetPresentationTimeStamp(sample).seconds();
                let (width, height, bgra) = bgra(pixels)?;
                let frame = VideoFrame {
                    time: time.unwrap_or_default(),
                    width,
                    height,
                    bgra,
                    surface: None,
                };
                Ok(Some((frame, CMSampleBufferGetDuration(sample).seconds())))
            })?;
            match read {
                None => return Ok(None),
                // a sample without a picture only marks an edit
                Some(None) => {}
                Some(Some((frame, duration))) => {
                    self.last = duration.filter(|duration| *duration > 0.0);
                    return Ok(Some(frame));
                }
            }
        }
    }
}

pub(in crate::video) struct AssetSound {
    track: Track,
    rate: u32,
    channels: u16,
}

impl AssetSound {
    pub(super) fn open(source: &MediaSource) -> Result<Self, String> {
        let mut track = Track::open(source, "soun")?;
        // SAFETY: the description starts with the rate, and its channels are the sixth u32 after
        let (rate, channels) = pool(|| unsafe {
            let formats = msg!(track.track, c"formatDescriptions"; Id);
            let format = msg!(formats, c"firstObject"; Id);
            if format.is_null() {
                return None;
            }
            let basic = CMAudioFormatDescriptionGetStreamBasicDescription(format);
            (!basic.is_null()).then(|| (*basic, *basic.add(1).cast::<u32>().add(5)))
        })
        .filter(|(rate, channels)| *rate >= 1.0 && (1..=32).contains(channels))
        .ok_or("the sound has no format")?;
        track.settings = pool(|| {
            let settings = settings(&[
                ("AVFormatIDKey", f64::from(LINEAR_PCM)),
                ("AVLinearPCMBitDepthKey", 32.0),
                ("AVLinearPCMIsFloatKey", 1.0),
                ("AVLinearPCMIsBigEndianKey", 0.0),
                ("AVLinearPCMIsNonInterleaved", 0.0),
            ]);
            // SAFETY: the dictionary is live
            unsafe { msg!(settings, c"retain"; Id) }
        });
        track.start(0.0)?;
        Ok(Self {
            track,
            rate: rate as u32,
            channels: channels as u16,
        })
    }

    pub(super) fn info(&self) -> AudioInfo {
        AudioInfo {
            rate: self.rate,
            channels: self.channels,
            duration: self.track.duration,
        }
    }

    pub(super) fn seek(&mut self, seconds: f64) -> Result<(), String> {
        self.track.start(seconds)
    }

    pub(super) fn read(&mut self) -> Result<Option<AudioChunk>, String> {
        // SAFETY: the sample is live for the call, and the bytes copied fill the samples exactly
        self.track.next(|sample| unsafe {
            let time = CMSampleBufferGetPresentationTimeStamp(sample).seconds();
            let block = CMSampleBufferGetDataBuffer(sample);
            let mut samples = Vec::new();
            if !block.is_null() {
                let count = CMBlockBufferGetDataLength(block) / size_of::<f32>();
                samples.resize(count, 0.0f32);
                let size = count * size_of::<f32>();
                if CMBlockBufferCopyDataBytes(block, 0, size, samples.as_mut_ptr().cast()) != 0 {
                    return Err("the decoded sound could not be read".to_string());
                }
            }
            Ok(AudioChunk {
                time: time.unwrap_or_default(),
                samples,
            })
        })
    }
}
