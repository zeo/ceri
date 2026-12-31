// the cameras a page films with: the host holds the devices and hands over their pictures

use crate::bridge::Waker;
use crate::image::Image;
use crate::{Color, DeviceError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CameraFacing {
    User,
    Environment,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraInfo {
    pub id: String,
    pub name: String,
    pub facing: Option<CameraFacing>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraShape {
    pub width: u32,
    pub height: u32,
    // pictures a second; one asked for less than it takes leaves some out
    pub rate: f64,
}

// called on a thread of its own, so a slow device holds no page up
pub trait Cameras: Send + Sync {
    // every camera, the one to take by default first
    fn list(&self) -> Vec<CameraInfo>;

    // what a camera can take, asked only of one the page may use
    fn shapes(&self, id: &str) -> Result<Vec<CameraShape>, DeviceError>;

    fn open(
        &self,
        id: &str,
        shape: CameraShape,
        pictures: CameraPictures,
    ) -> Result<Box<dyn CameraInput>, DeviceError>;
}

// an open camera, closed when dropped
pub trait CameraInput: Send {}

#[derive(Clone)]
pub struct CameraPictures {
    latest: Arc<Mutex<Option<Arc<Image>>>>,
    lost: Arc<AtomicBool>,
    waker: Option<Waker>,
}

impl CameraPictures {
    pub(crate) fn new(waker: Option<Waker>) -> Self {
        Self {
            latest: Arc::default(),
            lost: Arc::default(),
            waker,
        }
    }

    // rows top to bottom, four bytes per pixel in blue, green, red, unused order
    pub fn show(&self, width: u32, height: u32, bgrx: &[u8]) {
        let pixels: Vec<Color> = (bgrx.as_chunks::<4>().0.iter())
            .map(|[blue, green, red, _]| Color {
                red: *red,
                green: *green,
                blue: *blue,
                alpha: 255,
            })
            .collect();
        if pixels.is_empty() || pixels.len() != width as usize * height as usize {
            return;
        }
        let image = Arc::new(Image::from_pixels(width, height, pixels));
        *self.latest.lock().unwrap_or_else(PoisonError::into_inner) = Some(image);
        self.wake();
    }

    // the device went away, which ends the page's tracks
    pub fn lose(&self) {
        self.lost.store(true, Ordering::Release);
        self.wake();
    }

    fn wake(&self) {
        if let Some(waker) = &self.waker {
            waker();
        }
    }

    pub(crate) fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    pub(crate) fn latest(&self) -> Option<Arc<Image>> {
        (self.latest.lock().unwrap_or_else(PoisonError::into_inner)).clone()
    }
}
