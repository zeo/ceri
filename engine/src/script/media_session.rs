use super::object::{JsObject, ObjectClass, ObjectHandle, new_object};
use super::operations::{is_callable, is_primitive};
use super::*;
use crate::navigation::{MediaCommand, MediaControls, MediaPanel, MediaStatus};
use std::sync::mpsc::{Receiver, channel};

// a shorter sound is an effect, which the system's controls are not for
const SHORTEST: f64 = 5.0;
// how far a button moves a page that has no handler for it
const SKIP: f64 = 10.0;
// how often the system hears the position while it moves as expected
const POSITION_INTERVAL: u64 = 5_000;

const ACTIONS: [&str; 15] = [
    "play",
    "pause",
    "seekbackward",
    "seekforward",
    "seekto",
    "previoustrack",
    "nexttrack",
    "skipad",
    "stop",
    "togglemicrophone",
    "togglecamera",
    "hangup",
    "previousslide",
    "nextslide",
    "enterpictureinpicture",
];

#[derive(Clone, Copy)]
pub(super) enum SessionMember {
    Metadata,
    SetMetadata,
    PlaybackState,
    SetPlaybackState,
    SetActionHandler,
    SetPositionState,
    SetActive(&'static str),
    Text(usize),
    SetText(usize),
    Artwork,
    SetArtwork,
    ChapterInfo,
}

pub(super) const TEXTS: [&str; 3] = ["title", "artist", "album"];

pub(super) struct Metadata {
    texts: RefCell<[String; 3]>,
    artwork: RefCell<Value>,
    chapters: Value,
}

impl Metadata {
    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        tracer.trace_value(&self.artwork.borrow());
        tracer.trace_value(&self.chapters);
    }
}

// what a media element is doing, as the system's controls show it
pub(super) struct MediaMoment {
    pub(super) playing: bool,
    pub(super) duration: f64,
    pub(super) position: f64,
    pub(super) rate: f64,
}

struct Position {
    duration: f64,
    position: f64,
    rate: f64,
    since: u64,
}

struct Shown {
    panel: Box<dyn MediaPanel>,
    commands: Receiver<MediaCommand>,
    status: Option<(MediaStatus, u64)>,
}

#[derive(Default)]
pub(super) struct MediaSession {
    host: Option<Rc<dyn MediaControls>>,
    metadata: Option<ObjectHandle>,
    playback_state: &'static str,
    handlers: Vec<(&'static str, Value)>,
    position: Option<Position>,
    // the media elements that were heard, in the order they started
    heard: Vec<NodeId>,
    // the address of the artwork last looked up, and its picture as a png
    artwork: Option<(String, Option<Arc<[u8]>>)>,
    shown: Option<Shown>,
}

impl MediaSession {
    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        if let Some(metadata) = &self.metadata {
            tracer.mark_object(metadata.clone());
        }
        for (_, handler) in &self.handlers {
            tracer.trace_value(handler);
        }
    }

    fn handler(&self, action: &str) -> Option<Value> {
        self.handlers
            .iter()
            .find(|(name, _)| *name == action)
            .map(|(_, handler)| handler.clone())
    }
}

fn metadata_of(value: &Value) -> Option<Rc<Metadata>> {
    match value.resolve() {
        Value::Object(object) => match &object.borrow().class {
            ObjectClass::MediaMetadata(metadata) => Some(metadata.clone()),
            _ => None,
        },
        _ => None,
    }
}

impl ScriptRuntime {
    pub(crate) fn set_media_controls(&mut self, host: Option<Rc<dyn MediaControls>>) {
        self.media_session.host = host;
    }

    pub(super) fn call_media_session(
        &mut self,
        member: SessionMember,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        if let SessionMember::Text(_)
        | SessionMember::SetText(_)
        | SessionMember::Artwork
        | SessionMember::SetArtwork
        | SessionMember::ChapterInfo = member
        {
            let Some(metadata) = metadata_of(this) else {
                return Err(self.type_error("Illegal invocation"));
            };
            match member {
                SessionMember::Text(index) => {
                    return Ok(Value::String(
                        metadata.texts.borrow()[index].as_str().into(),
                    ));
                }
                SessionMember::Artwork => return Ok(metadata.artwork.borrow().clone()),
                SessionMember::ChapterInfo => return Ok(metadata.chapters.clone()),
                SessionMember::SetText(index) => {
                    let text = self.coerce_string(first)?;
                    metadata.texts.borrow_mut()[index] = text;
                }
                _ => {
                    let images = self.read_artwork(
                        first,
                        "Failed to set the 'artwork' property on 'MediaMetadata': ",
                    )?;
                    metadata.artwork.replace(self.artwork_list(images));
                }
            }
            return Ok(Value::Undefined);
        }
        let genuine = matches!(this.resolve(), Value::Object(object)
            if self.is_any_realms(&object, |realm| Some(&realm.navigator_apis.media_session)));
        if !genuine {
            return Err(self.type_error("Illegal invocation"));
        }
        match member {
            SessionMember::Metadata => {
                return Ok(self
                    .media_session
                    .metadata
                    .clone()
                    .map_or(Value::Null, Value::Object));
            }
            SessionMember::PlaybackState => {
                let state = match self.media_session.playback_state {
                    "" => "none",
                    state => state,
                };
                return Ok(Value::String(state.into()));
            }
            SessionMember::SetMetadata => {
                self.media_session.metadata = match first.resolve() {
                    Value::Undefined | Value::Null => None,
                    Value::Object(object) if metadata_of(&first).is_some() => Some(object),
                    _ => {
                        return Err(self.type_error(
                            "Failed to set the 'metadata' property on 'MediaSession': Failed to convert value to 'MediaMetadata'.",
                        ));
                    }
                };
            }
            SessionMember::SetPlaybackState => {
                let state = self.coerce_string(first)?;
                if let Some(state) = ["none", "paused", "playing"]
                    .into_iter()
                    .find(|known| *known == state)
                {
                    self.media_session.playback_state = state;
                }
            }
            SessionMember::SetActive(name) => {
                if arguments.is_empty() {
                    return Err(self.type_error(format!(
                        "Failed to execute '{name}' on 'MediaSession': 1 argument required, but only 0 present."
                    )));
                }
            }
            SessionMember::SetActionHandler => self.set_media_handler(arguments)?,
            _ => self.set_media_position(&first)?,
        }
        Ok(Value::Undefined)
    }

    fn set_media_handler(&mut self, arguments: &[Value]) -> Result<(), ScriptError> {
        const FAILED: &str = "Failed to execute 'setActionHandler' on 'MediaSession': ";
        let [action, handler, ..] = arguments else {
            return Err(self.type_error(format!(
                "{FAILED}2 arguments required, but only {} present.",
                arguments.len()
            )));
        };
        let action = self.coerce_string(action.clone())?;
        let Some(action) = ACTIONS.into_iter().find(|known| *known == action) else {
            return Err(self.type_error(format!(
                "{FAILED}The provided value '{action}' is not a valid enum value of type MediaSessionAction."
            )));
        };
        let handler = match handler {
            Value::Undefined | Value::Null => None,
            handler if is_callable(handler) => Some(handler.clone()),
            _ => {
                return Err(
                    self.type_error(format!("{FAILED}parameter 2 is not of type 'Function'."))
                );
            }
        };
        self.media_session
            .handlers
            .retain(|(name, _)| *name != action);
        if let Some(handler) = handler {
            self.media_session.handlers.push((action, handler));
        }
        Ok(())
    }

    fn set_media_position(&mut self, state: &Value) -> Result<(), ScriptError> {
        const FAILED: &str = "Failed to execute 'setPositionState' on 'MediaSession': ";
        let mut read = [None; 3];
        if !matches!(state, Value::Undefined | Value::Null) {
            if is_primitive(state) {
                return Err(self.type_error(format!(
                    "{FAILED}The provided value is not of type 'MediaPositionState'."
                )));
            }
            for (slot, name) in read
                .iter_mut()
                .zip(["duration", "playbackRate", "position"])
            {
                let value = self.get_property(state, name)?;
                if matches!(value, Value::Undefined) {
                    continue;
                }
                let number = self.coerce_number(value)?;
                if name != "duration" && !number.is_finite() {
                    return Err(self.type_error(format!(
                        "{FAILED}Failed to read the '{name}' property from 'MediaPositionState': The provided double value is non-finite."
                    )));
                }
                *slot = Some(number);
            }
        }
        let [duration, rate, position] = read;
        if read == [None; 3] {
            self.media_session.position = None;
            return Ok(());
        }
        let (rate, position) = (rate.unwrap_or(1.0), position.unwrap_or(0.0));
        let problem = match duration {
            None => "The duration must be provided.",
            Some(duration) if duration.is_nan() => "The provided duration cannot be NaN.",
            Some(duration) if duration < 0.0 => "The provided duration cannot be less than zero.",
            _ if position < 0.0 => "The provided position cannot be less than zero.",
            Some(duration) if position > duration => {
                "The provided position cannot be greater than the duration."
            }
            _ if rate == 0.0 => "The provided playbackRate cannot be equal to zero.",
            Some(duration) => {
                self.media_session.position = Some(Position {
                    duration,
                    position,
                    rate,
                    since: self.clock,
                });
                return Ok(());
            }
        };
        Err(self.type_error(format!("{FAILED}{problem}")))
    }

    pub(super) fn construct_media_metadata(
        &mut self,
        arguments: &[Value],
        new_target: &Value,
    ) -> Result<Value, ScriptError> {
        const FAILED: &str = "Failed to construct 'MediaMetadata': ";
        let init = arguments.first().cloned().unwrap_or(Value::Undefined);
        let mut texts = <[String; 3]>::default();
        let mut artwork = Vec::new();
        if !matches!(init, Value::Undefined | Value::Null) {
            if is_primitive(&init) {
                return Err(self.type_error(format!(
                    "{FAILED}The provided value is not of type 'MediaMetadataInit'."
                )));
            }
            for name in ["album", "artist", "artwork", "chapterInfo", "title"] {
                let value = self.get_property(&init, name)?;
                if matches!(value, Value::Undefined) {
                    continue;
                }
                if name == "artwork" {
                    artwork = self.read_artwork(
                        value,
                        &format!(
                            "{FAILED}Failed to read the 'artwork' property from 'MediaMetadataInit': "
                        ),
                    )?;
                } else if let Some(index) = TEXTS.iter().position(|text| *text == name) {
                    texts[index] = self.coerce_string(value)?;
                }
            }
        }
        let artwork = self.artwork_list(artwork);
        let prototype = match new_target {
            Value::Object(_) => self.prototype_from_constructor(new_target)?,
            _ => self.intrinsics.navigator_apis.media_metadata.clone(),
        };
        Ok(Value::Object(new_object(JsObject::with_prototype(
            Some(prototype),
            ObjectClass::MediaMetadata(Rc::new(Metadata {
                texts: RefCell::new(texts),
                artwork: RefCell::new(artwork),
                chapters: Self::frozen_array(Vec::new()),
            })),
        ))))
    }

    // the sizes, address and type of each picture
    fn read_artwork(
        &mut self,
        value: Value,
        failed: &str,
    ) -> Result<Vec<[String; 3]>, ScriptError> {
        if is_primitive(&value) {
            return Err(self.type_error(format!(
                "{failed}The provided value cannot be converted to a sequence."
            )));
        }
        let mut images = Vec::new();
        for item in self.iterate_to_vec(value)? {
            if is_primitive(&item) && !matches!(item, Value::Undefined | Value::Null) {
                return Err(self.type_error(format!(
                    "{failed}The provided value is not of type 'MediaImage'."
                )));
            }
            let mut read = [const { String::new() }; 3];
            for (slot, name) in read.iter_mut().zip(["sizes", "src", "type"]) {
                let value = match is_primitive(&item) {
                    true => Value::Undefined,
                    false => self.get_property(&item, name)?,
                };
                if !matches!(value, Value::Undefined) {
                    *slot = self.coerce_string(value)?;
                } else if name == "src" {
                    return Err(self.type_error(format!(
                        "{failed}Failed to read the 'src' property from 'MediaImage': Required member is undefined."
                    )));
                }
            }
            let [sizes, src, kind] = read;
            let Some(address) = self.resolve_document_url(&src) else {
                // a constructor's complaint about an address leaves out the property's name
                let failed = failed.split_inclusive("': ").next().unwrap_or(failed);
                return Err(
                    self.type_error(format!("{failed}'{src}' can't be resolved to a valid URL."))
                );
            };
            images.push([sizes, address.to_string(), kind]);
        }
        Ok(images)
    }

    fn artwork_list(&mut self, images: Vec<[String; 3]>) -> Value {
        let images = images
            .into_iter()
            .map(|image| {
                let entries = ["sizes", "src", "type"].into_iter().zip(image);
                let object = self.object_from_entries(
                    entries
                        .map(|(name, text)| (name.to_string(), Value::String(text.into())))
                        .collect(),
                );
                if let Value::Object(object) = &object {
                    object.borrow_mut().freeze(false);
                }
                object
            })
            .collect();
        Self::frozen_array(images)
    }

    // tells the system what plays, and does what it was asked to with its buttons
    pub(super) fn pump_media_session(&mut self) -> Result<(), ScriptError> {
        let Some(host) = self.media_session.host.clone() else {
            return Ok(());
        };
        for node in self.audible_media() {
            if !self.media_session.heard.contains(&node) {
                self.media_session.heard.push(node);
            }
        }
        let mut heard = std::mem::take(&mut self.media_session.heard);
        heard.retain(|node| self.media_moment(*node).is_some());
        self.media_session.heard = heard;
        if self.media_session.heard.is_empty() {
            self.media_session.shown = None;
            return Ok(());
        }
        if self.media_session.shown.is_none() {
            let (sender, commands) = channel();
            let waker = self.socket_waker();
            let report = Arc::new(move |command| {
                let _ = sender.send(command);
                if let Some(waker) = &waker {
                    waker();
                }
            });
            match host.open(report) {
                Ok(panel) => {
                    self.media_session.shown = Some(Shown {
                        panel,
                        commands,
                        status: None,
                    });
                }
                Err(error) => {
                    eprintln!("ceri: the system's media controls are not available: {error}");
                    self.media_session.host = None;
                    return Ok(());
                }
            }
        }
        while let Some(command) = self
            .media_session
            .shown
            .as_ref()
            .and_then(|shown| shown.commands.try_recv().ok())
        {
            self.obey_media_command(command)?;
        }
        self.show_media_status();
        Ok(())
    }

    fn show_media_status(&mut self) {
        let now = self.clock;
        let status = self.media_status();
        let Some(shown) = &mut self.media_session.shown else {
            return;
        };
        if let Some((last, at)) = &shown.status {
            let passed = now.saturating_sub(*at);
            let expected = match last.playing {
                true => last.position + passed as f64 / 1000.0 * last.rate,
                false => last.position,
            };
            let unmoved = (status.position - expected).abs() < 0.5
                && (!status.playing || passed < POSITION_INTERVAL);
            let same = MediaStatus {
                position: last.position,
                ..status.clone()
            } == *last;
            if unmoved && same {
                return;
            }
        }
        shown.panel.show(&status);
        shown.status = Some((status, now));
    }

    fn media_status(&mut self) -> MediaStatus {
        let moments: Vec<MediaMoment> = self
            .media_session
            .heard
            .iter()
            .filter_map(|node| self.media_moment(*node))
            .collect();
        let sounding = moments.iter().any(|moment| moment.playing);
        let playing = sounding || self.media_session.playback_state == "playing";
        let (duration, position, rate) = match &self.media_session.position {
            Some(given) => {
                let passed = match playing {
                    true => self.clock.saturating_sub(given.since) as f64 / 1000.0 * given.rate,
                    false => 0.0,
                };
                let position = (given.position + passed).clamp(0.0, given.duration);
                (given.duration, position, given.rate)
            }
            None => moments
                .iter()
                .rev()
                .find(|moment| moment.playing)
                .or(moments.last())
                .map_or((f64::NAN, 0.0, 1.0), |moment| {
                    (moment.duration, moment.position, moment.rate)
                }),
        };
        let metadata = self
            .media_session
            .metadata
            .clone()
            .and_then(|metadata| metadata_of(&Value::Object(metadata)));
        let [mut title, artist, album] = metadata
            .as_ref()
            .map(|metadata| metadata.texts.borrow().clone())
            .unwrap_or_default();
        if title.is_empty() {
            title = self
                .document
                .borrow()
                .title()
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| {
                    let address = self.location.borrow().to_string();
                    let host = crate::weburl::Url::parse(&address, None)
                        .map(|url| url.hostname().to_string());
                    host.unwrap_or(address)
                });
        }
        let artwork = metadata.and_then(|metadata| self.metadata_artwork(&metadata));
        MediaStatus {
            title,
            artist,
            album,
            artwork,
            playing,
            duration,
            position,
            rate,
            next: self.media_session.handler("nexttrack").is_some(),
            previous: self.media_session.handler("previoustrack").is_some(),
        }
    }

    fn metadata_artwork(&mut self, metadata: &Metadata) -> Option<Arc<[u8]>> {
        let list = metadata.artwork.borrow().clone();
        let Value::Array(array) = &list else {
            return None;
        };
        let images = array.borrow().to_vec();
        let mut best: Option<(u32, String)> = None;
        for image in images {
            let (Ok(Value::String(sizes)), Ok(Value::String(src))) = (
                self.get_property(&image, "sizes"),
                self.get_property(&image, "src"),
            ) else {
                continue;
            };
            let width = sizes
                .to_string()
                .split_ascii_whitespace()
                .filter_map(|size| size.split(['x', 'X']).next()?.parse().ok())
                .max()
                .unwrap_or(0);
            if best.as_ref().is_none_or(|(widest, _)| width > *widest) {
                best = Some((width, src.to_string()));
            }
        }
        let (_, address) = best?;
        if let Some((held, picture)) = &self.media_session.artwork
            && *held == address
        {
            return picture.clone();
        }
        let root = self.document.borrow().root();
        let picture = self.decoded_image(root, &address, false).map(|image| {
            let pixels: Vec<u8> = image
                .pixels
                .iter()
                .flat_map(|color| [color.red, color.green, color.blue, color.alpha])
                .collect();
            Arc::from(crate::png::encode_png(
                image.width,
                image.height,
                4,
                &pixels,
            ))
        });
        self.media_session.artwork = Some((address, picture.clone()));
        picture
    }

    fn obey_media_command(&mut self, command: MediaCommand) -> Result<(), ScriptError> {
        let action = match command {
            MediaCommand::Play => "play",
            MediaCommand::Pause => "pause",
            MediaCommand::Stop => "stop",
            MediaCommand::Next => "nexttrack",
            MediaCommand::Previous => "previoustrack",
            MediaCommand::SeekBackward => "seekbackward",
            MediaCommand::SeekForward => "seekforward",
            MediaCommand::SeekTo(_) => "seekto",
        };
        if let Some(handler) = self.media_session.handler(action) {
            let mut details = vec![("action".to_string(), Value::String(action.into()))];
            if let MediaCommand::SeekTo(time) = command {
                details.push(("seekTime".to_string(), Value::Number(time)));
            }
            let details = self.object_from_entries(details);
            if let Err(error) = self.call_function(handler, Value::Undefined, vec![details]) {
                self.report_exception(error);
            }
            return self.drain_microtasks();
        }
        for node in self.media_session.heard.clone() {
            let Some(moment) = self.media_moment(node) else {
                continue;
            };
            match command {
                MediaCommand::Play => self.steer_media(node, true),
                MediaCommand::Pause | MediaCommand::Stop => self.steer_media(node, false),
                MediaCommand::SeekBackward => self.move_media(node, moment.position - SKIP),
                MediaCommand::SeekForward => self.move_media(node, moment.position + SKIP),
                MediaCommand::SeekTo(time) => self.move_media(node, time),
                MediaCommand::Next | MediaCommand::Previous => {}
            }
        }
        self.drain_microtasks()
    }

    pub(super) fn is_long_media(duration: f64) -> bool {
        duration.is_nan() || duration > SHORTEST
    }
}

#[cfg(all(test, feature = "media"))]
mod tests {
    use super::*;
    use crate::navigation::{Browser, MediaReport, ResourceBundle};

    #[derive(Default)]
    struct System {
        report: RefCell<Option<MediaReport>>,
        shown: Rc<RefCell<Vec<MediaStatus>>>,
        open: Rc<Cell<bool>>,
    }

    struct Panel(Rc<RefCell<Vec<MediaStatus>>>, Rc<Cell<bool>>);

    impl MediaPanel for Panel {
        fn show(&self, status: &MediaStatus) {
            self.0.borrow_mut().push(status.clone());
        }
    }

    impl Drop for Panel {
        fn drop(&mut self) {
            self.1.set(false);
        }
    }

    impl MediaControls for System {
        fn open(&self, report: MediaReport) -> Result<Box<dyn MediaPanel>, String> {
            self.report.replace(Some(report));
            self.open.set(true);
            Ok(Box::new(Panel(self.shown.clone(), self.open.clone())))
        }
    }

    fn page() -> ScriptRuntime {
        let document = Rc::new(RefCell::new(
            crate::dom::Document::parse("<title>Radio</title>").unwrap(),
        ));
        ScriptRuntime::new(document)
    }

    #[test]
    fn media_session_checks_what_a_page_gives_it() {
        let mut runtime = page();
        let result = runtime.evaluate_script(
            "const s = navigator.mediaSession, log = [];
            const t = f => { try { log.push(String(f())); } catch (e) { log.push(e.name + ' ' + e.message); } };
            const m = new MediaMetadata({ title: 'T', artwork: [{ src: 'https://a.example/a.png', sizes: '96x96' }] });
            t(() => [s.metadata, s.playbackState, m.title, m.artist, JSON.stringify(m.artwork), Object.isFrozen(m.artwork[0])].join());
            t(() => { s.metadata = m; return s.metadata === m; });
            t(() => { s.metadata = {}; });
            t(() => { s.playbackState = 'bad'; s.playbackState = 'paused'; return s.playbackState; });
            t(() => MediaMetadata());
            t(() => new MediaSession());
            t(() => new MediaMetadata({ artwork: [{ src: 'http://[bad' }] }));
            t(() => new MediaMetadata({ artwork: [{}] }));
            t(() => s.setActionHandler('bad', null));
            t(() => s.setActionHandler('play', 5));
            t(() => s.setPositionState({ position: 1 }));
            t(() => s.setPositionState({ duration: 10, position: 11 }));
            t(() => s.setPositionState({ duration: 10, playbackRate: 0 }));
            t(() => s.setPositionState({ duration: 10, position: 1 / 0 }));
            log.join('\\n')",
        );
        assert_eq!(
            result
                .as_deref()
                .unwrap_or("threw")
                .split('\n')
                .collect::<Vec<_>>(),
            [
                ",none,T,,[{\"sizes\":\"96x96\",\"src\":\"https://a.example/a.png\",\"type\":\"\"}],true",
                "true",
                "TypeError Failed to set the 'metadata' property on 'MediaSession': Failed to convert value to 'MediaMetadata'.",
                "paused",
                "TypeError Failed to construct 'MediaMetadata': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
                "TypeError Failed to construct 'MediaSession': Illegal constructor",
                "TypeError Failed to construct 'MediaMetadata': 'http://[bad' can't be resolved to a valid URL.",
                "TypeError Failed to construct 'MediaMetadata': Failed to read the 'artwork' property from 'MediaMetadataInit': Failed to read the 'src' property from 'MediaImage': Required member is undefined.",
                "TypeError Failed to execute 'setActionHandler' on 'MediaSession': The provided value 'bad' is not a valid enum value of type MediaSessionAction.",
                "TypeError Failed to execute 'setActionHandler' on 'MediaSession': parameter 2 is not of type 'Function'.",
                "TypeError Failed to execute 'setPositionState' on 'MediaSession': The duration must be provided.",
                "TypeError Failed to execute 'setPositionState' on 'MediaSession': The provided position cannot be greater than the duration.",
                "TypeError Failed to execute 'setPositionState' on 'MediaSession': The provided playbackRate cannot be equal to zero.",
                "TypeError Failed to execute 'setPositionState' on 'MediaSession': Failed to read the 'position' property from 'MediaPositionState': The provided double value is non-finite.",
            ]
        );
    }

    fn silent_wave(seconds: usize) -> Vec<u8> {
        let mut wave = crate::video::MediaSource::wav_muxer(8_000, 1, false).unwrap();
        wave.write_interleaved_f32(&vec![0.0; 8_000 * seconds])
            .unwrap();
        wave.finish().unwrap()
    }

    #[test]
    fn the_system_shows_what_plays_and_its_buttons_reach_the_page() {
        let system = Rc::new(System::default());
        let mut bundle = ResourceBundle::default();
        let html = "<title>Radio</title><audio id=long src=long.wav></audio><audio id=short src=short.wav></audio>
            <script>
            var log = [];
            navigator.mediaSession.setActionHandler('nexttrack', d => log.push(d.action));
            navigator.mediaSession.setActionHandler('seekto', d => log.push(d.action + d.seekTime));
            </script>";
        bundle
            .insert("/index.html", "text/html", html.as_bytes().to_vec())
            .unwrap();
        bundle
            .insert("/long.wav", "audio/wav", silent_wave(20))
            .unwrap();
        bundle
            .insert("/short.wav", "audio/wav", silent_wave(1))
            .unwrap();
        let mut browser = Browser::new(bundle).with_media_controls(system.clone());
        browser
            .navigate("https://app.ceri.invalid/index.html")
            .unwrap();
        let settle = |browser: &mut Browser, until: &str| {
            for _ in 0..400 {
                browser.pump().unwrap();
                browser.advance_time(16).unwrap();
                if browser.evaluate_script(until).as_deref() == Ok("true") {
                    browser.advance_time(16).unwrap();
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            panic!("never came true: {until}");
        };
        browser.evaluate_script("short.play(); 0").unwrap();
        settle(&mut browser, "short.currentTime > 0");
        assert!(!system.open.get(), "an effect shows no controls");

        browser.evaluate_script("long.play(); 0").unwrap();
        settle(&mut browser, "long.currentTime > 0");
        let status = system.shown.borrow().last().cloned().unwrap();
        assert_eq!((status.title.as_str(), status.playing), ("Radio", true));
        assert_eq!(
            (status.duration, status.next, status.previous),
            (20.0, true, false)
        );

        browser
            .evaluate_script(
                "navigator.mediaSession.metadata = new MediaMetadata({ title: 'Song', artist: 'Band' }); 0",
            )
            .unwrap();
        let press = |command| system.report.borrow().as_ref().unwrap()(command);
        press(MediaCommand::Next);
        press(MediaCommand::SeekTo(7.0));
        press(MediaCommand::Pause);
        settle(&mut browser, "long.paused");
        let status = system.shown.borrow().last().cloned().unwrap();
        assert_eq!(
            (status.title.as_str(), status.artist.as_str()),
            ("Song", "Band")
        );
        assert!(!status.playing);
        assert_eq!(
            browser.evaluate_script("log.join()").as_deref(),
            Ok("nexttrack,seekto7")
        );

        press(MediaCommand::SeekForward);
        settle(&mut browser, "long.currentTime >= 10");
        press(MediaCommand::Play);
        settle(&mut browser, "!long.paused");
        browser
            .evaluate_script("long.removeAttribute('src'); long.load(); 0")
            .unwrap();
        settle(&mut browser, "long.networkState === 0");
        assert!(!system.open.get(), "nothing is left to control");
    }
}
