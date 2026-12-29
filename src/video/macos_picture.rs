// packets of pictures through videotoolbox, which takes h.264 as avcc and hands it back so,
// while pages and the engine's muxers trade annex b streams

use super::super::annexb;
use super::super::{
    DecodedVideoFrame, EncodedChunkKind, EncodedVideoChunk, EncodedVideoPacket,
    HardwareAcceleration, MediaCodec, VideoDecoderConfig, VideoEncodeOptions, VideoEncoderConfig,
    VideoFrame, VideoPacketDecoder, VideoPacketEncoder,
};
use super::asset::{BGRA, Time, bgra, dictionary, number, release_cf, settings};
use super::bits::reorder_depth;
use crate::objc::{Id, class, msg, pool, string};
use ceri_engine::MediaBytes;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, OnceLock, PoisonError};

type Encoded = extern "C" fn(*mut c_void, *mut c_void, i32, u32, Id);
type Decoded = extern "C" fn(*mut c_void, *mut c_void, i32, u32, Id, Time, Time);

#[repr(C)]
struct DecodedCallback {
    call: Decoded,
    context: *mut c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanFalse: Id;
    static kCFBooleanTrue: Id;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    fn VTIsHardwareDecodeSupported(codec: u32) -> u8;
    fn VTRegisterSupplementalVideoDecoderIfAvailable(codec: u32);
    fn VTDecompressionSessionCreate(
        allocator: *const c_void,
        format: Id,
        specification: Id,
        pixels: Id,
        callback: *const DecodedCallback,
        session: *mut Id,
    ) -> i32;
    fn VTDecompressionSessionDecodeFrame(
        session: Id,
        sample: Id,
        flags: u32,
        frame: *mut c_void,
        info: *mut u32,
    ) -> i32;
    fn VTDecompressionSessionWaitForAsynchronousFrames(session: Id) -> i32;
    fn VTDecompressionSessionInvalidate(session: Id);
    fn VTCompressionSessionCreate(
        allocator: *const c_void,
        width: i32,
        height: i32,
        codec: u32,
        specification: Id,
        pixels: Id,
        compressed: *const c_void,
        call: Encoded,
        context: *mut c_void,
        session: *mut Id,
    ) -> i32;
    fn VTCompressionSessionEncodeFrame(
        session: Id,
        pixels: Id,
        time: Time,
        duration: Time,
        options: Id,
        frame: *mut c_void,
        info: *mut u32,
    ) -> i32;
    fn VTCompressionSessionCompleteFrames(session: Id, until: Time) -> i32;
    fn VTCompressionSessionInvalidate(session: Id);
    fn VTSessionSetProperty(session: Id, key: Id, value: Id) -> i32;
    static kVTCompressionPropertyKey_RealTime: Id;
    static kVTCompressionPropertyKey_AllowFrameReordering: Id;
    static kVTCompressionPropertyKey_ProfileLevel: Id;
    static kVTCompressionPropertyKey_AverageBitRate: Id;
    static kVTCompressionPropertyKey_ExpectedFrameRate: Id;
    static kVTProfileLevel_H264_Baseline_AutoLevel: Id;
    static kVTProfileLevel_H264_Main_AutoLevel: Id;
    static kVTProfileLevel_H264_High_AutoLevel: Id;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: Id;
    static kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: Id;
    static kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: Id;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferCreate(
        allocator: *const c_void,
        width: usize,
        height: usize,
        format: u32,
        attributes: Id,
        pixels: *mut Id,
    ) -> i32;
    fn CVPixelBufferLockBaseAddress(pixels: Id, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pixels: Id, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pixels: Id) -> *mut u8;
    fn CVPixelBufferGetBytesPerRow(pixels: Id) -> usize;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: *const c_void,
        count: usize,
        sets: *const *const u8,
        sizes: *const usize,
        length_size: i32,
        format: *mut Id,
    ) -> i32;
    fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        allocator: *const c_void,
        count: usize,
        sets: *const *const u8,
        sizes: *const usize,
        length_size: i32,
        extensions: Id,
        format: *mut Id,
    ) -> i32;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        format: Id,
        index: usize,
        set: *mut *const u8,
        size: *mut usize,
        count: *mut usize,
        length_size: *mut i32,
    ) -> i32;
    fn CMVideoFormatDescriptionCreate(
        allocator: *const c_void,
        codec: u32,
        width: i32,
        height: i32,
        extensions: Id,
        format: *mut Id,
    ) -> i32;
    fn CMBlockBufferCreateWithMemoryBlock(
        allocator: *const c_void,
        memory: *mut c_void,
        size: usize,
        memory_allocator: *const c_void,
        source: *const c_void,
        offset: usize,
        length: usize,
        flags: u32,
        block: *mut Id,
    ) -> i32;
    fn CMBlockBufferReplaceDataBytes(
        from: *const c_void,
        block: Id,
        offset: usize,
        size: usize,
    ) -> i32;
    fn CMBlockBufferGetDataLength(block: Id) -> usize;
    fn CMBlockBufferCopyDataBytes(block: Id, at: usize, size: usize, to: *mut c_void) -> i32;
    fn CMSampleBufferCreateReady(
        allocator: *const c_void,
        block: Id,
        format: Id,
        samples: isize,
        timings: isize,
        timing: *const Timing,
        sizes: isize,
        size: *const usize,
        sample: *mut Id,
    ) -> i32;
    fn CMSampleBufferGetDataBuffer(sample: Id) -> Id;
    fn CMSampleBufferGetFormatDescription(sample: Id) -> Id;
    fn CMSampleBufferGetPresentationTimeStamp(sample: Id) -> Time;
    fn CMSampleBufferGetDuration(sample: Id) -> Time;
}

#[repr(C)]
struct Timing {
    duration: Time,
    presentation: Time,
    decode: Time,
}

const ASSURE_MEMORY_NOW: u32 = 1;

fn failed(what: &str, status: i32) -> String {
    format!("videotoolbox could not {what} ({status})")
}

fn four_cc(codec: MediaCodec) -> Option<u32> {
    Some(u32::from_be_bytes(match codec {
        MediaCodec::H264 => *b"avc1",
        MediaCodec::Hevc => *b"hvc1",
        MediaCodec::Vp9 => *b"vp09",
        MediaCodec::Av1 => *b"av01",
        _ => return None,
    }))
}

pub(super) fn decodes_in_hardware(codec: MediaCodec) -> bool {
    four_cc(codec).is_some_and(|codec| {
        // SAFETY: both calls take a codec type alone
        unsafe {
            VTRegisterSupplementalVideoDecoderIfAvailable(codec);
            VTIsHardwareDecodeSupported(codec) != 0
        }
    })
}

// whether vp9 opens, which counts apple's software decoder in
pub(super) fn decodes_vp9() -> bool {
    static OPENS: OnceLock<bool> = OnceLock::new();
    *OPENS.get_or_init(|| {
        decodes_in_hardware(MediaCodec::Vp9);
        Format::from_atom(MediaCodec::Vp9, &vp9_atom("vp09.00.10.08"), (64, 64))
            .and_then(|format| Session::open(&format, HardwareAcceleration::NoPreference))
            .is_ok()
    })
}

fn decodes(codec: MediaCodec) -> bool {
    match codec {
        MediaCodec::Vp9 => decodes_vp9(),
        MediaCodec::Av1 => decodes_in_hardware(codec),
        _ => four_cc(codec).is_some(),
    }
}

struct Format(Id);

impl Drop for Format {
    fn drop(&mut self) {
        release_cf(self.0);
    }
}

impl Format {
    // the sets are nals without start codes
    fn from_sets(codec: MediaCodec, sets: &[Vec<u8>]) -> Result<Self, String> {
        let pointers: Vec<*const u8> = sets.iter().map(|set| set.as_ptr()).collect();
        let sizes: Vec<usize> = sets.iter().map(Vec::len).collect();
        let mut format = null_mut();
        // SAFETY: the pointers and sizes describe the live sets, which are copied
        let status = unsafe {
            if codec == MediaCodec::H264 {
                CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    null(),
                    sets.len(),
                    pointers.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    &mut format,
                )
            } else {
                CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    null(),
                    sets.len(),
                    pointers.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    null_mut(),
                    &mut format,
                )
            }
        };
        match status {
            0 => Ok(Self(format)),
            _ => Err(failed("read the parameter sets", status)),
        }
    }

    fn from_atom(codec: MediaCodec, atom: &[u8], size: (u32, u32)) -> Result<Self, String> {
        let name = match codec {
            MediaCodec::Vp9 => "vpcC",
            _ => "av1C",
        };
        let kind = four_cc(codec).ok_or("videotoolbox has no such codec")?;
        pool(|| {
            let mut format = null_mut();
            // SAFETY: the data copies the atom, and the description retains the dictionaries
            let status = unsafe {
                let data = msg!(
                    class(c"NSData"),
                    c"dataWithBytes:length:",
                    atom.as_ptr() => *const u8,
                    atom.len() => usize;
                    Id
                );
                let atoms = dictionary(&[(string(name), data)]);
                CMVideoFormatDescriptionCreate(
                    null(),
                    kind,
                    size.0 as i32,
                    size.1 as i32,
                    dictionary(&[(string("SampleDescriptionExtensionAtoms"), atoms)]),
                    &mut format,
                )
            };
            match status {
                0 => Ok(Self(format)),
                _ => Err(failed("describe the video", status)),
            }
        })
    }
}

// the numbers after a dotted codec name, as in vp09.00.10.08
fn fields(codec: &str) -> Vec<u8> {
    codec
        .split('.')
        .skip(1)
        .map(|field| {
            field
                .trim_end_matches(|letter: char| !letter.is_ascii_digit())
                .parse()
                .unwrap_or(0)
        })
        .collect()
}

fn vp9_atom(codec: &str) -> Vec<u8> {
    let fields = fields(codec);
    let field = |index: usize, otherwise: u8| fields.get(index).copied().unwrap_or(otherwise);
    let packed = (field(2, 8) << 4) | (field(3, 1) << 1) | field(7, 0);
    let (primaries, transfer, matrix) = (field(4, 1), field(5, 1), field(6, 1));
    vec![
        1,
        0,
        0,
        0,
        field(0, 0),
        field(1, 10),
        packed,
        primaries,
        transfer,
        matrix,
        0,
        0,
    ]
}

fn av1_atom(codec: &str, header: &[u8]) -> Vec<u8> {
    let fields = fields(codec);
    let field = |index: usize| fields.get(index).copied().unwrap_or(0);
    let high_tier = codec
        .split('.')
        .nth(2)
        .is_some_and(|level| level.ends_with('H'));
    let depth = match field(3) {
        10 => 0x40,
        12 => 0x60,
        _ => 0,
    };
    // 4:2:0, the only sampling the main profile has
    let packed = (u8::from(high_tier) << 7) | depth | 0x0c;
    let mut atom = vec![0x81, (field(0) << 5) | (field(1) & 31), packed, 0];
    atom.extend_from_slice(header);
    atom
}

// the sequence header obu of a key frame, its size field included
fn av1_sequence_header(data: &[u8]) -> Option<&[u8]> {
    let mut at = 0;
    while let Some(&head) = data.get(at) {
        let mut body = at + 1 + usize::from(head & 4 != 0);
        if head & 2 == 0 {
            return None;
        }
        let mut size = 0usize;
        for shift in 0..8 {
            let byte = *data.get(body)?;
            body += 1;
            size |= usize::from(byte & 127) << (shift * 7);
            if byte & 128 == 0 {
                break;
            }
        }
        let end = body.checked_add(size)?;
        if (head >> 3) & 15 == 1 {
            return data.get(at..end);
        }
        at = end;
    }
    None
}

// boxed so the address given to videotoolbox stays put
type Output = Mutex<Vec<Result<DecodedVideoFrame, String>>>;

struct Session {
    session: Id,
    output: Box<Output>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: frames in flight finish first, so no callback outlives the output
        unsafe {
            VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            VTDecompressionSessionInvalidate(self.session);
        }
        release_cf(self.session);
    }
}

extern "C" fn decoded(
    context: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    _info: u32,
    pixels: Id,
    time: Time,
    duration: Time,
) {
    // SAFETY: the context is the output the session outlives
    let output = unsafe { &*context.cast::<Output>() };
    let frame = if status != 0 {
        Err(failed("decode a frame", status))
    } else if pixels.is_null() {
        return;
    } else {
        // SAFETY: the pixels are live for the call and bgra as the session asked
        unsafe { bgra(pixels) }.map(|(width, height, bgra)| DecodedVideoFrame {
            timestamp_us: time.value,
            duration_us: duration.seconds().map(|_| duration.value as u64),
            frame: VideoFrame {
                time: time.value as f64 / 1e6,
                width,
                height,
                bgra,
                surface: None,
            },
        })
    };
    output
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(frame);
}

fn specification(key: Id, acceleration: HardwareAcceleration) -> Id {
    match acceleration {
        // the specification takes a cfboolean, not a numeric zero
        HardwareAcceleration::PreferSoftware => dictionary(&[(key, unsafe { kCFBooleanFalse })]),
        _ => null_mut(),
    }
}

impl Session {
    fn open(format: &Format, acceleration: HardwareAcceleration) -> Result<Self, String> {
        let output: Box<Output> = Box::default();
        let mut session = null_mut();
        let callback = DecodedCallback {
            call: decoded,
            context: (&raw const *output).cast_mut().cast(),
        };
        // SAFETY: the output is boxed and dropped after the session
        let status = pool(|| unsafe {
            VTDecompressionSessionCreate(
                null(),
                format.0,
                specification(
                    kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder,
                    acceleration,
                ),
                settings(&[("PixelFormatType", f64::from(BGRA))]),
                &callback,
                &mut session,
            )
        });
        match status {
            0 => Ok(Self { session, output }),
            _ => Err(failed("open a decoder", status)),
        }
    }

    fn decode(
        &self,
        format: &Format,
        chunk: &EncodedVideoChunk,
        data: &[u8],
    ) -> Result<Vec<DecodedVideoFrame>, String> {
        let time = Time::microseconds(chunk.timestamp_us);
        let timing = Timing {
            duration: chunk.duration_us.map_or_else(Time::default, |duration| {
                Time::microseconds(duration as i64)
            }),
            presentation: time,
            decode: Time::default(),
        };
        let (mut block, mut sample) = (null_mut(), null_mut());
        // SAFETY: the block owns memory of the data's size, the sample retains the block, and a
        // decode without flags calls back before it returns
        let status = unsafe {
            let mut status = CMBlockBufferCreateWithMemoryBlock(
                null(),
                null_mut(),
                data.len(),
                null(),
                null(),
                0,
                data.len(),
                ASSURE_MEMORY_NOW,
                &mut block,
            );
            if status == 0 {
                status = CMBlockBufferReplaceDataBytes(data.as_ptr().cast(), block, 0, data.len());
            }
            if status == 0 {
                let size = data.len();
                status = CMSampleBufferCreateReady(
                    null(),
                    block,
                    format.0,
                    1,
                    1,
                    &timing,
                    1,
                    &size,
                    &mut sample,
                );
            }
            if status == 0 {
                status = VTDecompressionSessionDecodeFrame(
                    self.session,
                    sample,
                    0,
                    null_mut(),
                    null_mut(),
                );
            }
            status
        };
        release_cf(sample);
        release_cf(block);
        let frames =
            std::mem::take(&mut *self.output.lock().unwrap_or_else(PoisonError::into_inner));
        if status != 0 {
            return Err(failed("decode a frame", status));
        }
        frames.into_iter().collect()
    }
}

// the nals between annex b start codes
fn nals(data: &[u8]) -> Vec<&[u8]> {
    let starts: Vec<usize> = data
        .windows(3)
        .enumerate()
        .filter(|(_, window)| *window == [0, 0, 1])
        .map(|(at, _)| at)
        .collect();
    starts
        .iter()
        .enumerate()
        .map(|(index, &start)| {
            let end = starts.get(index + 1).copied().unwrap_or(data.len());
            let nal = &data[start + 3..end];
            let padding = nal.iter().rev().take_while(|byte| **byte == 0).count();
            &nal[..nal.len() - padding]
        })
        .filter(|nal| !nal.is_empty())
        .collect()
}

// an hvcc record read into what parse_avcc makes of an avcc one
fn parse_hvcc(description: &[u8]) -> Result<annexb::AvccConfig, String> {
    let truncated = || "truncated hvcC description".to_string();
    let head = description.get(..23).ok_or_else(truncated)?;
    let mut param_sets = Vec::new();
    let mut at = 23;
    let short = |at: usize| {
        description
            .get(at..at + 2)
            .map(|bytes| usize::from(u16::from_be_bytes([bytes[0], bytes[1]])))
            .ok_or_else(truncated)
    };
    for _ in 0..head[22] {
        let count = short(at + 1)?;
        at += 3;
        for _ in 0..count {
            let size = short(at)?;
            at += 2;
            param_sets.extend_from_slice(&[0, 0, 0, 1]);
            param_sets.extend_from_slice(description.get(at..at + size).ok_or_else(truncated)?);
            at += size;
        }
    }
    Ok(annexb::AvccConfig {
        nal_len_size: usize::from(head[21] & 3) + 1,
        param_sets,
    })
}

struct Decoder {
    codec: MediaCodec,
    config: VideoDecoderConfig,
    lengths: Option<annexb::AvccConfig>,
    // what the format was made from: parameter sets, or one atom
    sets: Vec<Vec<u8>>,
    size: (u32, u32),
    open: Option<(Session, Format)>,
    // frames that wait for ones shown before them
    held: Vec<DecodedVideoFrame>,
    depth: usize,
}

// SAFETY: the session and format are used from one thread at a time, as decoding takes &mut self
unsafe impl Send for Decoder {}

pub(in super::super) fn open_video_decoder(
    config: &VideoDecoderConfig,
) -> Result<Box<dyn VideoPacketDecoder>, String> {
    let codec = MediaCodec::from_rfc6381(&config.codec)
        .filter(|codec| decodes(*codec))
        .ok_or_else(|| format!("unsupported video codec: {}", config.codec))?;
    let description = config
        .description
        .as_deref()
        .filter(|description| !description.is_empty() && !annexb::has_start_code(description));
    let lengths = match (codec, description) {
        (MediaCodec::H264, Some(description)) => Some(annexb::parse_avcc(description)?),
        (MediaCodec::Hevc, Some(description)) => Some(parse_hvcc(description)?),
        _ => None,
    };
    let mut decoder = Decoder {
        codec,
        config: config.clone(),
        lengths,
        sets: Vec::new(),
        size: (0, 0),
        open: None,
        held: Vec::new(),
        depth: 0,
    };
    if let Some(lengths) = &decoder.lengths {
        let sets = parameter_sets(codec, &nals(&lengths.param_sets));
        if !sets.is_empty() {
            decoder.reopen(sets, (0, 0))?;
        }
    }
    // apple's vp9 decoder refuses small pictures, which the caller should hear of before a frame
    if codec == MediaCodec::Vp9
        && let Some(size) = config.coded_width.zip(config.coded_height)
    {
        decoder.reopen(vec![decoder.vp9_atom()], size)?;
    }
    Ok(Box::new(decoder))
}

fn is_parameter_set(codec: MediaCodec, nal: &[u8]) -> bool {
    match codec {
        MediaCodec::H264 => matches!(nal[0] & 31, 7 | 8),
        _ => matches!((nal[0] >> 1) & 63, 32..=34),
    }
}

// each set once, in the order they first come
fn parameter_sets(codec: MediaCodec, nals: &[&[u8]]) -> Vec<Vec<u8>> {
    let mut sets: Vec<Vec<u8>> = Vec::new();
    for nal in nals.iter().filter(|nal| is_parameter_set(codec, nal)) {
        if !sets.iter().any(|set| set == nal) {
            sets.push(nal.to_vec());
        }
    }
    sets
}

impl Decoder {
    fn vp9_atom(&self) -> Vec<u8> {
        self.config
            .description
            .as_deref()
            .filter(|description| description.len() >= 12)
            .map_or_else(|| vp9_atom(&self.config.codec), <[u8]>::to_vec)
    }

    fn reopen(&mut self, sets: Vec<Vec<u8>>, size: (u32, u32)) -> Result<(), String> {
        if self.open.is_some() && self.sets == sets && self.size == size {
            return Ok(());
        }
        self.open = None;
        let format = match self.codec {
            MediaCodec::H264 | MediaCodec::Hevc => Format::from_sets(self.codec, &sets)?,
            _ => Format::from_atom(self.codec, &sets[0], size)?,
        };
        let session = Session::open(&format, self.config.hardware_acceleration)
            .or_else(|_| Session::open(&format, HardwareAcceleration::NoPreference))?;
        self.depth =
            reorder_depth(self.codec, &sets).unwrap_or(if self.config.optimize_for_latency {
                0
            } else {
                16
            });
        self.open = Some((session, format));
        self.sets = sets;
        self.size = size;
        Ok(())
    }

    fn prepare(&mut self, chunk: &EncodedVideoChunk) -> Result<Vec<u8>, String> {
        let key = chunk.kind == EncodedChunkKind::Key;
        if matches!(self.codec, MediaCodec::H264 | MediaCodec::Hevc) {
            let stream = annexb::to_annexb(&chunk.data, self.lengths.as_ref(), key)?;
            let nals = nals(&stream);
            let sets = parameter_sets(self.codec, &nals);
            if !sets.is_empty() {
                self.reopen(sets, (0, 0))?;
            }
            let mut data = Vec::with_capacity(stream.len());
            for nal in nals.iter().filter(|nal| !is_parameter_set(self.codec, nal)) {
                data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                data.extend_from_slice(nal);
            }
            return Ok(data);
        }
        if key {
            let coded = self.config.coded_width.zip(self.config.coded_height);
            let (atom, size) = match self.codec {
                MediaCodec::Vp9 => (
                    self.vp9_atom(),
                    super::bits::vp9_size(&chunk.data).or(coded),
                ),
                _ => (
                    match self.config.description.as_deref() {
                        Some(description) if !description.is_empty() => description.to_vec(),
                        _ => av1_atom(
                            &self.config.codec,
                            av1_sequence_header(&chunk.data)
                                .ok_or("the av1 key frame has no sequence header")?,
                        ),
                    },
                    coded,
                ),
            };
            let (width, height) = size.ok_or("the video has no coded size")?;
            self.reopen(vec![atom], (width, height))?;
        }
        Ok(chunk.data.to_vec())
    }

    fn release(&mut self, keep: usize) -> Vec<DecodedVideoFrame> {
        self.held.sort_by_key(|frame| frame.timestamp_us);
        let ready = self.held.len().saturating_sub(keep);
        self.held.drain(..ready).collect()
    }
}

impl VideoPacketDecoder for Decoder {
    fn decode(&mut self, chunk: &EncodedVideoChunk) -> Result<Vec<DecodedVideoFrame>, String> {
        let data = self.prepare(chunk)?;
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let (session, format) = self
            .open
            .as_ref()
            .ok_or("the video has to start at a key frame")?;
        let frames = pool(|| session.decode(format, chunk, &data))?;
        self.held.extend(frames);
        Ok(self.release(self.depth))
    }

    fn flush(&mut self) -> Result<Vec<DecodedVideoFrame>, String> {
        Ok(self.release(0))
    }

    fn reset(&mut self) -> Result<(), String> {
        self.held.clear();
        Ok(())
    }
}

type Samples = Mutex<Vec<Result<EncodedVideoPacket, String>>>;

struct Encoder {
    session: Id,
    output: Box<Samples>,
    config: VideoEncoderConfig,
    emitted_config: bool,
}

// SAFETY: the session is used from one thread at a time, and its callback only locks the output
unsafe impl Send for Encoder {}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: an invalid session calls back no more, so the output can go
        unsafe {
            VTCompressionSessionCompleteFrames(self.session, Time::default());
            VTCompressionSessionInvalidate(self.session);
        }
        release_cf(self.session);
    }
}

// SAFETY: the sample is a live h.264 sample buffer
unsafe fn packet(sample: Id) -> Result<EncodedVideoPacket, String> {
    // SAFETY: the copy fills the data exactly, and the sets live as long as the format
    let (data, param_sets, time, duration) = unsafe {
        let block = CMSampleBufferGetDataBuffer(sample);
        if block.is_null() {
            return Err("videotoolbox encoded an empty frame".to_string());
        }
        let mut data = vec![0u8; CMBlockBufferGetDataLength(block)];
        let status = CMBlockBufferCopyDataBytes(block, 0, data.len(), data.as_mut_ptr().cast());
        if status != 0 {
            return Err(failed("hand over an encoded frame", status));
        }
        let format = CMSampleBufferGetFormatDescription(sample);
        let (mut index, mut count) = (0, 1);
        let mut param_sets = Vec::new();
        while index < count {
            let (mut set, mut size) = (null(), 0);
            let status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                format,
                index,
                &mut set,
                &mut size,
                &mut count,
                null_mut(),
            );
            if status != 0 {
                return Err(failed("read the parameter sets", status));
            }
            param_sets.extend_from_slice(&[0, 0, 0, 1]);
            param_sets.extend_from_slice(std::slice::from_raw_parts(set, size));
            index += 1;
        }
        (
            data,
            param_sets,
            CMSampleBufferGetPresentationTimeStamp(sample),
            CMSampleBufferGetDuration(sample),
        )
    };
    let lengths = annexb::AvccConfig {
        nal_len_size: 4,
        param_sets,
    };
    let stream = annexb::to_annexb(&data, Some(&lengths), false)?;
    let key = nals(&stream).iter().any(|nal| nal[0] & 31 == 5);
    let stream = match key {
        true => [lengths.param_sets, stream].concat(),
        false => stream,
    };
    Ok(EncodedVideoPacket {
        chunk: EncodedVideoChunk {
            kind: match key {
                true => EncodedChunkKind::Key,
                false => EncodedChunkKind::Delta,
            },
            timestamp_us: time.value,
            duration_us: duration.seconds().map(|_| duration.value as u64),
            data: MediaBytes::from(stream),
        },
        decoder_config: None,
    })
}

extern "C" fn encoded(
    context: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    _info: u32,
    sample: Id,
) {
    // SAFETY: the context is the output the session outlives
    let output = unsafe { &*context.cast::<Samples>() };
    let packet = if status != 0 {
        Err(failed("encode a frame", status))
    } else if sample.is_null() {
        return;
    } else {
        // SAFETY: the sample is live for the call
        unsafe { packet(sample) }
    };
    output
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(packet);
}

pub(in super::super) fn open_video_encoder(
    config: &VideoEncoderConfig,
) -> Result<Box<dyn VideoPacketEncoder>, String> {
    if MediaCodec::from_rfc6381(&config.codec) != Some(MediaCodec::H264) {
        return Err(format!("unsupported video encoder codec: {}", config.codec));
    }
    Ok(Box::new(start_encoder(config)?))
}

fn start_encoder(config: &VideoEncoderConfig) -> Result<Encoder, String> {
    // tiny canvas recordings can time out before the first frame reaches the software retry
    if config.hardware_acceleration == HardwareAcceleration::NoPreference
        && config.width <= 128
        && config.height <= 128
    {
        let mut software = config.clone();
        software.hardware_acceleration = HardwareAcceleration::PreferSoftware;
        if let Ok(encoder) = encoder_session(&software) {
            return Ok(encoder);
        }
    }
    encoder_session(config)
}

fn encoder_session(config: &VideoEncoderConfig) -> Result<Encoder, String> {
    let output: Box<Samples> = Box::default();
    let mut session = null_mut();
    // SAFETY: the output is boxed and dropped after the session
    let status = pool(|| unsafe {
        VTCompressionSessionCreate(
            null(),
            config.width as i32,
            config.height as i32,
            u32::from_be_bytes(*b"avc1"),
            specification(
                kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
                config.hardware_acceleration,
            ),
            null_mut(),
            null(),
            encoded,
            (&raw const *output).cast_mut().cast(),
            &mut session,
        )
    });
    if status != 0 {
        return Err(failed("open an encoder", status));
    }
    let encoder = Encoder {
        session,
        output,
        config: config.clone(),
        emitted_config: false,
    };
    // SAFETY: the keys and profiles are constants of the framework
    pool(|| unsafe {
        let profile = match config
            .codec
            .get(5..7)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("4d") => kVTProfileLevel_H264_Main_AutoLevel,
            Some("64") => kVTProfileLevel_H264_High_AutoLevel,
            _ => kVTProfileLevel_H264_Baseline_AutoLevel,
        };
        encoder.set(kVTCompressionPropertyKey_ProfileLevel, profile)?;
        encoder.set(
            kVTCompressionPropertyKey_RealTime,
            if config.latency_mode_realtime {
                kCFBooleanTrue
            } else {
                kCFBooleanFalse
            },
        )?;
        // packets go out in the order their frames came in
        encoder.set(
            kVTCompressionPropertyKey_AllowFrameReordering,
            kCFBooleanFalse,
        )?;
        if let Some(rate) = config.framerate {
            encoder.set(kVTCompressionPropertyKey_ExpectedFrameRate, number(rate))?;
        }
        if let Some(bitrate) = config.bitrate {
            encoder.set(
                kVTCompressionPropertyKey_AverageBitRate,
                number(bitrate as f64),
            )?;
        }
        Ok::<(), String>(())
    })?;
    Ok(encoder)
}

impl Encoder {
    fn set(&self, key: Id, value: Id) -> Result<(), String> {
        // not every encoder knows every key, and one without a key works without it
        const UNSUPPORTED: i32 = -12900;
        // SAFETY: the session is open, and the key and value are live
        match unsafe { VTSessionSetProperty(self.session, key, value) } {
            0 | UNSUPPORTED => Ok(()),
            status => Err(failed("set up the encoder", status)),
        }
    }

    fn packets(&mut self) -> Result<Vec<EncodedVideoPacket>, String> {
        // SAFETY: an invalid time completes every frame
        let status = unsafe { VTCompressionSessionCompleteFrames(self.session, Time::default()) };
        if status != 0 {
            return Err(failed("finish the encoded frames", status));
        }
        let output =
            std::mem::take(&mut *self.output.lock().unwrap_or_else(PoisonError::into_inner));
        let mut packets = output.into_iter().collect::<Result<Vec<_>, _>>()?;
        if !self.emitted_config
            && let Some(first) = packets.first_mut()
        {
            self.emitted_config = true;
            first.decoder_config = Some(VideoDecoderConfig {
                codec: self.config.codec.clone(),
                coded_width: Some(self.config.width),
                coded_height: Some(self.config.height),
                description: None,
                hardware_acceleration: HardwareAcceleration::NoPreference,
                optimize_for_latency: true,
            });
        }
        Ok(packets)
    }

    fn picture(&self, frame: &VideoFrame) -> Result<Id, String> {
        let (width, height) = (self.config.width as usize, self.config.height as usize);
        if frame.bgra.len() < width * height * 4 {
            return Err("the frame is smaller than the encoder's size".to_string());
        }
        let mut pixels = null_mut();
        // SAFETY: each row fits its stride while the pixels are locked
        unsafe {
            let status = CVPixelBufferCreate(null(), width, height, BGRA, null_mut(), &mut pixels);
            if status != 0 {
                return Err(failed("hold a frame", status));
            }
            CVPixelBufferLockBaseAddress(pixels, 0);
            let base = CVPixelBufferGetBaseAddress(pixels);
            let stride = CVPixelBufferGetBytesPerRow(pixels);
            for (index, row) in frame.bgra.chunks_exact(width * 4).take(height).enumerate() {
                std::ptr::copy_nonoverlapping(row.as_ptr(), base.add(index * stride), row.len());
            }
            CVPixelBufferUnlockBaseAddress(pixels, 0);
        }
        Ok(pixels)
    }

    fn submit(
        &mut self,
        pixels: Id,
        timestamp_us: i64,
        duration: u64,
        key_frame: bool,
    ) -> Result<Vec<EncodedVideoPacket>, String> {
        // SAFETY: the session retains the pixels it still needs
        let status = pool(|| unsafe {
            let options = match key_frame {
                true => dictionary(&[(kVTEncodeFrameOptionKey_ForceKeyFrame, kCFBooleanTrue)]),
                false => null_mut(),
            };
            VTCompressionSessionEncodeFrame(
                self.session,
                pixels,
                Time::microseconds(timestamp_us),
                Time::microseconds(duration as i64),
                options,
                null_mut(),
                null_mut(),
            )
        });
        if status != 0 {
            return Err(failed("encode a frame", status));
        }
        self.packets()
    }
}

impl VideoPacketEncoder for Encoder {
    fn encode(
        &mut self,
        frame: &VideoFrame,
        timestamp_us: i64,
        duration_us: Option<u64>,
        options: VideoEncodeOptions,
    ) -> Result<Vec<EncodedVideoPacket>, String> {
        let pixels = self.picture(frame)?;
        // without a duration the packet gets one frame at the configured rate
        let rate = self
            .config
            .framerate
            .filter(|rate| *rate > 0.0)
            .unwrap_or(30.0);
        let duration = duration_us.unwrap_or((1e6 / rate) as u64);
        let result = self
            .submit(pixels, timestamp_us, duration, options.key_frame)
            .or_else(|error| {
                if self.config.hardware_acceleration == HardwareAcceleration::PreferSoftware {
                    return Err(error);
                }
                // each submission completes before returning, so only this frame needs replaying
                let mut config = self.config.clone();
                config.hardware_acceleration = HardwareAcceleration::PreferSoftware;
                let mut fallback = encoder_session(&config)
                    .map_err(|why| format!("{error}, software encoder unavailable: {why}"))?;
                let packets = fallback
                    .submit(pixels, timestamp_us, duration, true)
                    .map_err(|why| format!("{error}, software retry failed: {why}"))?;
                *self = fallback;
                Ok(packets)
            });
        release_cf(pixels);
        result
    }

    fn flush(&mut self) -> Result<Vec<EncodedVideoPacket>, String> {
        self.packets()
    }

    fn reset(&mut self) -> Result<(), String> {
        self.packets()?;
        self.emitted_config = false;
        Ok(())
    }

    fn reconfigure_bitrate(&mut self, bitrate: u64) -> Result<bool, String> {
        // SAFETY: the key is a constant of the framework
        pool(|| unsafe {
            self.set(
                kVTCompressionPropertyKey_AverageBitRate,
                number(bitrate as f64),
            )
        })?;
        self.config.bitrate = Some(bitrate);
        Ok(true)
    }
}

#[test]
fn a_small_canvas_can_start_in_software_without_overriding_an_explicit_preference() {
    let mut config = VideoEncoderConfig::new("avc1.42e01e", 64, 64);
    let software = start_encoder(&config).unwrap();
    assert_eq!(
        software.config.hardware_acceleration,
        HardwareAcceleration::PreferSoftware
    );
    drop(software);
    config.hardware_acceleration = HardwareAcceleration::PreferHardware;
    let requested = start_encoder(&config).unwrap();
    assert_eq!(
        requested.config.hardware_acceleration,
        HardwareAcceleration::PreferHardware
    );
}

#[test]
fn an_encoder_failure_replays_the_frame_once_with_fresh_parameter_sets() {
    let config = VideoEncoderConfig::new("avc1.42e01e", 64, 64);
    let mut encoder = encoder_session(&config).unwrap();
    let frame = VideoFrame {
        time: 0.0,
        width: 64,
        height: 64,
        bgra: [20, 20, 230, 255].repeat(64 * 64),
        surface: None,
    };
    let fail = |encoder: &Encoder| {
        encoded(
            (&raw const *encoder.output).cast_mut().cast(),
            null_mut(),
            -19092,
            0,
            null_mut(),
        );
    };
    fail(&encoder);
    let packets = encoder
        .encode(&frame, 33_333, Some(33_333), VideoEncodeOptions::default())
        .unwrap();
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].chunk.kind, EncodedChunkKind::Key);
    assert_eq!(packets[0].chunk.timestamp_us, 33_333);
    assert!(packets[0].decoder_config.is_some());
    assert_eq!(
        encoder.config.hardware_acceleration,
        HardwareAcceleration::PreferSoftware
    );
    assert!(encoder.flush().unwrap().is_empty());

    fail(&encoder);
    assert!(
        encoder
            .encode(&frame, 66_666, Some(33_333), VideoEncodeOptions::default())
            .is_err()
    );
}
