// the microphones and cameras of this computer, for a program that passes on what they take to
// a page in another process

pub use crate::cameras::Filming;
pub use crate::microphones::Recording;
use ceri_engine::{CameraInfo, CameraShape, DeviceError, MicrophoneInfo};

// the default one first
pub fn microphones() -> Vec<MicrophoneInfo> {
    crate::microphones::found().unwrap_or_default()
}

// what heard gets is interleaved left and right samples from -1 to 1
pub fn record(
    id: &str,
    heard: impl FnMut(&[f32]) + Send + 'static,
    lost: impl FnOnce() + Send + 'static,
) -> Result<Recording, DeviceError> {
    crate::microphones::listen(id, heard, lost)
}

pub fn cameras() -> Vec<CameraInfo> {
    crate::cameras::found().unwrap_or_default()
}

pub fn camera_shapes(id: &str) -> Result<Vec<CameraShape>, DeviceError> {
    crate::cameras::shapes(id).map_err(|error| crate::cameras::device_error(&error))
}

// what seen gets is a picture's width, height and rows, in blue, green, red, unused order
pub fn film(
    id: &str,
    shape: CameraShape,
    seen: impl FnMut(u32, u32, &[u8]) + Send + 'static,
    lost: impl FnOnce() + Send + 'static,
) -> Result<Filming, DeviceError> {
    crate::cameras::film(id, shape, seen, lost)
}
