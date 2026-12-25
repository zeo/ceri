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
    vorbis: Option<EncodedAudioChunk>,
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
    video: Option<i64>,
    audio: Option<i64>,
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

    pub(super) fn mid_cluster(&self) -> bool {
        self.cluster.as_ref().is_some_and(|c| c.remaining.is_some())
    }

    pub(super) fn pending_bytes(&self) -> usize {
        self.first_frame.as_ref().map_or(0, |v| v.data.len())
            + self.vorbis.as_ref().map_or(0, |a| a.data.len())
    }

    pub(super) fn take_vorbis(&mut self) -> Option<EncodedAudioChunk> {
        self.vorbis.take()
    }

    fn finish_cluster(&mut self, part: &mut Part) -> Result<(), String> {
        let cluster = self.cluster.take().unwrap();
        if cluster.timecode.is_none() {
            return Err("webm cluster without a timestamp".into());
        }
        part.audio.extend(self.take_vorbis());
        Ok(())
    }

    pub(super) fn read(&mut self, bytes: &[u8]) -> Result<Part, String> {
        let mut part = Part::default();
        while let Some(t) = tag(&bytes[part.consumed..])? {
            if let Some(cluster) = &self.cluster {
                if cluster.remaining.is_none() && matches!(t.id, CLUSTER | EBML) {
                    self.finish_cluster(&mut part)?;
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
                    self.finish_cluster(&mut part)?;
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
        // muxers order the tracks against each other with or without the codec delay
        let (timestamp, last) = if Some(block.track) == header.audio_track_num {
            let timestamp = block.timestamp_us.saturating_sub(header.delay_us);
            (timestamp, &mut cluster.audio)
        } else if Some(block.track) == header.video_track_num {
            (block.timestamp_us, &mut cluster.video)
        } else {
            return Ok(());
        };
        if last.is_some_and(|last| timestamp < last) {
            return Err("webm blocks out of order".into());
        }
        *last = Some(timestamp);
        if part.audio.len() + part.video.len() >= MAX_DEMUX_SAMPLES {
            return Err("webm cluster has too many samples".into());
        }
        if Some(block.track) == header.video_track_num {
            let time = align(timestamp, self.video_end, header.scale_ns);
            // media source drops the frames between a gap and the next keyframe
            let frame_us = header.frame_us.or(self.frame_us).unwrap_or(0);
            let continues = self.first_frame.is_some()
                || self.video_end.is_some_and(|end| {
                    time >= end && time <= end.saturating_add_unsigned(2 * frame_us)
                });
            if !continues && block.kind != EncodedChunkKind::Key {
                return Ok(());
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
            // the end counts from the block's own timestamp, or the rounding would add up until
            // a frame looked like it followed a gap
            let duration = block.duration_us.or(header.frame_us).or(self.frame_us);
            let chunk = EncodedVideoChunk {
                kind: block.kind,
                timestamp_us: time,
                duration_us: duration
                    .map(|us| timestamp.saturating_add_unsigned(us).abs_diff(time).max(1)),
                data: MediaBytes::from(block.payload.to_vec()),
            };
            if let Some(duration) = chunk.duration_us {
                self.video_end = Some(time.saturating_add_unsigned(duration));
                part.video.push(chunk);
            } else {
                self.first_frame = Some(chunk);
            }
        } else if Some(block.track) == header.audio_track_num {
            if let Some(max_us) = header.vorbis_max_us {
                if block.payload.first().is_none_or(|b| b & 1 != 0) {
                    return Err("invalid webm vorbis packet".into());
                }
                // vorbis windows overlap, so the next timestamp gives the packet duration
                let tick = header.scale_ns.div_ceil(1000);
                if let Some(mut pending) = self.vorbis.take() {
                    let delta = timestamp
                        .checked_sub(pending.timestamp_us)
                        .filter(|&us| us > 0)
                        .ok_or("invalid vorbis interval")? as u64;
                    if delta <= max_us + tick {
                        pending.duration_us = Some(delta);
                    }
                    part.audio.push(pending);
                }
                let duration = block
                    .duration_us
                    .unwrap_or(max_us)
                    .checked_sub(block.padding_us.unsigned_abs())
                    .filter(|&us| us > 0)
                    .ok_or("invalid vorbis padding")?;
                let chunk = EncodedAudioChunk {
                    kind: EncodedChunkKind::Key,
                    timestamp_us: timestamp.saturating_sub(block.padding_us.min(0)),
                    duration_us: Some(duration),
                    data: MediaBytes::from(block.payload.to_vec()),
                };
                if block.duration_us.is_some() || block.padding_us != 0 {
                    part.audio.push(chunk);
                } else {
                    self.vorbis = Some(chunk);
                }
                return Ok(());
            }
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
    const VP8_VORBIS: &[u8] = include_bytes!("../../../../tests/fixtures/vp8-vorbis.webm");

    #[test]
    fn vp8_vorbis_keeps_variable_packet_intervals_across_appends() {
        let mut av = Segments::for_mime("video/webm; codecs=\"vp8, vorbis\"");
        for slice in VP8_VORBIS.chunks(7) {
            av.append(slice).unwrap();
        }
        av.finish().unwrap();
        let (video, audio) = av.track_ends();
        assert!(
            (video - 1.0).abs() < 0.01 && (audio - 1.0).abs() < 0.01,
            "{video} {audio}"
        );
        assert_eq!(av.buffered(false).len(), 1);
        let media = av.media.unwrap();
        let media = media.lock().unwrap();
        assert_eq!(media.video_config.as_ref().unwrap().codec, "vp8");
        let config = media.audio_config.as_ref().unwrap();
        assert_eq!(
            config.vorbis_headers().unwrap().map(<[u8]>::len),
            [30, 68, 3365]
        );
        let chunks = &media.audio_chunks;
        assert_eq!(chunks[0].duration_us, Some(3_000));
        assert_eq!(chunks[1].duration_us, Some(12_000));
        assert!(chunks.windows(2).all(|pair| {
            pair[0].timestamp_us + pair[0].duration_us.unwrap() as i64 == pair[1].timestamp_us
        }));
    }

    #[test]
    fn vp8_vorbis_flushes_the_last_window_of_an_unknown_size_cluster_once() {
        let mut bytes = VP8_VORBIS[..6342].to_vec();
        bytes[4041..4043].copy_from_slice(&[0x7f, 0xff]);
        let mut av = Segments::for_mime("video/webm; codecs=\"vp8, vorbis\"");
        av.append(&bytes).unwrap();
        let last_pts = 975_000 - 2_666;
        assert_eq!(av.track_ends(), (1.0, last_pts as f64 / 1e6));
        assert_eq!(av.webm.as_ref().unwrap().pending_bytes(), 66);
        av.finish().unwrap();
        av.finish().unwrap();
        assert_eq!(av.track_ends(), (1.0, (last_pts + 21_334) as f64 / 1e6));
        assert_eq!(av.webm.as_ref().unwrap().pending_bytes(), 0);
    }

    #[test]
    fn vp8_vorbis_rejects_bad_lacing_and_inconsistent_headers() {
        let mut config = MediaSource::demux_bytes(VP8_VORBIS)
            .unwrap()
            .audio_config
            .unwrap();
        let mut bytes = config.description.take().unwrap().to_vec();
        let mut matrix = CodecCapabilityMatrix::default();
        matrix.vorbis.software = true;
        assert!(!check_audio_decoder_support(&config, matrix).supported);
        config.description = Some(bytes.clone().into());
        assert!(check_audio_decoder_support(&config, matrix).supported);
        for index in [0, 1, 2, 3, 14, 15, 31, 33, 101] {
            bytes[index] ^= 0xff;
            config.description = Some(bytes.clone().into());
            assert!(
                !check_audio_decoder_support(&config, matrix).supported,
                "byte {index}"
            );
            bytes[index] ^= 0xff;
        }
        config.description = Some(vec![2, 255, 255].into());
        assert!(config.vorbis_headers().is_none());
    }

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

    // VIDEO's header at 24 frames a second, then clusters of 48 frames from the given ones
    fn frames(numbers: std::ops::Range<u64>) -> Vec<u8> {
        let mut bytes = VIDEO[..553].to_vec();
        let at = bytes
            .windows(4)
            .position(|w| w == [0x23, 0xE3, 0x83, 0x84])
            .unwrap();
        bytes[at + 4..at + 8].copy_from_slice(&41_666_666_u32.to_be_bytes());
        for first in numbers.clone().step_by(48) {
            let start = first * 1000 / 24;
            let mut cluster = vec![0xE7, 0x84];
            cluster.extend((start as u32).to_be_bytes());
            for frame in first..(first + 48).min(numbers.end) {
                let time = ((frame * 1000 + 12) / 24 - start) as i16;
                cluster.extend([0xA3, 0x85, 0x81]);
                cluster.extend(time.to_be_bytes());
                cluster.extend([if frame % 48 == 0 { 0x80 } else { 0 }, 0]);
            }
            bytes.extend(CLUSTER.to_be_bytes());
            bytes.extend((cluster.len() as u16 | 0x4000).to_be_bytes());
            bytes.extend(cluster);
        }
        bytes
    }

    #[test]
    fn rounded_frame_times_do_not_add_up_to_a_gap() {
        let mut video = Segments::for_mime("video/webm; codecs=vp9");
        video.append(&frames(0..24 * 600)).unwrap();
        let ranges = video.buffered(false);
        assert_eq!(ranges.len(), 1, "{ranges:?}");
        assert!((ranges[0].1 - 600.0).abs() < 0.002, "{ranges:?}");
    }

    #[test]
    fn frames_after_a_gap_are_dropped_until_a_keyframe() {
        let mut video = Segments::for_mime("video/webm; codecs=vp9");
        video.append(&frames(0..48)).unwrap();
        video.append(&frames(60..144)).unwrap();
        let ranges = video.buffered(false);
        assert_eq!(ranges.len(), 2, "{ranges:?}");
        assert!((ranges[1].0 - 4.0).abs() < 0.002, "{ranges:?}");
    }

    // stream-av's header, then a cluster at each start with blocks of a track, time and payload
    fn clusters(clusters: &[(u32, &[(u8, i16)])]) -> Vec<u8> {
        let bytes = include_bytes!("../../../../tests/fixtures/stream-av.webm");
        let at = bytes
            .windows(4)
            .position(|w| w == CLUSTER.to_be_bytes())
            .unwrap();
        let mut bytes = bytes[..at].to_vec();
        for (start, blocks) in clusters {
            let mut cluster = vec![0xE7, 0x84];
            cluster.extend(start.to_be_bytes());
            for (track, time) in *blocks {
                // a 20 ms opus packet, or a frame whose contents nothing here reads
                cluster.extend([0xA3, 0x85, 0x80 | track]);
                cluster.extend(time.to_be_bytes());
                cluster.extend([0x80, 0x08]);
            }
            bytes.extend(CLUSTER.to_be_bytes());
            bytes.push(0x80 | cluster.len() as u8);
            bytes.extend(cluster);
        }
        bytes
    }

    #[test]
    fn tracks_interleave_by_block_time_and_the_last_cluster_can_lack_one() {
        let mut av = Segments::for_mime("video/webm; codecs=\"vp9,opus\"");
        let blocks = [(2, 0), (1, 7), (2, 21), (1, 40), (2, 41)];
        av.append(&clusters(&[(0, &blocks), (61, &[(2, 0)])]))
            .unwrap();
        let media = av.media.as_ref().unwrap().lock().unwrap();
        assert_eq!(media.video_chunks.len(), 2);
        assert_eq!(media.audio_chunks.len(), 4);
        drop(media);
        assert!((av.track_ends().1 - 0.0735).abs() < 1e-6);
    }

    #[test]
    fn a_track_that_goes_back_in_time_is_rejected() {
        let mut av = Segments::for_mime("video/webm; codecs=\"vp9,opus\"");
        let blocks = [(2, 0), (1, 40), (2, 21), (1, 7)];
        assert!(av.append(&clusters(&[(0, &blocks)])).is_err());
    }
}
