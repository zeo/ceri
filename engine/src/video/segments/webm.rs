use super::*;

const EBML: u32 = 0x1A45DFA3;
const SEGMENT: u32 = 0x18538067;
const INFO: u32 = 0x1549A966;
const TRACKS: u32 = 0x1654AE6B;
const CLUSTER: u32 = 0x1F43B675;

#[derive(Default)]
pub(super) struct Stream {
    header: Option<WebmHeader>,
    init: WebmHeader,
    stage: Stage,
    init_left: Option<u64>,
    cluster: Option<Cluster>,
    video_end: Option<i64>,
    audio_end: Option<i64>,
    first_frame: Option<EncodedVideoChunk>,
    frame_us: Option<u64>,
}

#[derive(Default, PartialEq)]
enum Stage {
    #[default]
    Header,
    Segment,
    Info,
    Tracks,
    Ready,
}

#[derive(Default)]
pub(super) struct Part {
    pub(super) consumed: usize,
    pub(super) init: Option<DemuxedMedia>,
    pub(super) video: Vec<EncodedVideoChunk>,
    pub(super) audio: Vec<EncodedAudioChunk>,
}

#[derive(Default)]
struct Cluster {
    remaining: Option<u64>,
    timecode: Option<i64>,
    last: Option<i64>,
    video: bool,
    audio: bool,
}

struct Tag {
    id: u32,
    header: usize,
    size: Option<u64>,
}

fn tag(bytes: &[u8]) -> Result<Option<Tag>, String> {
    let Some(&first) = bytes.first() else {
        return Ok(None);
    };
    let width = first.leading_zeros() as usize + 1;
    if width > 4 {
        return Err("invalid webm element id".into());
    }
    let Some(&size) = bytes.get(width) else {
        return Ok(None);
    };
    if size == 0 {
        return Err("invalid webm element size".into());
    }
    if bytes.len() < width + size.leading_zeros() as usize + 1 {
        return Ok(None);
    }
    let mut header = 0;
    let id = read_ebml_id(bytes, &mut header)?;
    let (size, unknown) = read_ebml_vint(bytes, &mut header)?;
    Ok(Some(Tag {
        id,
        header,
        size: (!unknown).then_some(size),
    }))
}

fn opus_duration_us(packet: &[u8]) -> Result<u64, String> {
    let &toc = packet.first().ok_or("empty opus packet")?;
    let frame = match toc >> 3 {
        config @ 0..=11 => [10_000, 20_000, 40_000, 60_000][usize::from(config % 4)],
        config @ 12..=15 => [10_000, 20_000][usize::from(config % 2)],
        config => 2_500 << (config % 4),
    };
    let count = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u64::from(packet.get(1).ok_or("missing opus frame count")? & 63),
    };
    let duration = frame * count;
    if !(1..=120_000).contains(&duration) {
        return Err("invalid opus packet duration".into());
    }
    Ok(duration)
}

fn align(time: i64, previous_end: Option<i64>, scale_ns: u64) -> i64 {
    // webm rounds adjacent frame timestamps to whole timecode ticks
    previous_end
        .filter(|&t| t.abs_diff(time) <= scale_ns.div_ceil(1000))
        .unwrap_or(time)
}

impl Stream {
    pub(super) fn abort(&mut self) {
        let header = self.header.take();
        *self = Self {
            stage: if header.is_some() {
                Stage::Ready
            } else {
                Stage::Header
            },
            header,
            ..Self::default()
        };
    }

    fn finish_cluster(&mut self) -> Result<(), String> {
        let cluster = self.cluster.take().unwrap();
        let header = self.header.as_ref().unwrap();
        if cluster.timecode.is_none()
            || header.video_track_num.is_some() && !cluster.video
            || header.audio_track_num.is_some() && !cluster.audio
        {
            return Err("incomplete webm cluster".into());
        }
        Ok(())
    }

    pub(super) fn read(&mut self, bytes: &[u8]) -> Result<Part, String> {
        let mut part = Part::default();
        while let Some(t) = tag(&bytes[part.consumed..])? {
            if let Some(cluster) = &self.cluster {
                if cluster.remaining.is_none() && matches!(t.id, CLUSTER | EBML) {
                    self.finish_cluster()?;
                    if part.consumed > 0 {
                        break;
                    }
                    continue;
                }
            } else if self.stage == Stage::Segment {
                if t.id != SEGMENT {
                    return Err("expected webm segment".into());
                }
                self.stage = Stage::Info;
                self.init_left = t.size;
                part.consumed += t.header;
                continue;
            } else if t.id == CLUSTER {
                if self.stage != Stage::Ready || t.size == Some(0) {
                    return Err("unexpected webm cluster".into());
                }
                self.cluster = Some(Cluster {
                    remaining: t.size,
                    ..Cluster::default()
                });
                part.consumed += t.header;
                continue;
            }

            let size = t.size.ok_or("unexpected unknown webm element size")?;
            if size > LIMIT as u64 {
                return Err("webm element too large".into());
            }
            let len = t.header + size as usize;
            if self
                .cluster
                .as_ref()
                .and_then(|c| c.remaining)
                .is_some_and(|n| n < len as u64)
            {
                return Err("webm element crosses cluster boundary".into());
            }
            let Some(element) = bytes[part.consumed..].get(..len) else {
                break;
            };
            let body = &element[t.header..];
            part.consumed += len;

            if let Some(cluster) = &mut self.cluster {
                if let Some(left) = &mut cluster.remaining {
                    *left -= len as u64;
                }
                match t.id {
                    0xE7 if cluster.timecode.is_none() => {
                        cluster.timecode = Some(
                            i64::try_from(read_ebml_uint_val(body)?)
                                .map_err(|_| "webm timestamp overflow")?,
                        );
                    }
                    0xA3 | 0xA0 => self.block(EbmlElement { id: t.id, body }, &mut part)?,
                    CLUSTER | EBML | 0xE7 => return Err("unexpected webm cluster element".into()),
                    _ => {}
                }
                if self.cluster.as_ref().unwrap().remaining == Some(0) {
                    self.finish_cluster()?;
                    break;
                }
                continue;
            }

            if let Some(left) = &mut self.init_left {
                *left = left.checked_sub(len as u64).ok_or("short webm segment")?;
            }
            match t.id {
                EBML if matches!(self.stage, Stage::Header | Stage::Ready) => {
                    let fields = iter_ebml_elements(body)?;
                    if !fields.iter().any(|e| e.id == 0x4282 && e.body == b"webm") {
                        return Err("expected webm document".into());
                    }
                    self.init = WebmHeader::default();
                    self.stage = Stage::Segment;
                }
                INFO if self.stage == Stage::Info => {
                    self.init.info(body)?;
                    self.stage = Stage::Tracks;
                }
                TRACKS if self.stage == Stage::Tracks => {
                    self.init.tracks(body)?;
                    part.init = Some(self.init.media()?);
                    self.header = Some(std::mem::take(&mut self.init));
                    self.abort();
                    break;
                }
                EBML | SEGMENT | INFO | TRACKS | 0xA3 | 0xA0 => {
                    return Err("unexpected webm segment element".into());
                }
                _ if self.stage == Stage::Header => return Err("expected webm header".into()),
                _ => {}
            }
        }
        Ok(part)
    }

    fn block(&mut self, element: EbmlElement<'_>, part: &mut Part) -> Result<(), String> {
        let header = self.header.as_ref().unwrap();
        let cluster = self.cluster.as_mut().unwrap();
        let timestamp = cluster
            .timecode
            .ok_or("webm block before cluster timestamp")?;
        let block = webm_block(&element, timestamp, header.scale_ns)?;
        let timestamp = if Some(block.track) == header.audio_track_num {
            block.timestamp_us.saturating_sub(header.delay_us)
        } else {
            block.timestamp_us
        };
        if cluster.last.is_some_and(|last| timestamp < last) {
            return Err("webm blocks out of order".into());
        }
        cluster.last = Some(timestamp);
        if part.audio.len() + part.video.len() >= MAX_DEMUX_SAMPLES {
            return Err("webm cluster has too many samples".into());
        }
        if Some(block.track) == header.video_track_num {
            cluster.video = true;
            let time = align(timestamp, self.video_end, header.scale_ns);
            if self.video_end != Some(time)
                && self.first_frame.is_none()
                && block.kind != EncodedChunkKind::Key
            {
                return Err("webm video requires a keyframe after a gap".into());
            }
            if let Some(mut pending) = self.first_frame.take() {
                let delta = time
                    .checked_sub(pending.timestamp_us)
                    .filter(|d| *d > 0)
                    .ok_or("invalid webm frame interval")?;
                self.frame_us = Some(delta as u64);
                pending.duration_us = self.frame_us;
                part.video.push(pending);
            }
            let chunk = EncodedVideoChunk {
                kind: block.kind,
                timestamp_us: time,
                duration_us: block.duration_us.or(header.frame_us).or(self.frame_us),
                data: MediaBytes::from(block.payload.to_vec()),
            };
            if let Some(duration) = chunk.duration_us {
                self.video_end = Some(time.saturating_add_unsigned(duration));
                part.video.push(chunk);
            } else {
                self.first_frame = Some(chunk);
            }
        } else if Some(block.track) == header.audio_track_num {
            cluster.audio = true;
            // block duration may already reflect discard padding, rounded to whole ticks
            let duration = opus_duration_us(block.payload)?
                .checked_sub(block.padding_us.unsigned_abs())
                .filter(|&us| us > 0)
                .ok_or("invalid webm audio padding")?;
            let time = align(timestamp, self.audio_end, header.scale_ns)
                .saturating_sub(block.padding_us.min(0));
            self.audio_end = Some(time.saturating_add_unsigned(duration));
            part.audio.push(EncodedAudioChunk {
                kind: EncodedChunkKind::Key,
                timestamp_us: time,
                duration_us: Some(duration),
                data: MediaBytes::from(block.payload.to_vec()),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const VIDEO: &[u8] = include_bytes!("../../../../tests/fixtures/stream-video.webm");
    const AUDIO: &[u8] = include_bytes!("../../../../tests/fixtures/stream-audio.webm");

    #[test]
    fn split_headers_and_blocks_preserve_frame_timing() {
        let mut video = Segments::for_mime("video/webm; codecs=vp9");
        for byte in VIDEO {
            video.append(&[*byte]).unwrap();
        }
        assert_eq!(video.buffered(false), [(0.0, 1.0)]);
        assert_eq!(video.media.unwrap().lock().unwrap().video_chunks.len(), 10);
        let mut audio = Segments::for_mime("audio/webm; codecs=opus");
        for byte in AUDIO {
            audio.append(&[*byte]).unwrap();
        }
        assert_eq!(audio.buffered(false), [(0.0, 1.0)]);
        let media = audio.media.unwrap();
        let data = media.lock().unwrap();
        assert_eq!(data.audio_chunks.len(), 51);
        assert_eq!(data.audio_chunks[0].timestamp_us, -6500);
        assert_eq!(data.audio_chunks.last().unwrap().duration_us, Some(6500));
    }

    #[test]
    fn interleaved_blocks_are_ordered_by_presentation_time_after_codec_delay() {
        let mut av = Segments::for_mime("video/webm; codecs=\"vp9, opus\"");
        let bytes = include_bytes!("../../../../tests/fixtures/stream-av.webm");
        for slice in bytes.chunks(37) {
            av.append(slice).unwrap();
        }
        assert_eq!(av.track_ends(), (0.3, 0.3135));
        assert_eq!(av.buffered(false), [(0.0, 0.3)]);
        assert_eq!(av.buffered(true), [(0.0, 0.3135)]);
    }

    #[test]
    fn unknown_cluster_size_allows_reappend_after_abort_and_remove() {
        let mut bytes = VIDEO.to_vec();
        for pos in [553, 1993, 3291] {
            bytes[pos + 4..pos + 6].copy_from_slice(&[0x7f, 0xff]);
        }
        let mut video = Segments::for_mime("video/webm");
        video.append(&bytes[..588]).unwrap();
        video.abort();
        video.append(&bytes[553..1993]).unwrap();
        assert_eq!(video.end(), 0.4);
        video.append(&bytes[1993..]).unwrap();
        assert!(video.remove(0.4, 0.6));
        assert_eq!(video.buffered(false), [(0.0, 0.4), (0.8, 1.0)]);
        assert!(video.append(&bytes[1993..3291]).unwrap());
        assert_eq!(video.buffered(false), [(0.0, 1.0)]);
    }

    #[test]
    fn rejects_missing_timestamps_and_incompatible_headers() {
        let mut video = Segments::for_mime("video/webm");
        assert!(video.append(&VIDEO[553..]).is_err());
        video.abort();
        video.append(&VIDEO[..559]).unwrap();
        assert!(video.append(&VIDEO[562..]).is_err());
        video.abort();
        assert!(video.append(AUDIO).is_err());
        assert!(matches!(video.tracks(), Some(Tracks::Video)));
        assert!(Segments::default().append(VIDEO).is_err());
    }

    #[test]
    fn opus_duration_covers_all_packet_counts() {
        assert_eq!(opus_duration_us(&[0]).unwrap(), 10_000);
        assert_eq!(opus_duration_us(&[0x19]).unwrap(), 120_000);
        assert_eq!(opus_duration_us(&[0x62]).unwrap(), 20_000);
        assert_eq!(opus_duration_us(&[0x83, 4]).unwrap(), 10_000);
        for packet in [&[][..], &[3], &[3, 0], &[3, 13]] {
            assert!(opus_duration_us(packet).is_err());
        }
    }
}
