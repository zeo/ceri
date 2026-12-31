use super::{AudioChunk, AudioInfo, AudioReader, MediaDecoder, MediaSource, Source, input};
use crate::video::{
    AudioDecoderConfig, AudioPacketDecoder, DecodedAudioData, EncodedAudioChunk, EncodedChunkKind,
    opus_duration_us,
};
use std::collections::VecDeque;
use std::io::{Read, SeekFrom};

const OPUS_RATE: u64 = 48_000;
const PACKET_LIMIT: usize = 65_536;
const OPUS_PREROLL: u64 = OPUS_RATE * 80 / 1000;

fn checksum(page: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            let mut crc = (i as u32) << 24;
            let mut bits = 8;
            while bits > 0 {
                crc = (crc << 1) ^ if crc >> 31 != 0 { 0x04c11db7 } else { 0 };
                bits -= 1;
            }
            table[i] = crc;
            i += 1;
        }
        table
    };
    page.iter().fold(0, |crc, byte| {
        (crc << 8) ^ TABLE[((crc >> 24) as u8 ^ byte) as usize]
    })
}

struct Page {
    flags: u8,
    granule: u64,
    serial: u32,
    sequence: u32,
    bytes: Vec<u8>,
}

impl Page {
    fn read(input: &mut dyn Source) -> Result<Self, String> {
        let mut bytes = vec![0; 27];
        input.read_exact(&mut bytes).map_err(|e| e.to_string())?;
        if &bytes[..5] != b"OggS\0" || bytes[5] & !7 != 0 {
            return Err("invalid ogg page header".into());
        }
        let start = 27 + usize::from(bytes[26]);
        bytes.resize(start, 0);
        input
            .read_exact(&mut bytes[27..])
            .map_err(|e| e.to_string())?;
        let size: usize = bytes[27..].iter().map(|&n| usize::from(n)).sum();
        bytes.resize(start + size, 0);
        input
            .read_exact(&mut bytes[start..])
            .map_err(|e| e.to_string())?;
        let expected = u32::from_le_bytes(bytes[22..26].try_into().unwrap());
        bytes[22..26].fill(0);
        if checksum(&bytes) != expected {
            return Err("ogg page checksum mismatch".into());
        }
        Ok(Self {
            flags: bytes[5],
            granule: u64::from_le_bytes(bytes[6..14].try_into().unwrap()),
            serial: u32::from_le_bytes(bytes[14..18].try_into().unwrap()),
            sequence: u32::from_le_bytes(bytes[18..22].try_into().unwrap()),
            bytes,
        })
    }

    fn packets(
        &self,
        pending: &mut Vec<u8>,
        limit: usize,
        mut emit: impl FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        if (self.flags & 1 == 0) != pending.is_empty() {
            return Err("missing ogg packet continuation".into());
        }
        let start = 27 + usize::from(self.bytes[26]);
        let mut data = &self.bytes[start..];
        for &len in &self.bytes[27..start] {
            let (part, rest) = data.split_at(usize::from(len));
            data = rest;
            if pending.len() + part.len() > limit {
                return Err("oversized ogg packet".into());
            }
            pending.extend_from_slice(part);
            if len < 255 {
                emit(pending)?;
                pending.clear();
            }
        }
        Ok(())
    }
}

// how many frames each packet of a vorbis stream adds
#[derive(Clone)]
struct Blocks {
    sizes: [u64; 2],
    // whether each mode of the setup header has the long block size
    long: Vec<bool>,
    last: Option<u64>,
}

impl Blocks {
    // the modes close the setup header, whose earlier parts have to be decoded to know their
    // length, so they are read from its end, as other parsers of vorbis packets do
    fn new(id: &[u8], setup: &[u8]) -> Option<Self> {
        let count = setup.len() * 8;
        let bit = |at: usize| {
            let at = count.checked_sub(at + 1)?;
            Some(usize::from(setup[at / 8] >> (at % 8) & 1))
        };
        let bits = |at: usize, len: usize| {
            (at..at + len).try_fold(0, |value, at| Some(value << 1 | bit(at)?))
        };
        let framing = (0..8).find(|&at| bit(at) == Some(1))? + 1;
        let mut long = Vec::new();
        let mut modes = 0;
        let mut at = framing;
        // a mode is its flag, two zero words and a mapping number, the last mode first
        while bits(at, 8)? < 64 && bits(at + 8, 32)? == 0 && long.len() < 64 {
            long.push(bit(at + 40)? == 1);
            at += 41;
            if bits(at, 6)? + 1 == long.len() {
                modes = long.len();
            }
        }
        long.truncate(modes);
        long.reverse();
        (modes > 0).then(|| Self {
            sizes: [1 << (id[28] & 15), 1 << (id[28] >> 4)],
            long,
            last: None,
        })
    }

    fn frames(&mut self, packet: &[u8]) -> Result<u64, String> {
        let first = usize::from(*packet.first().ok_or("empty vorbis packet")?);
        let width = usize::BITS - (self.long.len() - 1).leading_zeros();
        let mode = first >> 1 & ((1 << width) - 1);
        let long = *self.long.get(mode).ok_or("invalid vorbis mode")?;
        if first & 1 != 0 {
            return Err("invalid vorbis packet".into());
        }
        let size = self.sizes[usize::from(long)];
        let last = self.last.replace(size);
        // each packet overlaps the one before it, so the first gives nothing
        Ok(last.map_or(0, |last| (last + size) / 4))
    }
}

#[derive(Clone)]
enum Codec {
    Opus,
    Vorbis(Blocks),
}

impl Codec {
    fn frames(&mut self, packet: &[u8]) -> Result<u64, String> {
        match self {
            Self::Opus => Ok(opus_duration_us(packet)? * OPUS_RATE / 1_000_000),
            Self::Vorbis(blocks) => blocks.frames(packet),
        }
    }
}

struct Point {
    offset: u64,
    frame: u64,
    codec: Codec,
}

struct Ogg {
    codec: Codec,
    source: Box<dyn Source>,
    decoder: Box<dyn AudioPacketDecoder>,
    index: Vec<Point>,
    info: AudioInfo,
    skip: u64,
    end: u64,
    gain: f32,
    pending: Vec<u8>,
    packets: VecDeque<EncodedAudioChunk>,
    output: VecDeque<DecodedAudioData>,
    encoded: u64,
    decoded: u64,
    target: u64,
    last: bool,
    // the first packet after a seek only prepares a vorbis decoder for the next
    unprimed: bool,
}

impl MediaSource {
    pub fn open_ogg(
        &self,
        decoder: &dyn MediaDecoder,
    ) -> Result<Option<Box<dyn AudioReader>>, String> {
        if let Self::Bytes { body, .. } = self
            && !body.starts_with(b"OggS")
        {
            return Ok(None);
        }
        let mut source = input(self).map_err(|e| e.to_string())?;
        let mut magic = [0; 4];
        if source.read_exact(&mut magic).is_err() || &magic != b"OggS" {
            return Ok(None);
        }
        source.rewind().map_err(|e| e.to_string())?;
        let head = Page::read(&mut *source)?;
        let start = 27 + usize::from(head.bytes[26]);
        let id = &head.bytes[start..];
        if id.starts_with(b"\x01vorbis") {
            return open_vorbis(source, &head, decoder);
        }
        if !id.starts_with(b"OpusHead") {
            return Ok(None);
        }
        if head.flags != 2
            || head.granule != 0
            || head.bytes[26] != 1
            || head.bytes[27] == 255
            || id.len() < 19
            || id[8] >= 16
            || !(1..=2).contains(&id[9])
            || id[18] != 0
        {
            return Err("unsupported ogg opus identification header".into());
        }
        let channels = u16::from(id[9]);
        let skip = u64::from(u16::from_le_bytes([id[10], id[11]]));
        let gain = 10.0_f32.powf(f32::from(i16::from_le_bytes([id[16], id[17]])) / 5120.0);
        let mut config = AudioDecoderConfig::new("opus", OPUS_RATE as u32, u32::from(channels));
        // apply pre-skip and gain once in the reader, including after decoder resets
        let mut description = id.to_vec();
        description[10..12].fill(0);
        description[16..18].fill(0);
        config.description = Some(description.into());

        let mut index = Vec::new();
        let mut pending = Vec::new();
        let mut sequence = head.sequence;
        let mut tags = false;
        let mut frames = 0;
        let mut origin = None;
        let end = loop {
            let offset = source.stream_position().map_err(|e| e.to_string())?;
            let page = Page::read(&mut *source)?;
            sequence = sequence.wrapping_add(1);
            if page.serial != head.serial || page.sequence != sequence || page.flags & 2 != 0 {
                return Err("discontinuous ogg stream".into());
            }
            if !tags {
                page.packets(&mut pending, 16 * 1024 * 1024, |packet| {
                    if tags || !packet.starts_with(b"OpusTags") {
                        return Err("invalid opus tags".into());
                    }
                    tags = true;
                    Ok(())
                })?;
                if page.flags & 4 != 0 || (tags && (page.granule != 0 || !pending.is_empty())) {
                    return Err("invalid opus header page".into());
                }
                continue;
            }

            let before = frames;
            if pending.is_empty() {
                if index.len() >= 500_000 {
                    return Err("too many ogg pages".into());
                }
                index.push(Point {
                    offset,
                    frame: frames,
                    codec: Codec::Opus,
                });
            }
            page.packets(&mut pending, PACKET_LIMIT, |packet| {
                frames += opus_duration_us(packet)? * OPUS_RATE / 1_000_000;
                Ok(())
            })?;
            let last = page.flags & 4 != 0;
            if frames == before && !last {
                if page.granule != u64::MAX {
                    return Err("ogg page has no completed packet".into());
                }
                continue;
            }
            if page.granule > i64::MAX as u64 {
                return Err("missing opus granule position".into());
            }
            let base = *origin.get_or_insert_with(|| page.granule.saturating_sub(frames));
            let position = page
                .granule
                .checked_sub(base)
                .ok_or("invalid ogg granule")?;
            if position > frames || position < before || (!last && position != frames) {
                return Err("invalid opus page duration".into());
            }
            if last {
                if !pending.is_empty() || position <= skip {
                    return Err("incomplete ogg audio".into());
                }
                break position;
            }
        };
        source
            .seek(SeekFrom::Start(index[0].offset))
            .map_err(|e| e.to_string())?;
        Ok(Some(Box::new(Ogg {
            codec: Codec::Opus,
            source,
            decoder: decoder.open_audio_decoder(&config)?,
            index,
            info: AudioInfo {
                rate: OPUS_RATE as u32,
                channels,
                duration: (end - skip) as f64 / OPUS_RATE as f64,
            },
            skip,
            end,
            gain,
            pending,
            packets: VecDeque::new(),
            output: VecDeque::new(),
            encoded: 0,
            decoded: 0,
            target: skip,
            last: false,
            unprimed: false,
        })))
    }
}

fn open_vorbis(
    mut source: Box<dyn Source>,
    head: &Page,
    decoder: &dyn MediaDecoder,
) -> Result<Option<Box<dyn AudioReader>>, String> {
    let id = &head.bytes[27 + usize::from(head.bytes[26])..];
    if head.flags != 2 || head.bytes[26] != 1 || id.len() != 30 {
        return Err("unsupported ogg vorbis identification header".into());
    }
    let channels = u16::from(id[11]);
    let rate = u32::from_le_bytes(id[12..16].try_into().unwrap());
    let mut pending = Vec::new();
    let mut sequence = head.sequence;
    let mut next = |source: &mut dyn Source| {
        let page = Page::read(source)?;
        sequence = sequence.wrapping_add(1);
        if page.serial != head.serial || page.sequence != sequence || page.flags & 2 != 0 {
            return Err("discontinuous ogg stream".to_string());
        }
        Ok(page)
    };
    let mut headers = Vec::new();
    while headers.len() < 2 {
        next(&mut *source)?.packets(&mut pending, 16 * 1024 * 1024, |packet| {
            headers.push(packet.to_vec());
            Ok(())
        })?;
    }
    if headers.len() != 2 || !pending.is_empty() {
        return Err("invalid ogg vorbis headers".into());
    }
    let setup = &headers[1];
    // comments can hold whole pictures, which no decoder needs
    let comments = b"\x03vorbis\0\0\0\0\0\0\0\0\x01";
    let mut description = vec![2, id.len() as u8, comments.len() as u8];
    for part in [id, comments.as_slice(), setup.as_slice()] {
        description.extend_from_slice(part);
    }
    let mut config = AudioDecoderConfig::new("vorbis", rate, u32::from(channels));
    config.description = Some(description.into());
    if config.vorbis_headers().is_none() {
        return Err("invalid ogg vorbis headers".into());
    }
    let Ok(decoder) = decoder.open_audio_decoder(&config) else {
        return Ok(None);
    };
    let first = Blocks::new(id, setup).ok_or("invalid vorbis setup header")?;
    let first = Codec::Vorbis(first);
    let mut codec = first.clone();
    let mut index = Vec::new();
    let mut frames = 0;
    // frames a cut stream decodes before the ones its first page counts
    let mut skip = None;
    let end = loop {
        let offset = source.stream_position().map_err(|e| e.to_string())?;
        // a file cut short plays as far as it goes
        let Ok(page) = next(&mut *source) else {
            break frames;
        };
        if pending.is_empty() {
            if index.len() >= 500_000 {
                return Err("too many ogg pages".into());
            }
            index.push(Point {
                offset,
                frame: frames,
                codec: codec.clone(),
            });
        }
        page.packets(&mut pending, PACKET_LIMIT, |packet| {
            frames += codec.frames(packet)?;
            Ok(())
        })?;
        let last = page.flags & 4 != 0;
        if page.granule <= i64::MAX as u64 {
            let skip = *skip.get_or_insert(if last {
                0
            } else {
                frames.saturating_sub(page.granule)
            });
            if last {
                break frames.min(page.granule + skip);
            }
        } else if last {
            break frames;
        }
    };
    let skip = skip.unwrap_or(0);
    if index.is_empty() || end <= skip {
        return Err("incomplete ogg audio".into());
    }
    source
        .seek(SeekFrom::Start(index[0].offset))
        .map_err(|e| e.to_string())?;
    Ok(Some(Box::new(Ogg {
        codec: first,
        source,
        decoder,
        index,
        info: AudioInfo {
            rate,
            channels,
            duration: (end - skip) as f64 / f64::from(rate),
        },
        skip,
        end,
        gain: 1.0,
        pending: Vec::new(),
        packets: VecDeque::new(),
        output: VecDeque::new(),
        encoded: 0,
        decoded: 0,
        target: skip,
        last: false,
        unprimed: false,
    })))
}

impl AudioReader for Ogg {
    fn info(&self) -> AudioInfo {
        self.info
    }

    fn seek(&mut self, seconds: f64) -> Result<(), String> {
        let rate = f64::from(self.info.rate);
        let frame = ((seconds * rate).round() as u64).min(self.end - self.skip);
        self.target = frame + self.skip;
        let vorbis = matches!(self.codec, Codec::Vorbis(_));
        let start = self
            .target
            .saturating_sub(if vorbis { 0 } else { OPUS_PREROLL });
        let mut index = self.index.partition_point(|p| p.frame <= start) - 1;
        if vorbis {
            // the page before gives the packet that the target's own overlaps
            index = index.saturating_sub(1);
        }
        let point = &self.index[index];
        self.source
            .seek(SeekFrom::Start(point.offset))
            .map_err(|e| e.to_string())?;
        self.encoded = point.frame;
        self.decoded = point.frame;
        self.codec = point.codec.clone();
        self.unprimed = vorbis;
        self.pending.clear();
        self.packets.clear();
        self.output.clear();
        self.last = false;
        self.decoder.reset()
    }

    fn read(&mut self) -> Result<Option<AudioChunk>, String> {
        while self.decoded < self.end {
            if let Some(data) = self.output.pop_front() {
                if data.number_of_channels != u32::from(self.info.channels)
                    || data.sample_rate != self.info.rate
                {
                    return Err("ogg decoder changed audio layout".into());
                }
                let begin = self.decoded;
                self.decoded += u64::from(data.number_of_frames);
                if self.decoded <= self.target {
                    continue;
                }
                let start = begin.max(self.target);
                let channels = usize::from(self.info.channels);
                let mut chunk = data.to_audio_chunk();
                chunk
                    .samples
                    .truncate((self.end.min(self.decoded) - begin) as usize * channels);
                chunk.samples.drain(..(start - begin) as usize * channels);
                if self.gain != 1.0 {
                    for sample in &mut chunk.samples {
                        *sample *= self.gain;
                    }
                }
                chunk.time = (start - self.skip) as f64 / f64::from(self.info.rate);
                return Ok(Some(chunk));
            }
            if let Some(packet) = self.packets.pop_front() {
                self.output.extend(self.decoder.decode(&packet)?);
            } else if self.last {
                self.output.extend(self.decoder.flush()?);
                if self.output.is_empty() {
                    return match self.codec {
                        Codec::Opus => Err("short opus decode".into()),
                        Codec::Vorbis(_) => Ok(None),
                    };
                }
            } else {
                let page = match Page::read(&mut *self.source) {
                    Err(_) if matches!(self.codec, Codec::Vorbis(_)) => {
                        self.last = true;
                        continue;
                    }
                    page => page?,
                };
                self.last = page.flags & 4 != 0;
                let rate = u64::from(self.info.rate);
                page.packets(&mut self.pending, PACKET_LIMIT, |packet| {
                    let frames = self.codec.frames(packet)?;
                    if std::mem::take(&mut self.unprimed) {
                        self.decoded += frames;
                    }
                    self.packets.push_back(EncodedAudioChunk {
                        kind: EncodedChunkKind::Key,
                        timestamp_us: (self.encoded * 1_000_000 / rate) as i64,
                        duration_us: Some(frames * 1_000_000 / rate),
                        data: packet.to_vec().into(),
                    });
                    self.encoded += frames;
                    Ok(())
                })?;
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const CLIP: &[u8] = include_bytes!("../../../tests/fixtures/voiced.ogg");

    #[test]
    fn rejects_truncated_pages_and_bad_checksums() {
        let mut data = Cursor::new(CLIP);
        let head = Page::read(&mut data).unwrap();
        assert_eq!(&head.bytes[28..36], b"OpusHead");
        for end in [0, 4, 26, 27, 35, 46] {
            assert!(Page::read(&mut Cursor::new(&CLIP[..end])).is_err());
        }
        let mut broken = CLIP[..47].to_vec();
        broken[38] ^= 1;
        assert!(Page::read(&mut Cursor::new(broken)).is_err());
    }

    #[test]
    fn a_continued_packet_requires_both_pages() {
        let page = |flags, laces: &[u8], data: &[u8]| {
            let mut bytes = vec![0; 27];
            bytes[..4].copy_from_slice(b"OggS");
            bytes[5] = flags;
            bytes[26] = laces.len() as u8;
            bytes.extend_from_slice(laces);
            bytes.extend_from_slice(data);
            let crc = checksum(&bytes);
            bytes[22..26].copy_from_slice(&crc.to_le_bytes());
            Page::read(&mut Cursor::new(bytes)).unwrap()
        };
        let first = page(0, &[255], &[4; 255]);
        let second = page(1, &[1, 2], &[5, 6, 7]);
        let mut pending = Vec::new();
        assert!(second.packets(&mut pending, 256, |_| Ok(())).is_err());
        first.packets(&mut pending, 256, |_| panic!()).unwrap();
        assert!(second.packets(&mut pending, 255, |_| Ok(())).is_err());
        let mut sizes = Vec::new();
        second
            .packets(&mut pending, 256, |p| {
                sizes.push((p.len(), p[0], p[p.len() - 1]));
                Ok(())
            })
            .unwrap();
        assert_eq!(sizes, [(256, 4, 5), (2, 6, 7)]);
        assert!(pending.is_empty());
    }

    // stands in for a vorbis decoder: as many frames as the packet adds, none for the first
    struct Counting(Codec, i64);

    impl AudioPacketDecoder for Counting {
        fn decode(&mut self, chunk: &EncodedAudioChunk) -> Result<Vec<DecodedAudioData>, String> {
            let frames = self.0.frames(&chunk.data)? as u32;
            self.1 += 1;
            let samples = vec![self.1 as f32; frames as usize];
            let data = DecodedAudioData::from_interleaved(chunk.timestamp_us, 44_100, 1, samples);
            Ok(if frames == 0 { Vec::new() } else { vec![data] })
        }

        fn flush(&mut self) -> Result<Vec<DecodedAudioData>, String> {
            Ok(Vec::new())
        }

        fn reset(&mut self) -> Result<(), String> {
            if let Codec::Vorbis(blocks) = &mut self.0 {
                blocks.last = None;
            }
            Ok(())
        }
    }

    struct Vorbis;

    impl MediaDecoder for Vorbis {
        fn open(&self, _: &MediaSource) -> Result<Box<dyn crate::VideoReader>, String> {
            Err("no pictures".into())
        }

        fn open_audio_decoder(
            &self,
            config: &AudioDecoderConfig,
        ) -> Result<Box<dyn AudioPacketDecoder>, String> {
            let [id, _, setup] = config.vorbis_headers().ok_or("no vorbis headers")?;
            let blocks = Blocks::new(id, setup).ok_or("no vorbis modes")?;
            Ok(Box::new(Counting(Codec::Vorbis(blocks), 0)))
        }
    }

    #[test]
    fn vorbis_packets_add_up_to_what_their_pages_count_and_seeks_land_between_them() {
        let clip = include_bytes!("../../../tests/fixtures/vorbis.ogg");
        let mut data = Cursor::new(clip);
        let mut counted = 0;
        while let Ok(page) = Page::read(&mut data) {
            counted = page.granule;
        }
        let source = MediaSource::Bytes {
            body: crate::MediaBytes::Static(clip),
            mime_type: "audio/ogg".into(),
        };
        let mut reader = source.open_ogg(&Vorbis).unwrap().unwrap();
        assert_eq!((reader.info().rate, reader.info().channels), (44_100, 1));
        assert!((reader.info().duration - counted as f64 / 44_100.0).abs() < 1e-9);
        let mut heard = |seconds: f64| {
            let mut chunks = Vec::new();
            reader.seek(seconds).unwrap();
            while let Some(chunk) = reader.read().unwrap() {
                chunks.push((chunk.time, chunk.samples.len()));
            }
            chunks
        };
        for seconds in [0.0, 0.3, 0.77] {
            let chunks = heard(seconds);
            let first = chunks[0].0;
            assert!(
                (first - seconds).abs() < 1.0 / 44_100.0,
                "{seconds}: {first}"
            );
            let total: usize = chunks.iter().map(|chunk| chunk.1).sum();
            let left = counted - (seconds * 44_100.0).round() as u64;
            assert_eq!(total as u64, left, "{seconds}");
            for pair in chunks.windows(2) {
                let end = pair[0].0 + pair[0].1 as f64 / 44_100.0;
                assert!((pair[1].0 - end).abs() < 1e-6, "{seconds}: {pair:?}");
            }
        }
    }
}
