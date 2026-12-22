// the four codecs: each is a queue of control messages feeding a worker, whose output the page
// gets as it is produced

use super::super::realm::Builder;
use super::*;
use std::collections::VecDeque;

// work handed to a worker at once; the rest waits here so its output cannot pile up unread
const WORK_AT_ONCE: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::script) enum CodecKind {
    VideoDecoder,
    AudioDecoder,
    VideoEncoder,
    AudioEncoder,
}

// how one member of a codec config is read, with what it is when left out
enum ConfigMember {
    Required,
    Size,
    Number,
    Default(f64),
    Flag(Option<bool>),
    Text(&'static str),
    // the first is the default
    OneOf(&'static [&'static str]),
    Echo,
}

impl CodecKind {
    fn name(self) -> &'static str {
        match self {
            Self::VideoDecoder => "VideoDecoder",
            Self::AudioDecoder => "AudioDecoder",
            Self::VideoEncoder => "VideoEncoder",
            Self::AudioEncoder => "AudioEncoder",
        }
    }

    fn config_members(self) -> &'static [(&'static str, ConfigMember)] {
        use ConfigMember::{Default, Echo, Flag, Number, OneOf, Required, Size, Text};
        const HARDWARE: ConfigMember =
            OneOf(&["no-preference", "prefer-hardware", "prefer-software"]);
        const BITRATE_MODE: ConfigMember = OneOf(&["variable", "constant", "quantizer"]);
        match self {
            Self::VideoDecoder => &[
                ("codec", Required),
                ("codedHeight", Size),
                ("codedWidth", Size),
                ("colorSpace", Echo),
                ("description", Echo),
                ("displayAspectHeight", Size),
                ("displayAspectWidth", Size),
                ("flip", Flag(Some(false))),
                ("hardwareAcceleration", HARDWARE),
                ("optimizeForLatency", Flag(None)),
                ("rotation", Default(0.0)),
            ],
            Self::AudioDecoder => &[
                ("codec", Required),
                ("description", Echo),
                ("numberOfChannels", Required),
                ("sampleRate", Required),
            ],
            Self::VideoEncoder => &[
                ("alpha", OneOf(&["discard", "keep"])),
                ("avc", Echo),
                ("bitrate", Number),
                ("bitrateMode", BITRATE_MODE),
                ("codec", Required),
                ("contentHint", Text("")),
                ("displayHeight", Size),
                ("displayWidth", Size),
                ("framerate", Number),
                ("hardwareAcceleration", HARDWARE),
                ("height", Required),
                ("latencyMode", OneOf(&["quality", "realtime"])),
                ("width", Required),
            ],
            Self::AudioEncoder => &[
                ("aac", Echo),
                ("bitrate", Number),
                ("bitrateMode", OneOf(&["variable", "constant"])),
                ("codec", Required),
                ("numberOfChannels", Required),
                ("opus", Echo),
                ("sampleRate", Required),
            ],
        }
    }

    fn is_decoder(self) -> bool {
        matches!(self, Self::VideoDecoder | Self::AudioDecoder)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::script) enum CodecMember {
    Constructor,
    IsConfigSupported,
    State,
    QueueSize,
    Configure,
    Process,
    Flush,
    Reset,
    Close,
}

enum CodecConfig {
    VideoDecoder(VideoDecoderConfig),
    AudioDecoder(AudioDecoderConfig),
    VideoEncoder(VideoEncoderConfig),
    AudioEncoder(AudioEncoderConfig),
}

enum CodecWork {
    Chunk(Rc<EncodedChunkState>),
    Frame {
        frame: HostVideoFrame,
        timestamp_us: i64,
        duration_us: Option<u64>,
        options: VideoEncodeOptions,
    },
    Samples(DecodedAudioData),
}

enum CodecMessage {
    Configure(CodecConfig),
    Work(CodecWork),
    Flush(PromiseHandle),
}

enum CodecOutput {
    Frame(DecodedVideoFrame),
    Samples(DecodedAudioData),
    Video(EncodedVideoPacket),
    Audio(EncodedAudioPacket),
}

enum CodecHost {
    VideoDecoder(VideoDecoderQueue),
    AudioDecoder(AudioDecoderQueue),
    VideoEncoder(VideoEncoderHost),
    AudioEncoder(AudioEncoderHost),
}

macro_rules! with_host {
    ($host:expr, $queue:ident => $body:expr) => {
        match $host {
            CodecHost::VideoDecoder($queue) => $body,
            CodecHost::AudioDecoder($queue) => $body,
            CodecHost::VideoEncoder($queue) => $body,
            CodecHost::AudioEncoder($queue) => $body,
        }
    };
}

impl CodecHost {
    fn configure(&self, config: CodecConfig) -> Result<(), String> {
        match (self, config) {
            (Self::VideoDecoder(queue), CodecConfig::VideoDecoder(config)) => {
                queue.configure(config)
            }
            (Self::AudioDecoder(queue), CodecConfig::AudioDecoder(config)) => {
                queue.configure(config)
            }
            (Self::VideoEncoder(queue), CodecConfig::VideoEncoder(config)) => {
                queue.configure(config)
            }
            (Self::AudioEncoder(queue), CodecConfig::AudioEncoder(config)) => {
                queue.configure(config)
            }
            _ => Err("the config is for another codec".to_string()),
        }
    }

    fn process(&self, work: CodecWork) -> Result<(), String> {
        match (self, work) {
            (Self::VideoDecoder(queue), CodecWork::Chunk(chunk)) => {
                queue.decode(EncodedVideoChunk {
                    kind: chunk.kind,
                    timestamp_us: chunk.timestamp_us,
                    duration_us: chunk.duration_us,
                    data: chunk.data.clone(),
                })
            }
            (Self::AudioDecoder(queue), CodecWork::Chunk(chunk)) => {
                queue.decode(EncodedAudioChunk {
                    kind: chunk.kind,
                    timestamp_us: chunk.timestamp_us,
                    duration_us: chunk.duration_us,
                    data: chunk.data.clone(),
                })
            }
            (
                Self::VideoEncoder(queue),
                CodecWork::Frame {
                    frame,
                    timestamp_us,
                    duration_us,
                    options,
                },
            ) => queue.encode(frame, timestamp_us, duration_us, options),
            (Self::AudioEncoder(queue), CodecWork::Samples(data)) => queue.encode(data),
            _ => Err("the work is for another codec".to_string()),
        }
    }

    fn queue_size(&self) -> usize {
        match self {
            Self::VideoDecoder(queue) => queue.decode_queue_size(),
            Self::AudioDecoder(queue) => queue.decode_queue_size(),
            Self::VideoEncoder(queue) => queue.encode_queue_size(),
            Self::AudioEncoder(queue) => queue.encode_queue_size(),
        }
    }

    fn drain(&self) -> Vec<CodecOutput> {
        match self {
            Self::VideoDecoder(queue) => queue
                .drain_frames()
                .into_iter()
                .map(CodecOutput::Frame)
                .collect(),
            Self::AudioDecoder(queue) => queue
                .drain_data()
                .into_iter()
                .map(CodecOutput::Samples)
                .collect(),
            Self::VideoEncoder(queue) => queue
                .drain_packets()
                .into_iter()
                .map(CodecOutput::Video)
                .collect(),
            Self::AudioEncoder(queue) => queue
                .drain_packets()
                .into_iter()
                .map(CodecOutput::Audio)
                .collect(),
        }
    }
}

struct CodecFault {
    name: &'static str,
    message: String,
}

pub(in crate::script) struct CodecState {
    kind: CodecKind,
    // the listener target the object is known by
    pub(in crate::script) id: u32,
    output: Value,
    error: Value,
    phase: Cell<DecoderQueueState>,
    // grows at each reset and close, which abandon whatever was under way
    generation: Cell<u64>,
    // the queue size the page sees, which changes between tasks only
    queued: Cell<usize>,
    dequeued: Cell<bool>,
    needs_key: Cell<bool>,
    host: RefCell<Option<CodecHost>>,
    waiting: RefCell<VecDeque<CodecMessage>>,
    flushes: RefCell<Vec<(u64, PromiseHandle)>>,
    fault: RefCell<Option<CodecFault>>,
}

impl CodecState {
    pub(super) fn trace(self: &Rc<Self>, tracer: &mut super::super::heap::Tracer) {
        if !tracer.visit_rc(self) {
            return;
        }
        tracer.trace_value(&self.output);
        tracer.trace_value(&self.error);
        for (_, promise) in self.flushes.borrow().iter() {
            tracer.trace_promise(promise);
        }
        for message in self.waiting.borrow().iter() {
            if let CodecMessage::Flush(promise) = message {
                tracer.trace_promise(promise);
            }
        }
    }

    fn queue_size(&self) -> usize {
        let waiting = self
            .waiting
            .borrow()
            .iter()
            .filter(|message| matches!(message, CodecMessage::Work(_)))
            .count();
        waiting + self.host.borrow().as_ref().map_or(0, CodecHost::queue_size)
    }

    // hands waiting messages to the worker, in order, as far as it has room
    fn feed(&self) {
        let host = self.host.borrow();
        let Some(host) = host.as_ref() else {
            return;
        };
        while self.fault.borrow().is_none() {
            let message = {
                let mut waiting = self.waiting.borrow_mut();
                if matches!(waiting.front(), Some(CodecMessage::Work(_)))
                    && host.queue_size() >= WORK_AT_ONCE
                {
                    return;
                }
                waiting.pop_front()
            };
            let (name, fed) = match message {
                None => return,
                Some(CodecMessage::Configure(config)) => {
                    ("NotSupportedError", host.configure(config))
                }
                Some(CodecMessage::Work(work)) => ("EncodingError", host.process(work)),
                Some(CodecMessage::Flush(promise)) => {
                    let token = with_host!(host, queue => queue.flush());
                    // a flush the worker refused stays listed, for the fault to reject
                    self.flushes
                        .borrow_mut()
                        .push((*token.as_ref().unwrap_or(&u64::MAX), promise));
                    ("EncodingError", token.map(|_| ()))
                }
            };
            if let Err(message) = fed {
                // a worker that stopped has the first cause
                let message = with_host!(host, queue => queue.take_error()).unwrap_or(message);
                *self.fault.borrow_mut() = Some(CodecFault { name, message });
            }
        }
    }

    // drops everything under way and returns the flushes nobody will finish
    fn abandon(&self) -> Vec<PromiseHandle> {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.dequeued
            .set(self.dequeued.get() || self.queued.replace(0) > 0);
        *self.fault.borrow_mut() = None;
        let listed = self.flushes.take().into_iter().map(|(_, promise)| promise);
        let waiting = self.waiting.take().into_iter();
        listed
            .chain(waiting.filter_map(|message| match message {
                CodecMessage::Flush(promise) => Some(promise),
                _ => None,
            }))
            .collect()
    }

    fn is_idle(&self) -> bool {
        self.queued.get() == 0
            && !self.dequeued.get()
            && self.waiting.borrow().is_empty()
            && self.flushes.borrow().is_empty()
            && self.fault.borrow().is_none()
    }
}

pub(super) fn install(
    build: &Builder,
    event_target_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
    kind: CodecKind,
) -> ObjectHandle {
    let member = |member| WebCodecsMember::Codec(kind, member);
    let (process, queue_size) = if kind.is_decoder() {
        ("decode", "decodeQueueSize")
    } else {
        ("encode", "encodeQueueSize")
    };
    let prototype = tagged_proto(event_target_prototype, kind.name());
    add_getter(build, &prototype, "state", member(CodecMember::State), None);
    add_getter(
        build,
        &prototype,
        queue_size,
        member(CodecMember::QueueSize),
        None,
    );
    for (name, method, length) in [
        ("configure", CodecMember::Configure, 1),
        (process, CodecMember::Process, 1),
        ("flush", CodecMember::Flush, 0),
        ("reset", CodecMember::Reset, 0),
        ("close", CodecMember::Close, 0),
    ] {
        add_method(build, &prototype, name, member(method), length);
    }
    let constructor = build.constructor(
        wc_native(member(CodecMember::Constructor)),
        kind.name(),
        1,
        &prototype,
    );
    add_method(
        build,
        &constructor,
        "isConfigSupported",
        member(CodecMember::IsConfigSupported),
        1,
    );
    globals.push((kind.name(), Value::Object(constructor)));
    prototype
}

impl ScriptRuntime {
    pub(super) fn construct_codec(
        &mut self,
        kind: CodecKind,
        init: &Value,
        new_target: &Value,
    ) -> Result<Value, ScriptError> {
        let (output, error) = self.require_init_callbacks(init)?;
        let interfaces = &self.intrinsics.webcodecs;
        let prototype = match kind {
            CodecKind::VideoDecoder => &interfaces.video_decoder,
            CodecKind::AudioDecoder => &interfaces.audio_decoder,
            CodecKind::VideoEncoder => &interfaces.video_encoder,
            CodecKind::AudioEncoder => &interfaces.audio_encoder,
        }
        .clone();
        self.next_event_target += 1;
        let id = self.next_event_target;
        let object = self.new_wc_object(
            prototype,
            WebCodecsObject::Codec(Rc::new(CodecState {
                kind,
                id,
                output,
                error,
                phase: Cell::new(DecoderQueueState::Unconfigured),
                generation: Cell::new(0),
                queued: Cell::new(0),
                dequeued: Cell::new(false),
                needs_key: Cell::new(true),
                host: RefCell::new(None),
                waiting: RefCell::default(),
                flushes: RefCell::default(),
                fault: RefCell::default(),
            })),
            Some(new_target),
        )?;
        object
            .borrow_mut()
            .insert("ondequeue".to_string(), Value::Null);
        self.event_targets.insert(id, object.downgrade());
        Ok(Value::Object(object))
    }

    pub(super) fn call_media_codec(
        &mut self,
        kind: CodecKind,
        member: CodecMember,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        if member == CodecMember::IsConfigSupported {
            return Ok(Value::Promise(
                match self.codec_config_support(kind, &first) {
                    Ok(support) => self.fulfilled_promise(support),
                    Err(error) => {
                        let reason = self.take_thrown(error);
                        self.rejected_promise_value(reason)
                    }
                },
            ));
        }
        let (Value::Object(object), Some(WebCodecsObject::Codec(codec))) = (this, wc_obj(this))
        else {
            return Err(self.type_error("Illegal invocation"));
        };
        if codec.kind != kind {
            return Err(self.type_error("Illegal invocation"));
        }
        match member {
            CodecMember::State => {
                return Ok(Value::String(
                    match codec.phase.get() {
                        DecoderQueueState::Unconfigured => "unconfigured",
                        DecoderQueueState::Configured => "configured",
                        DecoderQueueState::Closed => "closed",
                    }
                    .into(),
                ));
            }
            CodecMember::QueueSize => return Ok(Value::Number(codec.queued.get() as f64)),
            CodecMember::Configure => {
                self.codec_config_members(kind, &first)?;
                let config = self.parse_codec_config(kind, &first)?;
                self.require_codec(&codec, false)?;
                if codec.host.borrow().is_none() {
                    *codec.host.borrow_mut() = Some(self.open_codec_host(kind));
                }
                codec.phase.set(DecoderQueueState::Configured);
                codec.needs_key.set(true);
                codec
                    .waiting
                    .borrow_mut()
                    .push_back(CodecMessage::Configure(config));
            }
            CodecMember::Process => {
                let second = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let work = self.codec_work(&codec, &first, &second)?;
                codec
                    .waiting
                    .borrow_mut()
                    .push_back(CodecMessage::Work(work));
                codec.queued.set(codec.queued.get() + 1);
            }
            CodecMember::Flush => {
                if let Err(error) = self.require_codec(&codec, true) {
                    let reason = self.take_thrown(error);
                    return Ok(Value::Promise(self.rejected_promise_value(reason)));
                }
                codec.needs_key.set(true);
                let promise = Self::pending_promise();
                codec
                    .waiting
                    .borrow_mut()
                    .push_back(CodecMessage::Flush(promise.clone()));
                codec.feed();
                self.media.codecs.insert(codec.id, object.clone());
                return Ok(Value::Promise(promise));
            }
            CodecMember::Reset => {
                self.require_codec(&codec, false)?;
                codec.phase.set(DecoderQueueState::Unconfigured);
                if let Some(host) = codec.host.borrow().as_ref() {
                    let _ = with_host!(host, queue => queue.reset());
                }
                self.abort_flushes(&codec, "AbortError", "The codec was reset");
            }
            CodecMember::Close => {
                self.require_codec(&codec, false)?;
                self.shut_codec(&codec, "AbortError", "The codec was closed");
                return Ok(Value::Undefined);
            }
            CodecMember::Constructor | CodecMember::IsConfigSupported => {
                return Err(self.type_error("Illegal invocation"));
            }
        }
        codec.feed();
        if !codec.is_idle() {
            self.media.codecs.insert(codec.id, object.clone());
        }
        Ok(Value::Undefined)
    }

    fn require_codec(&mut self, codec: &CodecState, configured: bool) -> Result<(), ScriptError> {
        let problem = match codec.phase.get() {
            DecoderQueueState::Closed => "closed",
            DecoderQueueState::Unconfigured if configured => "not configured",
            _ => return Ok(()),
        };
        let message = format!("{} is {problem}", codec.kind.name());
        Err(self.throw_value(dom_exception("InvalidStateError", &message)))
    }

    fn open_codec_host(&self, kind: CodecKind) -> CodecHost {
        let waker = self.media.waker.clone();
        match kind {
            CodecKind::VideoDecoder => {
                CodecHost::VideoDecoder(VideoDecoderQueue::new(self.active_media_decoder(), waker))
            }
            CodecKind::AudioDecoder => {
                CodecHost::AudioDecoder(AudioDecoderQueue::new(self.active_media_decoder(), waker))
            }
            CodecKind::VideoEncoder => {
                CodecHost::VideoEncoder(VideoEncoderHost::new(self.active_media_encoder(), waker))
            }
            CodecKind::AudioEncoder => {
                CodecHost::AudioEncoder(AudioEncoderHost::new(self.active_media_encoder(), waker))
            }
        }
    }

    fn parse_codec_config(
        &mut self,
        kind: CodecKind,
        config: &Value,
    ) -> Result<CodecConfig, ScriptError> {
        Ok(match kind {
            CodecKind::VideoDecoder => {
                CodecConfig::VideoDecoder(self.parse_video_decoder_config(config)?)
            }
            CodecKind::AudioDecoder => {
                CodecConfig::AudioDecoder(self.parse_audio_decoder_config(config)?)
            }
            CodecKind::VideoEncoder => {
                CodecConfig::VideoEncoder(self.parse_video_encoder_config(config)?)
            }
            CodecKind::AudioEncoder => {
                CodecConfig::AudioEncoder(self.parse_audio_encoder_config(config)?)
            }
        })
    }

    fn codec_work(
        &mut self,
        codec: &CodecState,
        source: &Value,
        options: &Value,
    ) -> Result<CodecWork, ScriptError> {
        match (codec.kind, wc_obj(source)) {
            (CodecKind::VideoDecoder, Some(WebCodecsObject::EncodedChunk(chunk)))
                if chunk.is_video =>
            {
                self.require_codec(codec, true)?;
                self.require_key(codec, &chunk)?;
                Ok(CodecWork::Chunk(chunk))
            }
            (CodecKind::AudioDecoder, Some(WebCodecsObject::EncodedChunk(chunk)))
                if !chunk.is_video =>
            {
                self.require_codec(codec, true)?;
                self.require_key(codec, &chunk)?;
                Ok(CodecWork::Chunk(chunk))
            }
            (CodecKind::VideoEncoder, Some(WebCodecsObject::VideoFrame(frame))) => {
                let key_frame =
                    !is_primitive(options) && self.get_property(options, "keyFrame")?.truthy();
                let frame = frame.inner.borrow();
                if frame.closed {
                    return Err(self.type_error("VideoFrame is closed"));
                }
                self.require_codec(codec, true)?;
                let bgra = match frame.format {
                    VideoPixelFormat::Rgba | VideoPixelFormat::Rgbx => rgba_to_bgra(&frame.pixels),
                    VideoPixelFormat::Bgra | VideoPixelFormat::Bgrx => frame.pixels.clone(),
                };
                Ok(CodecWork::Frame {
                    frame: HostVideoFrame {
                        time: frame.timestamp_us as f64 / 1_000_000.0,
                        width: frame.coded_width,
                        height: frame.coded_height,
                        bgra,
                        surface: None,
                    },
                    timestamp_us: frame.timestamp_us,
                    duration_us: frame.duration_us,
                    options: VideoEncodeOptions { key_frame },
                })
            }
            (CodecKind::AudioEncoder, Some(WebCodecsObject::AudioData(data))) => {
                let data = data.inner.borrow();
                if data.closed {
                    return Err(self.type_error("AudioData is closed"));
                }
                self.require_codec(codec, true)?;
                Ok(CodecWork::Samples(data.data.clone()))
            }
            (kind, _) => {
                let wanted = match kind {
                    CodecKind::VideoDecoder => "decode requires an EncodedVideoChunk",
                    CodecKind::AudioDecoder => "decode requires an EncodedAudioChunk",
                    CodecKind::VideoEncoder => "encode requires a VideoFrame",
                    CodecKind::AudioEncoder => "encode requires an AudioData",
                };
                Err(self.type_error(format!("{}.{wanted}", kind.name())))
            }
        }
    }

    fn require_key(
        &mut self,
        codec: &CodecState,
        chunk: &EncodedChunkState,
    ) -> Result<(), ScriptError> {
        if codec.needs_key.get() && chunk.kind != EncodedChunkKind::Key {
            return Err(self.throw_value(dom_exception(
                "DataError",
                "A key frame is required after configure() or flush()",
            )));
        }
        codec.needs_key.set(false);
        Ok(())
    }

    // the members a config is read for, as isConfigSupported hands them back
    fn codec_config_members(
        &mut self,
        kind: CodecKind,
        config: &Value,
    ) -> Result<Vec<(String, Value)>, ScriptError> {
        if is_primitive(config) {
            return Err(self.type_error(format!("{}: the config must be an object", kind.name())));
        }
        let mut members = Vec::new();
        for (name, member) in kind.config_members() {
            let value = self.get_property(config, name)?;
            let given = !matches!(value, Value::Undefined);
            let value = match *member {
                ConfigMember::Required if !given => {
                    return Err(self.type_error(format!("{}: {name} is required", kind.name())));
                }
                ConfigMember::Text(default) if !given => Value::String(default.into()),
                ConfigMember::OneOf(allowed) if !given => Value::String(allowed[0].into()),
                ConfigMember::Default(default) if !given => Value::Number(default),
                ConfigMember::Flag(Some(default)) if !given => Value::Bool(default),
                _ if !given => continue,
                ConfigMember::Required | ConfigMember::Size if *name != "codec" => {
                    let size = self.coerce_uint32(value)?;
                    if size == 0 {
                        return Err(
                            self.type_error(format!("{}: {name} must not be 0", kind.name()))
                        );
                    }
                    Value::Number(f64::from(size))
                }
                ConfigMember::Required | ConfigMember::Size | ConfigMember::Text(_) => {
                    let text = self.coerce_string(value)?;
                    if *name == "codec" && text.trim().is_empty() {
                        return Err(
                            self.type_error(format!("{}: codec must not be empty", kind.name()))
                        );
                    }
                    Value::String(text.into())
                }
                ConfigMember::OneOf(allowed) => {
                    let text = self.coerce_string(value)?;
                    if !allowed.contains(&&*text) {
                        return Err(self.type_error(format!(
                            "{}: '{text}' is not a valid {name}",
                            kind.name()
                        )));
                    }
                    Value::String(text.into())
                }
                ConfigMember::Number | ConfigMember::Default(_) => {
                    Value::Number(self.coerce_number(value)?)
                }
                ConfigMember::Flag(_) => Value::Bool(value.truthy()),
                ConfigMember::Echo => value,
            };
            members.push((name.to_string(), value));
        }
        let has = |wanted: &str| members.iter().any(|(name, _)| name == wanted);
        if has("codedWidth") != has("codedHeight") {
            return Err(self.type_error(format!(
                "{}: codedWidth and codedHeight go together",
                kind.name()
            )));
        }
        Ok(members)
    }

    fn codec_config_support(
        &mut self,
        kind: CodecKind,
        config: &Value,
    ) -> Result<Value, ScriptError> {
        let members = self.codec_config_members(kind, config)?;
        let supported = match self.parse_codec_config(kind, config)? {
            CodecConfig::VideoDecoder(config) => {
                self.active_media_decoder()
                    .is_video_config_supported(&config)
                    .supported
            }
            CodecConfig::AudioDecoder(config) => {
                self.active_media_decoder()
                    .is_audio_config_supported(&config)
                    .supported
            }
            CodecConfig::VideoEncoder(config) => {
                self.active_media_encoder()
                    .is_video_encoder_config_supported(&config)
                    .supported
            }
            CodecConfig::AudioEncoder(config) => {
                self.active_media_encoder()
                    .is_audio_encoder_config_supported(&config)
                    .supported
            }
        };
        Ok(plain_object([
            ("supported".to_string(), Value::Bool(supported)),
            ("config".to_string(), plain_object(members)),
        ]))
    }

    fn abort_flushes(&mut self, codec: &CodecState, name: &str, message: &str) {
        for promise in codec.abandon() {
            self.settle_promise(
                &promise,
                PromiseOutcome::Rejected(dom_exception(name, message)),
            );
        }
    }

    fn shut_codec(&mut self, codec: &CodecState, name: &str, message: &str) {
        codec.phase.set(DecoderQueueState::Closed);
        if let Some(host) = codec.host.take() {
            with_host!(&host, queue => queue.close());
        }
        self.abort_flushes(codec, name, message);
        self.media.codecs.remove(&codec.id);
    }

    pub(in crate::script) fn codec_wake(&self) -> Option<u64> {
        (!self.media.codecs.is_empty()).then_some(5)
    }

    pub(in crate::script) fn pump_codecs(&mut self) -> Result<(), ScriptError> {
        let busy: Vec<ObjectHandle> = self.media.codecs.values().cloned().collect();
        for object in busy {
            if let Some(WebCodecsObject::Codec(codec)) = wc_obj(&Value::Object(object)) {
                self.pump_codec(&codec)?;
            }
        }
        Ok(())
    }

    fn pump_codec(&mut self, codec: &CodecState) -> Result<(), ScriptError> {
        let generation = codec.generation.get();
        // the worker takes work off its queue together with storing what came of it, and marks a
        // flush done after its output, so whatever these reads see finished is in the drain
        let queued = codec.queue_size();
        let (finished, fault, outputs) = match codec.host.borrow().as_ref() {
            Some(host) => {
                let mut finished = Vec::new();
                codec.flushes.borrow_mut().retain(|(token, promise)| {
                    let done =
                        with_host!(host, queue => queue.wait_flush(*token, Duration::ZERO)).is_ok();
                    if done {
                        finished.push(promise.clone());
                    }
                    !done
                });
                let fault =
                    with_host!(host, queue => queue.take_error()).map(|message| CodecFault {
                        name: "EncodingError",
                        message,
                    });
                (finished, fault, host.drain())
            }
            None => (Vec::new(), None, Vec::new()),
        };
        if let Some(fault) = fault {
            codec.fault.borrow_mut().get_or_insert(fault);
        }
        codec.feed();
        if codec.queued.replace(queued) > queued || codec.dequeued.replace(false) {
            let event = self.new_event("Event", "dequeue".to_string(), false, false, false, true);
            self.dispatch(&event, ListenerTarget::Object(codec.id))?;
            self.drain_microtasks()?;
        }
        for output in outputs {
            if codec.generation.get() != generation {
                break;
            }
            let arguments = self.codec_output(output)?;
            self.call_codec_callback(&codec.output, arguments)?;
        }
        let outcome = if codec.generation.get() == generation {
            PromiseOutcome::Fulfilled(Value::Undefined)
        } else {
            PromiseOutcome::Rejected(dom_exception("AbortError", "The codec was reset or closed"))
        };
        for promise in finished {
            self.settle_promise(&promise, outcome.clone());
        }
        self.drain_microtasks()?;
        if codec.generation.get() == generation {
            let fault = codec.fault.take();
            if let Some(CodecFault { name, message }) = fault {
                self.shut_codec(codec, name, &message);
                self.call_codec_callback(&codec.error, vec![dom_exception(name, &message)])?;
            }
        }
        if codec.is_idle() {
            self.media.codecs.remove(&codec.id);
        }
        Ok(())
    }

    fn call_codec_callback(
        &mut self,
        callback: &Value,
        arguments: Vec<Value>,
    ) -> Result<(), ScriptError> {
        if let Err(error) = self.call_function(callback.clone(), Value::Undefined, arguments) {
            self.report_exception(error);
        }
        self.drain_microtasks()
    }

    // what the output callback gets
    fn codec_output(&mut self, output: CodecOutput) -> Result<Vec<Value>, ScriptError> {
        let interfaces = &self.intrinsics.webcodecs;
        let (prototype, class, meta) = match output {
            CodecOutput::Frame(decoded) => (
                &interfaces.video_frame,
                WebCodecsObject::VideoFrame(Rc::new(VideoFrameState {
                    inner: RefCell::new(VideoFrameInner {
                        closed: false,
                        format: VideoPixelFormat::Rgba,
                        coded_width: decoded.frame.width,
                        coded_height: decoded.frame.height,
                        display_width: decoded.frame.width,
                        display_height: decoded.frame.height,
                        timestamp_us: decoded.timestamp_us,
                        duration_us: decoded.duration_us,
                        pixels: bgra_to_rgba(&decoded.frame.bgra),
                    }),
                })),
                None,
            ),
            CodecOutput::Samples(data) => (
                &interfaces.audio_data,
                WebCodecsObject::AudioData(Rc::new(AudioDataState {
                    inner: RefCell::new(AudioDataInner {
                        closed: false,
                        data,
                    }),
                })),
                None,
            ),
            CodecOutput::Video(packet) => (
                &interfaces.encoded_video_chunk,
                WebCodecsObject::EncodedChunk(Rc::new(EncodedChunkState {
                    is_video: true,
                    kind: packet.chunk.kind,
                    timestamp_us: packet.chunk.timestamp_us,
                    duration_us: packet.chunk.duration_us,
                    data: packet.chunk.data,
                })),
                Some(packet.decoder_config.map(|config| {
                    let mut entries =
                        vec![("codec".to_string(), Value::String(config.codec.into()))];
                    for (name, size) in [
                        ("codedWidth", config.coded_width),
                        ("codedHeight", config.coded_height),
                    ] {
                        entries.extend(
                            size.map(|size| (name.to_string(), Value::Number(f64::from(size)))),
                        );
                    }
                    (entries, config.description)
                })),
            ),
            CodecOutput::Audio(packet) => (
                &interfaces.encoded_audio_chunk,
                WebCodecsObject::EncodedChunk(Rc::new(EncodedChunkState {
                    is_video: false,
                    kind: packet.chunk.kind,
                    timestamp_us: packet.chunk.timestamp_us,
                    duration_us: packet.chunk.duration_us,
                    data: packet.chunk.data,
                })),
                Some(packet.decoder_config.map(|config| {
                    let entries = vec![
                        ("codec".to_string(), Value::String(config.codec.into())),
                        (
                            "sampleRate".to_string(),
                            Value::Number(f64::from(config.sample_rate)),
                        ),
                        (
                            "numberOfChannels".to_string(),
                            Value::Number(f64::from(config.number_of_channels)),
                        ),
                    ];
                    (entries, config.description)
                })),
            ),
        };
        let object = self.new_wc_object(prototype.clone(), class, None)?;
        let mut arguments = vec![Value::Object(object)];
        if let Some(config) = meta {
            arguments.push(plain_object(config.map(|(mut entries, description)| {
                entries.extend(description.map(|bytes| {
                    (
                        "description".to_string(),
                        Value::Bytes(Rc::new(RefCell::new(ByteBuffer::from(bytes.to_vec())))),
                    )
                }));
                ("decoderConfig".to_string(), plain_object(entries))
            })));
        }
        Ok(arguments)
    }
}
