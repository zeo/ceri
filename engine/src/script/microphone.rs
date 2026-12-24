// getUserMedia and enumerateDevices over the host's microphones, for a page whose app grants
// it microphone:capture

use super::operations::{is_primitive, plain_object};
use super::*;
use crate::bridge::Waker;
use crate::{MicrophoneError, MicrophoneInfo, MicrophoneInput, MicrophoneSound, Microphones};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

pub(super) const CONSTRAINTS: &[&str] = &[
    "autoGainControl",
    "channelCount",
    "deviceId",
    "echoCancellation",
    "noiseSuppression",
    "sampleRate",
];
const CAPTURE: &str = "microphone:capture";
// what the system's own processing would do, which ceri never asks of it
const PROCESSING: [&str; 3] = ["autoGainControl", "echoCancellation", "noiseSuppression"];

#[derive(Default)]
pub(super) struct MicrophoneState {
    host: Option<Arc<dyn Microphones>>,
    listing: Vec<(Receiver<Vec<MicrophoneInfo>>, PromiseHandle)>,
    opening: Vec<(Receiver<Opening>, PromiseHandle, String)>,
}

impl MicrophoneState {
    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        for (_, promise) in &self.listing {
            tracer.trace_promise(promise);
        }
        for (_, promise, _) in &self.opening {
            tracer.trace_promise(promise);
        }
    }
}

enum Refusal {
    Device(MicrophoneError),
    Constraint(&'static str),
}

type Opening = Result<Opened, Refusal>;

struct Opened {
    info: MicrophoneInfo,
    // the page named the default device rather than this one
    default: bool,
    input: Box<dyn MicrophoneInput>,
    sound: MicrophoneSound,
}

// what a track says of its microphone, open until the last track of it stops
#[derive(Clone)]
pub(super) struct Microphone {
    device: String,
    group: String,
    rate: u32,
    channels: u32,
    input: Option<Rc<dyn MicrophoneInput>>,
    sound: MicrophoneSound,
    // the constraints last applied, as JSON
    constraints: String,
}

impl Microphone {
    pub(super) fn close(&mut self) {
        self.input = None;
    }

    pub(super) fn is_lost(&self) -> bool {
        self.sound.is_lost()
    }
}

#[derive(Default)]
struct Wanted {
    devices: Vec<String>,
    exact_device: bool,
    rate: Span,
    channels: Span,
    mono: bool,
    processing: Option<&'static str>,
}

#[derive(Clone, Copy, Default)]
struct Span {
    least: Option<f64>,
    most: Option<f64>,
}

impl Span {
    fn holds(self, value: u32) -> bool {
        let value = f64::from(value);
        self.least.is_none_or(|least| value >= least) && self.most.is_none_or(|most| value <= most)
    }
}

impl Wanted {
    // the entry the page asked for, and whether it is the default one
    fn choose(
        &self,
        origin: &str,
        found: Vec<MicrophoneInfo>,
    ) -> Result<(MicrophoneInfo, bool), Refusal> {
        for wanted in &self.devices {
            if wanted == "default" {
                break;
            }
            if let Some(info) = found
                .iter()
                .find(|info| hashed(origin, &info.id) == *wanted)
            {
                return Ok((info.clone(), false));
            }
        }
        if found.is_empty() {
            return Err(Refusal::Device(MicrophoneError::Missing));
        }
        if self.exact_device && !self.devices.iter().any(|wanted| wanted == "default") {
            return Err(Refusal::Constraint("deviceId"));
        }
        Ok((found.into_iter().next().expect("one was found"), true))
    }

    fn unmet(&self, rate: u32, channels: u32) -> Option<&'static str> {
        if !self.rate.holds(rate) {
            Some("sampleRate")
        } else if !self.channels.holds(channels) {
            Some("channelCount")
        } else {
            self.processing
        }
    }
}

// a device's id as one origin sees it, so two sites cannot match a user by it
fn hashed(origin: &str, id: &str) -> String {
    sha256_digest(format!("{origin}\n{id}").as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn open(
    host: &dyn Microphones,
    wanted: &Wanted,
    origin: &str,
    waker: Option<Waker>,
) -> Result<Opened, Refusal> {
    let channels = if wanted.mono { 1 } else { 2 };
    if !wanted.channels.holds(channels) {
        return Err(Refusal::Constraint("channelCount"));
    }
    if let Some(name) = wanted.processing {
        return Err(Refusal::Constraint(name));
    }
    let (info, default) = wanted.choose(origin, host.list())?;
    let sound = MicrophoneSound::new(wanted.mono, waker);
    let input = host
        .open(&info.id, sound.clone())
        .map_err(Refusal::Device)?;
    if let Some(name) = wanted.unmet(input.sample_rate(), channels) {
        return Err(Refusal::Constraint(name));
    }
    Ok(Opened {
        info,
        default,
        input,
        sound,
    })
}

// runs on a thread of its own and wakes the page for the answer
fn ask<T: Send + 'static>(
    waker: Option<Waker>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Receiver<T> {
    let (answer, answered) = channel();
    // a thread that cannot start drops the sender, which reads as a failure
    let _ = std::thread::Builder::new()
        .name("ceri-microphone".to_string())
        .spawn(move || {
            let _ = answer.send(work());
            if let Some(waker) = waker {
                waker();
            }
        });
    answered
}

impl ScriptRuntime {
    pub(crate) fn set_microphones(&mut self, host: Option<Arc<dyn Microphones>>) {
        self.microphones.host = host;
    }

    // as for notices, the app's capabilities decide rather than a prompt
    pub(super) fn microphone_permission(&self) -> &'static str {
        match &self.bridge {
            Some(state) if self.microphones.host.is_some() && state.permits(CAPTURE) => "granted",
            _ => "denied",
        }
    }

    fn allowed_microphones(&self) -> Option<Arc<dyn Microphones>> {
        (self.microphone_permission() == "granted")
            .then(|| self.microphones.host.clone())
            .flatten()
    }

    pub(super) fn list_microphones(&mut self) -> Option<PromiseHandle> {
        let host = self.allowed_microphones()?;
        let promise = Self::pending_promise();
        let answered = ask(self.socket_waker(), move || host.list());
        self.microphones.listing.push((answered, promise.clone()));
        Some(promise)
    }

    // None where the page may not record
    pub(super) fn open_microphone(
        &mut self,
        audio: &Value,
    ) -> Result<Option<PromiseHandle>, ScriptError> {
        let wanted = self.read_wanted(audio)?;
        let constraints = self.constraint_text(audio)?;
        let Some(host) = self.allowed_microphones() else {
            return Ok(None);
        };
        let promise = Self::pending_promise();
        let waker = self.socket_waker();
        let lost = waker.clone();
        let origin = self.microphone_origin();
        let answered = ask(waker, move || open(&*host, &wanted, &origin, lost));
        self.microphones
            .opening
            .push((answered, promise.clone(), constraints));
        Ok(Some(promise))
    }

    fn microphone_origin(&self) -> String {
        self.location.borrow().origin().to_string()
    }

    fn constraint_text(&mut self, constraints: &Value) -> Result<String, ScriptError> {
        if is_primitive(constraints) {
            return Ok("{}".to_string());
        }
        self.json_text(constraints)
    }

    fn read_span(
        &mut self,
        constraints: &Value,
        name: &str,
    ) -> Result<(Span, Option<f64>), ScriptError> {
        let mut span = Span::default();
        let value = self.get_property(constraints, name)?;
        if matches!(value, Value::Undefined) {
            return Ok((span, None));
        }
        if is_primitive(&value) {
            return Ok((span, Some(self.coerce_number(value)?)));
        }
        let mut read = |key| match self.get_property(&value, key)? {
            Value::Undefined => Ok(None),
            number => self.coerce_number(number).map(Some),
        };
        let (exact, least, most, ideal) =
            (read("exact")?, read("min")?, read("max")?, read("ideal")?);
        span.least = exact.or(least);
        span.most = exact.or(most);
        Ok((span, exact.or(ideal)))
    }

    fn read_wanted(&mut self, constraints: &Value) -> Result<Wanted, ScriptError> {
        let mut wanted = Wanted::default();
        if is_primitive(constraints) {
            return Ok(wanted);
        }
        let mut device = self.get_property(constraints, "deviceId")?;
        if matches!(device, Value::Object(_)) {
            let exact = self.get_property(&device, "exact")?;
            wanted.exact_device = !matches!(exact, Value::Undefined);
            device = if wanted.exact_device {
                exact
            } else {
                self.get_property(&device, "ideal")?
            };
        }
        if is_primitive(&device) {
            if !matches!(device, Value::Undefined) {
                wanted.devices.push(self.coerce_string(device)?);
            }
        } else {
            for id in self.iterate_to_vec(device)? {
                let id = self.coerce_string(id)?;
                wanted.devices.push(id);
            }
        }
        (wanted.rate, _) = self.read_span(constraints, "sampleRate")?;
        let ideal;
        (wanted.channels, ideal) = self.read_span(constraints, "channelCount")?;
        wanted.mono = !wanted.channels.holds(2) || ideal == Some(1.0);
        for name in PROCESSING {
            let value = self.get_property(constraints, name)?;
            if !is_primitive(&value) && self.get_property(&value, "exact")?.truthy() {
                wanted.processing = Some(name);
            }
        }
        Ok(wanted)
    }

    pub(super) fn pump_microphones(&mut self) -> Result<(), ScriptError> {
        for (answered, promise) in std::mem::take(&mut self.microphones.listing) {
            match answered.try_recv() {
                Err(TryRecvError::Empty) => self.microphones.listing.push((answered, promise)),
                found => {
                    let devices = self.device_infos(&found.unwrap_or_default());
                    self.settle_promise(&promise, PromiseOutcome::Fulfilled(devices));
                }
            }
        }
        for (answered, promise, constraints) in std::mem::take(&mut self.microphones.opening) {
            let outcome = match answered.try_recv() {
                Err(TryRecvError::Empty) => {
                    self.microphones
                        .opening
                        .push((answered, promise, constraints));
                    continue;
                }
                Ok(Ok(opened)) => {
                    PromiseOutcome::Fulfilled(self.microphone_stream(opened, constraints))
                }
                Ok(Err(Refusal::Constraint(name))) => {
                    PromiseOutcome::Rejected(self.overconstrained(name, ""))
                }
                Ok(Err(Refusal::Device(MicrophoneError::Missing))) => PromiseOutcome::Rejected(
                    dom_exception("NotFoundError", "Requested device not found"),
                ),
                Ok(Err(Refusal::Device(MicrophoneError::Denied))) => PromiseOutcome::Rejected(
                    dom_exception("NotAllowedError", "Permission denied by system"),
                ),
                Ok(Err(Refusal::Device(MicrophoneError::Failed)))
                | Err(TryRecvError::Disconnected) => PromiseOutcome::Rejected(dom_exception(
                    "NotReadableError",
                    "Could not start audio source",
                )),
            };
            self.settle_promise(&promise, outcome);
        }
        self.end_lost_tracks()
    }

    fn device_infos(&mut self, found: &[MicrophoneInfo]) -> Value {
        let origin = self.microphone_origin();
        let default = found.first().map(|info| {
            (
                "default".to_string(),
                format!("Default - {}", info.name),
                info,
            )
        });
        let each = found
            .iter()
            .map(|info| (hashed(&origin, &info.id), info.name.clone(), info));
        let devices = default
            .into_iter()
            .chain(each)
            .map(|(id, label, info)| {
                self.device_info([id, "audioinput".to_string(), label, group(&origin, info)])
            })
            .collect();
        Self::new_array(devices)
    }

    fn microphone_stream(&mut self, opened: Opened, constraints: String) -> Value {
        let Opened {
            info,
            default,
            input,
            sound,
        } = opened;
        let origin = self.microphone_origin();
        let (device, label) = if default {
            ("default".to_string(), format!("Default - {}", info.name))
        } else {
            (hashed(&origin, &info.id), info.name.clone())
        };
        let microphone = Microphone {
            device,
            group: group(&origin, &info),
            rate: input.sample_rate(),
            channels: if sound.mono { 1 } else { 2 },
            input: Some(Rc::from(input)),
            sound: sound.clone(),
            constraints,
        };
        let rate = microphone.rate;
        Value::Object(self.new_audio_media_stream(sound.heard, rate, label, Some(microphone)))
    }

    pub(super) fn microphone_settings(microphone: &Microphone) -> Value {
        plain_object([
            ("autoGainControl".to_string(), Value::Bool(false)),
            (
                "channelCount".to_string(),
                Value::Number(f64::from(microphone.channels)),
            ),
            (
                "deviceId".to_string(),
                Value::String(microphone.device.clone().into()),
            ),
            ("echoCancellation".to_string(), Value::Bool(false)),
            (
                "groupId".to_string(),
                Value::String(microphone.group.clone().into()),
            ),
            ("noiseSuppression".to_string(), Value::Bool(false)),
            (
                "sampleRate".to_string(),
                Value::Number(f64::from(microphone.rate)),
            ),
        ])
    }

    pub(super) fn microphone_capabilities(microphone: &Microphone) -> Value {
        let span = |value: u32| {
            plain_object(
                ["max", "min"].map(|key| (key.to_string(), Value::Number(f64::from(value)))),
            )
        };
        let never = || Self::new_array(vec![Value::Bool(false)]);
        plain_object([
            ("autoGainControl".to_string(), never()),
            ("channelCount".to_string(), span(microphone.channels)),
            (
                "deviceId".to_string(),
                Value::String(microphone.device.clone().into()),
            ),
            ("echoCancellation".to_string(), never()),
            (
                "groupId".to_string(),
                Value::String(microphone.group.clone().into()),
            ),
            ("noiseSuppression".to_string(), never()),
            ("sampleRate".to_string(), span(microphone.rate)),
        ])
    }

    pub(super) fn microphone_constraints(
        &mut self,
        microphone: &Microphone,
    ) -> Result<Value, ScriptError> {
        self.parse_json_str(&microphone.constraints)
    }

    // the constraint an open microphone cannot meet, or its new constraints
    pub(super) fn constrain_microphone(
        &mut self,
        microphone: &Microphone,
        constraints: &Value,
    ) -> Result<Result<Microphone, &'static str>, ScriptError> {
        let wanted = self.read_wanted(constraints)?;
        if wanted.exact_device && !wanted.devices.contains(&microphone.device) {
            return Ok(Err("deviceId"));
        }
        if let Some(name) = wanted.unmet(microphone.rate, microphone.channels) {
            return Ok(Err(name));
        }
        Ok(Ok(Microphone {
            constraints: self.constraint_text(constraints)?,
            ..microphone.clone()
        }))
    }
}

fn group(origin: &str, info: &MicrophoneInfo) -> String {
    hashed(origin, &format!("{}\n{}", info.name, info.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{Capabilities, CommandCall, CommandReply, CommandRouter, Grant};
    use crate::{AudioDevice, AudioOutput, AudioRender, Browser};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct NoCommands;

    impl CommandRouter for NoCommands {
        fn invoke(&self, _call: CommandCall, _reply: CommandReply) {}
    }

    #[derive(Default)]
    struct Desk {
        sound: Mutex<Option<MicrophoneSound>>,
        open: Arc<AtomicUsize>,
    }

    struct Capture(Arc<AtomicUsize>);

    impl MicrophoneInput for Capture {
        fn sample_rate(&self) -> u32 {
            48_000
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl Microphones for Desk {
        fn list(&self) -> Vec<MicrophoneInfo> {
            ["Desk", "Headset"]
                .map(|name| MicrophoneInfo {
                    id: name.to_lowercase(),
                    name: name.to_string(),
                })
                .into()
        }

        fn open(
            &self,
            id: &str,
            sound: MicrophoneSound,
        ) -> Result<Box<dyn MicrophoneInput>, MicrophoneError> {
            if id == "headset" {
                return Err(MicrophoneError::Denied);
            }
            *self.sound.lock().unwrap() = Some(sound);
            self.open.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Capture(self.open.clone())))
        }
    }

    #[derive(Default)]
    struct Speakers(RefCell<Option<AudioRender>>);

    struct Playing;

    impl AudioOutput for Playing {
        fn sample_rate(&self) -> u32 {
            48_000
        }
    }

    impl AudioDevice for Speakers {
        fn open(
            &self,
            _rate: Option<u32>,
            render: AudioRender,
        ) -> Result<Box<dyn AudioOutput>, String> {
            *self.0.borrow_mut() = Some(render);
            Ok(Box::new(Playing))
        }
    }

    struct Studio {
        browser: Browser,
        desk: Arc<Desk>,
        speakers: Rc<Speakers>,
        read: usize,
    }

    fn studio(granted: bool) -> Studio {
        let mut bundle = crate::ResourceBundle::default();
        bundle
            .insert("/index.html", "text/html", b"<p>page</p>".to_vec())
            .unwrap();
        let desk = Arc::new(Desk::default());
        let speakers = Rc::new(Speakers::default());
        let commands = if granted {
            vec![CAPTURE.to_string()]
        } else {
            Vec::new()
        };
        let capabilities = Capabilities::new(vec![Grant {
            windows: vec!["main".to_string()],
            origins: vec!["https://app.ceri.invalid".to_string()],
            commands,
        }]);
        let mut browser = Browser::new(bundle)
            .with_audio_device(speakers.clone())
            .with_microphones(desk.clone())
            .with_host_bridge(HostBridge::new(Rc::new(NoCommands), capabilities, "main"));
        browser.navigate("https://app.ceri.invalid/").unwrap();
        Studio {
            browser,
            desk,
            speakers,
            read: 0,
        }
    }

    impl Studio {
        // what the page logs, once it has logged as many lines as expected
        fn run(&mut self, source: &str, lines: usize) -> Vec<String> {
            self.browser.evaluate_script(source).unwrap();
            for _ in 0..400 {
                self.browser.advance_time(5).unwrap();
                if self.browser.console_logs().len() >= self.read + lines {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let logs = self.browser.console_logs()[self.read..].to_vec();
            self.read += logs.len();
            logs
        }

        fn heard(&self, level: f32) -> f32 {
            let sound = self.desk.sound.lock().unwrap().clone().unwrap();
            let render = self.speakers.0.borrow().clone().unwrap();
            let mut out = vec![0.0; 960];
            let mut loudest: f32 = 0.0;
            for _ in 0..30 {
                sound.write(&vec![level; 960]);
                render.render(&mut out, 2);
                loudest = out.iter().fold(0.0, |most, sample| most.max(sample.abs()));
            }
            loudest
        }
    }

    #[test]
    fn a_page_without_the_grant_sees_and_opens_no_microphone() {
        let mut studio = studio(false);
        let logs = studio.run(
            "(async () => {
                console.log((await navigator.permissions.query({ name: 'microphone' })).state);
                console.log((await navigator.mediaDevices.enumerateDevices()).length);
                await navigator.mediaDevices.getUserMedia({ audio: true }).catch(e => console.log(e.name));
            })()",
            3,
        );
        assert_eq!(logs, ["denied", "0", "NotAllowedError"]);
        assert_eq!(studio.desk.open.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_granted_page_lists_opens_and_closes_a_microphone() {
        let mut studio = studio(true);
        let logs = studio.run(
            "var stream, copy;
            (async () => {
                const media = navigator.mediaDevices;
                const refused = options => media.getUserMedia(options).catch(e => console.log(e.name, e.constraint ?? ''));
                console.log((await navigator.permissions.query({ name: 'microphone' })).state);
                const found = await media.enumerateDevices();
                console.log(found.map(d => d.label).join(), found[0].deviceId, String(found[0]), found[0] instanceof MediaDeviceInfo);
                await refused({ audio: { deviceId: { exact: 'nope' } } });
                await refused({ audio: { sampleRate: { exact: 12345 } } });
                await refused({ audio: { channelCount: { min: 9 } } });
                await refused({ audio: { deviceId: { exact: found[2].deviceId } } });
                await refused({ audio: true, video: true });
                await refused({ audio: { get deviceId() { throw new RangeError('mine'); } } });
                stream = await media.getUserMedia({ audio: { deviceId: 'gone' } });
                const [track] = stream.getAudioTracks();
                console.log(track.label, track.getSettings().sampleRate, track.getSettings().deviceId, track.contentHint === '');
                await track.applyConstraints({ sampleRate: { exact: 5 } }).catch(e => console.log(e instanceof DOMException, e.message, e.constraint));
                copy = track.clone();
                track.stop();
                console.log(track.readyState, stream.active, copy.readyState, track.getSettings().sampleRate);
            })()",
            11,
        );
        assert_eq!(
            logs,
            [
                "granted",
                "Default - Desk,Desk,Headset default [object InputDeviceInfo] true",
                "OverconstrainedError deviceId",
                "OverconstrainedError sampleRate",
                "OverconstrainedError channelCount",
                "NotAllowedError ",
                "NotFoundError ",
                "RangeError ",
                "Default - Desk 48000 default true",
                "true Cannot satisfy constraints sampleRate",
                "ended false live 48000",
            ]
        );
        assert_eq!(studio.desk.open.load(Ordering::SeqCst), 1);
        studio.browser.evaluate_script("copy.stop()").unwrap();
        assert_eq!(studio.desk.open.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_microphone_plays_into_a_graph_until_it_is_disabled_or_lost() {
        let mut studio = studio(true);
        let logs = studio.run(
            "var track, context;
            (async () => {
                const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
                [track] = stream.getTracks();
                track.onended = () => console.log('ended ' + track.readyState);
                context = new AudioContext();
                const node = context.createMediaStreamSource(stream);
                node.connect(context.destination);
                console.log(node.mediaStream === stream, node.numberOfInputs, node.numberOfOutputs);
                try { context.createMediaStreamSource({}); } catch (e) { console.log(e.name); }
                try { new MediaStreamAudioSourceNode(context, { mediaStream: new MediaStream() }); } catch (e) { console.log(e.name); }
            })()",
            3,
        );
        assert_eq!(logs, ["true 0 1", "TypeError", "InvalidStateError"]);
        studio.browser.evaluate_script("context.resume()").unwrap();
        studio.browser.advance_time(20).unwrap();
        let level = studio.heard(0.5);
        assert!((level - 0.5).abs() < 0.01, "{level}");
        studio
            .browser
            .evaluate_script("track.enabled = false")
            .unwrap();
        assert!(studio.heard(0.5) < 0.01);
        studio
            .browser
            .evaluate_script("track.enabled = true")
            .unwrap();
        assert!(studio.heard(0.25) > 0.2);
        let sound = studio.desk.sound.lock().unwrap().clone().unwrap();
        sound.lose();
        assert_eq!(studio.run("0", 1), ["ended ended"]);
        assert_eq!(studio.desk.open.load(Ordering::SeqCst), 0);
        assert!(studio.heard(0.5) < 0.01);
    }
}
