use super::*;
use crate::video::segments::{Ranges, Segments, Tracks, Transport, intersect};
use crate::weburl::Url;
use std::cell::Cell;
use std::future::poll_fn;
use std::ops::Range;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

const PREFETCH_SECONDS: f64 = 12.0;
const MAX_VARIANTS: usize = 8;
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
    key: Option<Arc<Key>>,
}

// an aes-128 key from #EXT-X-KEY: the whole resource is cbc encrypted with pkcs7 padding
#[derive(PartialEq)]
struct Key {
    uri: String,
    iv: Option<[u8; 16]>,
}

fn decrypt(key: &Key, secret: &[u8], number: u64, body: &[u8]) -> Option<Vec<u8>> {
    if secret.len() != 16 {
        return None;
    }
    let iv = key.iv.unwrap_or(u128::from(number).to_be_bytes());
    crate::script::subtle::aes_cbc_decrypt(secret, &iv, body).ok()
}

fn key(attrs: &str) -> Option<Option<Arc<Key>>> {
    match attribute(attrs, "METHOD")? {
        "NONE" => return Some(None),
        "AES-128" => {}
        _ => return None,
    }
    if attribute(attrs, "KEYFORMAT").is_some_and(|format| format != "identity") {
        return None;
    }
    let iv = match attribute(attrs, "IV") {
        Some(text) => {
            let hex = text
                .strip_prefix("0x")
                .or_else(|| text.strip_prefix("0X"))?;
            let value = u128::from_str_radix(hex, 16).ok()?;
            (hex.len() <= 32).then_some(Some(value.to_be_bytes()))?
        }
        None => None,
    };
    Some(Some(Arc::new(Key {
        uri: attribute(attrs, "URI")?.to_owned(),
        iv,
    })))
}

struct Segment {
    part: Part,
    period: Period,
    end: f64,
}

#[derive(Clone, Default, PartialEq)]
struct Period {
    number: u64,
    map: Option<Arc<Part>>,
}

#[derive(PartialEq)]
struct Variant {
    primary: Part,
    audio: Option<Part>,
}

enum Playlist {
    Master(Vec<Variant>),
    Media(MediaPlaylist),
}

struct MediaPlaylist {
    segments: Vec<Segment>,
    sequence: u64,
    target_ms: u64,
    complete: bool,
    event: bool,
}

impl MediaPlaylist {
    fn start(&self, index: usize) -> f64 {
        if index == 0 {
            0.0
        } else {
            self.segments[index - 1].end
        }
    }

    fn duration(&self) -> f64 {
        self.segments.last().unwrap().end
    }

    fn index_at(&self, time: f64) -> usize {
        self.segments
            .partition_point(|s| s.end <= time)
            .min(self.segments.len() - 1)
    }

    fn index_in_period(&self, time: f64, number: u64) -> usize {
        let index = self.index_at(time);
        if self.segments[index].period.number == number {
            return index;
        }
        // audio and video segments can end a few samples apart
        let first = self.segments.partition_point(|s| s.period.number < number);
        let end = self.segments.partition_point(|s| s.period.number <= number);
        if first == end {
            index
        } else {
            index.clamp(first, end - 1)
        }
    }

    fn first_index(&self, delay: f64) -> usize {
        if self.complete {
            0
        } else {
            self.index_at(self.duration() - delay)
        }
    }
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
    let mut period = Period::default();
    let mut current_key = None;
    let mut numbered = false;
    let mut segments: Vec<Segment> = Vec::new();
    let mut end = 0.0;
    let mut duration = None;
    let mut range = None;
    let mut complete = false;
    let mut sequence = None;
    let mut target_ms = None;
    let mut kind = None;
    let mut variant = None;
    let mut master = false;
    let mut variants = Vec::new();
    for line in lines.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            if variant.is_some() || period.map.is_some() || numbered || duration.is_some() {
                return None;
            }
            master = true;
            let group = attribute(attrs, "AUDIO");
            let playable = attribute(attrs, "BANDWIDTH")
                .and_then(|b| b.parse::<u64>().ok())
                .is_some_and(|b| b > 0)
                && group.is_none_or(|id| groups.contains_key(id))
                && attribute(attrs, "VIDEO").is_none()
                && supported(attribute(attrs, "CODECS"));
            variant = Some((playable, group));
        } else if let Some(number) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            if !segments.is_empty() || sequence.replace(number.parse::<u64>().ok()?).is_some() {
                return None;
            }
        } else if let Some(number) = line.strip_prefix("#EXT-X-DISCONTINUITY-SEQUENCE:") {
            if master || numbered || !segments.is_empty() {
                return None;
            }
            period.number = number.parse().ok()?;
            numbered = true;
        } else if line == "#EXT-X-DISCONTINUITY" {
            if master {
                return None;
            }
            period.number = period.number.checked_add(1)?;
            numbered = true;
        } else if let Some(number) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            let ms = number.parse::<u64>().ok()?.checked_mul(1000)?;
            if target_ms.replace(ms).is_some() {
                return None;
            }
        } else if let Some(value) = line.strip_prefix("#EXT-X-PLAYLIST-TYPE:") {
            if !matches!(value, "VOD" | "EVENT") || kind.replace(value).is_some() {
                return None;
            }
        } else if let Some(attrs) = line.strip_prefix("#EXT-X-MAP:") {
            let map = Part {
                uri: attribute(attrs, "URI")?.to_owned(),
                range: match attribute(attrs, "BYTERANGE") {
                    Some(r) => Some(byte_range(r, None)?),
                    None => None,
                },
                key: current_key.clone(),
            };
            if master {
                return None;
            }
            period.map = Some(Arc::new(map));
        } else if let Some(attrs) = line.strip_prefix("#EXT-X-KEY:") {
            if master {
                return None;
            }
            current_key = key(attrs)?;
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
        } else if matches!(line, "#EXT-X-GAP" | "#EXT-X-I-FRAMES-ONLY") {
            return None;
        } else if !line.starts_with('#') {
            if let Some((playable, group)) = variant.take() {
                if playable {
                    let part = |uri: &str| Part {
                        uri: uri.to_owned(),
                        range: None,
                        key: None,
                    };
                    let audio = group.and_then(|id| groups[id].1).map(part);
                    let entry = Variant {
                        primary: part(line),
                        audio,
                    };
                    if !variants.contains(&entry) {
                        variants.push(entry);
                        if variants.len() == MAX_VARIANTS {
                            break;
                        }
                    }
                }
                continue;
            }
            if master || segments.len() >= 65536 {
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
                key: current_key.clone(),
            };
            end += duration.take()?;
            if segments
                .last()
                .is_some_and(|s| s.period.number == period.number && s.period.map != period.map)
            {
                return None;
            }
            segments.push(Segment {
                part,
                period: period.clone(),
                end,
            });
        }
    }
    if master {
        return (!variants.is_empty()).then_some(Playlist::Master(variants));
    }
    let target_ms = target_ms.unwrap_or(0);
    if (!complete && (target_ms == 0 || kind == Some("VOD")))
        || segments.is_empty()
        || duration.is_some()
        || range.is_some()
        || !end.is_finite()
    {
        return None;
    }
    let sequence = sequence.unwrap_or(0);
    sequence.checked_add(segments.len() as u64)?;
    Some(Playlist::Media(MediaPlaylist {
        segments,
        sequence,
        target_ms,
        complete,
        event: kind == Some("EVENT"),
    }))
}

enum Change {
    Opened,
    Idle,
    Appended,
    Reindexed,
    Restart,
}

#[derive(Clone, Copy)]
struct Resume<'a> {
    position: f64,
    live: Option<&'a Player>,
}

struct Variants {
    base: Url,
    remaining: std::vec::IntoIter<Variant>,
    pictures: bool,
}

struct Player {
    renditions: Vec<Rendition>,
    buffered: Ranges,
    alternatives: Option<Variants>,
}

impl Player {
    fn reload_at(&self) -> Option<u64> {
        self.renditions
            .iter()
            .filter(|r| !r.playlist.complete)
            .map(|r| r.reload_at)
            .min()
    }

    fn seekable(&self) -> (f64, f64) {
        let start = self.renditions.iter().map(|r| r.origin).fold(0.0, f64::max);
        let end = if self.reload_at().is_some() {
            self.renditions
                .iter()
                .map(|r| {
                    let end = r.origin + r.playlist.duration();
                    if r.next == r.playlist.segments.len() {
                        end.min(r.buffered[0].1)
                    } else {
                        end
                    }
                })
                .fold(f64::INFINITY, f64::min)
        } else {
            self.window().duration
        };
        (start, end.max(start))
    }

    fn live_delay(&self) -> f64 {
        self.renditions
            .iter()
            .map(|r| r.playlist.target_ms)
            .max()
            .unwrap_or(0) as f64
            * 0.003
    }

    fn window(&self) -> StreamWindow<'_> {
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

    fn needs_update(&self, now: u64, position: f64, seeking: bool) -> bool {
        self.reload_at().is_some_and(|at| now >= at)
            || self.ready_to_switch(position) && !seeking
            || self.renditions.iter().any(|r| {
                r.next_index(position, self.seek_period(position, seeking))
                    .is_some()
            })
    }

    fn seek_period(&self, position: f64, seeking: bool) -> Option<u64> {
        seeking.then(|| {
            let primary = &self.renditions[0];
            let index = primary.playlist.index_at(position - primary.origin);
            primary.playlist.segments[index].period.number
        })
    }

    fn ready_to_switch(&self, position: f64) -> bool {
        // keep both decoders until the join unless the live window has already passed it
        self.renditions.iter().all(Rendition::at_boundary)
            && (position >= self.buffered[0].1 || self.renditions.iter().any(|r| r.next == 0))
    }

    fn refresh_ranges(&mut self) -> Option<()> {
        let ended = self.window().ended || self.renditions.iter().all(Rendition::at_boundary);
        self.buffered = match self.renditions.as_slice() {
            [only] => only.buffered.clone(),
            [video, audio] => intersect(&video.buffered, &audio.buffered, ended),
            _ => return None,
        };
        let (start, _) = self.seekable();
        self.buffered.retain_mut(|range| {
            range.0 = range.0.max(start);
            range.1 > range.0
        });
        (!self.buffered.is_empty()).then_some(())
    }

    fn buffers(&self) -> impl Iterator<Item = (&Segments, Tracks, bool)> {
        self.renditions
            .iter()
            .map(|r| (&r.segments, r.segments.tracks().unwrap(), r.appended))
    }
}

enum Init {
    Mp4(MediaBytes),
    Transport(Transport),
}

struct Rendition {
    base: Url,
    init: Option<(u64, Init)>,
    playlist: MediaPlaylist,
    origin: f64,
    reload_at: u64,
    failures: u8,
    next: usize,
    selection: Option<Tracks>,
    appended: bool,
    segments: Segments,
    buffered: Ranges,
}

#[derive(Debug, PartialEq)]
enum Reload {
    Unchanged,
    Updated,
    Missed,
}

impl Rendition {
    fn window(&self) -> StreamWindow<'_> {
        StreamWindow {
            duration: if self.playlist.complete {
                self.origin + self.playlist.duration()
            } else {
                f64::INFINITY
            },
            ended: self.playlist.complete && self.next == self.playlist.segments.len(),
            buffered: &self.buffered,
        }
    }

    fn merge(&mut self, fresh: MediaPlaylist, now: u64) -> Result<Reload, u16> {
        let old = &self.playlist;
        self.failures = 0;
        self.reload_at = now.saturating_add(old.target_ms / 2);
        if fresh.sequence < old.sequence {
            return Ok(Reload::Unchanged);
        }
        let dropped = usize::try_from(fresh.sequence - old.sequence).unwrap_or(usize::MAX);
        if fresh.target_ms != old.target_ms || (old.event && dropped != 0) {
            return Err(MEDIA_ERR_DECODE);
        }
        let overlap = old.segments.get(dropped..).unwrap_or_default();
        if overlap.is_empty() {
            let prev = &old.segments.last().unwrap().period;
            let next = &fresh.segments[0].period;
            if next.number < prev.number || (next.number == prev.number && next.map != prev.map) {
                return Err(MEDIA_ERR_DECODE);
            }
        }
        if fresh.segments.len() < overlap.len()
            || overlap
                .iter()
                .zip(&fresh.segments)
                .any(|(a, b)| a.part != b.part || a.period != b.period)
        {
            return Err(MEDIA_ERR_DECODE);
        }
        if dropped == 0 && fresh.segments.len() == old.segments.len() && !fresh.complete {
            return Ok(Reload::Unchanged);
        }
        self.reload_at = now.saturating_add(old.target_ms);
        let missed = dropped > self.next;
        if !missed {
            self.origin += old.start(dropped);
            self.next -= dropped;
        }
        self.playlist = fresh;
        if missed {
            return Ok(Reload::Missed);
        }
        if self.window().ended || self.at_boundary() {
            self.refresh_buffered();
        }
        Ok(Reload::Updated)
    }

    fn same_period(&self, index: usize) -> bool {
        self.init
            .as_ref()
            .is_some_and(|(number, _)| *number == self.playlist.segments[index].period.number)
    }

    fn at_boundary(&self) -> bool {
        self.next < self.playlist.segments.len() && !self.same_period(self.next)
    }

    fn refresh_buffered(&mut self) {
        let boundary = self.at_boundary();
        self.buffered = self.segments.buffered(self.window().ended || boundary);
        if boundary && let Some(last) = self.buffered.last_mut() {
            last.1 = last.1.min(self.origin + self.playlist.start(self.next));
        }
    }

    fn next_index(&self, position: f64, seek_period: Option<u64>) -> Option<usize> {
        let (start, end) = self.buffered[0];
        let ended = self.next == self.playlist.segments.len();
        if let Some(number) = seek_period {
            let index = self
                .playlist
                .index_in_period(position - self.origin, number);
            if position < start || !self.same_period(index) {
                return Some(index);
            }
            if !ended && position > end && !self.at_boundary() {
                return Some(index.max(self.next));
            }
        }
        (!ended && !self.at_boundary() && end - position < PREFETCH_SECONDS).then_some(self.next)
    }

    fn start(&mut self, index: usize) -> Option<()> {
        self.segments = Segments::for_tracks(self.selection);
        let (number, init) = self.init.as_ref()?;
        if let Init::Mp4(data) = init {
            self.segments.append_complete(data).ok()?;
            self.segments.initialized().then_some(())?;
            // retain the initial live timestamps to synchronize staggered playlists
            if self.playlist.complete || *number != 0 {
                self.segments
                    .align_to(self.origin + self.playlist.start(index));
            }
        }
        self.next = index;
        self.buffered.clear();
        Some(())
    }

    fn append(&mut self, data: &[u8], position: f64) -> Option<bool> {
        let evicted = self.segments.evict(data.len(), position);
        if !self.segments.fits(data.len()) {
            return None;
        }
        let end = self.segments.end();
        let reindexed = match &mut self.init.as_mut()?.1 {
            Init::Mp4(_) => self.segments.append_complete(data).ok()?,
            Init::Transport(transport) => {
                let at = self.playlist.start(self.next);
                let duration = self.playlist.segments[self.next].end - at;
                transport.append(&mut self.segments, data, self.origin + at, duration)?
            }
        };
        if self.segments.end() <= end {
            return None;
        }
        self.next += 1;
        self.refresh_buffered();
        (self.buffered.len() == 1).then_some(evicted || reindexed)
    }
}

// the media element keeps its last complete window while the next segment arrives
pub(super) struct Playback {
    player: Option<Player>,
    duration: f64,
    ended: bool,
    buffered: Ranges,
    seekable: (f64, f64),
    reload_at: Option<u64>,
}

impl Playback {
    fn new(player: Player) -> Self {
        let window = player.window();
        Self {
            duration: window.duration,
            ended: window.ended,
            buffered: player.buffered.clone(),
            seekable: player.seekable(),
            reload_at: player.reload_at(),
            player: Some(player),
        }
    }

    pub(super) fn reload_at(&self) -> Option<u64> {
        self.reload_at
    }

    pub(super) fn seekable(&self) -> (f64, f64) {
        self.seekable
    }

    pub(super) fn window(&self) -> StreamWindow<'_> {
        StreamWindow {
            duration: self.duration,
            ended: self.ended,
            buffered: &self.buffered,
        }
    }

    pub(super) fn buffers(&self) -> impl Iterator<Item = (&Segments, Tracks, bool)> {
        self.player.iter().flat_map(Player::buffers)
    }
}

struct Request {
    url: String,
    range: Option<Range<usize>>,
    reload: bool,
}

type Response = Result<Option<(String, MediaBytes)>, u16>;

#[derive(Default)]
struct Loader {
    clock: Cell<u64>,
    target: Cell<(u64, f64)>,
    request: Cell<Option<Request>>,
    response: Cell<Option<Response>>,
}

type Update = Result<(Player, Change), u16>;

pub(super) struct Loading {
    loader: Rc<Loader>,
    work: Pin<Box<dyn Future<Output = Update>>>,
    range: Option<Range<usize>>,
}

impl Loading {
    fn new<F: Future<Output = Update> + 'static>(start: impl FnOnce(Rc<Loader>) -> F) -> Self {
        let loader = Rc::new(Loader::default());
        let work = Box::pin(start(loader.clone()));
        Self {
            loader,
            work,
            range: None,
        }
    }

    fn respond(&self, source: Option<(String, MediaSource)>) {
        self.loader.response.set(Some(Ok(match source {
            Some((url, MediaSource::Bytes { body, .. })) => Some((url, body)),
            _ => None,
        })));
    }
}

impl Loader {
    async fn get(&self, url: String, range: Option<Range<usize>>, reload: bool) -> Response {
        self.request.set(Some(Request { url, range, reload }));
        poll_fn(|_| self.response.take().map_or(Poll::Pending, Poll::Ready)).await
    }

    async fn playlist_part(&self, base: &Url, part: &Part) -> Option<(String, MediaBytes)> {
        let url = Url::parse(&part.uri, Some(base))?;
        match url.scheme() {
            "http" | "https" | "blob" | "data" => {}
            "file" if base.scheme() == "file" => {}
            _ => return None,
        }
        self.get(url.to_string(), part.range.clone(), false)
            .await
            .ok()?
    }

    // fetches a segment or map and decrypts it with its key; without an iv the media sequence
    // number of the segment is the iv
    async fn media_part(&self, base: &Url, part: &Part, number: u64) -> Option<MediaBytes> {
        let (_, body) = self.playlist_part(base, part).await?;
        let Some(key) = &part.key else {
            return Some(body);
        };
        let key_part = Part {
            uri: key.uri.clone(),
            range: None,
            key: None,
        };
        let (_, secret) = self.playlist_part(base, &key_part).await?;
        let clear = decrypt(key, &secret, number, &body)?;
        Some(MediaBytes::Shared(Arc::from(clear)))
    }

    async fn load_playlist(
        &self,
        base: &str,
        body: &[u8],
        pictures: bool,
        decoder: &dyn MediaDecoder,
    ) -> Option<Player> {
        let supported = |codecs: Option<&str>| can_decode(decoder, codecs);
        let base = Url::parse(base, None)?;
        match parse(body, supported)? {
            Playlist::Master(variants) => {
                self.next_variant(
                    Variants {
                        base,
                        remaining: variants.into_iter(),
                        pictures,
                    },
                    None,
                )
                .await
            }
            media => {
                let rendition =
                    self.start_rendition(base, media, (!pictures).then_some(Tracks::Audio))?;
                self.prime_player(vec![rendition], None).await
            }
        }
    }

    async fn next_variant(
        &self,
        mut variants: Variants,
        resume: Option<Resume<'_>>,
    ) -> Option<Player> {
        let base = &variants.base;
        let pictures = variants.pictures;
        while let Some(variant) = variants.remaining.next() {
            let Some(mut player) = self.load_variant(base, variant, pictures, resume).await else {
                continue;
            };
            if !variants.remaining.as_slice().is_empty() {
                player.alternatives = Some(variants);
            }
            return Some(player);
        }
        None
    }

    async fn load_variant(
        &self,
        base: &Url,
        variant: Variant,
        pictures: bool,
        resume: Option<Resume<'_>>,
    ) -> Option<Player> {
        let mut renditions = Vec::new();
        if let Some(audio) = variant.audio {
            if pictures {
                renditions.push(
                    self.load_rendition(base, &variant.primary, Some(Tracks::Video))
                        .await?,
                );
            }
            renditions.push(
                self.load_rendition(base, &audio, Some(Tracks::Audio))
                    .await?,
            );
        } else {
            let selection = (!pictures).then_some(Tracks::Audio);
            renditions.push(
                self.load_rendition(base, &variant.primary, selection)
                    .await?,
            );
        }
        self.prime_player(renditions, resume).await
    }

    async fn prime_player(
        &self,
        renditions: Vec<Rendition>,
        resume: Option<Resume<'_>>,
    ) -> Option<Player> {
        let mut player = Player {
            renditions,
            buffered: Vec::new(),
            alternatives: None,
        };
        if let Some(resume) = resume {
            let mut period = None;
            for rendition in &mut player.renditions {
                period = Some(self.resume_rendition(rendition, resume, period).await?);
            }
            player.refresh_ranges()?;
            if resume.position > player.seekable().1 {
                return None;
            }
        } else {
            let delay = player.live_delay();
            for rendition in &mut player.renditions {
                self.prime_rendition(rendition, delay).await.ok()?;
            }
            self.align_playlist(&mut player).await.ok()?;
        }
        Some(player)
    }

    async fn resume_rendition(
        &self,
        rendition: &mut Rendition,
        resume: Resume<'_>,
        period: Option<u64>,
    ) -> Option<u64> {
        let previous = resume.live.map(|player| {
            player
                .renditions
                .iter()
                .find(|r| r.selection == rendition.selection)
                .unwrap_or(&player.renditions[0])
        });
        if let Some(old) = previous {
            let edge = old.origin + old.playlist.duration();
            rendition.origin = (edge - rendition.playlist.duration()).max(0.0);
        }
        let index_at = |r: &Rendition| {
            let time = resume.position - r.origin;
            match period {
                Some(number) => r.playlist.index_in_period(time, number),
                None => r.playlist.index_at(time),
            }
        };
        let index = index_at(rendition);
        self.start_segment(rendition, index).await.ok()?;
        if let (Some((before, Init::Transport(old))), Some((after, Init::Transport(new)))) = (
            previous.and_then(|r| r.init.as_ref()),
            rendition.init.as_mut(),
        ) && before == after
        {
            new.sync_clock(old);
        }
        self.append_segment(rendition, resume.position).await.ok()?;
        if previous.is_some() {
            // live variants can publish different windows with unrelated sequence numbers
            rendition.origin =
                (rendition.segments.start() - rendition.playlist.start(index)).max(0.0);
            let actual = index_at(rendition);
            if actual != index {
                self.start_segment(rendition, actual).await.ok()?;
                self.append_segment(rendition, resume.position).await.ok()?;
            }
        }
        Some(rendition.init.as_ref()?.0)
    }

    async fn load_rendition(
        &self,
        base: &Url,
        part: &Part,
        selection: Option<Tracks>,
    ) -> Option<Rendition> {
        let (url, bytes) = self.playlist_part(base, part).await?;
        self.start_rendition(
            Url::parse(&url, None)?,
            parse(&bytes, |_| false)?,
            selection,
        )
    }

    fn start_rendition(
        &self,
        base: Url,
        playlist: Playlist,
        selection: Option<Tracks>,
    ) -> Option<Rendition> {
        let Playlist::Media(playlist) = playlist else {
            return None;
        };
        Some(Rendition {
            base,
            init: None,
            reload_at: self.clock.get().saturating_add(playlist.target_ms),
            failures: 0,
            origin: 0.0,
            playlist,
            next: 0,
            selection,
            appended: false,
            segments: Segments::default(),
            buffered: Vec::new(),
        })
    }

    async fn start_segment(&self, rendition: &mut Rendition, index: usize) -> Result<(), u16> {
        if !rendition.same_period(index) {
            let period = &rendition.playlist.segments[index].period;
            let init = if let Some(map) = &period.map {
                let number = rendition.playlist.sequence + index as u64;
                let bytes = self
                    .media_part(&rendition.base, map, number)
                    .await
                    .ok_or(MEDIA_ERR_NETWORK)?;
                if bytes.len() > 4 * 1024 * 1024 {
                    return Err(MEDIA_ERR_DECODE);
                }
                if bytes.first() == Some(&0x47) {
                    Init::Transport(Transport::with_tables(&bytes).ok_or(MEDIA_ERR_DECODE)?)
                } else {
                    Init::Mp4(bytes)
                }
            } else {
                Init::Transport(Transport::default())
            };
            rendition.init = Some((period.number, init));
        }
        rendition.start(index).ok_or(MEDIA_ERR_DECODE)
    }

    async fn append_segment(&self, rendition: &mut Rendition, position: f64) -> Result<bool, u16> {
        let number = rendition.playlist.sequence + rendition.next as u64;
        let data = self
            .media_part(
                &rendition.base,
                &rendition.playlist.segments[rendition.next].part,
                number,
            )
            .await
            .ok_or(MEDIA_ERR_NETWORK)?;
        rendition.append(&data, position).ok_or(MEDIA_ERR_DECODE)
    }

    async fn prime_rendition(&self, rendition: &mut Rendition, delay: f64) -> Result<(), u16> {
        let index = rendition.playlist.first_index(delay);
        self.start_segment(rendition, index).await?;
        self.append_segment(rendition, 0.0).await?;
        if !rendition.playlist.complete || rendition.playlist.sequence != 0 {
            rendition.origin =
                (rendition.segments.start() - rendition.playlist.start(index)).max(0.0);
        }
        Ok(())
    }

    async fn align_playlist(&self, player: &mut Player) -> Result<bool, u16> {
        if player.refresh_ranges().is_some() {
            return Ok(false);
        }
        // separate live playlists can publish their latest segments at different times
        let (start, end) = player.seekable();
        if end <= start || player.reload_at().is_none() {
            return Err(MEDIA_ERR_DECODE);
        }
        let time = (end - player.live_delay()).max(start);
        for rendition in &mut player.renditions {
            let (first, last) = rendition.buffered[0];
            if time < first || time >= last {
                let index = rendition.playlist.index_at(time - rendition.origin);
                self.start_segment(rendition, index).await?;
                self.append_segment(rendition, time).await?;
            }
        }
        player.refresh_ranges().ok_or(MEDIA_ERR_DECODE)?;
        Ok(true)
    }

    async fn reload_rendition(&self, rendition: &mut Rendition) -> Result<Reload, u16> {
        let url = rendition.base.to_string();
        let Some((url, body)) = self.get(url, None, true).await? else {
            rendition.failures += 1;
            if rendition.failures > 3 {
                return Err(MEDIA_ERR_NETWORK);
            }
            rendition.reload_at = self
                .clock
                .get()
                .saturating_add(rendition.playlist.target_ms);
            return Ok(Reload::Unchanged);
        };
        let Some(Playlist::Media(fresh)) = parse(&body, |_| false) else {
            return Err(MEDIA_ERR_DECODE);
        };
        rendition.base = Url::parse(&url, None).ok_or(MEDIA_ERR_NETWORK)?;
        rendition.merge(fresh, self.clock.get())
    }

    async fn advance_playlist(
        &self,
        player: &mut Player,
        position: f64,
        seeking: bool,
    ) -> Result<Change, u16> {
        let mut restart = false;
        let mut reindexed = false;
        let mut refreshed = false;
        let delay = player.live_delay();
        for rendition in &mut player.renditions {
            rendition.appended = false;
            if !rendition.playlist.complete && self.clock.get() >= rendition.reload_at {
                match self.reload_rendition(rendition).await? {
                    Reload::Unchanged => {}
                    Reload::Updated => refreshed = true,
                    Reload::Missed => {
                        self.prime_rendition(rendition, delay).await?;
                        restart = true;
                        rendition.appended = true;
                    }
                }
            }
        }
        let switch = !seeking && !restart && player.ready_to_switch(position);
        let seek_period = player.seek_period(position, seeking);
        for rendition in &mut player.renditions {
            if rendition.appended {
                continue;
            }
            let index = if switch {
                rendition.next
            } else if let Some(index) = rendition.next_index(position, seek_period) {
                index
            } else {
                continue;
            };
            if index != rendition.next || !rendition.same_period(index) {
                restart = true;
                self.start_segment(rendition, index).await?;
            }
            reindexed |= self.append_segment(rendition, position).await?;
            rendition.appended = true;
        }
        if !refreshed && !player.renditions.iter().any(|r| r.appended) {
            return Ok(Change::Idle);
        }
        restart |= self.align_playlist(player).await?;
        Ok(if restart || position < player.seekable().0 {
            Change::Restart
        } else if reindexed {
            Change::Reindexed
        } else {
            Change::Appended
        })
    }
}

impl ScriptRuntime {
    pub(super) fn open_playlist(
        &mut self,
        node: NodeId,
        base: String,
        body: MediaBytes,
        pictures: bool,
    ) {
        let Some(decoder) = self.media.decoder.clone() else {
            self.fail_media(node);
            return;
        };
        self.media.elements.get_mut(&node).unwrap().pictures = pictures;
        let load = Loading::new(move |loader| async move {
            let player = loader
                .load_playlist(&base, &body, pictures, &*decoder)
                .await
                .ok_or(MEDIA_ERR_DECODE)?;
            Ok((player, Change::Opened))
        });
        self.poll_playlist(node, load);
    }

    pub(super) fn pump_playlist(&mut self, node: NodeId, connected: bool) {
        let element = self.media.elements.get_mut(&node).unwrap();
        if element.dormant
            || element.error.is_some()
            || (element.connected && !connected)
            || element.loading_playlist.is_some()
        {
            return;
        }
        let position = element.current_time(self.clock);
        let seeking = element.seeking;
        let playback = element.hls.as_mut().unwrap();
        let Some(player) = &playback.player else {
            return;
        };
        if !player.needs_update(self.clock, position, seeking) {
            return;
        }
        let mut player = playback.player.take().unwrap();
        let live = playback.duration.is_infinite();
        let load = Loading::new(move |loader| async move {
            let mut seek = loader.target.get().0;
            let mut update = loader
                .advance_playlist(&mut player, position, seeking)
                .await;
            if update.is_err()
                && let Some(variants) = player.alternatives.take()
            {
                let resume = Resume {
                    position,
                    live: live.then_some(&player),
                };
                if let Some(next) = loader.next_variant(variants, Some(resume)).await {
                    player = next;
                    update = Ok(Change::Restart);
                }
            }
            let change = update?;
            if matches!(change, Change::Restart) {
                // a new seek may have landed on the old buffer while the replacement was loading
                while loader.target.get().0 != seek {
                    let (latest, at) = loader.target.get();
                    seek = latest;
                    if at < player.seekable().0 || player.window().limit(at) > at {
                        break;
                    }
                    loader.advance_playlist(&mut player, at, true).await?;
                }
            }
            Ok((player, change))
        });
        self.poll_playlist(node, load);
    }

    pub(super) fn answer_playlist(&mut self, node: NodeId, load: Loading, answer: &PromiseOutcome) {
        let generation = self.media.elements[&node].generation;
        self.note_media_origin(node, generation, answer);
        load.respond(media_answer(answer, load.range.as_ref()));
        self.poll_playlist(node, load);
    }

    fn poll_playlist(&mut self, node: NodeId, mut load: Loading) {
        // the page's network queue wakes the runtime and passes each answer back here
        let mut cx = Context::from_waker(Waker::noop());
        load.loader.clock.set(self.clock);
        let element = &self.media.elements[&node];
        load.loader
            .target
            .set((element.seek, element.current_time(self.clock)));
        loop {
            if let Poll::Ready(update) = load.work.as_mut().poll(&mut cx) {
                self.finish_playlist(node, update);
                return;
            }
            let request = load
                .loader
                .request
                .take()
                .expect("waiting for a playlist part");
            let range = request.range.as_ref();
            if !self.permits_media(&request.url) {
                load.loader.response.set(Some(Err(MEDIA_ERR_NETWORK)));
            } else if let Some(held) = self.held_media(&request.url, range) {
                load.respond(held);
            } else {
                let answer = self.fetch_media(node, &request.url, range, request.reload);
                let answer = answer.borrow();
                if self.web_mode && matches!(answer.outcome, PromiseOutcome::Pending) {
                    load.range = request.range;
                    self.media.elements.get_mut(&node).unwrap().loading_playlist =
                        Some(Box::new(load));
                    return;
                }
                let generation = self.media.elements[&node].generation;
                self.note_media_origin(node, generation, &answer.outcome);
                load.respond(media_answer(&answer.outcome, range));
            }
        }
    }

    fn finish_playlist(&mut self, node: NodeId, update: Update) {
        let element = self.media.elements.get_mut(&node).unwrap();
        let position = element.current_time(self.clock);
        let seeking = element.seeking;
        let previous_duration = element.duration();
        let (player, change) = match update {
            Ok(done) => done,
            Err(code) => {
                if element.info.is_some() {
                    self.fail_stream(node, code);
                } else {
                    self.fail_media(node);
                }
                return;
            }
        };
        let start = player.buffered[0].0;
        element.hls = Some(Box::new(Playback::new(player)));
        let mut cues = Vec::new();
        match change {
            Change::Idle => return,
            Change::Opened => {}
            Change::Restart => {
                element.track = None;
                element.sound = None;
                element.shown = false;
                if position < element.seek_window().0 && !seeking {
                    cues.extend(element.begin_seek(self.clock, start));
                } else {
                    element.position = position.max(start);
                    if !seeking {
                        cues.extend(element.wait_for_data(element.position));
                    }
                }
            }
            Change::Reindexed => element.reset_stream_readers(position, self.clock),
            Change::Appended => {
                if element.position < element.seek_window().0 && element.anchor.is_some() {
                    element.position = position;
                    element.anchor = Some(self.clock);
                }
            }
        }
        if element.info.is_some() && previous_duration != element.duration() {
            cues.push(Cue::Event("durationchange"));
        }
        self.refresh_stream(node, None);
        cues.push(Cue::Event("progress"));
        self.queue_cues(node, cues);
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
        let Some(Playlist::Master(variants)) =
            parse(master, |c| c.is_none_or(|c| c == "avc1.42E01E,mp4a.40.2"))
        else {
            panic!("expected playable variant");
        };
        assert_eq!(variants.len(), 1);
        assert_eq!(variants[0].primary.uri, "video/index.m3u8");
        assert!(variants[0].audio.is_none());
        assert!(parse(master, |_| false).is_none());
    }

    #[test]
    fn master_bounds_retries_and_keeps_distinct_variants_in_order() {
        let mut list = String::from("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=0\nbad\n");
        for i in 0..MAX_VARIANTS + 3 {
            for bandwidth in [100, 200] {
                list.push_str(&format!(
                    "#EXT-X-STREAM-INF:BANDWIDTH={bandwidth}\n{i}.m3u8\n"
                ));
            }
        }
        let Some(Playlist::Master(variants)) = parse(list.as_bytes(), |_| true) else {
            panic!("expected variants");
        };
        assert_eq!(variants.len(), MAX_VARIANTS);
        for (i, variant) in variants.iter().enumerate() {
            assert_eq!(variant.primary.uri, format!("{i}.m3u8"));
        }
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
            let Some(Playlist::Master(variants)) = parse(text.as_bytes(), |_| true) else {
                panic!("expected variant");
            };
            variants
                .into_iter()
                .next()
                .unwrap()
                .audio
                .map(|part| part.uri)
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
        let Some(Playlist::Media(MediaPlaylist { segments, .. })) =
            parse(playlist.as_bytes(), |_| true)
        else {
            panic!("expected media playlist");
        };
        let map = segments[0].period.map.as_ref().unwrap();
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
                "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key\"\n#EXT-X-MAP",
            ),
            playlist
                .replace(
                    "#EXT-X-MAP",
                    "#EXT-X-KEY:METHOD=AES-128,URI=\"key\",IV=0x123\n#EXT-X-MAP",
                )
                .replace("IV=0x123", &format!("IV=0x{}", "1".repeat(33))),
            playlist.replace("#EXT-X-MAP", "#EXT-X-GAP\n#EXT-X-MAP"),
        ] {
            assert!(parse(invalid.as_bytes(), |_| true).is_none(), "{invalid}");
        }
    }

    #[test]
    fn aes_128_keys_take_their_iv_or_the_media_sequence_number() {
        let list = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\",IV=0X0abc\n#EXTINF:1,\na\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\",KEYFORMAT=\"identity\"\n#EXTINF:1,\nb\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:1,\nc\n#EXT-X-ENDLIST";
        let Some(Playlist::Media(playlist)) = parse(list.as_bytes(), |_| true) else {
            panic!("expected media playlist")
        };
        let keys = playlist
            .segments
            .iter()
            .map(|s| s.part.key.as_ref().map(|k| (k.uri.as_str(), k.iv)))
            .collect::<Vec<_>>();
        assert_eq!(
            keys,
            [
                Some(("k", Some(0xabc_u128.to_be_bytes()))),
                Some(("k", None)),
                None
            ]
        );
        let secret = [7; 16];
        let clear = (0..100).collect::<Vec<u8>>();
        let key = playlist.segments[1].part.key.as_ref().unwrap();
        let sealed =
            crate::script::subtle::aes_cbc_encrypt(&secret, &8_u128.to_be_bytes(), &clear).unwrap();
        assert_eq!(decrypt(key, &secret, 8, &sealed), Some(clear.clone()));
        assert_ne!(decrypt(key, &secret, 7, &sealed), Some(clear));
        assert_eq!(decrypt(key, &secret[..15], 8, &sealed), None);
        assert!(
            parse(
                list.replace("identity", "com.apple.streamingkeydelivery")
                    .as_bytes(),
                |_| true
            )
            .is_none()
        );
    }

    fn rendition(playlist: &[u8]) -> Rendition {
        let bytes = include_bytes!("../../../../tests/fixtures/fragmented.mp4");
        let Some(Playlist::Media(playlist)) = parse(playlist, |_| true) else {
            panic!("expected media playlist")
        };
        Rendition {
            base: Url::parse("https://media.example/clip/index.m3u8", None).unwrap(),
            selection: None,
            appended: false,
            playlist,
            failures: 0,
            origin: 0.0,
            reload_at: 0,
            init: Some((0, Init::Mp4(MediaBytes::Static(&bytes[..742])))),
            next: 0,
            segments: Segments::default(),
            buffered: Vec::new(),
        }
    }

    fn live(sequence: u64) -> Rendition {
        let mut list = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:{sequence}\n#EXT-X-MAP:URI=\"init.mp4\"\n"
        );
        for id in sequence..sequence + 5 {
            list.push_str(&format!("#EXTINF:2,\n{id}.m4s\n"));
        }
        rendition(list.as_bytes())
    }

    #[test]
    fn discontinuities_keep_their_maps_and_numbers_when_the_window_slides() {
        let list = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"a.mp4\"\n#EXTINF:1,\na.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"b.mp4\"\n#EXTINF:1,\nb.m4s\n";
        let mut stream = rendition(list.as_bytes());
        let second = &stream.playlist.segments[1].period;
        assert_eq!(second.number, 1);
        assert_eq!(second.map.as_ref().unwrap().uri, "b.mp4");
        stream.next = 2;
        stream.init.as_mut().unwrap().0 = 1;
        let slide = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n#EXT-X-MAP:URI=\"b.mp4\"\n#EXTINF:1,\nb.m4s\n#EXTINF:1,\nc.m4s\n";
        for invalid in [
            slide.replace("DISCONTINUITY-SEQUENCE:1", "DISCONTINUITY-SEQUENCE:2"),
            slide.replace("b.mp4", "c.mp4"),
        ] {
            assert_eq!(
                stream.merge(rendition(invalid.as_bytes()).playlist, 0),
                Err(MEDIA_ERR_DECODE)
            );
        }
        assert_eq!(
            stream.merge(rendition(slide.as_bytes()).playlist, 0),
            Ok(Reload::Updated)
        );
        assert_eq!(stream.origin, 1.0);
        assert_eq!(stream.next, 1);
        assert!(!stream.at_boundary());
        for invalid in [
            list.replace("#EXT-X-DISCONTINUITY\n", ""),
            list.replace("#EXT-X-DISCONTINUITY", "#EXT-X-DISCONTINUITY-SEQUENCE:1"),
            list.replace(
                "#EXTM3U",
                "#EXTM3U\n#EXT-X-DISCONTINUITY-SEQUENCE:18446744073709551615",
            ),
            slide.replace("#EXTM3U", "#EXTM3U\n#EXT-X-DISCONTINUITY-SEQUENCE:0"),
            slide.replace("#EXTM3U", "#EXTM3U\n#EXT-X-DISCONTINUITY"),
        ] {
            assert!(parse(invalid.as_bytes(), |_| true).is_none(), "{invalid}");
        }
    }

    #[test]
    fn a_paused_live_stream_switches_when_the_old_period_expires() {
        let bytes = include_bytes!("../../../../tests/fixtures/fragmented.mp4");
        let mut stream = rendition(b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:0.4,\na\n#EXT-X-DISCONTINUITY\n#EXTINF:0.4,\nb");
        stream.start(0).unwrap();
        stream.append(&bytes[742..1857], 0.0).unwrap();
        let mut player = Player {
            buffered: stream.buffered.clone(),
            renditions: vec![stream],
            alternatives: None,
        };
        assert!(!player.ready_to_switch(0.1));
        assert!(player.ready_to_switch(0.4));
        let fresh = rendition(b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:0.4,\nb");
        assert_eq!(
            player.renditions[0].merge(fresh.playlist, 1000),
            Ok(Reload::Updated)
        );
        assert!(player.ready_to_switch(0.1));
    }

    #[test]
    fn discontinuities_shift_each_fragment_by_the_same_offset() {
        let bytes = include_bytes!("../../../../tests/fixtures/fragmented.mp4");
        let mut stream = rendition(b"#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:0.4,\na\n#EXT-X-DISCONTINUITY\n#EXTINF:0.4,\na\n#EXTINF:0.6,\nb\n#EXT-X-ENDLIST");
        stream.start(0).unwrap();
        stream.append(&bytes[1857..2367], 0.0).unwrap();
        assert_eq!(stream.buffered, [(0.0, 0.4)]);
        assert!(stream.at_boundary());
        assert_eq!(stream.next_index(0.0, None), None);
        assert_eq!(stream.next_index(0.4, Some(1)), Some(1));
        assert_eq!(stream.next_index(0.39, Some(1)), Some(1));
        assert_eq!(stream.next_index(0.41, Some(0)), None);
        stream.init.as_mut().unwrap().0 = 1;
        stream.start(1).unwrap();
        stream.append(&bytes[742..1857], 0.4).unwrap();
        stream.append(&bytes[1857..2775], 0.7).unwrap();
        assert_eq!(stream.buffered, [(0.4, 1.4)]);
        assert_eq!(stream.next_index(0.0, Some(0)), Some(0));
    }

    #[test]
    fn sliding_playlists_preserve_time_and_resume_after_the_last_download() {
        let mut stream = live(75);
        assert_eq!(stream.playlist.first_index(6.0), 2);
        stream.next = 5;
        stream.origin = 150.0;
        stream.buffered = vec![(154.0, 160.0)];
        assert_eq!(stream.next_index(160.0, None), None);
        assert!(!stream.window().ended);
        assert_eq!(stream.merge(live(76).playlist, 2000), Ok(Reload::Updated));
        assert_eq!(stream.reload_at, 4000);
        assert_eq!(stream.origin, 152.0);
        assert_eq!(stream.next_index(160.0, None), Some(4));
        assert_eq!(stream.next_index(152.0, Some(0)), Some(0));
        assert_eq!(stream.merge(live(75).playlist, 4000), Ok(Reload::Unchanged));
        assert_eq!(stream.reload_at, 5000);
        assert_eq!(stream.merge(live(85).playlist, 5000), Ok(Reload::Missed));
    }

    #[test]
    fn live_updates_validate_overlap_and_accept_an_end_tag_without_new_media() {
        let mut stream = live(10);
        stream.next = 5;
        let mut changed = live(11).playlist;
        changed.segments[0].part.range = Some(0..10);
        assert_eq!(stream.merge(changed, 0), Err(MEDIA_ERR_DECODE));
        let mut final_list = live(10).playlist;
        final_list.complete = true;
        assert_eq!(stream.merge(final_list, 0), Ok(Reload::Updated));
        assert_eq!(stream.window().duration, 10.0);
        assert!(stream.window().ended);
    }

    #[test]
    fn complete_fragments_extend_playback_and_truncated_fragments_fail() {
        let bytes = include_bytes!("../../../../tests/fixtures/fragmented.mp4");
        let mut player = rendition(b"#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:0.4,\none.m4s\n#EXTINF:0.4,\ntwo.m4s\n#EXTINF:0.2,\nthree.m4s\n#EXT-X-ENDLIST");
        player.start(0).unwrap();
        player.append(&bytes[742..1857], 0.0).unwrap();
        assert_eq!(player.window().limit(0.0), 0.4);
        assert_eq!(player.next_index(0.9, Some(0)), Some(2));
        assert!(!player.window().ended);
        player.append(&bytes[1857..2367], 0.3).unwrap();
        player.append(&bytes[2367..], 0.7).unwrap();
        assert_eq!(player.window().limit(0.0), 1.0);
        assert!(player.window().ended);
        assert_eq!(player.next_index(1.001, Some(0)), None);
        player.start(1).unwrap();
        assert!(player.append(&bytes[1857..2366], 0.5).is_none());
    }
}
