use super::{AudioChunk, AudioInfo, AudioReader, MediaDecoder, MediaSource, Source, input};
use crate::video::{
    AudioDecoderConfig, AudioPacketDecoder, DecodedAudioData, EncodedAudioChunk, EncodedChunkKind,
    opus_duration_us,
};
use std::collections::VecDeque;
use std::io::{Read, SeekFrom};

const RATE: u64 = 48_000;
const PACKET_LIMIT: usize = 65_536;
const PREROLL: u64 = RATE * 80 / 1000;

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

struct Point {
    offset: u64,
    frame: u64,
}

struct Opus {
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
}

impl MediaSource {
    pub fn open_ogg_opus(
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
        let mut config = AudioDecoderConfig::new("opus", RATE as u32, u32::from(channels));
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
                });
            }
            page.packets(&mut pending, PACKET_LIMIT, |packet| {
                frames += opus_duration_us(packet)? * RATE / 1_000_000;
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
        Ok(Some(Box::new(Opus {
            source,
            decoder: decoder.open_audio_decoder(&config)?,
            index,
            info: AudioInfo {
                rate: RATE as u32,
                channels,
                duration: (end - skip) as f64 / RATE as f64,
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
        })))
    }
}

impl AudioReader for Opus {
    fn info(&self) -> AudioInfo {
        self.info
    }

    fn seek(&mut self, seconds: f64) -> Result<(), String> {
        let frame = ((seconds * RATE as f64).round() as u64).min(self.end - self.skip);
        self.target = frame + self.skip;
        let start = self.target.saturating_sub(PREROLL);
        let index = self.index.partition_point(|p| p.frame <= start) - 1;
        let point = &self.index[index];
        self.source
            .seek(SeekFrom::Start(point.offset))
            .map_err(|e| e.to_string())?;
        self.encoded = point.frame;
        self.decoded = point.frame;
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
                    return Err("opus decoder changed audio layout".into());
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
                chunk.time = (start - self.skip) as f64 / RATE as f64;
                return Ok(Some(chunk));
            }
            if let Some(packet) = self.packets.pop_front() {
                self.output.extend(self.decoder.decode(&packet)?);
            } else if self.last {
                self.output.extend(self.decoder.flush()?);
                if self.output.is_empty() {
                    return Err("short opus decode".into());
                }
            } else {
                let page = Page::read(&mut *self.source)?;
                self.last = page.flags & 4 != 0;
                page.packets(&mut self.pending, PACKET_LIMIT, |packet| {
                    let duration = opus_duration_us(packet)?;
                    self.packets.push_back(EncodedAudioChunk {
                        kind: EncodedChunkKind::Key,
                        timestamp_us: (self.encoded * 1_000_000 / RATE) as i64,
                        duration_us: Some(duration),
                        data: packet.to_vec().into(),
                    });
                    self.encoded += duration * RATE / 1_000_000;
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
}
