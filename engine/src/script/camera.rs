// what a page may ask of a camera, and what a track says of the one it came from

use super::operations::{is_primitive, plain_object};
use super::user_media::{Refusal, Span, group, hashed};
use super::*;
use crate::bridge::Waker;
use crate::{
    CameraFacing, CameraInfo, CameraInput, CameraPictures, CameraShape, Cameras, DeviceError,
};

pub(super) const CONSTRAINTS: &[&str] = &[
    "aspectRatio",
    "deviceId",
    "facingMode",
    "frameRate",
    "height",
    "width",
];
pub(super) const CAPTURE: &str = "camera:capture";
// what a page gets that names no size, as in chromium
const USUAL: CameraShape = CameraShape {
    width: 640,
    height: 480,
    rate: 30.0,
};

pub(super) struct Opened {
    info: CameraInfo,
    shape: CameraShape,
    largest: CameraShape,
    input: Box<dyn CameraInput>,
    pictures: CameraPictures,
}

// what a track says of its camera, open until the last track of it stops
#[derive(Clone)]
pub(super) struct Camera {
    device: String,
    group: String,
    facing: Option<&'static str>,
    pub(super) shape: CameraShape,
    // the most it can take of each
    largest: CameraShape,
    input: Option<Rc<dyn CameraInput>>,
    pub(super) pictures: CameraPictures,
    // the constraints last applied, as JSON
    constraints: String,
}

impl Camera {
    pub(super) fn close(&mut self) {
        self.input = None;
    }

    pub(super) fn is_lost(&self) -> bool {
        self.pictures.is_lost()
    }
}

// a range a value must lie in, and the value it would best have
type Wish = (Span, Option<f64>);

#[derive(Default)]
pub(super) struct Wanted {
    devices: (Vec<String>, bool),
    facing: (Vec<String>, bool),
    width: Wish,
    height: Wish,
    rate: Wish,
    aspect: Wish,
}

fn facing_name(facing: CameraFacing) -> &'static str {
    match facing {
        CameraFacing::User => "user",
        CameraFacing::Environment => "environment",
    }
}

fn aspect(shape: CameraShape) -> f64 {
    f64::from(shape.width) / f64::from(shape.height)
}

// how far a value is from the one wished for, from 0 to 1
fn distance(value: f64, ideal: f64) -> f64 {
    if value == ideal {
        return 0.0;
    }
    (value - ideal).abs() / value.abs().max(ideal.abs())
}

impl Wanted {
    fn takes(&self, origin: &str, info: &CameraInfo) -> Result<f64, &'static str> {
        let (devices, only) = &self.devices;
        let named = devices.contains(&hashed(origin, &info.id));
        if *only && !named {
            return Err("deviceId");
        }
        let (facings, only) = &self.facing;
        let faces = (info.facing)
            .is_some_and(|facing| facings.iter().any(|wanted| wanted == facing_name(facing)));
        if *only && !faces {
            return Err("facingMode");
        }
        let missed = |wanted: &[String], met: bool| f64::from(!wanted.is_empty() && !met);
        Ok(missed(devices, named) + missed(facings, faces))
    }

    // how a camera would film in one of its shapes, leaving out pictures it was not asked for
    fn fit(&self, shape: CameraShape) -> Result<(CameraShape, f64), &'static str> {
        let (rates, rate) = self.rate;
        let paced = (rate.unwrap_or(shape.rate))
            .max(rates.least.unwrap_or(0.0))
            .min(rates.most.unwrap_or(f64::INFINITY))
            .min(shape.rate);
        let shape = CameraShape {
            rate: paced,
            ..shape
        };
        let (width, height) = (f64::from(shape.width), f64::from(shape.height));
        // the ratio of a size in whole pixels is seldom the one written out
        let aspects = Span {
            least: self.aspect.0.least.map(|least| least - 0.01),
            most: self.aspect.0.most.map(|most| most + 0.01),
        };
        for (name, span, value) in [
            ("width", self.width.0, width),
            ("height", self.height.0, height),
            ("frameRate", rates, shape.rate),
            ("aspectRatio", aspects, aspect(shape)),
        ] {
            if !span.holds(value) {
                return Err(name);
            }
        }
        let far =
            |value: f64, ideal: Option<f64>| ideal.map_or(0.0, |ideal| distance(value, ideal));
        let mut off = far(width, self.width.1)
            + far(height, self.height.1)
            + far(shape.rate, rate)
            + far(aspect(shape), self.aspect.1);
        // what the page left open is settled by the usual size, which weighs next to nothing
        off += (distance(width, f64::from(USUAL.width))
            + distance(height, f64::from(USUAL.height))
            + distance(shape.rate, USUAL.rate))
            / 1000.0;
        Ok((shape, off))
    }

    // the constraint that a camera as it films now does not meet
    fn unmet(&self, camera: &Camera) -> Option<&'static str> {
        if self.devices.1 && !self.devices.0.contains(&camera.device) {
            return Some("deviceId");
        }
        let faces = |facing: &str| self.facing.0.iter().any(|wanted| wanted == facing);
        if self.facing.1 && !camera.facing.is_some_and(faces) {
            return Some("facingMode");
        }
        match self.fit(camera.shape) {
            Ok(_) if self.rate.0.holds(camera.shape.rate) => None,
            Ok(_) => Some("frameRate"),
            Err(name) => Some(name),
        }
    }
}

pub(super) fn open(
    host: &dyn Cameras,
    wanted: &Wanted,
    origin: &str,
    waker: Option<Waker>,
) -> Result<Opened, Refusal> {
    let found = host.list();
    if found.is_empty() {
        return Err(Refusal::Device(DeviceError::Missing));
    }
    let mut refusal = None;
    let mut best: Option<(f64, CameraInfo, CameraShape, CameraShape)> = None;
    for info in found {
        let missed = match wanted.takes(origin, &info) {
            Ok(missed) => missed,
            Err(name) => {
                refusal.get_or_insert(Refusal::Constraint(name));
                continue;
            }
        };
        let shapes = match host.shapes(&info.id) {
            Ok(shapes) => shapes,
            Err(error) => {
                refusal = Some(Refusal::Device(error));
                continue;
            }
        };
        let largest = shapes.iter().fold(shapes.first().copied(), |most, shape| {
            most.map(|most| CameraShape {
                width: most.width.max(shape.width),
                height: most.height.max(shape.height),
                rate: most.rate.max(shape.rate),
            })
        });
        for shape in shapes {
            match wanted.fit(shape) {
                Ok((shape, off)) => {
                    let off = off + missed;
                    if best.as_ref().is_none_or(|(least, ..)| off < *least) {
                        best = Some((off, info.clone(), shape, largest.unwrap_or(shape)));
                    }
                }
                Err(name) => refusal = Some(Refusal::Constraint(name)),
            }
        }
    }
    let Some((_, info, shape, largest)) = best else {
        return Err(refusal.unwrap_or(Refusal::Device(DeviceError::Failed)));
    };
    let pictures = CameraPictures::new(waker);
    let input = host
        .open(&info.id, shape, pictures.clone())
        .map_err(Refusal::Device)?;
    Ok(Opened {
        info,
        shape,
        largest,
        input,
        pictures,
    })
}

impl ScriptRuntime {
    pub(super) fn wanted_camera(&mut self, constraints: &Value) -> Result<Wanted, ScriptError> {
        if is_primitive(constraints) {
            return Ok(Wanted::default());
        }
        Ok(Wanted {
            devices: self.read_names(constraints, "deviceId")?,
            facing: self.read_names(constraints, "facingMode")?,
            width: self.read_span(constraints, "width")?,
            height: self.read_span(constraints, "height")?,
            rate: self.read_span(constraints, "frameRate")?,
            aspect: self.read_span(constraints, "aspectRatio")?,
        })
    }

    pub(super) fn camera_track(
        &mut self,
        opened: Opened,
        constraints: String,
    ) -> (u32, ObjectHandle) {
        let Opened {
            info,
            shape,
            largest,
            input,
            pictures,
        } = opened;
        let origin = self.device_origin();
        let camera = Camera {
            device: hashed(&origin, &info.id),
            group: group(&origin, &info.id, &info.name),
            facing: info.facing.map(facing_name),
            shape,
            largest,
            input: Some(Rc::from(input)),
            pictures,
            constraints,
        };
        self.new_camera_track(info.name, camera)
    }

    pub(super) fn camera_settings(camera: &Camera) -> Value {
        let number = |value: f64| Value::Number(value);
        let mut fields = vec![
            ("aspectRatio", number(aspect(camera.shape))),
            ("deviceId", Value::String(camera.device.clone().into())),
            ("frameRate", number(camera.shape.rate)),
            ("groupId", Value::String(camera.group.clone().into())),
            ("height", number(f64::from(camera.shape.height))),
            ("resizeMode", Value::String("none".into())),
            ("width", number(f64::from(camera.shape.width))),
        ];
        if let Some(facing) = camera.facing {
            fields.insert(2, ("facingMode", Value::String(facing.into())));
        }
        plain_object((fields.into_iter()).map(|(name, value)| (name.to_string(), value)))
    }

    pub(super) fn camera_capabilities(camera: &Camera) -> Value {
        let span = |least: f64, most: f64| {
            plain_object([
                ("max".to_string(), Value::Number(most)),
                ("min".to_string(), Value::Number(least)),
            ])
        };
        let (width, height) = (
            f64::from(camera.largest.width),
            f64::from(camera.largest.height),
        );
        let facings = (camera.facing.into_iter())
            .map(|facing| Value::String(facing.into()))
            .collect();
        plain_object(
            [
                ("aspectRatio", span(1.0 / height, width)),
                ("deviceId", Value::String(camera.device.clone().into())),
                ("facingMode", Self::new_array(facings)),
                ("frameRate", span(0.0, camera.largest.rate)),
                ("groupId", Value::String(camera.group.clone().into())),
                ("height", span(1.0, height)),
                (
                    "resizeMode",
                    Self::new_array(vec![Value::String("none".into())]),
                ),
                ("width", span(1.0, width)),
            ]
            .map(|(name, value)| (name.to_string(), value)),
        )
    }

    pub(super) fn camera_constraints(&mut self, camera: &Camera) -> Result<Value, ScriptError> {
        self.parse_json_str(&camera.constraints)
    }

    // the constraint an open camera cannot meet, or its new constraints
    pub(super) fn constrain_camera(
        &mut self,
        camera: &Camera,
        constraints: &Value,
    ) -> Result<Result<Camera, &'static str>, ScriptError> {
        let wanted = self.wanted_camera(constraints)?;
        if let Some(name) = wanted.unmet(camera) {
            return Ok(Err(name));
        }
        Ok(Ok(Camera {
            constraints: self.constraint_text(constraints)?,
            ..camera.clone()
        }))
    }
}
