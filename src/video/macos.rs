// avfoundation reads the files it knows; webm goes through the engine's demuxer, and packets
// through videotoolbox and audiotoolbox

use super::{
    AudioChunk, AudioInfo, AudioPacketDecoder, AudioReader, CodecCapabilityDetail,
    CodecCapabilityMatrix, DecodedVideoFrame, EncodedAudioChunk, EncodedChunkKind,
    EncodedVideoChunk, MediaCodec, MediaInfo, MediaSource, VideoFrame, VideoPacketDecoder,
    VideoReader,
};
use std::collections::VecDeque;
use std::io::Read;

#[path = "macos_asset.rs"]
mod asset;
#[path = "macos_bits.rs"]
mod bits;
#[path = "macos_picture.rs"]
mod picture;
#[path = "macos_audio.rs"]
mod sound;

pub(super) use picture::{open_video_decoder, open_video_encoder};
pub(super) use sound::{open_audio_decoder, open_audio_encoder};

pub(super) fn warm_gpu() {}

pub(super) const TYPES: &[&str] = &[
    "video/mp4",
    "video/webm",
    "video/quicktime",
    "audio/mp4",
    "audio/mpeg",
    "audio/aac",
    "audio/webm",
    "audio/ogg",
];

const SOFTWARE: CodecCapabilityDetail = CodecCapabilityDetail {
    software: true,
    hardware: false,
};

pub(super) fn codec_capability_matrix() -> CodecCapabilityMatrix {
    let hardware = |codec| CodecCapabilityDetail {
        software: false,
        hardware: picture::decodes_in_hardware(codec),
    };
    let either = |codec| CodecCapabilityDetail {
        software: true,
        ..hardware(codec)
    };
    CodecCapabilityMatrix {
        h264: either(MediaCodec::H264),
        hevc: either(MediaCodec::Hevc),
        vp9: CodecCapabilityDetail {
            software: picture::decodes_vp9(),
            ..hardware(MediaCodec::Vp9)
        },
        av1: hardware(MediaCodec::Av1),
        opus: SOFTWARE,
        aac: SOFTWARE,
        ..CodecCapabilityMatrix::default()
    }
}

pub(super) fn encoder_capability_matrix() -> CodecCapabilityMatrix {
    CodecCapabilityMatrix {
        h264: SOFTWARE,
        opus: SOFTWARE,
        aac: SOFTWARE,
        ..CodecCapabilityMatrix::default()
    }
}

// none when the source is not webm; the file is only read whole when it is
fn webm(source: &MediaSource) -> Result<Option<ceri_engine::DemuxedMedia>, String> {
    const EBML: [u8; 4] = [0x1a, 0x45, 0xdf, 0xa3];
    match source {
        MediaSource::Bytes { body, .. } if body.starts_with(&EBML) => {
            MediaSource::demux_bytes(body).map(Some)
        }
        MediaSource::Bytes { .. } | MediaSource::Remote { .. } => Ok(None),
        MediaSource::File(path) => {
            let failed = |error| format!("could not read {}: {error}", path.display());
            let mut file = std::fs::File::open(path).map_err(failed)?;
            let mut body = Vec::new();
            (&mut file).take(4).read_to_end(&mut body).map_err(failed)?;
            if body != EBML {
                return Ok(None);
            }
            file.read_to_end(&mut body).map_err(failed)?;
            MediaSource::demux_bytes(&body).map(Some)
        }
    }
}

// a webm that does not say how long it is demuxes to zero
fn seconds(duration_us: u64) -> f64 {
    match duration_us {
        0 => f64::NAN,
        _ => duration_us as f64 / 1e6,
    }
}

pub(super) enum Reader {
    Asset(asset::AssetVideo),
    Webm(WebmVideo),
}

impl Reader {
    pub(super) fn open(source: &MediaSource) -> Result<Self, String> {
        match webm(source)? {
            Some(media) => WebmVideo::open(media).map(Self::Webm),
            None => asset::AssetVideo::open(source).map(Self::Asset),
        }
    }
}

impl VideoReader for Reader {
    fn info(&self) -> MediaInfo {
        match self {
            Self::Asset(video) => video.info(),
            Self::Webm(video) => video.info,
        }
    }

    fn last_frame_duration(&self) -> Option<f64> {
        match self {
            Self::Asset(video) => video.last_frame_duration(),
            Self::Webm(video) => video.last,
        }
    }

    fn seek(&mut self, seconds: f64) -> Result<(), String> {
        match self {
            Self::Asset(video) => video.seek(seconds),
            Self::Webm(video) => video.seek(seconds),
        }
    }

    fn read(&mut self) -> Result<Option<VideoFrame>, String> {
        match self {
            Self::Asset(video) => video.read(),
            Self::Webm(video) => video.read(),
        }
    }
}

pub(super) struct WebmVideo {
    decoder: Box<dyn VideoPacketDecoder>,
    chunks: Vec<EncodedVideoChunk>,
    next: usize,
    ready: VecDeque<DecodedVideoFrame>,
    info: MediaInfo,
    last: Option<f64>,
}

impl WebmVideo {
    fn open(media: ceri_engine::DemuxedMedia) -> Result<Self, String> {
        let config = media.video_config.ok_or("the webm has no video track")?;
        Ok(Self {
            decoder: open_video_decoder(&config)?,
            info: MediaInfo {
                duration: seconds(media.duration_us),
                width: config.coded_width.unwrap_or(0),
                height: config.coded_height.unwrap_or(0),
            },
            chunks: media.video_chunks,
            next: 0,
            ready: VecDeque::new(),
            last: None,
        })
    }

    fn seek(&mut self, seconds: f64) -> Result<(), String> {
        let target = (seconds * 1e6) as i64;
        self.next = self
            .chunks
            .iter()
            .rposition(|chunk| chunk.kind == EncodedChunkKind::Key && chunk.timestamp_us <= target)
            .unwrap_or(0);
        self.ready.clear();
        self.last = None;
        self.decoder.reset()
    }

    fn read(&mut self) -> Result<Option<VideoFrame>, String> {
        while self.ready.is_empty() {
            let Some(chunk) = self.chunks.get(self.next) else {
                self.ready.extend(self.decoder.flush()?);
                break;
            };
            self.next += 1;
            self.ready.extend(self.decoder.decode(chunk)?);
        }
        Ok(self.ready.pop_front().map(|decoded| {
            self.last = decoded.duration_us.map(|duration| duration as f64 / 1e6);
            decoded.frame
        }))
    }
}

pub(super) enum Sound {
    Asset(asset::AssetSound),
    Webm(WebmSound),
}

impl Sound {
    pub(super) fn open(source: &MediaSource) -> Result<Self, String> {
        match webm(source)? {
            Some(media) => WebmSound::open(media).map(Self::Webm),
            None => asset::AssetSound::open(source).map(Self::Asset),
        }
    }
}

impl AudioReader for Sound {
    fn info(&self) -> AudioInfo {
        match self {
            Self::Asset(sound) => sound.info(),
            Self::Webm(sound) => sound.info,
        }
    }

    fn seek(&mut self, seconds: f64) -> Result<(), String> {
        match self {
            Self::Asset(sound) => sound.seek(seconds),
            Self::Webm(sound) => sound.seek(seconds),
        }
    }

    fn read(&mut self) -> Result<Option<AudioChunk>, String> {
        match self {
            Self::Asset(sound) => sound.read(),
            Self::Webm(sound) => sound.read(),
        }
    }
}

pub(super) struct WebmSound {
    decoder: Box<dyn AudioPacketDecoder>,
    chunks: Vec<EncodedAudioChunk>,
    next: usize,
    info: AudioInfo,
    // where the next sound starts in microseconds, as block times are rounded to a tick
    clock: Option<f64>,
    // sound before this only settles the decoder
    from: f64,
}

impl WebmSound {
    fn open(media: ceri_engine::DemuxedMedia) -> Result<Self, String> {
        let config = media.audio_config.ok_or("the webm has no sound track")?;
        let mut chunks = media.audio_chunks;
        let rate = match MediaCodec::from_rfc6381(&config.codec) {
            Some(MediaCodec::Opus) => 48_000,
            _ => config.sample_rate,
        };
        // block times count the pre-skip, which is not heard
        if let Some([low, high]) = config
            .description
            .as_deref()
            .filter(|head| head.starts_with(b"OpusHead"))
            .and_then(|head| head.get(10..12))
        {
            let delay_us = i64::from(u16::from_le_bytes([*low, *high])) * 1000 / 48;
            for chunk in &mut chunks {
                chunk.timestamp_us -= delay_us;
            }
        }
        Ok(Self {
            decoder: open_audio_decoder(&config)?,
            info: AudioInfo {
                rate,
                channels: config.number_of_channels as u16,
                duration: seconds(media.duration_us),
            },
            chunks,
            next: 0,
            clock: None,
            from: 0.0,
        })
    }

    fn seek(&mut self, seconds: f64) -> Result<(), String> {
        const PREROLL_US: f64 = 80_000.0;
        self.from = (seconds * 1e6).max(0.0);
        self.next = self
            .chunks
            .partition_point(|chunk| chunk.timestamp_us as f64 <= self.from - PREROLL_US)
            .saturating_sub(1);
        self.clock = None;
        self.decoder.reset()
    }

    fn read(&mut self) -> Result<Option<AudioChunk>, String> {
        const TICK_US: f64 = 2_000.0;
        let channels = usize::from(self.info.channels);
        let frame_us = 1e6 / f64::from(self.info.rate);
        while let Some(chunk) = self.chunks.get(self.next) {
            self.next += 1;
            let mut samples = Vec::new();
            for data in self.decoder.decode(chunk)? {
                samples.extend(data.samples);
            }
            let stamp = chunk.timestamp_us as f64;
            let start = self
                .clock
                .filter(|clock| (clock - stamp).abs() < TICK_US)
                .unwrap_or(stamp);
            self.clock = Some(start + (samples.len() / channels) as f64 * frame_us);
            // only the last packet can be padded
            if self.next == self.chunks.len()
                && let Some(duration) = chunk.duration_us
            {
                samples.truncate((duration as f64 / frame_us).round() as usize * channels);
            }
            let early = ((self.from - start) / frame_us).round().max(0.0);
            samples.drain(..(early as usize * channels).min(samples.len()));
            if !samples.is_empty() {
                return Ok(Some(AudioChunk {
                    time: (start + early * frame_us) / 1e6,
                    samples,
                }));
            }
        }
        Ok(None)
    }
}
