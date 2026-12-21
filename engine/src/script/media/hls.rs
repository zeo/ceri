use super::*;
use crate::video::segments::{Ranges, Segments, Tracks};
use crate::weburl::Url;
use std::ops::Range;

const PREFETCH_SECONDS: f64 = 12.0;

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
    Master(Part),
    Media(Part, Vec<Segment>),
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
            variant = Some(
                attribute(attrs, "BANDWIDTH")?.parse::<u64>().ok()? > 0
                    && attribute(attrs, "AUDIO").is_none()
                    && attribute(attrs, "VIDEO").is_none()
                    && supported(attribute(attrs, "CODECS")),
            );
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
            if let Some(playable) = variant.take() {
                if playable {
                    return Some(Playlist::Master(Part {
                        uri: line.to_owned(),
                        range: None,
                    }));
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

pub(super) struct Player {
    base: Url,
    init: MediaBytes,
    playlist: Vec<Segment>,
    next: usize,
    pub(super) segments: Segments,
    buffered: Ranges,
}

impl Player {
    pub(super) fn window(&self) -> StreamWindow<'_> {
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
        self.segments = Segments::default();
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
        let mut base = Url::parse(base, None)?;
        let mut playlist = parse(body, supported)?;
        if let Playlist::Master(variant) = playlist {
            let (url, bytes) = self.playlist_part(&base, &variant)?;
            base = Url::parse(&url, None)?;
            playlist = parse(&bytes, supported)?;
        }
        let Playlist::Media(map, playlist) = playlist else {
            return None;
        };
        let (_, init) = self.playlist_part(&base, &map)?;
        if init.len() > 4 * 1024 * 1024 {
            return None;
        }
        let mut player = Player {
            base,
            init,
            playlist,
            next: 0,
            segments: Segments::default(),
            buffered: Vec::new(),
        };
        player.start(0)?;
        if !pictures && player.segments.tracks() == Some(Tracks::Video) {
            return None;
        }
        let (_, first) = self.playlist_part(&player.base, &player.playlist[0].part)?;
        player.append(&first, 0.0)?;
        Some(player)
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
        let element = &self.media.elements[&node];
        if element.dormant || (element.connected && !connected) {
            return;
        }
        let position = element.current_time(self.clock);
        let player = element.hls.as_ref().unwrap();
        let Some(index) = player.next_index(position, element.seeking) else {
            return;
        };
        let mut player = self
            .media
            .elements
            .get_mut(&node)
            .unwrap()
            .hls
            .take()
            .unwrap();
        let restart = index != player.next;
        let Some((_, data)) = self.playlist_part(&player.base, &player.playlist[index].part) else {
            self.playlist_error(node, 2);
            return;
        };
        if restart && player.start(index).is_none() {
            self.playlist_error(node, 3);
            return;
        }
        let Some(reindexed) = player.append(&data, position) else {
            self.playlist_error(node, 3);
            return;
        };
        let element = self.media.elements.get_mut(&node).unwrap();
        if restart {
            element.track = None;
            element.sound = None;
            element.position = position.max(player.buffered[0].0);
        } else if reindexed {
            element.reset_stream_readers(position, self.clock);
        }
        element.hls = Some(player);
        self.refresh_stream(node, None);
        self.queue_cues(node, vec![Cue::Event("progress")]);
    }

    fn playlist_error(&mut self, node: NodeId, code: u16) {
        if self.media.elements[&node].info.is_some() {
            self.fail_stream(node, code);
        } else {
            self.fail_media(node);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_skips_external_audio_and_unsupported_codecs() {
        let master = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=400,AUDIO="other"
external.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=300,CODECS="unknown,mp4a.40.2"
bad.m3u8
#EXT-X-STREAM-INF:CODECS="avc1.42E01E,mp4a.40.2",BANDWIDTH=200
video/index.m3u8
"#;
        let Some(Playlist::Master(part)) = parse(master, |c| c == Some("avc1.42E01E,mp4a.40.2"))
        else {
            panic!("expected playable variant");
        };
        assert_eq!(part.uri, "video/index.m3u8");
        assert!(parse(master, |_| false).is_none());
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
        let mut player = Player {
            base: Url::parse("https://media.example/clip/index.m3u8", None).unwrap(),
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
