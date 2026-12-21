use super::*;
use crate::video::segments::{Ranges, Segments, Tracks, intersect};
use crate::weburl::Url;
use std::ops::Range;

const PREFETCH_SECONDS: f64 = 12.0;
const MEDIA_ERR_NETWORK: u16 = 2;
const MEDIA_ERR_DECODE: u16 = 3;

pub(super) fn is_playlist_type(mime: &str) -> bool {
    let essence = mime.split(';').next().unwrap_or_default().trim();
    [
        "application/vnd.apple.mpegurl",
        "application/x-mpegurl",
        "audio/mpegurl",
        "audio/x-mpegurl",
    ]
    .iter()
    .any(|t| t.eq_ignore_ascii_case(essence))
}

pub(super) fn can_decode(decoder: &dyn MediaDecoder, codecs: Option<&str>) -> bool {
    let mime = codecs.map(|c| format!("video/mp4; codecs=\"{c}\""));
    !decoder
        .can_play(mime.as_deref().unwrap_or("video/mp4"))
        .is_empty()
}

pub(super) fn slice(body: MediaBytes, range: Option<&Range<usize>>) -> Option<MediaBytes> {
    match range {
        Some(range) => Some(MediaBytes::Shared(Arc::from(body.get(range.clone())?))),
        None => Some(body),
    }
}

#[derive(PartialEq)]
struct Part {
    uri: String,
    range: Option<Range<usize>>,
}

struct Segment {
    part: Part,
    end: f64,
}

enum Playlist {
    Master { primary: Part, audio: Option<Part> },
    Media(Part, Vec<Segment>),
}

fn audio_groups<'a>(
    lines: impl Iterator<Item = &'a str>,
) -> HashMap<&'a str, (u8, Option<&'a str>)> {
    let mut groups = HashMap::default();
    for attrs in lines.filter_map(|line| line.trim().strip_prefix("#EXT-X-MEDIA:")) {
        if attribute(attrs, "TYPE") != Some("AUDIO") {
            continue;
        }
        let Some(group) = attribute(attrs, "GROUP-ID") else {
            continue;
        };
        let rank = if attribute(attrs, "DEFAULT") == Some("YES") {
            2
        } else {
            u8::from(attribute(attrs, "AUTOSELECT") == Some("YES"))
        };
        if groups.get(group).is_none_or(|(best, _)| rank > *best) {
            groups.insert(group, (rank, attribute(attrs, "URI")));
        }
    }
    groups
}

fn attribute<'a>(mut text: &'a str, name: &str) -> Option<&'a str> {
    while !text.is_empty() {
        let (key, tail) = text.split_once('=')?;
        let (value, rest) = if let Some(quoted) = tail.strip_prefix('"') {
            let (value, rest) = quoted.split_once('"')?;
            (value, rest.strip_prefix(',').unwrap_or(rest))
        } else {
            tail.split_once(',').unwrap_or((tail, ""))
        };
        if key.trim() == name {
            return Some(value.trim());
        }
        text = rest;
    }
    None
}

fn byte_range(text: &str, previous: Option<usize>) -> Option<Range<usize>> {
    let (len, offset) = match text.split_once('@') {
        Some((len, start)) => (len, start.parse::<usize>().ok()?),
        None => (text, previous?),
    };
    let len = len.parse::<usize>().ok().filter(|n| *n != 0)?;
    Some(offset..offset.checked_add(len)?)
}

fn parse(body: &[u8], supported: impl Fn(Option<&str>) -> bool) -> Option<Playlist> {
    if body.len() > 2 * 1024 * 1024 {
        return None;
    }
    let mut lines = std::str::from_utf8(body).ok()?.lines();
    if lines.next()? != "#EXTM3U" {
        return None;
    }
    let groups = audio_groups(lines.clone());
    let mut init = None;
    let mut segments: Vec<Segment> = Vec::new();
    let mut end = 0.0;
    let mut duration = None;
    let mut range = None;
    let mut complete = false;
    let mut variant = None;
    let mut master = false;
    for line in lines.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            if variant.is_some() || init.is_some() || duration.is_some() {
                return None;
            }
            master = true;
            let group = attribute(attrs, "AUDIO");
            let playable = attribute(attrs, "BANDWIDTH")?.parse::<u64>().ok()? > 0
                && group.is_none_or(|id| groups.contains_key(id))
                && attribute(attrs, "VIDEO").is_none()
                && supported(attribute(attrs, "CODECS"));
            variant = Some((playable, group));
        } else if let Some(attrs) = line.strip_prefix("#EXT-X-MAP:") {
            let map = Part {
                uri: attribute(attrs, "URI")?.to_owned(),
                range: match attribute(attrs, "BYTERANGE") {
                    Some(r) => Some(byte_range(r, None)?),
                    None => None,
                },
            };
            if master || init.as_ref().is_some_and(|prev| prev != &map) {
                return None;
            }
            init = Some(map);
        } else if let Some(attrs) = line.strip_prefix("#EXT-X-KEY:") {
            if attribute(attrs, "METHOD")? != "NONE" {
                return None;
            }
        } else if let Some(info) = line.strip_prefix("#EXTINF:") {
            let seconds = info.split_once(',')?.0.parse::<f64>().ok()?;
            if !seconds.is_finite()
                || seconds <= 0.0
                || duration.replace(seconds).is_some()
                || master
            {
                return None;
            }
        } else if let Some(r) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            if range.replace(r).is_some() {
                return None;
            }
        } else if line == "#EXT-X-ENDLIST" {
            complete = true;
        } else if matches!(
            line,
            "#EXT-X-DISCONTINUITY" | "#EXT-X-GAP" | "#EXT-X-I-FRAMES-ONLY"
        ) {
            return None;
        } else if !line.starts_with('#') {
            if let Some((playable, group)) = variant.take() {
                if playable {
                    let part = |uri: &str| Part {
                        uri: uri.to_owned(),
                        range: None,
                    };
                    let audio = group.and_then(|id| groups[id].1).map(part);
                    return Some(Playlist::Master {
                        primary: part(line),
                        audio,
                    });
                }
                continue;
            }
            if init.is_none() || segments.len() >= 65536 {
                return None;
            }
            let previous = segments
                .last()
                .filter(|s| s.part.uri == line)
                .and_then(|s| s.part.range.as_ref())
                .map(|r| r.end);
            let part = Part {
                uri: line.to_owned(),
                range: match range.take() {
                    Some(r) => Some(byte_range(r, previous)?),
                    None => None,
                },
            };
            end += duration.take()?;
            segments.push(Segment { part, end });
        }
    }
    if !complete || segments.is_empty() || duration.is_some() || range.is_some() || !end.is_finite()
    {
        return None;
    }
    Some(Playlist::Media(init?, segments))
}

enum Change {
    Idle,
    Appended,
    Reindexed,
    Restart(f64),
}

pub(super) struct Player {
    renditions: Vec<Rendition>,
    buffered: Ranges,
}

impl Player {
    pub(super) fn window(&self) -> StreamWindow<'_> {
        StreamWindow {
            duration: self
                .renditions
                .iter()
                .map(|r| r.window().duration)
                .fold(0.0, f64::max),
            ended: self.renditions.iter().all(|r| r.window().ended),
            buffered: &self.buffered,
        }
    }

    fn refresh_ranges(&mut self) -> Option<()> {
        let ended = self.window().ended;
        self.buffered = match self.renditions.as_slice() {
            [only] => only.buffered.clone(),
            [video, audio] => intersect(&video.buffered, &audio.buffered, ended),
            _ => return None,
        };
        (!self.buffered.is_empty()).then_some(())
    }

    pub(super) fn buffers(&self) -> impl Iterator<Item = (&Segments, Tracks, bool)> {
        self.renditions
            .iter()
            .map(|r| (&r.segments, r.segments.tracks().unwrap(), r.appended))
    }
}

struct Rendition {
    base: Url,
    init: MediaBytes,
    playlist: Vec<Segment>,
    next: usize,
    selection: Option<Tracks>,
    appended: bool,
    segments: Segments,
    buffered: Ranges,
}

impl Rendition {
    fn window(&self) -> StreamWindow<'_> {
        StreamWindow {
            duration: self.playlist.last().unwrap().end,
            ended: self.next == self.playlist.len(),
            buffered: &self.buffered,
        }
    }

    fn next_index(&self, position: f64, seeking: bool) -> Option<usize> {
        let (start, end) = self.buffered[0];
        let ended = self.next == self.playlist.len();
        if seeking && (position < start || (!ended && position > end)) {
            let index = self
                .playlist
                .partition_point(|s| s.end <= position)
                .min(self.playlist.len() - 1);
            return Some(if position < start {
                index
            } else {
                index.max(self.next)
            });
        }
        (!ended && end - position < PREFETCH_SECONDS).then_some(self.next)
    }

    fn start(&mut self, index: usize) -> Option<()> {
        self.segments = Segments::for_tracks(self.selection);
        self.segments.append_complete(&self.init).ok()?;
        self.next = index;
        self.buffered.clear();
        self.segments.initialized().then_some(())
    }

    fn append(&mut self, data: &[u8], position: f64) -> Option<bool> {
        let evicted = self.segments.evict(data.len(), position);
        if !self.segments.fits(data.len()) {
            return None;
        }
        let end = self.segments.end();
        let reindexed = self.segments.append_complete(data).ok()?;
        if self.segments.end() <= end {
            return None;
        }
        self.next += 1;
        self.buffered = self.segments.buffered(self.window().ended);
        (self.buffered.len() == 1).then_some(evicted || reindexed)
    }
}

impl ScriptRuntime {
    fn playlist_part(&mut self, base: &Url, part: &Part) -> Option<(String, MediaBytes)> {
        let url = Url::parse(&part.uri, Some(base))?;
        match url.scheme() {
            "http" | "https" | "blob" | "data" => {}
            "file" if base.scheme() == "file" => {}
            _ => return None,
        }
        let url = url.to_string();
        if !self.permits_media(&url) {
            return None;
        }
        let (url, MediaSource::Bytes { body, .. }) =
            self.media_source(&url, part.range.as_ref())?
        else {
            return None;
        };
        Some((url, body))
    }

    fn load_playlist(&mut self, base: &str, body: &[u8], pictures: bool) -> Option<Player> {
        let decoder = self.media.decoder.clone()?;
        let supported = |codecs: Option<&str>| can_decode(decoder.as_ref(), codecs);
        let base = Url::parse(base, None)?;
        let mut renditions = Vec::new();
        let selection = (!pictures).then_some(Tracks::Audio);
        match parse(body, supported)? {
            Playlist::Master {
                primary,
                audio: Some(audio),
            } => {
                if pictures {
                    renditions.push(self.load_rendition(&base, &primary, Some(Tracks::Video))?);
                }
                renditions.push(self.load_rendition(&base, &audio, Some(Tracks::Audio))?);
            }
            Playlist::Master {
                primary,
                audio: None,
            } => {
                renditions.push(self.load_rendition(&base, &primary, selection)?);
            }
            media => renditions.push(self.start_rendition(base, media, selection)?),
        }
        let mut player = Player {
            renditions,
            buffered: Vec::new(),
        };
        player.refresh_ranges()?;
        Some(player)
    }

    fn load_rendition(
        &mut self,
        base: &Url,
        part: &Part,
        selection: Option<Tracks>,
    ) -> Option<Rendition> {
        let (url, bytes) = self.playlist_part(base, part)?;
        self.start_rendition(
            Url::parse(&url, None)?,
            parse(&bytes, |_| false)?,
            selection,
        )
    }

    fn start_rendition(
        &mut self,
        base: Url,
        playlist: Playlist,
        selection: Option<Tracks>,
    ) -> Option<Rendition> {
        let Playlist::Media(map, playlist) = playlist else {
            return None;
        };
        let (_, init) = self.playlist_part(&base, &map)?;
        if init.len() > 4 * 1024 * 1024 {
            return None;
        }
        let mut rendition = Rendition {
            base,
            init,
            playlist,
            next: 0,
            selection,
            appended: false,
            segments: Segments::default(),
            buffered: Vec::new(),
        };
        rendition.start(0)?;
        let (_, first) = self.playlist_part(&rendition.base, &rendition.playlist[0].part)?;
        rendition.append(&first, 0.0)?;
        Some(rendition)
    }

    pub(super) fn open_playlist(&mut self, node: NodeId, base: &str, body: &[u8], pictures: bool) {
        let Some(player) = self.load_playlist(base, body, pictures) else {
            self.fail_media(node);
            return;
        };
        let element = self.media.elements.get_mut(&node).unwrap();
        element.pictures = pictures;
        element.hls = Some(Box::new(player));
        self.refresh_stream(node, None);
        self.queue_cues(node, vec![Cue::Event("progress")]);
    }

    pub(super) fn pump_playlist(&mut self, node: NodeId, connected: bool) {
        let element = self.media.elements.get_mut(&node).unwrap();
        if element.dormant || element.error.is_some() || (element.connected && !connected) {
            return;
        }
        let position = element.current_time(self.clock);
        let seeking = element.seeking;
        let mut player = element.hls.take().unwrap();
        let update = self.advance_playlist(&mut player, position, seeking);
        let element = self.media.elements.get_mut(&node).unwrap();
        element.hls = Some(player);
        match update {
            Err(code) => {
                if element.info.is_some() {
                    self.fail_stream(node, code);
                } else {
                    self.fail_media(node);
                }
                return;
            }
            Ok(Change::Idle) => return,
            Ok(Change::Restart(start)) => {
                element.track = None;
                element.sound = None;
                element.position = position.max(start);
            }
            Ok(Change::Reindexed) => element.reset_stream_readers(position, self.clock),
            Ok(Change::Appended) => {}
        }
        self.refresh_stream(node, None);
        self.queue_cues(node, vec![Cue::Event("progress")]);
    }

    fn advance_playlist(
        &mut self,
        player: &mut Player,
        position: f64,
        seeking: bool,
    ) -> Result<Change, u16> {
        let mut restart = false;
        let mut reindexed = false;
        for rendition in &mut player.renditions {
            rendition.appended = false;
            let Some(index) = rendition.next_index(position, seeking) else {
                continue;
            };
            let (_, data) = self
                .playlist_part(&rendition.base, &rendition.playlist[index].part)
                .ok_or(MEDIA_ERR_NETWORK)?;
            if index != rendition.next {
                restart = true;
                rendition.start(index).ok_or(MEDIA_ERR_DECODE)?;
            }
            reindexed |= rendition.append(&data, position).ok_or(MEDIA_ERR_DECODE)?;
            rendition.appended = true;
        }
        if !player.renditions.iter().any(|r| r.appended) {
            return Ok(Change::Idle);
        }
        player.refresh_ranges().ok_or(MEDIA_ERR_DECODE)?;
        Ok(if restart {
            Change::Restart(player.buffered[0].0)
        } else if reindexed {
            Change::Reindexed
        } else {
            Change::Appended
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_skips_missing_audio_groups_and_unsupported_codecs() {
        let master = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=400,AUDIO="other"
external.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=300,CODECS="unknown,mp4a.40.2"
bad.m3u8
#EXT-X-STREAM-INF:CODECS="avc1.42E01E,mp4a.40.2",BANDWIDTH=200
video/index.m3u8
"#;
        let Some(Playlist::Master {
            primary: part,
            audio: None,
        }) = parse(master, |c| c.is_none_or(|c| c == "avc1.42E01E,mp4a.40.2"))
        else {
            panic!("expected playable variant");
        };
        assert_eq!(part.uri, "video/index.m3u8");
        assert!(parse(master, |_| false).is_none());
    }

    #[test]
    fn audio_selection_prefers_the_group_default_including_in_band_audio() {
        let master = r#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=200,AUDIO="tracks"
video.m3u8
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="other",NAME="Main",DEFAULT=YES,URI="other.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="tracks",NAME="First",URI="first.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="tracks",NAME="Second",AUTOSELECT=YES,URI="second.m3u8"
"#;
        let selected = |text: &str| {
            let Some(Playlist::Master { audio, .. }) = parse(text.as_bytes(), |_| true) else {
                panic!("expected variant");
            };
            audio.map(|part| part.uri)
        };
        assert_eq!(selected(master).as_deref(), Some("second.m3u8"));
        let default = format!(
            r#"{master}#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="tracks",NAME="Default",DEFAULT=YES"#
        );
        assert_eq!(selected(&default), None);
        assert_eq!(
            selected(&(default + r#",URI="chosen.m3u8""#)).as_deref(),
            Some("chosen.m3u8")
        );
    }

    #[test]
    fn map_and_implicit_ranges_are_relative_to_the_same_resource() {
        let playlist = "#EXTM3U\n#EXT-X-MAP:BYTERANGE=\"80@0\",URI=\"a,b.mp4\"\n#EXTINF:2,\n#EXT-X-BYTERANGE:20@80\na,b.mp4\n#EXTINF:1.75,\n#EXT-X-BYTERANGE:30\na,b.mp4\n#EXT-X-ENDLIST";
        let Some(Playlist::Media(map, segments)) = parse(playlist.as_bytes(), |_| true) else {
            panic!("expected media playlist");
        };
        assert_eq!(map.uri, "a,b.mp4");
        assert_eq!(map.range, Some(0..80));
        assert_eq!(segments[0].part.range, Some(80..100));
        assert_eq!(segments[1].part.range, Some(100..130));
        assert_eq!(segments[1].end, 3.75);
        for invalid in [
            playlist.replace("30\na,b", "30\nother"),
            playlist.replace("20@80", "20"),
            playlist.replace("20@80", &format!("20@{}", usize::MAX)),
            playlist.replace("1.75", "NaN"),
            playlist.replace("#EXT-X-ENDLIST", ""),
            playlist.replace(
                "#EXT-X-MAP",
                "#EXT-X-KEY:METHOD=AES-128,URI=\"key\"\n#EXT-X-MAP",
            ),
            playlist.replace("#EXT-X-MAP", "#EXT-X-DISCONTINUITY\n#EXT-X-MAP"),
            playlist.replace("#EXT-X-MAP", "#EXT-X-GAP\n#EXT-X-MAP"),
        ] {
            assert!(parse(invalid.as_bytes(), |_| true).is_none(), "{invalid}");
        }
    }

    #[test]
    fn complete_fragments_extend_playback_and_truncated_fragments_fail() {
        let bytes = include_bytes!("../../../../tests/fixtures/fragmented.mp4");
        let playlist = b"#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:0.4,\none.m4s\n#EXTINF:0.4,\ntwo.m4s\n#EXTINF:0.2,\nthree.m4s\n#EXT-X-ENDLIST";
        let Some(Playlist::Media(_, playlist)) = parse(playlist, |_| true) else {
            panic!("expected media playlist")
        };
        let mut player = Rendition {
            base: Url::parse("https://media.example/clip/index.m3u8", None).unwrap(),
            selection: None,
            appended: false,
            playlist,
            init: MediaBytes::Static(&bytes[..742]),
            next: 0,
            segments: Segments::default(),
            buffered: Vec::new(),
        };
        player.start(0).unwrap();
        player.append(&bytes[742..1857], 0.0).unwrap();
        assert_eq!(player.window().limit(0.0), 0.4);
        assert_eq!(player.next_index(0.9, true), Some(2));
        assert!(!player.window().ended);
        player.append(&bytes[1857..2367], 0.3).unwrap();
        player.append(&bytes[2367..], 0.7).unwrap();
        assert_eq!(player.window().limit(0.0), 1.0);
        assert!(player.window().ended);
        assert_eq!(player.next_index(1.001, true), None);
        player.start(1).unwrap();
        assert!(player.append(&bytes[1857..2366], 0.5).is_none());
    }
}
