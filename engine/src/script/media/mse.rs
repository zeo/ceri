use super::super::object::{PRIVATE_PREFIX, Slot};
use super::*;
use crate::video::segments::{Ranges, Segments, Tracks, intersect};

#[derive(Clone)]
pub(in crate::script) enum Member {
    Constructor,
    Supported,
    Ready,
    Duration,
    SetDuration,
    Buffers,
    ActiveBuffers,
    Add,
    Remove,
    End,
    Updating,
    Buffered,
    Append,
    RemoveRange,
    Abort,
    Mode,
    SetMode,
    Offset,
    SetOffset,
    WindowStart,
    SetWindowStart,
    WindowEnd,
    SetWindowEnd,
    ChangeType,
    SetLiveRange,
    ClearLiveRange,
    RangeCount,
    Boundary(&'static str),
    Event(u32, &'static str),
    Process(u32, u64),
}

fn native(member: Member) -> Native {
    Native::MediaSource(Box::new(member))
}

pub(in crate::script) struct Interfaces {
    source: ObjectHandle,
    buffer: ObjectHandle,
    list: ObjectHandle,
    ranges: ObjectHandle,
}

impl Interfaces {
    fn prototypes(&self) -> [&ObjectHandle; 4] {
        [&self.source, &self.buffer, &self.list, &self.ranges]
    }

    pub(in crate::script) fn collect_roots(&self, out: &mut Vec<ObjectHandle>) {
        out.extend(self.prototypes().into_iter().cloned());
    }

    pub(in crate::script) fn matching_prototype(
        &self,
        proto: &ObjectHandle,
        other: &Self,
    ) -> Option<ObjectHandle> {
        self.prototypes()
            .into_iter()
            .zip(other.prototypes())
            .find_map(|(a, b)| ObjectHandle::ptr_eq(proto, a).then(|| b.clone()))
    }
}

pub(in crate::script) fn create(
    build: &Builder,
    target: &ObjectHandle,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> Interfaces {
    use Member::*;
    let mut interface = |name: &'static str, ctor| {
        let proto = new_object(JsObject::with_prototype(
            Some(target.clone()),
            ObjectClass::Ordinary,
        ));
        build.value(&proto, symbol_key!(toStringTag), Value::String(name.into()));
        let constructor = build.constructor(ctor, name, 0, &proto);
        globals.push((name, Value::Object(constructor.clone())));
        (proto, constructor)
    };
    let (source, constructor) = interface("MediaSource", native(Constructor));
    let (buffer, _) = interface("SourceBuffer", Native::IllegalConstructor);
    let (list, _) = interface("SourceBufferList", Native::IllegalConstructor);
    build.method(&constructor, "isTypeSupported", native(Supported), 1);
    build.getter(&source, "readyState", native(Ready), None);
    build.getter(
        &source,
        "duration",
        native(Duration),
        Some(native(SetDuration)),
    );
    build.getter(&source, "sourceBuffers", native(Buffers), None);
    build.getter(&source, "activeSourceBuffers", native(ActiveBuffers), None);
    build.method(&source, "addSourceBuffer", native(Add), 1);
    build.method(&source, "removeSourceBuffer", native(Remove), 1);
    build.method(&source, "endOfStream", native(End), 0);
    build.method(&source, "setLiveSeekableRange", native(SetLiveRange), 2);
    build.method(&source, "clearLiveSeekableRange", native(ClearLiveRange), 0);
    build.getter(&buffer, "updating", native(Updating), None);
    build.getter(&buffer, "buffered", native(Buffered), None);
    build.method(&buffer, "appendBuffer", native(Append), 1);
    build.method(&buffer, "remove", native(RemoveRange), 2);
    build.method(&buffer, "abort", native(Abort), 0);
    build.method(&buffer, "changeType", native(ChangeType), 1);
    for (name, get, set) in [
        ("mode", Mode, SetMode),
        ("timestampOffset", Offset, SetOffset),
        ("appendWindowStart", WindowStart, SetWindowStart),
        ("appendWindowEnd", WindowEnd, SetWindowEnd),
    ] {
        build.getter(&buffer, name, native(get), Some(native(set)));
    }
    let ranges = new_object(JsObject::with_prototype(
        Some(object_prototype.clone()),
        ObjectClass::Ordinary,
    ));
    build.value(
        &ranges,
        symbol_key!(toStringTag),
        Value::String("TimeRanges".into()),
    );
    build.getter(&ranges, "length", native(RangeCount), None);
    build.method(&ranges, "end", native(Boundary("end")), 1);
    build.method(&ranges, "start", native(Boundary("start")), 1);
    let constructor = build.constructor(Native::IllegalConstructor, "TimeRanges", 0, &ranges);
    globals.push(("TimeRanges", Value::Object(constructor)));
    Interfaces {
        source,
        buffer,
        list,
        ranges,
    }
}

#[derive(Default)]
pub(super) struct Sources {
    urls: HashMap<String, ObjectHandle>,
    sources: HashMap<u32, Source>,
    buffers: HashMap<u32, NodeId>,
}

struct Source {
    node: Option<NodeId>,
    list: ObjectHandle,
    active: ObjectHandle,
}

impl Sources {
    pub(super) fn trace(&self, tracer: &mut crate::script::heap::Tracer) {
        for obj in self
            .urls
            .values()
            .chain(self.sources.values().flat_map(|s| [&s.list, &s.active]))
        {
            tracer.trace_value(&Value::Object(obj.clone()));
        }
    }
}

pub(super) struct Playback {
    source: ObjectHandle,
    ended: bool,
    duration: f64,
    buffers: Vec<Buffer>,
    buffered: Ranges,
    live: Option<(f64, f64)>,
}

enum Update {
    Append(Vec<u8>),
    Remove(f64, f64),
}

struct Buffer {
    object: ObjectHandle,
    tracks: Tracks,
    segments: Segments,
    pending: Option<Update>,
    revision: u64,
    // what the page set as the append window, in seconds
    window: (f64, f64),
}

impl Buffer {
    fn active(&self) -> bool {
        self.segments.initialized()
    }
}

impl Playback {
    pub(super) fn trace(&self, tracer: &mut crate::script::heap::Tracer) {
        tracer.trace_value(&Value::Object(self.source.clone()));
        for b in &self.buffers {
            tracer.trace_value(&Value::Object(b.object.clone()));
        }
    }

    fn index(&self, key: u32) -> usize {
        self.buffers
            .iter()
            .position(|b| id(&b.object) == key)
            .unwrap()
    }

    fn highest_end(&self) -> f64 {
        self.buffers
            .iter()
            .map(|b| b.segments.end())
            .fold(0.0, f64::max)
    }

    fn initialized(&self) -> bool {
        !self.buffers.is_empty() && self.buffers.iter().all(Buffer::active)
    }

    fn refresh_ranges(&mut self) {
        self.buffered = self
            .buffers
            .iter()
            .filter(|b| b.active())
            .map(|b| b.segments.buffered(self.ended))
            .reduce(|a, b| intersect(&a, &b, self.ended))
            .unwrap_or_default();
    }

    pub(super) fn window(&self) -> StreamWindow<'_> {
        StreamWindow {
            duration: self.duration,
            ended: self.ended,
            buffered: &self.buffered,
        }
    }
}

fn id(object: &ObjectHandle) -> u32 {
    let ObjectClass::EventTarget(id) = object.borrow().class else {
        unreachable!()
    };
    id
}

fn target(value: &Value) -> Option<u32> {
    if let Value::Object(object) = value
        && let ObjectClass::EventTarget(id) = object.borrow().class
    {
        Some(id)
    } else {
        None
    }
}

fn set_list(list: &ObjectHandle, buffers: impl Iterator<Item = ObjectHandle>) {
    let mut list = list.borrow_mut();
    let property = |v| Property {
        writable: false,
        ..Property::data(v)
    };
    let mut length = 0;
    for (index, buffer) in buffers.enumerate() {
        list.define(index.to_string(), property(Value::Object(buffer)));
        length = index + 1;
    }
    for index in length..2 {
        list.remove(&index.to_string());
    }
    list.define("length".into(), property(Value::Number(length as f64)));
}

impl ScriptRuntime {
    pub(in crate::script) fn construct_media_source(
        &mut self,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        let proto =
            self.prototype_from_constructor_or(&new_target, &self.intrinsics.mse.source.clone())?;
        let source = self.new_event_target(proto);
        let list = self.new_event_target(self.intrinsics.mse.list.clone());
        let active = self.new_event_target(self.intrinsics.mse.list.clone());
        set_list(&list, std::iter::empty());
        set_list(&active, std::iter::empty());
        self.media.mse.sources.insert(
            id(&source),
            Source {
                node: None,
                list,
                active,
            },
        );
        Ok(Value::Object(source))
    }

    pub(in crate::script) fn prune_media_sources(&mut self) {
        self.media
            .mse
            .sources
            .retain(|key, _| self.event_targets.contains_key(key));
    }

    pub(in crate::script) fn register_media_url(
        &mut self,
        url: &str,
        value: Option<&Value>,
    ) -> bool {
        if let Some(v @ Value::Object(obj)) = value
            && target(v).is_some_and(|id| self.media.mse.sources.contains_key(&id))
        {
            self.media.mse.urls.insert(url.to_string(), obj.clone());
            return true;
        }
        false
    }

    pub(in crate::script) fn revoke_media_url(&mut self, url: &str) {
        self.media.mse.urls.remove(url);
    }

    fn stream_event(&mut self, id: u32, name: &'static str) {
        self.schedule_native_task(native(Member::Event(id, name)));
    }

    pub(super) fn attach_stream(&mut self, node: NodeId, url: &str, pictures: bool) -> bool {
        let Some(obj) = self.media.mse.urls.get(url).cloned() else {
            return false;
        };
        let key = id(&obj);
        let source = self.media.mse.sources.get_mut(&key).unwrap();
        if source.node.is_some() {
            self.fail_media(node);
            return true;
        }
        source.node = Some(node);
        let element = self.media.elements.get_mut(&node).unwrap();
        element.pictures = pictures;
        element.stream = Some(Box::new(Playback {
            source: obj,
            ended: false,
            duration: f64::NAN,
            buffers: Vec::new(),
            buffered: Vec::new(),
            live: None,
        }));
        self.stream_event(key, "sourceopen");
        true
    }

    pub(super) fn detach_stream(&mut self, node: NodeId) {
        let Some(stream) = self
            .media
            .elements
            .get_mut(&node)
            .and_then(|el| el.stream.take())
        else {
            return;
        };
        let key = id(&stream.source);
        let source = self.media.mse.sources.get_mut(&key).unwrap();
        source.node = None;
        set_list(&source.list, std::iter::empty());
        set_list(&source.active, std::iter::empty());
        for buffer in stream.buffers {
            self.media.mse.buffers.remove(&id(&buffer.object));
        }
        self.stream_event(key, "sourceclose");
    }

    fn stream(&self, node: NodeId) -> &Playback {
        self.media.elements[&node].stream.as_deref().unwrap()
    }

    fn stream_mut(&mut self, node: NodeId) -> &mut Playback {
        self.media
            .elements
            .get_mut(&node)
            .unwrap()
            .stream
            .as_deref_mut()
            .unwrap()
    }

    fn sync_buffers(&mut self, node: NodeId, active: bool, event: &'static str) {
        let stream = self.stream(node);
        let source = &self.media.mse.sources[&id(&stream.source)];
        let list = if active { &source.active } else { &source.list };
        set_list(
            list,
            stream
                .buffers
                .iter()
                .filter(|b| !active || b.active())
                .map(|b| b.object.clone()),
        );
        self.stream_event(id(list), event);
    }

    pub(super) fn refresh_stream(&mut self, node: NodeId, appended: Option<u32>) {
        let element = self.media.elements.get_mut(&node).unwrap();
        if element.dormant
            || element.error.is_some()
            || element.stream.as_ref().is_some_and(|s| !s.initialized())
        {
            return;
        }
        let Some(decoder) = &self.media.decoder else {
            return;
        };
        if !element.loaded_data && !element.seeking && element.start_at.is_none() {
            element.position = element
                .window()
                .unwrap()
                .buffered
                .first()
                .map_or(0.0, |r| r.0);
        }
        let pos = element.current_time(self.clock);
        let mut attach = |segments: &Segments, tracks: Tracks, changed: bool| {
            let video = tracks != Tracks::Audio && element.pictures;
            let audio = tracks != Tracks::Video;
            if (video && element.track.is_some()) || (audio && element.sound.is_some()) {
                if changed {
                    if video && let Some(track) = &element.track {
                        track.appended();
                    }
                    if audio && let Some(sound) = &element.sound {
                        sound.appended();
                    }
                }
                return;
            }
            let (track, sound) = segments.readers(decoder.clone(), video, self.media.waker.clone());
            if let Some(track) = track {
                if pos > 0.0 || element.seek != 0 {
                    track.seek(element.seek, pos);
                }
                element.track = Some(track);
            }
            if let Some(sound) = sound {
                if pos > 0.0 || element.seek != 0 {
                    sound.seek(element.seek, pos);
                }
                element.sound = Some(sound);
            }
        };
        if let Some(stream) = &element.stream {
            for b in &stream.buffers {
                attach(&b.segments, b.tracks, appended == Some(id(&b.object)));
            }
        } else if let Some(player) = &element.hls {
            for (segments, tracks, changed) in player.buffers() {
                attach(segments, tracks, changed);
            }
        }
    }

    fn ranges(&self, ranges: &[(f64, f64)]) -> Value {
        let object = new_object(JsObject::with_prototype(
            Some(self.intrinsics.mse.ranges.clone()),
            ObjectClass::Ordinary,
        ));
        for (name, times) in [
            ("start", ranges.iter().map(|range| range.0).collect()),
            (
                "end",
                ranges.iter().map(|range| range.1).collect::<Vec<_>>(),
            ),
        ] {
            let times = times.into_iter().map(Value::Number).collect();
            object.borrow_mut().define(
                format!("{PRIVATE_PREFIX}{name}"),
                Property::hidden(Self::frozen_array(times)),
            );
        }
        Value::Object(object)
    }

    pub(super) fn played_ranges(&self, node: NodeId) -> Value {
        let played = (self.media.elements.get(&node)).map(|element| element.played(self.clock));
        self.ranges(&played.unwrap_or_default())
    }

    pub(super) fn media_ranges(&self, node: NodeId, seekable: bool) -> Value {
        let Some(el) = self.media.elements.get(&node) else {
            return self.ranges(&[]);
        };
        if el.live.is_some() {
            return self.ranges(&[]);
        }
        if seekable && let Some(player) = &el.hls {
            return self.ranges(&[player.seekable()]);
        }
        if let Some(stream) = el.window()
            && !(seekable && stream.duration.is_finite())
        {
            if seekable && let Some(live) = el.stream.as_ref().and_then(|s| s.live) {
                let (start, end) = match (stream.buffered.first(), stream.buffered.last()) {
                    (Some(first), Some(last)) => (live.0.min(first.0), live.1.max(last.1)),
                    _ => live,
                };
                return self.ranges(&[(start, end)]);
            }
            return self.ranges(stream.buffered);
        }
        let duration = el.duration();
        if !seekable
            && let Some(body) = el.remote()
            && duration.is_finite()
        {
            // no reader says where in the file a time is, so an even spread stands for it
            let loaded = body.loaded().into_iter();
            let loaded: Vec<_> = loaded.map(|(a, b)| (a * duration, b * duration)).collect();
            return self.ranges(&loaded);
        }
        if duration > 0.0 {
            self.ranges(&[(0.0, duration)])
        } else {
            self.ranges(&[])
        }
    }

    pub(in crate::script) fn stream_type_supported(&self, mime: &str) -> bool {
        let essence = mime.split(';').next().unwrap_or_default().trim();
        ["video/mp4", "audio/mp4", "video/webm", "audio/webm"]
            .iter()
            .any(|t| essence.eq_ignore_ascii_case(t))
            && !self.can_play_type(mime).is_empty()
    }

    fn stream_error(&mut self, name: &str) -> ScriptError {
        self.throw_value(dom_exception(
            name,
            "The media source cannot perform this operation.",
        ))
    }

    fn process_update(&mut self, buffer: u32, revision: u64) {
        let Some(&node) = self.media.mse.buffers.get(&buffer) else {
            return;
        };
        let element = self.media.elements.get_mut(&node).unwrap();
        let position = element.current_time(self.clock);
        let stream = element.stream.as_mut().unwrap();
        let index = stream.index(buffer);
        let only_buffer = stream.buffers.len() == 1;
        let b = &mut stream.buffers[index];
        if revision != b.revision {
            return;
        }
        let Some(update) = b.pending.take() else {
            return;
        };
        let previous = b.segments.track_ends();
        let was_active = b.active();
        let parsed = match update {
            Update::Append(bytes) => b.segments.append(&bytes),
            Update::Remove(start, end) => Ok(b.segments.remove(start, end)),
        };
        let activated = !was_active && b.active();
        let tracks = b.segments.tracks();
        if parsed.is_err() || tracks.is_some_and(|t| !b.tracks.accepts(t, only_buffer)) {
            b.segments.abort();
            self.stream_event(buffer, "error");
            self.stream_event(buffer, "updateend");
            self.finish_stream(node, Some(3));
            return;
        }
        if let Some(tracks) = tracks {
            b.tracks = tracks;
        }
        let end = b.segments.end();
        let reindexed = parsed.unwrap();
        let appended = !reindexed && b.segments.track_ends() != previous;
        let extended = end > stream.duration;
        if activated && stream.duration.is_nan() {
            stream.duration = f64::INFINITY;
        } else if extended {
            stream.duration = end;
        }
        stream.refresh_ranges();
        let lost_position = reindexed && stream.window().limit(position) <= position;
        if reindexed {
            element.reset_stream_readers(position, self.clock);
        }
        if activated || lost_position {
            let cues = element.wait_for_data(position);
            if lost_position && element.loaded_data {
                element.ready = HAVE_METADATA;
            }
            self.queue_cues(node, cues);
        }
        if activated {
            self.sync_buffers(node, true, "addsourcebuffer");
        }
        if activated || appended || reindexed {
            self.refresh_stream(node, appended.then_some(buffer));
        }
        if extended {
            self.queue_cues(node, vec![Cue::Event("durationchange")]);
        }
        self.stream_event(buffer, "update");
        self.stream_event(buffer, "updateend");
    }

    fn finish_stream(&mut self, node: NodeId, error: Option<u16>) {
        let stream = self.stream_mut(node);
        let error = error.or_else(|| {
            stream
                .buffers
                .iter_mut()
                .any(|b| b.segments.finish().is_err())
                .then_some(3)
        });
        stream.ended = true;
        stream.refresh_ranges();
        let key = id(&stream.source);
        let end = stream.highest_end();
        let changed = stream.duration != end;
        stream.duration = end;
        if error.is_some() {
            let pending = stream
                .buffers
                .iter()
                .find(|b| b.pending.is_some())
                .map(|b| id(&b.object));
            if let Some(buffer) = pending {
                self.cancel_update(node, buffer);
            }
        }
        self.stream_event(key, "sourceended");
        if let Some(code) = error {
            self.fail_stream(node, code);
        } else if changed {
            self.queue_cues(node, vec![Cue::Event("durationchange")]);
        }
    }

    fn cancel_update(&mut self, node: NodeId, buffer: u32) {
        let stream = self.stream_mut(node);
        let index = stream.index(buffer);
        let b = &mut stream.buffers[index];
        b.segments.abort();
        if b.pending.take().is_some() {
            self.stream_event(buffer, "abort");
            self.stream_event(buffer, "updateend");
        }
    }

    fn reopen_stream(&mut self, node: NodeId) {
        let stream = self.stream_mut(node);
        if std::mem::take(&mut stream.ended) {
            stream.refresh_ranges();
            let key = id(&stream.source);
            self.stream_event(key, "sourceopen");
        }
    }

    fn call_source_buffer(
        &mut self,
        member: Member,
        buffer: u32,
        first: Value,
        second: Option<&Value>,
    ) -> Result<Value, ScriptError> {
        use Member::*;
        let removal = if matches!(member, RemoveRange) {
            let start = self.media_number(first.clone(), "remove")?;
            let end = self.coerce_number(second.cloned().unwrap_or(Value::Undefined))?;
            Some((start, end))
        } else {
            None
        };
        let number = match member {
            SetOffset => self.media_number(first.clone(), "timestampOffset")?,
            SetWindowStart => self.media_number(first.clone(), "appendWindowStart")?,
            SetWindowEnd => self.coerce_number(first.clone())?,
            _ => 0.0,
        };
        let text = match member {
            SetMode | ChangeType => self.coerce_string(first.clone())?,
            _ => Default::default(),
        };
        if matches!(member, SetMode) && !matches!(&*text, "segments" | "sequence") {
            return Ok(Value::Undefined);
        }
        if matches!(member, ChangeType) && text.is_empty() {
            return Err(self.type_error("Expected a media type"));
        }
        let Some(&node) = self.media.mse.buffers.get(&buffer) else {
            match member {
                Updating => return Ok(Value::Bool(false)),
                Mode => return Ok(Value::String("segments".into())),
                Offset | WindowStart => return Ok(Value::Number(0.0)),
                WindowEnd => return Ok(Value::Number(f64::INFINITY)),
                _ => {}
            }
            return Err(self.stream_error("InvalidStateError"));
        };
        let stream = self.stream(node);
        let index = stream.index(buffer);
        let b = &stream.buffers[index];
        let update = match member {
            Updating => return Ok(Value::Bool(b.pending.is_some())),
            Buffered => return Ok(self.ranges(&b.segments.buffered(stream.ended))),
            Mode => {
                let mode = if b.segments.sequence() {
                    "sequence"
                } else {
                    "segments"
                };
                return Ok(Value::String(mode.into()));
            }
            Offset => return Ok(Value::Number(b.segments.offset())),
            WindowStart => return Ok(Value::Number(b.window.0)),
            WindowEnd => return Ok(Value::Number(b.window.1)),
            Abort if !stream.ended && !matches!(b.pending, Some(Update::Remove(..))) => {
                self.cancel_update(node, buffer);
                let b = &mut self.stream_mut(node).buffers[index];
                b.window = (0.0, f64::INFINITY);
                b.segments.set_window(b.window.0, b.window.1);
                return Ok(Value::Undefined);
            }
            _ if b.pending.is_some() => return Err(self.stream_error("InvalidStateError")),
            SetWindowStart | SetWindowEnd => {
                let window = if matches!(member, SetWindowStart) {
                    (number, b.window.1)
                } else {
                    (b.window.0, number)
                };
                if window.0 < 0.0 || window.1.is_nan() || window.1 <= window.0 {
                    return Err(self.type_error("Invalid append window"));
                }
                let b = &mut self.stream_mut(node).buffers[index];
                b.window = window;
                b.segments.set_window(window.0, window.1);
                return Ok(Value::Undefined);
            }
            SetMode | SetOffset | ChangeType => {
                if matches!(member, ChangeType) {
                    if !self.stream_type_supported(&text) {
                        return Err(self.stream_error("NotSupportedError"));
                    }
                } else if b.segments.mid_segment() {
                    return Err(self.stream_error("InvalidStateError"));
                }
                self.reopen_stream(node);
                let segments = &mut self.stream_mut(node).buffers[index].segments;
                match member {
                    SetMode => segments.set_sequence(&*text == "sequence"),
                    SetOffset => segments.set_offset(number),
                    _ => segments.change_type(&text),
                }
                return Ok(Value::Undefined);
            }
            RemoveRange => {
                let (start, end) = removal.unwrap();
                if stream.duration.is_nan()
                    || start < 0.0
                    || start > stream.duration
                    || end.is_nan()
                    || end <= start
                {
                    return Err(self.type_error("Invalid range for SourceBuffer.remove"));
                }
                Update::Remove(start, end)
            }
            Append if self.media.elements[&node].error.is_none() => {
                if matches!(first, Value::Undefined) {
                    return Err(self.type_error("appendBuffer requires a BufferSource"));
                }
                let bytes = self.buffer_source_bytes(&first)?;
                let element = self.media.elements.get_mut(&node).unwrap();
                let position = element.current_time(self.clock);
                let stream = element.stream.as_mut().unwrap();
                if stream.buffers[index].segments.evict(bytes.len(), position) {
                    stream.refresh_ranges();
                    element.reset_stream_readers(position, self.clock);
                }
                if !self.stream(node).buffers[index].segments.fits(bytes.len()) {
                    return Err(self.stream_error("QuotaExceededError"));
                }
                Update::Append(bytes)
            }
            _ => return Err(self.stream_error("InvalidStateError")),
        };
        self.reopen_stream(node);
        let b = &mut self.stream_mut(node).buffers[index];
        b.pending = Some(update);
        b.revision += 1;
        let revision = b.revision;
        self.stream_event(buffer, "updatestart");
        self.schedule_native_task(native(Process(buffer, revision)));
        Ok(Value::Undefined)
    }

    pub(in crate::script) fn call_media_source(
        &mut self,
        member: Member,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        use Member::*;
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        match member {
            Constructor => return Err(self.type_error("MediaSource requires new")),
            Event(key, name) => {
                let event = self.new_event("Event", name.to_string(), false, false, false, true);
                self.dispatch(&event, events::ListenerTarget::Object(key))?;
                return Ok(Value::Undefined);
            }
            Process(buffer, revision) => {
                self.process_update(buffer, revision);
                return Ok(Value::Undefined);
            }
            RangeCount | Boundary(_) => {
                let name = match member {
                    Boundary(name) => name,
                    _ => "start",
                };
                let times = match &this {
                    Value::Object(object) => (object.borrow())
                        .property(&format!("{PRIVATE_PREFIX}{name}"))
                        .map(|property| property.slot.clone()),
                    _ => None,
                };
                let Some(Slot::Data(times)) = times else {
                    return Err(self.type_error("Illegal invocation"));
                };
                let times = self.iterate_to_vec(times)?;
                if matches!(member, RangeCount) {
                    return Ok(Value::Number(times.len() as f64));
                }
                if arguments.is_empty() {
                    return Err(self.type_error(format!(
                        "Failed to execute '{name}' on 'TimeRanges': 1 argument required, but only 0 present."
                    )));
                }
                let index = self.coerce_uint32(first)?;
                if let Some(time) = times.get(index as usize) {
                    return Ok(time.clone());
                }
                return Err(self.throw_value(dom_exception(
                    "IndexSizeError",
                    &format!(
                        "Failed to execute '{name}' on 'TimeRanges': The index provided ({index}) is greater than or equal to the maximum bound ({}).",
                        times.len()
                    ),
                )));
            }
            Supported => {
                let mime = self.coerce_string(first)?;
                return Ok(Value::Bool(self.stream_type_supported(&mime)));
            }
            _ => {}
        }
        let Some(key) = target(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        if matches!(
            member,
            Updating
                | Buffered
                | Append
                | RemoveRange
                | Abort
                | Mode
                | SetMode
                | Offset
                | SetOffset
                | WindowStart
                | SetWindowStart
                | WindowEnd
                | SetWindowEnd
                | ChangeType
        ) {
            return self.call_source_buffer(member, key, first, arguments.get(1));
        }
        let duration = if matches!(member, SetDuration) {
            self.coerce_number(first.clone())?
        } else {
            f64::NAN
        };
        let live = if matches!(member, SetLiveRange) {
            let start = self.media_number(first.clone(), "start")?;
            let end = arguments.get(1).cloned().unwrap_or(Value::Undefined);
            Some((start, self.media_number(end, "end")?))
        } else {
            None
        };
        let requested_tracks = if matches!(member, Add) {
            let mime = self.coerce_string(first.clone())?;
            if mime.is_empty() {
                return Err(self.type_error("Expected a media type"));
            }
            if !self.stream_type_supported(&mime) {
                return Err(self.stream_error("NotSupportedError"));
            }
            Some((Tracks::declared(&mime), mime))
        } else {
            None
        };
        let Some(source) = self.media.mse.sources.get(&key) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let current = source.node.map(|node| self.stream(node));
        match member {
            Ready => {
                return Ok(Value::String(
                    match current {
                        None => "closed",
                        Some(s) if s.ended => "ended",
                        _ => "open",
                    }
                    .into(),
                ));
            }
            Duration => return Ok(Value::Number(current.map_or(f64::NAN, |s| s.duration))),
            Buffers => return Ok(Value::Object(source.list.clone())),
            ActiveBuffers => return Ok(Value::Object(source.active.clone())),
            _ => {}
        }
        let Some(node) = source.node else {
            return Err(self.stream_error("InvalidStateError"));
        };
        let stream = self.stream(node);
        if stream.ended && !matches!(member, Remove) {
            return Err(self.stream_error("InvalidStateError"));
        }
        match member {
            Add => {
                let (tracks, mime) = requested_tracks.unwrap();
                if stream.buffers.iter().any(|b| b.tracks.overlaps(tracks)) {
                    return Err(self.stream_error("QuotaExceededError"));
                }
                let obj = self.new_event_target(self.intrinsics.mse.buffer.clone());
                let buffer = id(&obj);
                self.media.mse.buffers.insert(buffer, node);
                self.stream_mut(node).buffers.push(Buffer {
                    object: obj.clone(),
                    tracks,
                    segments: Segments::for_mime(&mime),
                    pending: None,
                    revision: 0,
                    window: (0.0, f64::INFINITY),
                });
                self.sync_buffers(node, false, "addsourcebuffer");
                return Ok(Value::Object(obj));
            }
            Remove => {
                let Some(buffer) =
                    target(&first).filter(|b| self.media.mse.buffers.get(b) == Some(&node))
                else {
                    return Err(self.stream_error("NotFoundError"));
                };
                let index = stream.index(buffer);
                self.cancel_update(node, buffer);
                self.media.mse.buffers.remove(&buffer);
                let stream = self.stream_mut(node);
                let removed = stream.buffers.remove(index);
                stream.refresh_ranges();
                let el = self.media.elements.get_mut(&node).unwrap();
                if removed.tracks != Tracks::Audio {
                    el.track = None;
                    el.frame = None;
                    el.shown = false;
                    if let Some(info) = &mut el.info {
                        info.width = 0;
                        info.height = 0;
                    }
                }
                if removed.tracks != Tracks::Video {
                    el.sound = None;
                }
                if el.track.is_none() && el.sound.is_none() {
                    el.ready = HAVE_NOTHING;
                    el.loaded_data = false;
                    el.info = None;
                    el.settle_clock(self.clock);
                }
                if removed.active() {
                    self.sync_buffers(node, true, "removesourcebuffer");
                    if removed.tracks != Tracks::Audio {
                        self.queue_cues(node, vec![Cue::Event("resize")]);
                    }
                }
                self.sync_buffers(node, false, "removesourcebuffer");
                self.refresh_stream(node, None);
            }
            SetLiveRange | ClearLiveRange => {
                if live.is_some_and(|(start, end)| start < 0.0 || start > end) {
                    return Err(self.type_error("Invalid live seekable range"));
                }
                self.stream_mut(node).live = live;
            }
            _ if stream.buffers.iter().any(|b| b.pending.is_some()) => {
                return Err(self.stream_error("InvalidStateError"));
            }
            End => {
                let code = match first {
                    Value::Undefined => None,
                    Value::String(s) if &*s == "network" => Some(2),
                    Value::String(s) if &*s == "decode" => Some(3),
                    _ => return Err(self.type_error("Invalid endOfStream error")),
                };
                self.finish_stream(node, code);
            }
            SetDuration => {
                if duration.is_nan() || duration < 0.0 {
                    return Err(self.type_error("Invalid duration"));
                }
                if duration < stream.highest_end() {
                    return Err(self.stream_error("InvalidStateError"));
                }
                if duration != stream.duration {
                    self.stream_mut(node).duration = duration;
                    self.queue_cues(node, vec![Cue::Event("durationchange")]);
                }
            }
            _ => unreachable!(),
        }
        Ok(Value::Undefined)
    }
}
