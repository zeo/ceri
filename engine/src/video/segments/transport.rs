use super::*;

const PACKET: usize = 188;
const WRAP: i64 = 1 << 33;

#[derive(Default)]
pub(crate) struct Transport {
    tables: Option<Program>,
    zero: Option<i64>,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Program {
    video: Option<u16>,
    audio: Option<u16>,
}

fn word(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

type Packet = [u8; PACKET];

fn packets(data: &[u8]) -> Option<&[Packet]> {
    let (packets, tail) = data.as_chunks::<PACKET>();
    (!packets.is_empty()
        && tail.is_empty()
        && packets
            .iter()
            .all(|p| p[0] == 0x47 && p[1] & 0x80 == 0 && p[3] & 0x30 != 0 && p[3] & 0xc0 == 0))
    .then_some(packets)
}

// a payload unit can span several packets, with its own continuity counter per pid
fn units(
    data: &[Packet],
    pid: u16,
    table: bool,
    mut read: impl FnMut(&[u8]) -> Option<()>,
) -> Option<()> {
    let mut counter = None;
    let mut unit = Vec::new();
    for p in data {
        if word(&p[1..]) & 0x1fff != pid || p[3] & 0x10 == 0 {
            continue;
        }
        let cc = p[3] & 15;
        if counter.is_some_and(|expected| expected != cc) {
            return None;
        }
        counter = Some((cc + 1) & 15);
        let mut bytes = if p[3] & 0x20 == 0 {
            &p[4..]
        } else {
            p.get(5 + p[4] as usize..)?
        };
        if bytes.is_empty() {
            return None;
        }
        if p[1] & 0x40 != 0 {
            if table {
                let (tail, next) = bytes[1..].split_at_checked(bytes[0] as usize)?;
                if !unit.is_empty() {
                    unit.extend_from_slice(tail);
                }
                if next.is_empty() {
                    return None;
                }
                bytes = next;
            }
            if !unit.is_empty() {
                read(&unit)?;
                unit.clear();
            }
        } else if unit.is_empty() {
            return None;
        }
        let limit = if table {
            1024 + PACKET
        } else {
            MAX_WEBCODECS_CHUNK_BYTES
        };
        if unit.len() + bytes.len() > limit {
            return None;
        }
        unit.extend_from_slice(bytes);
    }
    if !unit.is_empty() {
        read(&unit)?;
    }
    Some(())
}

fn section(bytes: &[u8], id: u8) -> Option<&[u8]> {
    let header = bytes.get(..8)?;
    let len = (word(&header[1..]) & 0xfff) as usize;
    if header[0] != id
        || header[1] & 0x80 == 0
        || header[5] & 1 == 0
        || header[6..8] != [0, 0]
        || !(9..=1021).contains(&len)
    {
        return None;
    }
    let (section, rest) = bytes.split_at_checked(len + 3)?;
    if rest.iter().any(|b| *b != 0xff) {
        return None;
    }
    let mut crc = u32::MAX;
    for byte in section {
        crc ^= u32::from(*byte) << 24;
        for _ in 0..8 {
            crc = (crc << 1) ^ if crc >> 31 != 0 { 0x04c11db7 } else { 0 };
        }
    }
    (crc == 0).then(|| &section[..section.len() - 4])
}

fn program(data: &[Packet], init: Option<Program>) -> Option<Program> {
    let mut mapping = None;
    units(data, 0, true, |bytes| {
        let pat = section(bytes, 0)?;
        let (entries, tail) = pat[8..].as_chunks::<4>();
        if !tail.is_empty() {
            return None;
        }
        let mut entries = entries.iter().filter(|e| word(*e) != 0);
        let item = entries.next()?;
        let pair = (word(item), word(&item[2..]) & 0x1fff);
        if entries.next().is_some() || mapping.replace(pair).is_some_and(|old| old != pair) {
            return None;
        }
        Some(())
    })?;
    let Some((number, pid)) = mapping else {
        return init;
    };
    let mut result = None;
    units(data, pid, true, |bytes| {
        let pmt = section(bytes, 2)?;
        if pmt.len() < 12 || word(&pmt[3..]) != number {
            return None;
        }
        let mut streams = pmt.get(12 + (word(&pmt[10..]) & 0xfff) as usize..)?;
        let mut tracks = Program::default();
        while !streams.is_empty() {
            let header = streams.get(..5)?;
            let id = word(&header[1..]) & 0x1fff;
            if id < 16 || id == pid || id == 0x1fff {
                return None;
            }
            match header[0] {
                0x1b if tracks.video.is_none() => tracks.video = Some(id),
                0x0f if tracks.audio.is_none() => tracks.audio = Some(id),
                _ => {}
            }
            streams = streams.get(5 + (word(&header[3..]) & 0xfff) as usize..)?;
        }
        if tracks.video == tracks.audio || result.replace(tracks).is_some_and(|old| old != tracks) {
            return None;
        }
        Some(())
    })?;
    result
}

fn timestamp(bytes: &[u8], prefix: u8) -> Option<i64> {
    let field = bytes.get(..5)?;
    if field[0] >> 4 != prefix || field[0] & field[2] & field[4] & 1 == 0 {
        return None;
    }
    Some(
        (i64::from(field[0] & 14) << 29)
            | (i64::from(word(&field[1..]) >> 1) << 15)
            | i64::from(word(&field[3..]) >> 1),
    )
}

fn pes(bytes: &[u8], video: bool) -> Option<(i64, &[u8])> {
    let header = bytes.get(..9)?;
    let len = word(&header[4..]) as usize;
    if header[..3] != [0, 0, 1]
        || header[6] & 0xf0 != 0x80
        || !(if video { 0xe0..=0xef } else { 0xc0..=0xdf }).contains(&header[3])
        || (len == 0 && !video)
        || (len != 0 && len + 6 != bytes.len())
    {
        return None;
    }
    let (optional, payload) = bytes[9..].split_at_checked(header[8] as usize)?;
    let flag = header[7] >> 6;
    if flag < 2 || payload.is_empty() {
        return None;
    }
    let pts = timestamp(optional, flag)?;
    if flag == 3 {
        timestamp(&optional[5..], 1)?;
    }
    Some((pts, payload))
}

struct Bits {
    data: Vec<u8>,
    bit: usize,
}

impl Bits {
    fn read(&mut self, n: usize) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | u32::from((self.data.get(self.bit / 8)? >> (7 - self.bit % 8)) & 1);
            self.bit += 1;
        }
        Some(v)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut n = 0;
        while self.read(1)? == 0 {
            n += 1;
            if n > 30 {
                return None;
            }
        }
        Some((1 << n) - 1 + self.read(n)?)
    }

    fn skip_scaling_list(&mut self, count: usize) -> Option<()> {
        let mut scale = 8;
        for _ in 0..count {
            let code = self.ue()? as i32;
            let delta = if code & 1 == 0 {
                -(code / 2)
            } else {
                code / 2 + 1
            };
            scale = (scale + delta).rem_euclid(256);
            if scale == 0 {
                break;
            }
        }
        Some(())
    }
}

fn dimensions(sps: &[u8]) -> Option<(u32, u32)> {
    let mut bits = Bits {
        data: Vec::new(),
        bit: 0,
    };
    for (i, &byte) in sps.get(4..)?.iter().enumerate() {
        if byte != 3 || sps[i + 2..i + 4] != [0, 0] {
            bits.data.push(byte);
        }
    }
    bits.ue()?;
    let mut chroma = 1;
    if matches!(
        sps[1],
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma = bits.ue()?;
        if chroma > 3 {
            return None;
        }
        if chroma == 3 {
            bits.read(1)?;
        }
        bits.ue()?;
        bits.ue()?;
        bits.read(1)?;
        if bits.read(1)? != 0 {
            for i in 0..if chroma == 3 { 12 } else { 8 } {
                if bits.read(1)? != 0 {
                    bits.skip_scaling_list(if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    bits.ue()?;
    match bits.ue()? {
        0 => {
            bits.ue()?;
        }
        1 => {
            bits.read(1)?;
            bits.ue()?;
            bits.ue()?;
            let cycle = bits.ue()?;
            if cycle > 255 {
                return None;
            }
            for _ in 0..cycle {
                bits.ue()?;
            }
        }
        2 => {}
        _ => return None,
    }
    bits.ue()?;
    bits.read(1)?;
    let mut width = (bits.ue()? + 1).checked_mul(16)?;
    let rows = bits.ue()? + 1;
    let field = 2 - bits.read(1)?;
    let mut height = rows.checked_mul(16 * field)?;
    if field == 2 {
        bits.read(1)?;
    }
    bits.read(1)?;
    if bits.read(1)? != 0 {
        let dx = if matches!(chroma, 1 | 2) { 2 } else { 1 };
        let dy = if chroma == 1 { 2 } else { 1 };
        width = width.checked_sub((bits.ue()? + bits.ue()?).checked_mul(dx)?)?;
        height = height.checked_sub((bits.ue()? + bits.ue()?).checked_mul(dy * field)?)?;
    }
    if width == 0
        || height == 0
        || width > MAX_WEBCODECS_DIM
        || height > MAX_WEBCODECS_DIM
        || u64::from(width) * u64::from(height) > MAX_WEBCODECS_PIXELS
    {
        return None;
    }
    Some((width, height))
}

impl Transport {
    pub(crate) fn sync_clock(&mut self, other: &Self) {
        self.zero = other.zero;
    }

    pub(crate) fn with_tables(data: &[u8]) -> Option<Self> {
        let data = packets(data)?;
        Some(Self {
            tables: Some(program(data, None)?),
            zero: None,
        })
    }

    fn time(&mut self, pts: i64, start: i64) -> i64 {
        // unwrap the 33-bit clock around the requested segment, including backward seeks
        let expected = (start * 9 + 50) / 100;
        let zero = *self.zero.get_or_insert(pts - expected);
        let ticks = (pts - zero - expected + WRAP / 2).rem_euclid(WRAP) - WRAP / 2;
        start + (ticks * 100 + 4 * ticks.signum()) / 9
    }

    pub(crate) fn append(
        &mut self,
        segments: &mut Segments,
        data: &[u8],
        at: f64,
        duration: f64,
    ) -> Option<bool> {
        if at + duration > 1e10 {
            return None;
        }
        let data = packets(data)?;
        let program = program(data, self.tables)?;
        let mut samples = SampleBuffer::default();
        let start = (at * 1e6).round() as i64;
        if let Some(pid) = program.video
            && segments.selection != Some(Tracks::Audio)
        {
            let end = ((at + duration) * 1e6).round() as i64;
            self.video(&mut samples, data, pid, start, end)?;
        }
        if let Some(pid) = program.audio
            && segments.selection != Some(Tracks::Video)
        {
            let previous = (segments.audio.end() * 1e6).round() as i64;
            self.audio(&mut samples, data, pid, start, previous)?;
        }
        segments
            .configure(samples.video_config, samples.audio_config)
            .ok()?;
        segments
            .insert(samples.video_chunks, samples.audio_chunks)
            .ok()
    }

    fn video(
        &mut self,
        out: &mut SampleBuffer,
        data: &[Packet],
        pid: u16,
        start: i64,
        end: i64,
    ) -> Option<()> {
        units(data, pid, false, |unit| {
            let (pts, bytes) = pes(unit, true)?;
            if !is_annex_b(bytes) || out.video_chunks.len() >= MAX_DEMUX_SAMPLES {
                return None;
            }
            let mut key = false;
            let mut picture = false;
            let mut pps = false;
            for nalu in split_annex_b_nalus(bytes) {
                match nalu[0] & 31 {
                    1 => picture = true,
                    5 => {
                        picture = true;
                        key = true;
                    }
                    7 => {
                        if nalu.len() > u16::MAX as usize {
                            return None;
                        }
                        let (width, height) = dimensions(nalu)?;
                        let mut config = VideoDecoderConfig::new(format!(
                            "avc1.{:02x}{:02x}{:02x}",
                            nalu[1], nalu[2], nalu[3]
                        ));
                        config.coded_width = Some(width);
                        config.coded_height = Some(height);
                        if out
                            .video_config
                            .replace(config.clone())
                            .is_some_and(|prev| prev != config)
                        {
                            return None;
                        }
                    }
                    8 => pps = true,
                    9 if picture => return None,
                    _ => {}
                }
            }
            if !picture
                || (out.video_chunks.is_empty() && (!key || !pps || out.video_config.is_none()))
            {
                return None;
            }
            out.video_chunks.push(EncodedVideoChunk {
                kind: if key {
                    EncodedChunkKind::Key
                } else {
                    EncodedChunkKind::Delta
                },
                timestamp_us: self.time(pts, start),
                duration_us: None,
                data: bytes.to_vec().into(),
            });
            Some(())
        })?;
        // durations follow presentation order while the decoder consumes the original order
        let mut order: Vec<_> = out.video_chunks.iter_mut().collect();
        order.sort_unstable_by_key(|frame| frame.timestamp_us);
        let first = order.first()?.timestamp_us;
        let adjustment = if (first - start).abs() <= 1000 {
            start - first
        } else {
            0
        };
        let mut next = end + first + adjustment - start;
        for frame in order.into_iter().rev() {
            frame.timestamp_us += adjustment;
            if next <= frame.timestamp_us {
                return None;
            }
            frame.duration_us = Some((next - frame.timestamp_us) as u64);
            next = frame.timestamp_us;
        }
        Some(())
    }

    fn audio(
        &mut self,
        out: &mut SampleBuffer,
        data: &[Packet],
        pid: u16,
        start: i64,
        mut next: i64,
    ) -> Option<()> {
        units(data, pid, false, |unit| {
            let (pts, mut bytes) = pes(unit, false)?;
            let mut at = self.time(pts, start);
            if (at - next).abs() <= 20 {
                at = next;
            }
            let mut frames = 0;
            while !bytes.is_empty() {
                let (raw, config) = strip_aac_adts_if_present(bytes);
                let config = config?;
                if bytes[1] & 6 != 0
                    || bytes[6] & 3 != 0
                    || raw.is_empty()
                    || out.audio_chunks.len() >= MAX_DEMUX_SAMPLES
                {
                    return None;
                }
                let rate = *AAC_SAMPLE_RATES.get(((bytes[2] >> 2) & 15) as usize)?;
                let channels = match config[1] >> 3 & 7 {
                    0 => return None,
                    7 => 8,
                    n => u32::from(n),
                };
                if let Some(old) = &out.audio_config {
                    if old.description.as_deref() != Some(&config[..]) {
                        return None;
                    }
                } else {
                    let mut audio = AudioDecoderConfig::new(
                        format!("mp4a.40.{}", config[0] >> 3),
                        rate,
                        channels,
                    );
                    audio.description = Some(config.into());
                    out.audio_config = Some(audio);
                }
                let frame_len = raw.len() + if bytes[1] & 1 == 0 { 9 } else { 7 };
                let rate = i64::from(rate);
                let time = at + (frames * 1_024_000_000 + rate / 2) / rate;
                frames += 1;
                next = at + (frames * 1_024_000_000 + rate / 2) / rate;
                out.audio_chunks.push(EncodedAudioChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: time,
                    duration_us: Some((next - time) as u64),
                    data: raw.to_vec().into(),
                });
                bytes = bytes.get(frame_len..)?;
            }
            Some(())
        })?;
        out.audio_config.as_ref().map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIP: &[u8] = include_bytes!("../../../../tests/fixtures/transport.ts");
    const SPLIT: usize = 21 * PACKET;

    #[test]
    fn presentation_order_sets_frame_lengths_without_reordering_the_decoder_input() {
        let mut transport = Transport::default();
        let mut segments = Segments::default();
        transport
            .append(&mut segments, &CLIP[..SPLIT], 0.0, 0.5)
            .unwrap();
        transport
            .append(&mut segments, &CLIP[SPLIT..], 0.5, 0.5)
            .unwrap();
        assert_eq!(segments.buffered(false), [(0.0, 1.0)]);
        let media = segments.media.as_ref().unwrap().lock().unwrap();
        let video = &media.video_chunks;
        assert_eq!(video.len(), 10);
        assert!(video[1].timestamp_us > video[2].timestamp_us);
        assert!(video.iter().all(|c| c.duration_us == Some(100_000)));
        assert_eq!(video_keyframe_index(video, 700_000), Some(5));
        assert_eq!(media.audio_chunks.len(), 48);
        assert_eq!(media.audio_config.as_ref().unwrap().sample_rate, 48_000);
    }

    #[test]
    fn external_program_tables_support_seeking_and_track_selection() {
        let mut transport = Transport::with_tables(&CLIP[PACKET..3 * PACKET]).unwrap();
        for selection in [Tracks::Video, Tracks::Audio] {
            let mut segments = Segments::for_tracks(Some(selection));
            transport
                .append(&mut segments, &CLIP[SPLIT + 3 * PACKET..], 0.5, 0.5)
                .unwrap();
            assert!(segments.tracks() == Some(selection));
            let mut earlier = Segments::for_tracks(Some(selection));
            transport
                .append(&mut earlier, &CLIP[3 * PACKET..SPLIT], 0.0, 0.5)
                .unwrap();
            assert!(earlier.start() < 0.001);
        }
    }

    #[test]
    fn timestamps_unwrap_in_both_directions() {
        let mut transport = Transport::default();
        assert_eq!(transport.time(WRAP - 45_000, 0), 0);
        assert_eq!(transport.time(0, 500_000), 500_000);
        assert_eq!(transport.time(WRAP - 9_000, 0), 400_000);
        let mut alternate = Transport::default();
        alternate.sync_clock(&transport);
        assert_eq!(alternate.time(0, 0), 500_000);
    }

    #[test]
    fn incomplete_tables_packets_and_payloads_do_not_reach_the_decoders() {
        let part = &CLIP[..SPLIT];
        let invalid = |data: &[u8]| {
            let mut segments = Segments::default();
            assert!(
                Transport::default()
                    .append(&mut segments, data, 0.0, 0.5)
                    .is_none()
            );
            assert!(!segments.initialized());
        };
        invalid(&part[..part.len() - 1]);
        invalid(&part[..part.len() - PACKET]);
        invalid(&part[2 * PACKET..]);
        for (index, mask) in [
            (0, 1),
            (PACKET + 9, 1),
            (2 * PACKET + 12, 4),
            (3 * PACKET + 1, 0x80),
            (4 * PACKET + 3, 1),
            (12 * PACKET + 3, 0xc0),
        ] {
            let mut corrupt = part.to_vec();
            corrupt[index] ^= mask;
            invalid(&corrupt);
        }
    }
}
