// getUserMedia and enumerateDevices over the host's microphones and cameras

use super::operations::is_primitive;
use super::page_access::{ask, state_name};
use super::*;
use crate::{
    CameraInfo, Cameras, DeviceError, MicrophoneInfo, Microphones, PageAccess, PageFeature,
    Standing,
};
use std::sync::mpsc::{Receiver, TryRecvError};

#[derive(Default)]
pub(super) struct UserMedia {
    microphones: Option<Arc<dyn Microphones>>,
    cameras: Option<Arc<dyn Cameras>>,
    listing: Vec<(Receiver<Found>, PromiseHandle)>,
    opening: Vec<Opening>,
}

// the devices of a kind, none where the page may not know them
#[derive(Default)]
struct Found {
    microphones: Vec<MicrophoneInfo>,
    cameras: Vec<CameraInfo>,
}

struct Opening {
    answer: Receiver<Result<Opened, Refusal>>,
    promise: PromiseHandle,
    // as JSON, of the sound and of the pictures
    constraints: [String; 2],
}

struct Opened {
    microphone: Option<microphone::Opened>,
    camera: Option<camera::Opened>,
}

pub(super) enum Refusal {
    User,
    Device(DeviceError),
    Constraint(&'static str),
}

impl UserMedia {
    pub(super) fn is_idle(&self) -> bool {
        self.opening.is_empty()
    }

    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        for (_, promise) in &self.listing {
            tracer.trace_promise(promise);
        }
        for opening in &self.opening {
            tracer.trace_promise(&opening.promise);
        }
    }
}

// what getSupportedConstraints names
pub(super) fn constraints() -> BTreeSet<&'static str> {
    (microphone::CONSTRAINTS.iter())
        .chain(camera::CONSTRAINTS)
        .copied()
        .collect()
}

#[derive(Clone, Copy, Default)]
pub(super) struct Span {
    pub(super) least: Option<f64>,
    pub(super) most: Option<f64>,
}

impl Span {
    pub(super) fn holds(self, value: impl Into<f64>) -> bool {
        let value = value.into();
        self.least.is_none_or(|least| value >= least) && self.most.is_none_or(|most| value <= most)
    }
}

// a device's id as one origin sees it, so two sites cannot match a user by it
pub(super) fn hashed(origin: &str, id: &str) -> String {
    sha256_digest(format!("{origin}\n{id}").as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn group(origin: &str, id: &str, name: &str) -> String {
    hashed(origin, &format!("{name}\n{id}"))
}

impl ScriptRuntime {
    pub(crate) fn set_capture_devices(
        &mut self,
        microphones: Option<Arc<dyn Microphones>>,
        cameras: Option<Arc<dyn Cameras>>,
    ) {
        self.user_media.microphones = microphones;
        self.user_media.cameras = cameras;
    }

    fn microphone_standing(&self) -> Standing {
        match self.user_media.microphones {
            Some(_) => self.standing_or_grant(PageFeature::Microphone, microphone::CAPTURE),
            None => Standing::Denied,
        }
    }

    fn camera_standing(&self) -> Standing {
        match self.user_media.cameras {
            Some(_) => self.standing_or_grant(PageFeature::Camera, camera::CAPTURE),
            None => Standing::Denied,
        }
    }

    pub(super) fn microphone_permission(&self) -> &'static str {
        state_name(self.microphone_standing())
    }

    pub(super) fn camera_permission(&self) -> &'static str {
        state_name(self.camera_standing())
    }

    pub(super) fn device_origin(&self) -> String {
        self.location.borrow().origin().to_string()
    }

    pub(super) fn list_devices(&mut self) -> Option<PromiseHandle> {
        let microphones = (self.user_media.microphones.clone())
            .filter(|_| self.microphone_standing() != Standing::Denied);
        let cameras = (self.user_media.cameras.clone())
            .filter(|_| self.camera_standing() != Standing::Denied);
        if microphones.is_none() && cameras.is_none() {
            return None;
        }
        let promise = Self::pending_promise();
        let answered = ask(self.socket_waker(), move || Found {
            microphones: microphones.map_or_else(Vec::new, |host| host.list()),
            cameras: cameras.map_or_else(Vec::new, |host| host.list()),
        });
        self.user_media.listing.push((answered, promise.clone()));
        Some(promise)
    }

    pub(super) fn open_devices(
        &mut self,
        audio: &Value,
        video: &Value,
    ) -> Result<PromiseHandle, ScriptError> {
        let mut constraints = [String::new(), String::new()];
        let sound = if audio.truthy() {
            constraints[0] = self.constraint_text(audio)?;
            Some(self.wanted_microphone(audio)?)
        } else {
            None
        };
        let pictures = if video.truthy() {
            constraints[1] = self.constraint_text(video)?;
            Some(self.wanted_camera(video)?)
        } else {
            None
        };
        let standings = [
            (
                sound.is_some(),
                self.microphone_standing(),
                PageFeature::Microphone,
            ),
            (
                pictures.is_some(),
                self.camera_standing(),
                PageFeature::Camera,
            ),
        ];
        let wanted = || standings.iter().filter(|(wanted, ..)| *wanted);
        // a page that may record learns that there is no camera to go with it
        let lacks_camera = pictures.is_some()
            && self.user_media.cameras.is_none()
            && standings[0].1 == Standing::Granted;
        if lacks_camera {
            let error = dom_exception("NotFoundError", "Requested device not found");
            return Ok(self.rejected_promise_value(error));
        }
        if wanted().any(|(_, standing, _)| *standing == Standing::Denied) {
            let error = dom_exception("NotAllowedError", "Permission denied");
            return Ok(self.rejected_promise_value(error));
        }
        let features: Vec<PageFeature> = wanted()
            .filter(|(_, standing, _)| *standing == Standing::Prompt)
            .map(|(.., feature)| *feature)
            .collect();
        let microphone = sound.zip(self.user_media.microphones.clone());
        let camera = pictures.zip(self.user_media.cameras.clone());
        let user: Option<(Arc<dyn PageAccess>, String)> = (self.access.host.clone())
            .filter(|_| !features.is_empty())
            .map(|host| (host, self.access.origin.clone()));
        let origin = self.device_origin();
        let waker = self.socket_waker();
        let lost = waker.clone();
        let answer = ask(waker, move || {
            if (microphone.as_ref()).is_some_and(|(_, host)| host.list().is_empty())
                || (camera.as_ref()).is_some_and(|(_, host)| host.list().is_empty())
            {
                return Err(Refusal::Device(DeviceError::Missing));
            }
            if let Some((host, top)) = user
                && !host.ask(&features, &top)
            {
                return Err(Refusal::User);
            }
            Ok(Opened {
                microphone: (microphone.as_ref())
                    .map(|(wanted, host)| microphone::open(&**host, wanted, &origin, lost.clone()))
                    .transpose()?,
                camera: (camera.as_ref())
                    .map(|(wanted, host)| camera::open(&**host, wanted, &origin, lost.clone()))
                    .transpose()?,
            })
        });
        let promise = Self::pending_promise();
        self.user_media.opening.push(Opening {
            answer,
            promise: promise.clone(),
            constraints,
        });
        Ok(promise)
    }

    pub(super) fn constraint_text(&mut self, constraints: &Value) -> Result<String, ScriptError> {
        if is_primitive(constraints) {
            return Ok("{}".to_string());
        }
        self.json_text(constraints)
    }

    pub(super) fn read_span(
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

    // the values a constraint on a string names, and whether it takes nothing else
    pub(super) fn read_names(
        &mut self,
        constraints: &Value,
        name: &str,
    ) -> Result<(Vec<String>, bool), ScriptError> {
        let mut names = Vec::new();
        let mut value = self.get_property(constraints, name)?;
        let mut only = false;
        if matches!(value, Value::Object(_)) {
            let exact = self.get_property(&value, "exact")?;
            only = !matches!(exact, Value::Undefined);
            value = if only {
                exact
            } else {
                self.get_property(&value, "ideal")?
            };
        }
        if is_primitive(&value) {
            if !matches!(value, Value::Undefined) {
                names.push(self.coerce_string(value)?);
            }
        } else {
            for value in self.iterate_to_vec(value)? {
                let value = self.coerce_string(value)?;
                names.push(value);
            }
        }
        Ok((names, only))
    }

    pub(super) fn pump_user_media(&mut self) -> Result<(), ScriptError> {
        for (answered, promise) in std::mem::take(&mut self.user_media.listing) {
            match answered.try_recv() {
                Err(TryRecvError::Empty) => self.user_media.listing.push((answered, promise)),
                found => {
                    let devices = self.device_infos(&found.unwrap_or_default());
                    self.settle_promise(&promise, PromiseOutcome::Fulfilled(devices));
                }
            }
        }
        for opening in std::mem::take(&mut self.user_media.opening) {
            let refused = |name, message| PromiseOutcome::Rejected(dom_exception(name, message));
            let outcome = match opening.answer.try_recv() {
                Err(TryRecvError::Empty) => {
                    self.user_media.opening.push(opening);
                    continue;
                }
                Ok(Ok(opened)) => {
                    PromiseOutcome::Fulfilled(self.device_stream(opened, opening.constraints))
                }
                Ok(Err(Refusal::Constraint(name))) => {
                    PromiseOutcome::Rejected(self.overconstrained(name, ""))
                }
                Ok(Err(Refusal::User)) => refused("NotAllowedError", "Permission denied"),
                Ok(Err(Refusal::Device(DeviceError::Missing))) => {
                    refused("NotFoundError", "Requested device not found")
                }
                Ok(Err(Refusal::Device(DeviceError::Denied))) => {
                    refused("NotAllowedError", "Permission denied by system")
                }
                Ok(Err(Refusal::Device(DeviceError::Failed))) | Err(TryRecvError::Disconnected) => {
                    refused(
                        "NotReadableError",
                        if opening.constraints[1].is_empty() {
                            "Could not start audio source"
                        } else {
                            "Could not start video source"
                        },
                    )
                }
            };
            self.settle_promise(&opening.promise, outcome);
        }
        self.end_lost_tracks()
    }

    fn device_stream(&mut self, opened: Opened, constraints: [String; 2]) -> Value {
        let [sound, pictures] = constraints;
        let mut tracks = Vec::new();
        if let Some(opened) = opened.microphone {
            tracks.push(self.microphone_track(opened, sound));
        }
        if let Some(opened) = opened.camera {
            tracks.push(self.camera_track(opened, pictures));
        }
        Value::Object(self.new_media_stream_with_tracks(tracks))
    }

    // a page that may not use a kind of device learns only whether there is one
    fn device_infos(&mut self, found: &Found) -> Value {
        let origin = self.device_origin();
        let mut devices = Vec::new();
        let unnamed = |kind: &str| {
            [
                String::new(),
                kind.to_string(),
                String::new(),
                String::new(),
            ]
        };
        if self.microphone_standing() == Standing::Granted {
            let default = found.microphones.first().map(|info| {
                (
                    "default".to_string(),
                    format!("Default - {}", info.name),
                    info,
                )
            });
            let each = (found.microphones.iter())
                .map(|info| (hashed(&origin, &info.id), info.name.clone(), info));
            devices.extend(default.into_iter().chain(each).map(|(id, label, info)| {
                let group = group(&origin, &info.id, &info.name);
                [id, "audioinput".to_string(), label, group]
            }));
        } else if !found.microphones.is_empty() {
            devices.push(unnamed("audioinput"));
        }
        if self.camera_standing() == Standing::Granted {
            devices.extend(found.cameras.iter().map(|info| {
                [
                    hashed(&origin, &info.id),
                    "videoinput".to_string(),
                    info.name.clone(),
                    group(&origin, &info.id, &info.name),
                ]
            }));
        } else if !found.cameras.is_empty() {
            devices.push(unnamed("videoinput"));
        }
        let devices = devices
            .into_iter()
            .map(|fields| self.device_info(fields))
            .collect();
        Self::new_array(devices)
    }
}
