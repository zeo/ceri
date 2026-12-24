// the microphones a page records from: the host holds the devices and writes what they hear

use crate::bridge::Waker;
use crate::web_audio::{Heard, lock};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

// ten seconds of stereo at 48 kHz, for a reader that falls behind
const KEPT: usize = 48_000 * 2 * 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MicrophoneInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicrophoneError {
    // no such device
    Missing,
    // the system keeps programs from recording
    Denied,
    Failed,
}

// called on a thread of its own, so a slow device holds no page up
pub trait Microphones: Send + Sync {
    // every microphone, the default one first
    fn list(&self) -> Vec<MicrophoneInfo>;

    fn open(
        &self,
        id: &str,
        sound: MicrophoneSound,
    ) -> Result<Box<dyn MicrophoneInput>, MicrophoneError>;
}

// an open microphone, closed when dropped
pub trait MicrophoneInput: Send {
    fn sample_rate(&self) -> u32;
}

#[derive(Clone)]
pub struct MicrophoneSound {
    pub(crate) heard: Heard,
    pub(crate) mono: bool,
    lost: Arc<AtomicBool>,
    waker: Option<Waker>,
}

impl MicrophoneSound {
    pub(crate) fn new(mono: bool, waker: Option<Waker>) -> Self {
        Self {
            heard: Heard::default(),
            mono,
            lost: Arc::default(),
            waker,
        }
    }

    // interleaved left and right samples from -1 to 1
    pub fn write(&self, stereo: &[f32]) {
        if self.mono {
            let mixed: Vec<f32> = stereo
                .as_chunks::<2>()
                .0
                .iter()
                .flat_map(|[left, right]| [f32::midpoint(*left, *right); 2])
                .collect();
            lock(&self.heard).write(&mixed, KEPT);
        } else {
            lock(&self.heard).write(stereo, KEPT);
        }
    }

    // the device went away, which ends the page's tracks
    pub fn lose(&self) {
        self.lost.store(true, Ordering::Release);
        if let Some(waker) = &self.waker {
            waker();
        }
    }

    pub(crate) fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }
}
