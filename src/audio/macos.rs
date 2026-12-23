// an audio queue plays on the default output and moves with it when the user picks another

use super::{AtomicBool, AudioRender, Duration, Instant, Ordering, RETRY, Sender, TICK, pace};
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Receiver};

#[repr(C)]
struct Format {
    rate: f64,
    id: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}

// the head of AudioQueueBuffer
#[repr(C)]
struct Buffer {
    capacity: u32,
    data: *mut c_void,
    size: u32,
}

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

type Returned = extern "C" fn(*mut c_void, *mut c_void, *mut Buffer);

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioQueueNewOutput(
        format: *const Format,
        returned: Returned,
        data: *mut c_void,
        run_loop: *const c_void,
        mode: *const c_void,
        flags: u32,
        queue: *mut *mut c_void,
    ) -> i32;
    fn AudioQueueAllocateBuffer(queue: *mut c_void, size: u32, buffer: *mut *mut Buffer) -> i32;
    fn AudioQueueEnqueueBuffer(
        queue: *mut c_void,
        buffer: *mut Buffer,
        packets: u32,
        descriptions: *const c_void,
    ) -> i32;
    fn AudioQueueStart(queue: *mut c_void, at: *const c_void) -> i32;
    fn AudioQueueDispose(queue: *mut c_void, now: u8) -> i32;
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyData(
        object: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
}

const LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
const PACKED_FLOAT: u32 = 1 | 8;
const SYSTEM: u32 = 1;
const GLOBAL: u32 = u32::from_be_bytes(*b"glob");
const DEFAULT_OUTPUT: u32 = u32::from_be_bytes(*b"dOut");
const NOMINAL_RATE: u32 = u32::from_be_bytes(*b"nsrt");
const FRAME: usize = 8;
const BUFFERS: usize = 4;
// a buffer lasts a hundredth of a second, so a queue this quiet has lost its device
const SILENT: Duration = Duration::from_secs(1);

// SAFETY: the value has the type the property is documented with
unsafe fn property<T: Default>(object: u32, selector: u32) -> Option<T> {
    let address = Address {
        selector,
        scope: GLOBAL,
        element: 0,
    };
    let mut value = T::default();
    let mut size = size_of::<T>() as u32;
    // SAFETY: the size is the value's own
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            &address,
            0,
            null(),
            &mut size,
            (&raw mut value).cast(),
        )
    };
    (status == 0).then_some(value)
}

fn default_rate() -> Option<u32> {
    // SAFETY: a device id is a u32 and a nominal rate an f64
    unsafe {
        let device: u32 = property(SYSTEM, DEFAULT_OUTPUT).filter(|device| *device != 0)?;
        property::<f64>(device, NOMINAL_RATE)
    }
    .filter(|rate| rate.is_finite() && *rate >= 1.0)
    .map(|rate| rate as u32)
}

extern "C" fn returned(data: *mut c_void, _queue: *mut c_void, buffer: *mut Buffer) {
    // SAFETY: the sender is boxed in the stream, which outlives its queue
    let _ = unsafe { &*data.cast::<Sender<usize>>() }.send(buffer as usize);
}

struct Stream {
    queue: *mut c_void,
    // buffers the queue has played, as addresses it owns
    free: Receiver<usize>,
    _returns: Box<Sender<usize>>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: disposing at once ends the callbacks and frees the buffers
        unsafe { AudioQueueDispose(self.queue, 1) };
    }
}

impl Stream {
    fn open(rate: u32) -> Option<Self> {
        // a queue starts without a device too, and then plays nothing
        default_rate()?;
        let format = Format {
            rate: f64::from(rate),
            id: LINEAR_PCM,
            flags: PACKED_FLOAT,
            bytes_per_packet: FRAME as u32,
            frames_per_packet: 1,
            bytes_per_frame: FRAME as u32,
            channels: 2,
            bits: 32,
            reserved: 0,
        };
        let (returns, free) = mpsc::channel();
        let returns = Box::new(returns);
        let mut queue = null_mut();
        // SAFETY: the format is whole, and the sender lives in the stream beside the queue
        let status = unsafe {
            AudioQueueNewOutput(
                &format,
                returned,
                (&raw const *returns).cast_mut().cast(),
                null(),
                null(),
                0,
                &mut queue,
            )
        };
        if status != 0 {
            return None;
        }
        let stream = Self {
            queue,
            free,
            _returns: returns,
        };
        let size = (rate / 100).max(1) * FRAME as u32;
        for _ in 0..BUFFERS {
            let mut buffer = null_mut();
            // SAFETY: the queue is live and owns the buffer it makes
            if unsafe { AudioQueueAllocateBuffer(queue, size, &mut buffer) } != 0 {
                return None;
            }
            let _ = stream._returns.send(buffer as usize);
        }
        // SAFETY: the queue is live
        (unsafe { AudioQueueStart(queue, null()) } == 0).then_some(stream)
    }

    fn play(&self, buffer: usize, render: &AudioRender) -> bool {
        let buffer = buffer as *mut Buffer;
        // SAFETY: the buffer came back from the queue, which does not touch it until it is
        // enqueued, and its data is aligned for floats and as long as its capacity
        unsafe {
            let samples = std::slice::from_raw_parts_mut(
                (*buffer).data.cast::<f32>(),
                (*buffer).capacity as usize / size_of::<f32>(),
            );
            render.render(samples, 2);
            (*buffer).size = (*buffer).capacity;
            AudioQueueEnqueueBuffer(self.queue, buffer, 0, null()) == 0
        }
    }
}

pub(super) fn play(
    rate: Option<u32>,
    render: &AudioRender,
    stop: &AtomicBool,
    opened: Sender<Result<u32, String>>,
) {
    let rate = rate.or_else(default_rate).unwrap_or(48_000);
    let _ = opened.send(Ok(rate));
    while !stop.load(Ordering::Acquire) {
        let Some(stream) = Stream::open(rate) else {
            pace(render, rate, stop, RETRY);
            continue;
        };
        let mut heard = Instant::now();
        while !stop.load(Ordering::Acquire) {
            if !render.is_running() {
                std::thread::park_timeout(TICK);
                heard = Instant::now();
                continue;
            }
            match stream.free.recv_timeout(TICK) {
                Ok(buffer) if stream.play(buffer, render) => heard = Instant::now(),
                Err(_) if heard.elapsed() < SILENT => {}
                _ => break,
            }
        }
    }
}
