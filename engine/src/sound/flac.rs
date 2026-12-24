use super::{AudioChunk, AudioInfo, AudioReader, MediaSource, Source, input};
use std::io::{Read, SeekFrom};

// bytes read from the file at a time
const CHUNK: usize = 65_536;
// no real frame is larger, so one still incomplete at this size is damage
const FRAME_LIMIT: usize = 16 << 20;

const RATES: [u32; 12] = [
    0, 88_200, 176_400, 192_000, 8_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 96_000,
];

const fn table(polynomial: u16, width: u32) -> [u16; 256] {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = (i as u16) << (width - 8);
        let mut bits = 8;
        while bits > 0 {
            let carry = crc >> (width - 1) & 1 != 0;
            crc = (crc << 1) ^ if carry { polynomial } else { 0 };
            bits -= 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

fn header_checksum(bytes: &[u8]) -> u8 {
    const TABLE: [u16; 256] = table(0x07, 8);
    bytes
        .iter()
        .fold(0, |crc, byte| TABLE[usize::from(crc ^ byte)] as u8)
}

fn frame_checksum(bytes: &[u8]) -> u16 {
    const TABLE: [u16; 256] = table(0x8005, 16);
    bytes.iter().fold(0, |crc, byte| {
        (crc << 8) ^ TABLE[usize::from((crc >> 8) as u8 ^ byte)]
    })
}

#[derive(Debug, PartialEq)]
enum Flaw {
    // the bytes end before the frame does
    Short,
    Damaged,
}

struct Bits<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    // the next 57 bits or more at the top of a word, zeros past the end
    fn peek(&self) -> u64 {
        let rest = self.bytes.get(self.at / 8..).unwrap_or_default();
        let word = rest.first_chunk::<8>().copied().unwrap_or_else(|| {
            let mut word = [0; 8];
            word[..rest.len()].copy_from_slice(rest);
            word
        });
        u64::from_be_bytes(word) << (self.at % 8)
    }

    fn skip(&mut self, count: usize) -> Result<(), Flaw> {
        self.at += count;
        if self.at > self.bytes.len() * 8 {
            return Err(Flaw::Short);
        }
        Ok(())
    }

    fn take(&mut self, count: u32) -> Result<u64, Flaw> {
        let value = self.peek().checked_shr(64 - count).unwrap_or(0);
        self.skip(count as usize)?;
        Ok(value)
    }

    fn signed(&mut self, count: u32) -> Result<i64, Flaw> {
        let value = (self.peek() as i64).checked_shr(64 - count).unwrap_or(0);
        self.skip(count as usize)?;
        Ok(value)
    }

    fn zeros(&mut self) -> Result<u64, Flaw> {
        let mut count = 0;
        loop {
            let run = self.peek().leading_zeros();
            if run < 57 {
                self.skip(run as usize + 1)?;
                return Ok(count + u64::from(run));
            }
            self.skip(57)?;
            count += 57;
        }
    }
}

#[derive(Clone, Copy)]
struct Stream {
    block: u64,
    rate: u32,
    channels: u16,
    depth: u32,
    // zero when the encoder did not know
    frames: u64,
}

impl Stream {
    fn parse(info: &[u8]) -> Option<Self> {
        let block = u64::from(u16::from_be_bytes(*info.get(2..)?.first_chunk()?));
        let packed = u64::from_be_bytes(*info.get(10..)?.first_chunk()?);
        let stream = Self {
            block,
            rate: (packed >> 44) as u32,
            channels: (packed >> 41 & 7) as u16 + 1,
            depth: (packed >> 36 & 31) as u32 + 1,
            frames: packed & 0xf_ffff_ffff,
        };
        (stream.rate > 0 && stream.depth >= 4).then_some(stream)
    }
}

struct Frame {
    first: u64,
    samples: Vec<f32>,
    // bytes it took
    size: usize,
}

fn frame(bytes: &[u8], stream: &Stream) -> Result<Frame, Flaw> {
    let mut bits = Bits { bytes, at: 0 };
    if bits.take(15)? != 0x7ffc {
        return Err(Flaw::Damaged);
    }
    let variable = bits.take(1)? == 1;
    let block = bits.take(4)? as u32;
    let rate = bits.take(4)? as usize;
    let layout = bits.take(4)? as u16;
    let depth = bits.take(3)?;
    bits.take(1)?;
    // the frame's or first sample's number, coded the way utf-8 codes a character
    let lead = bits.take(8)?;
    let number = match (lead as u8).leading_ones() {
        0 => lead,
        ones @ 2..=7 => {
            let mut number = lead & (0x7f >> ones);
            for _ in 1..ones {
                number = number << 6 | bits.take(8)? & 0x3f;
            }
            number
        }
        _ => return Err(Flaw::Damaged),
    };
    let count = match block {
        0 => return Err(Flaw::Damaged),
        1 => 192,
        2..=5 => 144 << block,
        6 => bits.take(8)? as usize + 1,
        7 => bits.take(16)? as usize + 1,
        _ => 1 << block,
    };
    let rate = match rate {
        0 => stream.rate,
        12 => bits.take(8)? as u32 * 1000,
        13 => bits.take(16)? as u32,
        14 => bits.take(16)? as u32 * 10,
        15 => return Err(Flaw::Damaged),
        listed => RATES[listed],
    };
    let depth = match depth {
        0 => stream.depth,
        3 => return Err(Flaw::Damaged),
        listed => [0, 8, 12, 0, 16, 20, 24, 32][listed as usize],
    };
    let header = bits.at / 8;
    let checksum = bits.take(8)? as u8;
    let channels = if layout < 8 { layout + 1 } else { 2 };
    if header_checksum(&bytes[..header]) != checksum
        || layout > 10
        || (rate, channels, depth) != (stream.rate, stream.channels, stream.depth)
    {
        return Err(Flaw::Damaged);
    }

    let mut planes = Vec::with_capacity(usize::from(channels));
    for channel in 0..channels {
        let side = matches!((layout, channel), (8 | 10, 1) | (9, 0));
        planes.push(subframe(&mut bits, count, depth + u32::from(side))?);
    }
    bits.skip(bits.at.next_multiple_of(8) - bits.at + 16)?;
    let size = bits.at / 8;
    // the checksum closes the frame, so running it over itself leaves nothing
    if frame_checksum(&bytes[..size]) != 0 {
        return Err(Flaw::Damaged);
    }

    if let [left, right] = planes.as_mut_slice() {
        for (a, b) in left.iter_mut().zip(right) {
            (*a, *b) = match layout {
                8 => (*a, a.wrapping_sub(*b)),
                9 => (a.wrapping_add(*b), *b),
                10 => {
                    let middle = *a << 1 | *b & 1;
                    (middle.wrapping_add(*b) >> 1, middle.wrapping_sub(*b) >> 1)
                }
                _ => continue,
            };
        }
    }
    let scale = 1.0 / (1u64 << (depth - 1)) as f32;
    let mut samples = vec![0.0; count * planes.len()];
    for (channel, plane) in planes.iter().enumerate() {
        let places = samples.iter_mut().skip(channel).step_by(planes.len());
        for (place, &sample) in places.zip(plane) {
            *place = sample as f32 * scale;
        }
    }
    Ok(Frame {
        first: if variable {
            number
        } else {
            number * stream.block
        },
        samples,
        size,
    })
}

fn subframe(bits: &mut Bits, count: usize, depth: u32) -> Result<Vec<i64>, Flaw> {
    let kind = bits.take(7)? as usize;
    let wasted = if bits.take(1)? == 1 {
        bits.zeros()? + 1
    } else {
        0
    };
    let depth = u32::try_from(wasted)
        .ok()
        .and_then(|wasted| depth.checked_sub(wasted))
        .filter(|&depth| depth > 0)
        .ok_or(Flaw::Damaged)?;
    let mut samples = Vec::with_capacity(count);
    match kind {
        0 => samples.resize(count, bits.signed(depth)?),
        1 => {
            for _ in 0..count {
                samples.push(bits.signed(depth)?);
            }
        }
        8..=12 => {
            const FIXED: [&[i64]; 5] = [&[], &[1], &[2, -1], &[3, -3, 1], &[4, -6, 4, -1]];
            let coefficients = FIXED[kind - 8];
            warm_up(bits, &mut samples, coefficients.len(), count, depth)?;
            residual(bits, &mut samples, count, coefficients, 0)?;
        }
        32..=63 => {
            let order = kind - 31;
            warm_up(bits, &mut samples, order, count, depth)?;
            let precision = bits.take(4)? as u32 + 1;
            let shift = bits.signed(5)?;
            if precision == 16 || shift < 0 {
                return Err(Flaw::Damaged);
            }
            let mut coefficients = [0; 32];
            for coefficient in &mut coefficients[..order] {
                *coefficient = bits.signed(precision)?;
            }
            residual(bits, &mut samples, count, &coefficients[..order], shift)?;
        }
        _ => return Err(Flaw::Damaged),
    }
    if wasted > 0 {
        for sample in &mut samples {
            *sample <<= wasted;
        }
    }
    Ok(samples)
}

fn warm_up(
    bits: &mut Bits,
    samples: &mut Vec<i64>,
    order: usize,
    count: usize,
    depth: u32,
) -> Result<(), Flaw> {
    if order > count {
        return Err(Flaw::Damaged);
    }
    for _ in 0..order {
        samples.push(bits.signed(depth)?);
    }
    Ok(())
}

// what each sample differs by from the one its predecessors predict, latest first
fn residual(
    bits: &mut Bits,
    samples: &mut Vec<i64>,
    count: usize,
    coefficients: &[i64],
    shift: i64,
) -> Result<(), Flaw> {
    let width = match bits.take(2)? {
        0 => 4,
        1 => 5,
        _ => return Err(Flaw::Damaged),
    };
    let partitions = 1 << bits.take(4)?;
    let size = count / partitions;
    if !count.is_multiple_of(partitions) || size < coefficients.len() {
        return Err(Flaw::Damaged);
    }
    for partition in 1..=partitions {
        let parameter = bits.take(width)? as u32;
        let raw = if parameter == (1 << width) - 1 {
            Some(bits.take(5)? as u32)
        } else {
            None
        };
        while samples.len() < partition * size {
            let difference = match raw {
                Some(depth) => bits.signed(depth)?,
                None => {
                    let folded = bits.zeros()? << parameter | bits.take(parameter)?;
                    (folded >> 1) as i64 ^ -((folded & 1) as i64)
                }
            };
            // damaged frames may predict anything, and their checksum rejects them after
            let predicted = samples
                .iter()
                .rev()
                .zip(coefficients)
                .fold(0i64, |sum, (sample, coefficient)| {
                    sum.wrapping_add(sample.wrapping_mul(*coefficient))
                });
            samples.push((predicted >> shift).wrapping_add(difference));
        }
    }
    Ok(())
}

pub(super) struct FlacReader {
    input: Box<dyn Source>,
    stream: Stream,
    // where the first frame starts and the file ends
    start: u64,
    end: u64,
    // the file's bytes from an offset on, read up to an index in them
    bytes: Vec<u8>,
    offset: u64,
    at: usize,
    sought: Option<Frame>,
}

impl FlacReader {
    // none for anything but a native flac file
    pub(super) fn open(source: &MediaSource) -> Option<Self> {
        let mut input = input(source).ok()?;
        let end = input.seek(SeekFrom::End(0)).ok()?;
        let mut start = 0;
        input.rewind().ok()?;
        let mut magic = [0; 4];
        input.read_exact(&mut magic).ok()?;
        if magic.starts_with(b"ID3") {
            let mut rest = [0; 6];
            input.read_exact(&mut rest).ok()?;
            let size = rest[2..]
                .iter()
                .fold(0, |size, &byte| size << 7 | u64::from(byte & 0x7f));
            start = input.seek(SeekFrom::Start(10 + size)).ok()?;
            input.read_exact(&mut magic).ok()?;
        }
        if &magic != b"fLaC" {
            return None;
        }
        start += 4;
        let mut stream = None;
        loop {
            let mut header = [0; 4];
            input.read_exact(&mut header).ok()?;
            let last = header[0] & 0x80 != 0;
            let size = u64::from(u32::from_be_bytes(header) & 0xff_ffff);
            if header[0] & 0x7f == 0 {
                let mut info = [0; 34];
                input.read_exact(&mut info).ok()?;
                stream = Stream::parse(&info);
            }
            start = input.seek(SeekFrom::Start(start + 4 + size)).ok()?;
            if last {
                return Some(Self {
                    input,
                    stream: stream?,
                    start,
                    end,
                    bytes: Vec::new(),
                    offset: start,
                    at: 0,
                    sought: None,
                });
            }
        }
    }

    fn move_to(&mut self, offset: u64) -> Result<(), String> {
        self.bytes.clear();
        self.at = 0;
        self.offset = self
            .input
            .seek(SeekFrom::Start(offset))
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    // false at the end of the file
    fn fill(&mut self) -> Result<bool, String> {
        self.bytes.drain(..self.at);
        self.offset += self.at as u64;
        self.at = 0;
        // grow with what one frame has needed so far, so a large one is not decoded many times
        let more = self.bytes.len().max(CHUNK) as u64;
        (&mut self.input)
            .take(more)
            .read_to_end(&mut self.bytes)
            .map(|count| count > 0)
            .map_err(|error| error.to_string())
    }

    // the next whole frame and where it starts, stepping over damage and trailing tags
    fn frame(&mut self) -> Result<Option<(u64, Frame)>, String> {
        loop {
            let rest = &self.bytes[self.at..];
            let sync = rest
                .array_windows()
                .position(|&[a, b]| a == 0xff && b & 0xfe == 0xf8);
            let Some(sync) = sync else {
                self.at = self.bytes.len() - rest.len().min(1);
                if self.fill()? {
                    continue;
                }
                return Ok(None);
            };
            self.at += sync;
            match frame(&self.bytes[self.at..], &self.stream) {
                Ok(frame) => {
                    let offset = self.offset + self.at as u64;
                    self.at += frame.size;
                    return Ok(Some((offset, frame)));
                }
                Err(Flaw::Short) if self.bytes.len() - self.at < FRAME_LIMIT && self.fill()? => {}
                Err(_) => self.at += 1,
            }
        }
    }
}

impl AudioReader for FlacReader {
    fn info(&self) -> AudioInfo {
        let Stream { rate, frames, .. } = self.stream;
        AudioInfo {
            rate,
            channels: self.stream.channels,
            duration: if frames == 0 {
                f64::NAN
            } else {
                frames as f64 / f64::from(rate)
            },
        }
    }

    fn seek(&mut self, seconds: f64) -> Result<(), String> {
        let target = (seconds.max(0.0) * f64::from(self.stream.rate)) as u64;
        // frames carry their own place, so halving the file finds one without a seek table
        let (mut low, mut high) = (self.start, self.end);
        while target > 0 && high.saturating_sub(low) > CHUNK as u64 {
            let middle = low + (high - low) / 2;
            self.move_to(middle)?;
            match self.frame()? {
                Some((offset, frame)) if offset < high && frame.first <= target => low = offset,
                _ => high = middle,
            }
        }
        self.move_to(low)?;
        self.sought = None;
        while let Some((_, frame)) = self.frame()? {
            let count = frame.samples.len() / usize::from(self.stream.channels);
            if frame.first + count as u64 > target {
                self.sought = Some(frame);
                break;
            }
        }
        Ok(())
    }

    fn read(&mut self) -> Result<Option<AudioChunk>, String> {
        let frame = match self.sought.take() {
            Some(frame) => Some(frame),
            None => self.frame()?.map(|(_, frame)| frame),
        };
        Ok(frame.map(|frame| AudioChunk {
            time: frame.first as f64 / f64::from(self.stream.rate),
            samples: frame.samples,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 13,230 frames in blocks of 1024: a sine a hundred frames long, the right channel at half
    // the left's height
    const TONE: &[u8] = include_bytes!("../../tests/fixtures/tone.flac");

    fn open(file: Vec<u8>) -> Option<FlacReader> {
        FlacReader::open(&MediaSource::Bytes {
            body: file.into(),
            mime_type: "audio/flac".into(),
        })
    }

    fn chunks(reader: &mut FlacReader) -> Vec<(u64, Vec<f32>)> {
        std::iter::from_fn(|| reader.read().expect("reads"))
            .map(|chunk| ((chunk.time * 44_100.0).round() as u64, chunk.samples))
            .collect()
    }

    #[test]
    fn a_flac_file_decodes_to_the_samples_it_was_made_from() {
        let mut reader = open(TONE.to_vec()).expect("a flac file");
        assert_eq!(
            reader.info(),
            AudioInfo {
                rate: 44_100,
                channels: 2,
                duration: 0.3
            }
        );
        let chunks = chunks(&mut reader);
        assert_eq!(chunks.len(), 13);
        let samples: Vec<f32> = chunks.into_iter().flat_map(|chunk| chunk.1).collect();
        assert_eq!(samples.len(), 2 * 13_230);
        for (at, pair) in samples.as_chunks::<2>().0.iter().enumerate() {
            let sine = (at as f32 * std::f32::consts::TAU / 100.0).sin();
            // a step of 16 bit sound and what rounding the sine adds
            assert!((pair[0] - sine / 8.0).abs() < 4e-5, "{at}: {pair:?}");
            assert!((pair[1] - sine / 16.0).abs() < 4e-5, "{at}: {pair:?}");
        }
    }

    #[test]
    fn a_seek_lands_on_the_frame_that_holds_the_time() {
        let mut long = TONE.to_vec();
        // trailing bytes that are no frame, enough for the search to halve the file
        long.resize(300_000, 0xff);
        for file in [TONE.to_vec(), long] {
            let mut reader = open(file).expect("a flac file");
            for (seconds, first) in [(0.2, 8 * 1024), (0.0, 0), (0.299, 12 * 1024)] {
                reader.seek(seconds).expect("seeks");
                let chunk = reader.read().expect("reads").expect("a chunk");
                assert_eq!((chunk.time * 44_100.0).round() as u64, first);
            }
            reader.seek(5.0).expect("seeks");
            assert!(reader.read().expect("reads").is_none());
        }
    }

    #[test]
    fn a_damaged_frame_is_left_out_and_a_tag_before_the_file_is_skipped() {
        let mut reader = open(TONE.to_vec()).expect("a flac file");
        reader.seek(0.05).expect("seeks");
        let hit = (reader.offset + reader.at as u64) as usize - 20;
        let mut file = b"ID3\x04\0\0\0\0\x01\x02".to_vec();
        file.extend([0; 130]);
        file.extend_from_slice(TONE);
        file[140 + hit] ^= 0x10;
        let firsts: Vec<u64> = chunks(&mut open(file).expect("a flac file"))
            .iter()
            .map(|chunk| chunk.0 / 1024)
            .collect();
        assert_eq!(firsts, [0, 1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    }

    #[test]
    fn broken_files_end_without_a_crash() {
        assert!(open(b"RIFF".to_vec()).is_none());
        for cut in (0..TONE.len()).step_by(997) {
            if let Some(mut reader) = open(TONE[..cut].to_vec()) {
                assert!(chunks(&mut reader).len() < 13);
            }
        }
        for at in (0..TONE.len()).step_by(211) {
            let mut file = TONE.to_vec();
            file[at] ^= 0xff;
            if let Some(mut reader) = open(file) {
                chunks(&mut reader);
                reader.seek(0.2).expect("seeks");
            }
        }
    }
}
