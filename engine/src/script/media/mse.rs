use super::*;
use crate::video::segments::Segments;

#[derive(Clone, Copy)]
pub(in crate::script) enum Member {
    Constructor,
    Supported,
    Ready,
    Duration,
    SetDuration,
    Buffers,
    Add,
    Remove,
    End,
    Updating,
    Buffered,
    Append,
    Abort,
    Boundary(Option<f64>),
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
}

impl Interfaces {
    fn prototypes(&self) -> [&ObjectHandle; 3] {
        [&self.source, &self.buffer, &self.list]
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
    globals: &mut Vec<(&'static str, Value)>,
) -> Interfaces {
    use Member::*;
    let mut interface = |name: &'static str, ctor| {
        let proto = new_object(JsObject::with_prototype(
            Some(target.clone()),
            ObjectClass::Ordinary,
        ));
        build.value(&proto, "@@toStringTag", Value::String(name.into()));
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
    build.getter(&source, "activeSourceBuffers", native(Buffers), None);
    build.method(&source, "addSourceBuffer", native(Add), 1);
    build.method(&source, "removeSourceBuffer", native(Remove), 1);
    build.method(&source, "endOfStream", native(End), 0);
    build.getter(&buffer, "updating", native(Updating), None);
    build.getter(&buffer, "buffered", native(Buffered), None);
    build.method(&buffer, "appendBuffer", native(Append), 1);
    build.method(&buffer, "abort", native(Abort), 0);
    Interfaces {
        source,
        buffer,
        list,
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
}

impl Sources {
    pub(super) fn trace(&self, tracer: &mut crate::script::heap::Tracer) {
        for obj in self
            .urls
            .values()
            .chain(self.sources.values().map(|s| &s.list))
        {
            tracer.trace_value(&Value::Object(obj.clone()));
        }
    }
}

pub(super) struct Playback {
    pub(super) source: ObjectHandle,
    pub(super) segments: Segments,
    pub(super) ended: bool,
    pub(super) duration: f64,
    buffer: Option<u32>,
    pending: Option<Vec<u8>>,
    revision: u64,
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

fn set_list(list: &ObjectHandle, buffer: Option<ObjectHandle>) {
    let mut list = list.borrow_mut();
    let property = |v| Property {
        writable: false,
        ..Property::data(v)
    };
    list.define(
        "length".into(),
        property(Value::Number(if buffer.is_some() { 1.0 } else { 0.0 })),
    );
    if let Some(buffer) = buffer {
        list.define("0".into(), property(Value::Object(buffer)));
    } else {
        list.remove("0");
    }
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
        set_list(&list, None);
        self.media
            .mse
            .sources
            .insert(id(&source), Source { node: None, list });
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
            segments: Segments::default(),
            ended: false,
            duration: f64::NAN,
            buffer: None,
            pending: None,
            revision: 0,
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
        set_list(&source.list, None);
        if let Some(buffer) = stream.buffer {
            self.media.mse.buffers.remove(&buffer);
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

    pub(super) fn refresh_stream(&mut self, node: NodeId) {
        let element = self.media.elements.get_mut(&node).unwrap();
        let stream = element.stream.as_ref().unwrap();
        if element.dormant || stream.segments.end == 0.0 {
            return;
        }
        if element.track.is_none() && element.sound.is_none() {
            let Some(decoder) = self.media.decoder.clone() else {
                return;
            };
            let pos = element.current_time(self.clock);
            (element.track, element.sound) =
                stream
                    .segments
                    .readers(decoder, element.pictures, self.media.waker.clone());
            if element.info.is_some() {
                if let Some(track) = &element.track {
                    track.seek(element.seek, pos);
                }
                if let Some(sound) = &element.sound {
                    sound.seek(element.seek, pos);
                }
            }
        } else {
            if let Some(track) = &element.track {
                track.appended();
            }
            if let Some(sound) = &element.sound {
                sound.appended();
            }
        }
    }

    fn ranges(&self, start: f64, end: f64) -> Value {
        let valid = end > start;
        let method = |name, time| {
            self.native_function(native(Member::Boundary(valid.then_some(time))), name, 1)
        };
        self.object_from_entries(vec![
            (
                "length".into(),
                Value::Number(if valid { 1.0 } else { 0.0 }),
            ),
            ("start".into(), method("start", start)),
            ("end".into(), method("end", end)),
        ])
    }

    pub(super) fn media_ranges(&self, node: NodeId, seekable: bool) -> Value {
        let Some(el) = self.media.elements.get(&node) else {
            return self.ranges(0.0, 0.0);
        };
        if let Some(stream) = &el.stream
            && !(seekable && stream.duration.is_finite())
        {
            return self.ranges(stream.segments.start, stream.segments.end);
        }
        self.ranges(0.0, el.duration())
    }

    fn stream_type_supported(&self, mime: &str) -> bool {
        let essence = mime.split(';').next().unwrap_or_default().trim();
        (essence.eq_ignore_ascii_case("video/mp4") || essence.eq_ignore_ascii_case("audio/mp4"))
            && !self.can_play_type(mime).is_empty()
    }

    fn stream_error(&mut self, name: &str) -> ScriptError {
        self.throw_value(dom_exception(
            name,
            "The media source cannot perform this operation.",
        ))
    }

    fn process_append(&mut self, buffer: u32, revision: u64) {
        let Some(&node) = self.media.mse.buffers.get(&buffer) else {
            return;
        };
        let stream = self.stream_mut(node);
        if revision != stream.revision {
            return;
        }
        let Some(bytes) = stream.pending.take() else {
            return;
        };
        let previous = stream.segments.end;
        if stream.segments.append(&bytes).is_err() {
            stream.segments.abort();
            self.stream_event(buffer, "error");
            self.stream_event(buffer, "updateend");
            self.finish_stream(node, Some(3));
            return;
        }
        let end = stream.segments.end;
        if end > previous {
            let extended = end > stream.duration;
            if stream.duration.is_nan() {
                stream.duration = f64::INFINITY;
            } else if extended {
                stream.duration = end;
            }
            if previous == 0.0 {
                let start = stream.segments.start;
                let element = self.media.elements.get_mut(&node).unwrap();
                element.position = start;
                element.seek = 0;
            }
            self.refresh_stream(node);
            if extended {
                self.queue_cues(node, vec![Cue::Event("durationchange")]);
            }
        }
        self.stream_event(buffer, "update");
        self.stream_event(buffer, "updateend");
    }

    fn finish_stream(&mut self, node: NodeId, error: Option<u16>) {
        let stream = self.stream_mut(node);
        stream.ended = true;
        let key = id(&stream.source);
        let changed = stream.duration != stream.segments.end;
        stream.duration = stream.segments.end;
        self.stream_event(key, "sourceended");
        if let Some(code) = error {
            let el = self.media.elements.get_mut(&node).unwrap();
            el.error = Some(code);
            el.network = NETWORK_IDLE;
            el.paused = true;
            el.settle_clock(self.clock);
            self.reject_waiters(node, || {
                dom_exception("NotSupportedError", "The stream failed.")
            });
            self.queue_cues(node, vec![Cue::Event("error")]);
        } else if changed {
            self.queue_cues(node, vec![Cue::Event("durationchange")]);
        }
    }

    fn cancel_append(&mut self, node: NodeId, buffer: u32) {
        let stream = self.stream_mut(node);
        stream.segments.abort();
        if stream.pending.take().is_some() {
            self.stream_event(buffer, "abort");
            self.stream_event(buffer, "updateend");
        }
    }

    fn call_source_buffer(
        &mut self,
        member: Member,
        buffer: u32,
        first: Value,
    ) -> Result<Value, ScriptError> {
        use Member::*;
        let Some(&node) = self.media.mse.buffers.get(&buffer) else {
            if matches!(member, Updating) {
                return Ok(Value::Bool(false));
            }
            return Err(self.stream_error("InvalidStateError"));
        };
        let stream = self.stream(node);
        match member {
            Updating => return Ok(Value::Bool(stream.pending.is_some())),
            Buffered => return Ok(self.media_ranges(node, false)),
            Abort if !stream.ended => self.cancel_append(node, buffer),
            Append if stream.pending.is_none() && self.media.elements[&node].error.is_none() => {
                if matches!(first, Value::Undefined) {
                    return Err(self.type_error("appendBuffer requires a BufferSource"));
                }
                let bytes = self.buffer_source_bytes(&first)?;
                let stream = self.stream_mut(node);
                if !stream.segments.fits(bytes.len()) {
                    return Err(self.stream_error("QuotaExceededError"));
                }
                let reopen = std::mem::take(&mut stream.ended);
                let key = id(&stream.source);
                stream.pending = Some(bytes);
                stream.revision += 1;
                let revision = stream.revision;
                if reopen {
                    self.stream_event(key, "sourceopen");
                }
                self.stream_event(buffer, "updatestart");
                self.schedule_native_task(native(Process(buffer, revision)));
            }
            _ => return Err(self.stream_error("InvalidStateError")),
        }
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
                self.process_append(buffer, revision);
                return Ok(Value::Undefined);
            }
            Boundary(time) => {
                let index = self.coerce_number(first)?;
                if let Some(time) = time
                    && index == 0.0
                {
                    return Ok(Value::Number(time));
                }
                return Err(self.stream_error("IndexSizeError"));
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
        if matches!(member, Updating | Buffered | Append | Abort) {
            return self.call_source_buffer(member, key, first);
        }
        let duration = if matches!(member, SetDuration) {
            self.coerce_number(first.clone())?
        } else {
            f64::NAN
        };
        if matches!(member, Add) {
            let mime = self.coerce_string(first.clone())?;
            if mime.is_empty() {
                return Err(self.type_error("Expected a media type"));
            }
            if !self.stream_type_supported(&mime) {
                return Err(self.stream_error("NotSupportedError"));
            }
        }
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
            _ => {}
        }
        let Some(node) = source.node else {
            return Err(self.stream_error("InvalidStateError"));
        };
        let list = source.list.clone();
        let stream = self.stream(node);
        if stream.ended && !matches!(member, Remove) {
            return Err(self.stream_error("InvalidStateError"));
        }
        match member {
            Add => {
                if stream.buffer.is_some() {
                    return Err(self.stream_error("QuotaExceededError"));
                }
                let obj = self.new_event_target(self.intrinsics.mse.buffer.clone());
                let buffer = id(&obj);
                self.media.mse.buffers.insert(buffer, node);
                self.stream_mut(node).buffer = Some(buffer);
                set_list(&list, Some(obj.clone()));
                self.stream_event(id(&list), "addsourcebuffer");
                return Ok(Value::Object(obj));
            }
            Remove => {
                let Some(buffer) = stream.buffer.filter(|&b| target(&first) == Some(b)) else {
                    return Err(self.stream_error("NotFoundError"));
                };
                self.cancel_append(node, buffer);
                self.media.mse.buffers.remove(&buffer);
                let el = self.media.elements.get_mut(&node).unwrap();
                el.track = None;
                el.sound = None;
                el.ready = HAVE_NOTHING;
                el.info = None;
                el.frame = None;
                el.shown = false;
                el.settle_clock(self.clock);
                let stream = self.stream_mut(node);
                stream.segments = Segments::default();
                stream.buffer = None;
                set_list(&list, None);
                self.stream_event(id(&list), "removesourcebuffer");
            }
            _ if stream.pending.is_some() => return Err(self.stream_error("InvalidStateError")),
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
                if duration < stream.segments.end {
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
