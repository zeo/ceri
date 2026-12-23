// packets of sound through an audio converter

use super::super::audio_config::{aac_specific_config, build_opus_head, to_interleaved_f32};
use super::super::{
    AudioDecoderConfig, AudioEncoderConfig, AudioPacketDecoder, AudioPacketEncoder,
    DecodedAudioData, EncodedAudioChunk, EncodedAudioPacket, EncodedChunkKind, MediaCodec,
};
use ceri_engine::MediaBytes;
use std::ffi::c_void;
use std::ptr::null_mut;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Format {
    rate: f64,
    id: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}

#[repr(C)]
struct Buffer {
    channels: u32,
    size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct BufferList {
    count: u32,
    buffer: Buffer,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Packet {
    start: i64,
    frames: u32,
    size: u32,
}

type Supply =
    extern "C" fn(*mut c_void, *mut u32, *mut BufferList, *mut *mut Packet, *mut c_void) -> i32;

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioConverterNew(
        from: *const Format,
        to: *const Format,
        converter: *mut *mut c_void,
    ) -> i32;
    fn AudioConverterDispose(converter: *mut c_void) -> i32;
    fn AudioConverterReset(converter: *mut c_void) -> i32;
    fn AudioConverterSetProperty(
        converter: *mut c_void,
        property: u32,
        size: u32,
        data: *const c_void,
    ) -> i32;
    fn AudioConverterGetProperty(
        converter: *mut c_void,
        property: u32,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
    fn AudioConverterFillComplexBuffer(
        converter: *mut c_void,
        supply: Supply,
        context: *mut c_void,
        packets: *mut u32,
        output: *mut BufferList,
        descriptions: *mut Packet,
    ) -> i32;
}

const fn code(name: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*name)
}

const BITRATE: u32 = code(b"brat");
const LARGEST_PACKET: u32 = code(b"xops");
const PRIMING: u32 = code(b"prim");
const INPUT_LAYOUT: u32 = code(b"icl ");
const OUTPUT_LAYOUT: u32 = code(b"ocl ");
// left, right, center, lfe, left and right surround
const FIVE_POINT_ONE: u32 = (121 << 16) | 6;
const PACKED_FLOAT: u32 = 1 | 8;
const OPUS_RATE: u32 = 48_000;
// what the supply answers once its data is taken, which leaves the stream open
const LATER: i32 = i32::from_be_bytes(*b"late");

fn pcm(rate: u32, channels: u32) -> Format {
    Format {
        rate: f64::from(rate),
        id: code(b"lpcm"),
        flags: PACKED_FLOAT,
        bytes_per_packet: channels * 4,
        frames_per_packet: 1,
        bytes_per_frame: channels * 4,
        channels,
        bits: 32,
        reserved: 0,
    }
}

fn compressed(id: &[u8; 4], rate: u32, channels: u32, frames: u32) -> Format {
    Format {
        rate: f64::from(rate),
        id: code(id),
        frames_per_packet: frames,
        channels,
        ..Format::default()
    }
}

struct Converter {
    converter: *mut c_void,
    // kept until the converter asks again, as it may read the data until then
    input: Vec<u8>,
}

// SAFETY: a converter works on whichever thread calls it, one at a time as calls take &mut self
unsafe impl Send for Converter {}

impl Drop for Converter {
    fn drop(&mut self) {
        // SAFETY: the converter was made by AudioConverterNew
        unsafe { AudioConverterDispose(self.converter) };
    }
}

struct Supplied {
    data: *mut c_void,
    size: u32,
    packets: u32,
    channels: u32,
    packet: Packet,
    done: i32,
}

extern "C" fn supply(
    _converter: *mut c_void,
    packets: *mut u32,
    buffers: *mut BufferList,
    descriptions: *mut *mut Packet,
    context: *mut c_void,
) -> i32 {
    // SAFETY: the context is the call's own, and the converter gives room for its answers
    unsafe {
        let supplied = &mut *context.cast::<Supplied>();
        *packets = std::mem::take(&mut supplied.packets);
        if *packets == 0 {
            (*buffers).buffer.size = 0;
            return supplied.done;
        }
        (*buffers).buffer.channels = supplied.channels;
        (*buffers).buffer.size = supplied.size;
        (*buffers).buffer.data = supplied.data;
        if !descriptions.is_null() {
            *descriptions = &raw mut supplied.packet;
        }
        0
    }
}

impl Converter {
    fn new(from: &Format, to: &Format) -> Result<Self, String> {
        let mut converter = null_mut();
        // SAFETY: both formats are live for the call
        match unsafe { AudioConverterNew(from, to, &mut converter) } {
            0 => Ok(Self {
                converter,
                input: Vec::new(),
            }),
            status => Err(format!("macOS cannot convert the sound ({status})")),
        }
    }

    fn set<T>(&self, property: u32, value: &T) -> Result<(), String> {
        // SAFETY: the size is the value's
        let status = unsafe {
            AudioConverterSetProperty(
                self.converter,
                property,
                size_of::<T>() as u32,
                (&raw const *value).cast(),
            )
        };
        match status {
            0 => Ok(()),
            _ => Err(format!("macOS refused a sound setting ({status})")),
        }
    }

    fn get<T: Default>(&self, property: u32) -> Option<T> {
        let mut value = T::default();
        let mut size = size_of::<T>() as u32;
        // SAFETY: at most the value's size is written
        let status = unsafe {
            AudioConverterGetProperty(self.converter, property, &mut size, (&raw mut value).cast())
        };
        (status == 0).then_some(value)
    }

    fn reset(&mut self) {
        // SAFETY: the converter is live
        unsafe { AudioConverterReset(self.converter) };
    }

    // the converter's output for the packets of input, one buffer with its packet count at a
    // time; done says whether the stream ends after them
    fn convert(
        &mut self,
        input: Vec<u8>,
        channels: u32,
        packets: u32,
        done: i32,
        (count, room): (u32, usize),
        mut each: impl FnMut(&[u8], u32),
    ) -> Result<(), String> {
        let mut last = std::mem::replace(&mut self.input, input);
        let mut supplied = Supplied {
            data: self.input.as_mut_ptr().cast(),
            size: self.input.len() as u32,
            packets,
            channels,
            packet: Packet {
                start: 0,
                frames: 0,
                size: self.input.len() as u32,
            },
            done,
        };
        // f32 keeps the output aligned for samples
        let mut output = vec![0.0f32; room.div_ceil(4)];
        let mut descriptions = vec![Packet::default(); count as usize];
        loop {
            let mut got = count;
            let mut buffers = BufferList {
                count: 1,
                buffer: Buffer {
                    channels,
                    size: (output.len() * 4) as u32,
                    data: output.as_mut_ptr().cast(),
                },
            };
            // SAFETY: the buffers hold count packets, and the input outlives the call
            let status = unsafe {
                AudioConverterFillComplexBuffer(
                    self.converter,
                    supply,
                    (&raw mut supplied).cast(),
                    &mut got,
                    &mut buffers,
                    descriptions.as_mut_ptr(),
                )
            };
            if status != 0 && status != LATER {
                return Err(format!("macOS could not convert the sound ({status})"));
            }
            if got > 0 {
                // SAFETY: the converter wrote this many bytes
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        output.as_ptr().cast::<u8>(),
                        buffers.buffer.size as usize,
                    )
                };
                each(bytes, got);
            }
            if status == LATER || got == 0 {
                last.clear();
                return Ok(());
            }
        }
    }
}

// 48 khz frames in an opus packet
fn opus_frames(packet: &[u8]) -> Option<u32> {
    let head = *packet.first()?;
    let size = usize::from((head >> 3) & 3);
    let frames = match head >> 3 {
        0..12 => [480, 960, 1920, 2880][size],
        12..16 => [480, 960][size & 1],
        _ => [120, 240, 480, 960][size],
    };
    let count = match head & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u32::from(packet.get(1)? & 63),
    };
    (1..=5760)
        .contains(&(frames * count))
        .then_some(frames * count)
}

// what the converter drops from the start of an opus stream, which readers count in the pre-skip
const OPUS_TRIM: usize = 120;

struct Decoder {
    converter: Converter,
    fresh: bool,
    from: Format,
    rate: u32,
    channels: u32,
    next: i64,
}

fn open_converter(from: &Format, rate: u32, channels: u32) -> Result<Converter, String> {
    let converter = Converter::new(from, &pcm(rate, channels))?;
    if channels == 6 {
        converter.set(OUTPUT_LAYOUT, &[FIVE_POINT_ONE, 0, 0])?;
    }
    Ok(converter)
}

pub(in super::super) fn open_audio_decoder(
    config: &AudioDecoderConfig,
) -> Result<Box<dyn AudioPacketDecoder>, String> {
    let channels = config.number_of_channels;
    let (from, rate) = match MediaCodec::from_rfc6381(&config.codec) {
        Some(MediaCodec::Aac) => {
            let kind = config
                .description
                .as_deref()
                .and_then(|description| description.first())
                .map_or(2, |byte| byte >> 3);
            let (id, frames) = match kind {
                5 => (b"aach", 2048),
                29 => (b"aacp", 2048),
                _ => (b"aac ", 1024),
            };
            (
                compressed(id, config.sample_rate, channels, frames),
                config.sample_rate,
            )
        }
        Some(MediaCodec::Opus) => (compressed(b"opus", OPUS_RATE, channels, 960), OPUS_RATE),
        _ => return Err(format!("unsupported audio codec: {}", config.codec)),
    };
    Ok(Box::new(Decoder {
        converter: open_converter(&from, rate, channels)?,
        fresh: true,
        from,
        rate,
        channels,
        next: 0,
    }))
}

impl Decoder {
    fn samples(&mut self, data: &[u8], packets: u32, done: i32) -> Result<Vec<f32>, String> {
        let frames = self.from.frames_per_packet;
        let room = (frames * self.channels * 4) as usize;
        let mut samples = Vec::new();
        self.converter.convert(
            data.to_vec(),
            self.channels,
            packets,
            done,
            (frames, room),
            |bytes, _| {
                samples.extend(
                    bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|sample| f32::from_ne_bytes(*sample)),
                );
            },
        )?;
        Ok(samples)
    }

    fn data(&mut self, time: i64, samples: Vec<f32>) -> Vec<DecodedAudioData> {
        if samples.is_empty() {
            return Vec::new();
        }
        let data = DecodedAudioData::from_interleaved(time, self.rate, self.channels, samples);
        self.next = time + data.duration_us as i64;
        vec![data]
    }
}

impl AudioPacketDecoder for Decoder {
    fn decode(&mut self, chunk: &EncodedAudioChunk) -> Result<Vec<DecodedAudioData>, String> {
        if chunk.data.is_empty() {
            return Err("encoded audio chunk data must not be empty".to_string());
        }
        if self.from.id == code(b"opus") {
            let frames = opus_frames(&chunk.data).ok_or("invalid opus packet")?;
            if frames != self.from.frames_per_packet {
                self.from.frames_per_packet = frames;
                self.converter = open_converter(&self.from, self.rate, self.channels)?;
                self.fresh = true;
            }
        }
        let mut samples = self.samples(&chunk.data, 1, LATER)?;
        let whole = (self.from.frames_per_packet * self.channels) as usize;
        if self.from.id == code(b"opus")
            && std::mem::take(&mut self.fresh)
            && samples.len() + OPUS_TRIM * self.channels as usize == whole
        {
            samples.splice(..0, vec![0.0; whole - samples.len()]);
        }
        Ok(self.data(chunk.timestamp_us, samples))
    }

    fn flush(&mut self) -> Result<Vec<DecodedAudioData>, String> {
        let samples = self.samples(&[], 0, 0)?;
        self.converter.reset();
        self.fresh = true;
        Ok(self.data(self.next, samples))
    }

    fn reset(&mut self) -> Result<(), String> {
        self.converter.reset();
        self.fresh = true;
        self.next = 0;
        Ok(())
    }
}

struct Encoder {
    converter: Converter,
    config: AudioEncoderConfig,
    description: MediaBytes,
    rate: u32,
    frames: u32,
    largest: usize,
    // whole packets of priming, which hold nothing the page gave
    priming: u32,
    skip: u32,
    start: Option<i64>,
    sent: i64,
    emitted_config: bool,
    from: Format,
    to: Format,
    // recent input a new converter starts from, and the frames and packets counted so far
    recent: Vec<f32>,
    fed: usize,
    made: usize,
    // whether a new converter still has to read the recent input, and the packets it repeats
    replays: bool,
    repeats: usize,
}

// packets a new converter makes before its output matches one that ran all along
const SETTLE: usize = 3;

fn open_encoding(from: &Format, to: &Format, bitrate: Option<u64>) -> Result<Converter, String> {
    let converter = Converter::new(from, to)?;
    if from.channels == 6 {
        converter.set(INPUT_LAYOUT, &[FIVE_POINT_ONE, 0, 0])?;
    }
    let bitrate = bitrate.unwrap_or(128_000).min(u64::from(u32::MAX)) as u32;
    converter.set(BITRATE, &bitrate)?;
    Ok(converter)
}

pub(in super::super) fn open_audio_encoder(
    config: &AudioEncoderConfig,
) -> Result<Box<dyn AudioPacketEncoder>, String> {
    let channels = config.number_of_channels;
    if config.sample_rate == 0 || channels == 0 {
        return Err("invalid audio encoder format".to_string());
    }
    let codec = MediaCodec::from_rfc6381(&config.codec);
    let (to, rate) = match codec {
        Some(MediaCodec::Aac) => (
            compressed(b"aac ", config.sample_rate, channels, 1024),
            config.sample_rate,
        ),
        Some(MediaCodec::Opus) => (compressed(b"opus", OPUS_RATE, channels, 960), OPUS_RATE),
        _ => return Err(format!("unsupported audio encoder codec: {}", config.codec)),
    };
    let from = pcm(config.sample_rate, channels);
    let converter = open_encoding(&from, &to, config.bitrate)?;
    let leading = converter
        .get::<[u32; 2]>(PRIMING)
        .map_or(0, |[leading, _]| leading);
    let description = match codec {
        Some(MediaCodec::Aac) => aac_specific_config(config.sample_rate, channels, None)?,
        _ => {
            let mut head = build_opus_head(config.sample_rate, channels, None)?;
            head[10..12].copy_from_slice(&(leading as u16).to_le_bytes());
            head
        }
    };
    let priming = leading / to.frames_per_packet;
    Ok(Box::new(Encoder {
        largest: converter.get::<u32>(LARGEST_PACKET).unwrap_or(0).max(1536) as usize,
        converter,
        config: config.clone(),
        description: MediaBytes::from(description),
        rate,
        frames: to.frames_per_packet,
        priming,
        skip: priming,
        start: None,
        sent: 0,
        emitted_config: false,
        from,
        to,
        recent: Vec::new(),
        fed: 0,
        made: 0,
        replays: false,
        repeats: 0,
    }))
}

impl Encoder {
    // input frames before a packet
    fn before(&self, packet: usize) -> usize {
        packet * self.frames as usize * self.config.sample_rate as usize / self.rate as usize
    }

    fn convert(&mut self, samples: &[f32], done: i32) -> Result<Vec<Vec<u8>>, String> {
        let channels = self.config.number_of_channels;
        let input = samples
            .iter()
            .flat_map(|sample| sample.to_ne_bytes())
            .collect();
        let mut encoded = Vec::new();
        self.converter.convert(
            input,
            channels,
            samples.len() as u32 / channels,
            done,
            (1, self.largest),
            |bytes, _| encoded.push(bytes.to_vec()),
        )?;
        Ok(encoded)
    }

    fn packets(&mut self, samples: &[f32], done: i32) -> Result<Vec<EncodedAudioPacket>, String> {
        let channels = self.config.number_of_channels;
        self.fed += samples.len() / channels as usize;
        self.recent.extend_from_slice(samples);
        let mut encoded = match self.replays {
            true => self.convert(&self.recent.clone(), done)?,
            false => self.convert(samples, done)?,
        };
        self.replays = false;
        let repeated = self.repeats.min(encoded.len());
        self.repeats -= repeated;
        encoded.drain(..repeated);
        self.made += encoded.len();
        let kept = self.fed - self.before(self.made.saturating_sub(SETTLE)).min(self.fed);
        let spare = self.recent.len().saturating_sub(kept * channels as usize);
        self.recent.drain(..spare);
        let microseconds =
            |packets: i64| packets * i64::from(self.frames) * 1_000_000 / i64::from(self.rate);
        let mut packets = Vec::new();
        for data in encoded {
            if self.skip > 0 {
                self.skip -= 1;
                continue;
            }
            let decoder_config = (!self.emitted_config).then(|| AudioDecoderConfig {
                codec: self.config.codec.clone(),
                sample_rate: self.config.sample_rate,
                number_of_channels: channels,
                description: Some(self.description.clone()),
            });
            self.emitted_config = true;
            packets.push(EncodedAudioPacket {
                chunk: EncodedAudioChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: self.start.unwrap_or(0) + microseconds(self.sent),
                    duration_us: Some(microseconds(1) as u64),
                    data: MediaBytes::from(data),
                },
                decoder_config,
            });
            self.sent += 1;
        }
        Ok(packets)
    }

    fn restart(&mut self) {
        self.converter.reset();
        self.skip = self.priming;
        self.start = None;
        self.sent = 0;
        self.recent.clear();
        self.fed = 0;
        self.made = 0;
        self.replays = false;
        self.repeats = 0;
    }
}

impl AudioPacketEncoder for Encoder {
    fn encode(&mut self, audio: &DecodedAudioData) -> Result<Vec<EncodedAudioPacket>, String> {
        if audio.number_of_channels != self.config.number_of_channels {
            return Err("the sound's channels differ from the encoder's".to_string());
        }
        self.start.get_or_insert(audio.timestamp_us);
        self.packets(&to_interleaved_f32(audio), LATER)
    }

    fn flush(&mut self) -> Result<Vec<EncodedAudioPacket>, String> {
        // nothing came in since the last flush, so only priming would come out
        if self.start.is_none() {
            return Ok(Vec::new());
        }
        let packets = self.packets(&[], 0)?;
        self.restart();
        Ok(packets)
    }

    fn reset(&mut self) -> Result<(), String> {
        self.restart();
        self.emitted_config = false;
        Ok(())
    }

    // a converter drops the input it holds when its bitrate changes, so a new one takes over
    fn reconfigure_bitrate(&mut self, bitrate: u64) -> Result<bool, String> {
        self.converter = open_encoding(&self.from, &self.to, Some(bitrate))?;
        self.config.bitrate = Some(bitrate);
        self.replays = true;
        self.repeats = self.made.min(SETTLE);
        Ok(true)
    }
}
