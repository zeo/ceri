// the speakers web audio plays through: a thread per context feeds the default output device,
// follows it when the user switches or unplugs it, and keeps time by the wall clock while
// there is none

use ceri_engine::{AudioDevice, AudioOutput, AudioRender};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

// how long the thread runs without speakers before it looks for them again
const RETRY: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_millis(10);
// ceiling on how far an unpaced virtual sink may outrun the wall clock
#[cfg_attr(any(target_os = "windows", target_os = "macos"), allow(dead_code))]
const MAX_STREAM_AHEAD: Duration = Duration::from_millis(120);

#[cfg_attr(any(target_os = "windows", target_os = "macos"), allow(dead_code))]
fn stream_ahead_wait(rendered_frames: u64, rate: u32, elapsed: Duration) -> Option<Duration> {
    if rate == 0 {
        return None;
    }
    let rendered = Duration::from_secs_f64(rendered_frames as f64 / f64::from(rate));
    let budget = elapsed.saturating_add(MAX_STREAM_AHEAD);
    rendered.checked_sub(budget).filter(|wait| !wait.is_zero())
}

#[derive(Default)]
pub(crate) struct DesktopAudio;

struct Speakers {
    rate: u32,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioDevice for DesktopAudio {
    fn open(
        &self,
        sample_rate: Option<u32>,
        render: AudioRender,
    ) -> Result<Box<dyn AudioOutput>, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let (opened, opening) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("ceri-audio".to_string())
            .spawn(move || speakers::play(sample_rate, &render, &stopped, opened))
            .map_err(|error| error.to_string())?;
        match opening.recv() {
            Ok(Ok(rate)) => Ok(Box::new(Speakers {
                rate,
                stop,
                thread: Some(thread),
            })),
            Ok(Err(error)) => Err(error),
            Err(_) => Err("the audio thread stopped before it opened the device".to_string()),
        }
    }
}

impl AudioOutput for Speakers {
    fn sample_rate(&self) -> u32 {
        self.rate
    }
}

impl Drop for Speakers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

// renders by the wall clock for a while, so the context's time moves on with no device
fn pace(render: &AudioRender, rate: u32, stop: &AtomicBool, span: Duration) {
    let max_slice = (rate as usize / 10).max(1);
    let span_start = Instant::now();
    let mut began = span_start;
    let mut done = 0u64;
    let mut scratch = Vec::new();
    while !stop.load(Ordering::Acquire) && span_start.elapsed() < span {
        if !render.is_running() {
            std::thread::park_timeout(TICK);
            began = Instant::now();
            done = 0;
            continue;
        }
        std::thread::park_timeout(TICK);
        if !render.is_running() {
            began = Instant::now();
            done = 0;
            continue;
        }
        let due = (began.elapsed().as_secs_f64() * f64::from(rate)) as u64;
        let mut remaining = due.saturating_sub(done) as usize;
        while remaining > 0 && !stop.load(Ordering::Acquire) && render.is_running() {
            let take = remaining.min(max_slice);
            scratch.resize(2 * take, 0.0);
            render.render(&mut scratch, 2);
            done += take as u64;
            remaining -= take;
        }
    }
}

#[cfg(target_os = "windows")]
mod speakers {
    use super::{AtomicBool, AudioRender, Instant, Ordering, RETRY, Sender, pace};
    use std::sync::OnceLock;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient,
        IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eConsole,
        eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        CoUninitialize,
    };
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::core::{BOOL, PCWSTR, Result, s, w};

    type FarProc = unsafe extern "system" fn() -> isize;
    type SetCharacteristicsFn = unsafe extern "system" fn(PCWSTR, *mut u32) -> HANDLE;
    type RevertCharacteristicsFn = unsafe extern "system" fn(HANDLE) -> BOOL;

    struct Avrt {
        set: SetCharacteristicsFn,
        revert: RevertCharacteristicsFn,
    }

    fn avrt() -> Option<&'static Avrt> {
        static AVRT: OnceLock<Option<Avrt>> = OnceLock::new();
        AVRT.get_or_init(|| {
            // safety: avrt stays loaded for the process lifetime and exports match mmcss abi
            unsafe {
                let module = LoadLibraryW(w!("avrt.dll")).ok()?;
                let set = GetProcAddress(module, s!("AvSetMmThreadCharacteristicsW"))?;
                let revert = GetProcAddress(module, s!("AvRevertMmThreadCharacteristics"))?;
                Some(Avrt {
                    set: std::mem::transmute::<FarProc, SetCharacteristicsFn>(set),
                    revert: std::mem::transmute::<FarProc, RevertCharacteristicsFn>(revert),
                })
            }
        })
        .as_ref()
    }

    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

    struct Event(HANDLE);

    impl Drop for Event {
        fn drop(&mut self) {
            // SAFETY: the handle came from CreateEventW and nothing uses it after this
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    // a shared-mode stream of float stereo the audio engine converts to the device's format
    struct Stream {
        client: IAudioClient,
        output: IAudioRenderClient,
        frames: u32,
        device: String,
    }

    fn default_device(devices: &IMMDeviceEnumerator) -> Result<String> {
        // SAFETY: GetId hands over a CoTaskMemAlloc string, freed once it is copied
        unsafe {
            let id = devices
                .GetDefaultAudioEndpoint(eRender, eConsole)?
                .GetId()?;
            let text = id.to_string().unwrap_or_default();
            CoTaskMemFree(Some(id.0 as _));
            Ok(text)
        }
    }

    fn client_latency(client: &IAudioClient) -> f64 {
        // SAFETY: the client is initialized; the answer is in units of 100 nanoseconds
        unsafe { client.GetStreamLatency() }.map_or(0.0, |ticks| ticks as f64 / 1e7)
    }

    impl Stream {
        fn open(
            devices: &IMMDeviceEnumerator,
            event: &Event,
            rate: Option<u32>,
            render: &AudioRender,
        ) -> Result<(Self, u32)> {
            // SAFETY: the calls follow WASAPI's documented order, initialize before the rest,
            // and the mix format is freed with the allocator that made it
            unsafe {
                let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
                let id = device.GetId()?;
                let name = id.to_string().unwrap_or_default();
                CoTaskMemFree(Some(id.0 as _));
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let rate = match rate {
                    Some(rate) => rate,
                    None => {
                        let mix = client.GetMixFormat()?;
                        let rate = (*mix).nSamplesPerSec;
                        CoTaskMemFree(Some(mix as _));
                        rate
                    }
                };
                let format = WAVEFORMATEX {
                    wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
                    nChannels: 2,
                    nSamplesPerSec: rate,
                    nAvgBytesPerSec: rate * 8,
                    nBlockAlign: 8,
                    wBitsPerSample: 32,
                    cbSize: 0,
                };
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    0,
                    0,
                    &format,
                    None,
                )?;
                client.SetEventHandle(event.0)?;
                let stream = Self {
                    frames: client.GetBufferSize()?,
                    output: client.GetService()?,
                    client,
                    device: name,
                };
                // a frame waits behind a full buffer, then takes the engine's own time to the speakers
                let engine = client_latency(&stream.client);
                render.set_latency(f64::from(stream.frames) / f64::from(rate) + engine);
                stream.feed(render)?;
                stream.client.Start()?;
                Ok((stream, rate))
            }
        }

        fn feed(&self, render: &AudioRender) -> Result<()> {
            // SAFETY: GetBuffer lends room for free frames of 8 bytes each, which render fills
            // before ReleaseBuffer hands them back
            unsafe {
                let free = self.frames - self.client.GetCurrentPadding()?;
                if free == 0 {
                    return Ok(());
                }
                let data = self.output.GetBuffer(free)?;
                render.render(
                    std::slice::from_raw_parts_mut(data.cast::<f32>(), 2 * free as usize),
                    2,
                );
                self.output.ReleaseBuffer(free, 0)
            }
        }
    }

    impl Drop for Stream {
        fn drop(&mut self) {
            // SAFETY: stopping a started client has no preconditions
            let _ = unsafe { self.client.Stop() };
        }
    }

    pub(super) fn play(
        rate: Option<u32>,
        render: &AudioRender,
        stop: &AtomicBool,
        opened: Sender<std::result::Result<u32, String>>,
    ) {
        // SAFETY: the thread is new, so this is its first COM initialization
        if let Err(error) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
            let _ = opened.send(Err(error.message()));
            return;
        }
        run(rate, render, stop, opened);
        // SAFETY: balances the initialization above, after run released every COM object
        unsafe { CoUninitialize() };
    }

    fn run(
        rate: Option<u32>,
        render: &AudioRender,
        stop: &AtomicBool,
        opened: Sender<std::result::Result<u32, String>>,
    ) {
        // SAFETY: plain object and event creation with no borrowed arguments
        let started = unsafe {
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .and_then(|devices| Ok((devices, Event(CreateEventW(None, false, false, None)?))))
        };
        let (devices, event) = match started {
            Ok(started) => started,
            Err(error) => {
                let _ = opened.send(Err(error.message()));
                return;
            }
        };
        let (stream, rate) = match Stream::open(&devices, &event, rate, render) {
            Ok(opened) => opened,
            Err(error) => {
                let _ = opened.send(Err(error.message()));
                return;
            }
        };
        let _ = opened.send(Ok(rate));
        let mut stream = Some(stream);
        let mut task = 0;
        let avrt = avrt();
        // safety: registers this thread with the multimedia scheduler until the revert below
        let priority = avrt.and_then(|api| {
            let handle = unsafe { (api.set)(w!("Pro Audio"), &mut task) };
            (!handle.is_invalid()).then_some(handle)
        });
        let mut checked = Instant::now();
        while !stop.load(Ordering::Acquire) {
            let playing = match &stream {
                Some(current) => {
                    // SAFETY: the event outlives the wait
                    unsafe { WaitForSingleObject(event.0, 200) };
                    let moved = checked.elapsed() >= RETRY && {
                        checked = Instant::now();
                        default_device(&devices).is_ok_and(|id| id != current.device)
                    };
                    !moved && current.feed(render).is_ok()
                }
                None => {
                    pace(render, rate, stop, RETRY);
                    false
                }
            };
            if !playing && !stop.load(Ordering::Acquire) {
                drop(stream.take());
                stream = Stream::open(&devices, &event, Some(rate), render)
                    .ok()
                    .map(|(stream, _)| stream);
            }
        }
        drop(stream);
        if let (Some(api), Some(priority)) = (avrt, priority) {
            // safety: the handle came from AvSetMmThreadCharacteristicsW on this thread
            let _ = unsafe { (api.revert)(priority) };
        }
    }
}

#[cfg(target_os = "macos")]
#[path = "audio/macos.rs"]
mod speakers;

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod speakers {
    use super::{
        AtomicBool, AudioRender, Duration, Instant, Ordering, RETRY, Sender, TICK, pace,
        stream_ahead_wait,
    };
    use std::ffi::{c_char, c_int, c_void};
    use std::sync::OnceLock;

    const RTLD_NOW: c_int = 2;
    const PA_STREAM_PLAYBACK: c_int = 1;
    const PA_SAMPLE_FLOAT32LE: c_int = 5;
    const SND_PCM_STREAM_PLAYBACK: c_int = 0;
    const SND_PCM_ACCESS_RW_INTERLEAVED: c_int = 3;
    const SND_PCM_FORMAT_FLOAT_LE_DEFAULT: c_int = 14;
    const ALSA_LATENCY_US: u32 = 40_000;

    #[repr(C)]
    struct SampleSpec {
        format: c_int,
        rate: u32,
        channels: u8,
    }

    #[repr(C)]
    struct BufferAttr {
        maxlength: u32,
        tlength: u32,
        prebuf: u32,
        minreq: u32,
        fragsize: u32,
    }

    type New = unsafe extern "C" fn(
        *const c_char,
        *const c_char,
        c_int,
        *const c_char,
        *const c_char,
        *const SampleSpec,
        *const c_void,
        *const BufferAttr,
        *mut c_int,
    ) -> *mut c_void;
    type Write = unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_int) -> c_int;
    type Flush = unsafe extern "C" fn(*mut c_void, *mut c_int) -> c_int;
    type Free = unsafe extern "C" fn(*mut c_void);

    type AlsaOpen = unsafe extern "C" fn(*mut *mut c_void, *const c_char, c_int, c_int) -> c_int;
    type AlsaClose = unsafe extern "C" fn(*mut c_void) -> c_int;
    type AlsaSetParams =
        unsafe extern "C" fn(*mut c_void, c_int, c_int, u32, u32, c_int, u32) -> c_int;
    type AlsaWritei = unsafe extern "C" fn(*mut c_void, *const c_void, usize) -> isize;
    type AlsaRecover = unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int;
    type AlsaFormatValue = unsafe extern "C" fn(*const c_char) -> c_int;
    type AlsaDeviceNameHint =
        unsafe extern "C" fn(c_int, *const c_char, *mut *mut *mut c_void) -> c_int;
    type AlsaDeviceNameGetHint = unsafe extern "C" fn(*const c_void, *const c_char) -> *mut c_char;
    type AlsaDeviceNameFreeHint = unsafe extern "C" fn(*mut *mut c_void) -> c_int;

    const MAX_ALSA_RECOVERIES: usize = 8;
    const MAX_ALSA_CANDIDATES: usize = 12;

    unsafe extern "C" {
        fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(library: *mut c_void, name: *const c_char) -> *mut c_void;
        fn free(ptr: *mut c_void);
    }

    // libpulse-simple, loaded at first use so a system without it still runs, silently;
    // pipewire serves the same api
    struct Pulse {
        new: New,
        write: Write,
        flush: Option<Flush>,
        free: Free,
    }

    // libasound fallback for linux systems running plain alsa without pulseaudio or pipewire
    pub(super) struct Alsa {
        open: AlsaOpen,
        close: AlsaClose,
        pub(super) drop_pcm: Option<AlsaClose>,
        set_params: AlsaSetParams,
        writei: AlsaWritei,
        recover: AlsaRecover,
        pub(super) device_name_hint: Option<AlsaDeviceNameHint>,
        pub(super) device_name_get_hint: Option<AlsaDeviceNameGetHint>,
        pub(super) device_name_free_hint: Option<AlsaDeviceNameFreeHint>,
        pub(super) float_le: c_int,
    }

    fn pulse() -> Option<&'static Pulse> {
        static PULSE: OnceLock<Option<Pulse>> = OnceLock::new();
        PULSE
            .get_or_init(|| {
                // SAFETY: the library stays loaded for the life of the process, and each symbol
                // is cast to the signature simple.h declares for it
                unsafe {
                    let library = dlopen(c"libpulse-simple.so.0".as_ptr(), RTLD_NOW);
                    if library.is_null() {
                        return None;
                    }
                    let symbol = |name: &std::ffi::CStr| {
                        let symbol = dlsym(library, name.as_ptr());
                        (!symbol.is_null()).then_some(symbol)
                    };
                    Some(Pulse {
                        new: std::mem::transmute::<*mut c_void, New>(symbol(c"pa_simple_new")?),
                        write: std::mem::transmute::<*mut c_void, Write>(symbol(
                            c"pa_simple_write",
                        )?),
                        flush: symbol(c"pa_simple_flush")
                            .map(|sym| std::mem::transmute::<*mut c_void, Flush>(sym)),
                        free: std::mem::transmute::<*mut c_void, Free>(symbol(c"pa_simple_free")?),
                    })
                }
            })
            .as_ref()
    }

    pub(super) fn alsa() -> Option<&'static Alsa> {
        static ALSA: OnceLock<Option<Alsa>> = OnceLock::new();
        ALSA.get_or_init(|| {
            // safety: libasound stays loaded for the process lifetime and each symbol matches
            // alsa/pcm.h signatures
            unsafe {
                let library = dlopen(c"libasound.so.2".as_ptr(), RTLD_NOW);
                if library.is_null() {
                    return None;
                }
                let symbol = |name: &std::ffi::CStr| {
                    let symbol = dlsym(library, name.as_ptr());
                    (!symbol.is_null()).then_some(symbol)
                };
                let format_value = std::mem::transmute::<*mut c_void, AlsaFormatValue>(symbol(
                    c"snd_pcm_format_value",
                )?);
                let resolved = format_value(c"FLOAT_LE".as_ptr());
                let float_le = if resolved >= 0 {
                    resolved
                } else {
                    SND_PCM_FORMAT_FLOAT_LE_DEFAULT
                };
                Some(Alsa {
                    open: std::mem::transmute::<*mut c_void, AlsaOpen>(symbol(c"snd_pcm_open")?),
                    close: std::mem::transmute::<*mut c_void, AlsaClose>(symbol(c"snd_pcm_close")?),
                    drop_pcm: symbol(c"snd_pcm_drop")
                        .map(|sym| std::mem::transmute::<*mut c_void, AlsaClose>(sym)),
                    set_params: std::mem::transmute::<*mut c_void, AlsaSetParams>(symbol(
                        c"snd_pcm_set_params",
                    )?),
                    writei: std::mem::transmute::<*mut c_void, AlsaWritei>(symbol(
                        c"snd_pcm_writei",
                    )?),
                    recover: std::mem::transmute::<*mut c_void, AlsaRecover>(symbol(
                        c"snd_pcm_recover",
                    )?),
                    device_name_hint: symbol(c"snd_device_name_hint")
                        .map(|sym| std::mem::transmute::<*mut c_void, AlsaDeviceNameHint>(sym)),
                    device_name_get_hint: symbol(c"snd_device_name_get_hint")
                        .map(|sym| std::mem::transmute::<*mut c_void, AlsaDeviceNameGetHint>(sym)),
                    device_name_free_hint: symbol(c"snd_device_name_free_hint")
                        .map(|sym| std::mem::transmute::<*mut c_void, AlsaDeviceNameFreeHint>(sym)),
                    float_le,
                })
            }
        })
        .as_ref()
    }

    struct PulseStream {
        pulse: &'static Pulse,
        handle: *mut c_void,
    }

    impl PulseStream {
        fn open(rate: u32) -> Option<Self> {
            let pulse = pulse()?;
            let name = std::env::current_exe()
                .ok()
                .and_then(|path| {
                    path.file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                })
                .and_then(|stem| std::ffi::CString::new(stem).ok())
                .unwrap_or_else(|| c"ceri".into());
            let spec = SampleSpec {
                format: PA_SAMPLE_FLOAT32LE,
                rate,
                channels: 2,
            };
            let frame_bytes = |milliseconds: u32| rate / 1000 * milliseconds * 8;
            let buffer = BufferAttr {
                maxlength: u32::MAX,
                tlength: frame_bytes(40),
                prebuf: u32::MAX,
                minreq: frame_bytes(10),
                fragsize: u32::MAX,
            };
            let mut error = 0;
            // SAFETY: every pointer refers to a live value or is null where simple.h allows it
            let handle = unsafe {
                (pulse.new)(
                    std::ptr::null(),
                    name.as_ptr(),
                    PA_STREAM_PLAYBACK,
                    std::ptr::null(),
                    c"playback".as_ptr(),
                    &spec,
                    std::ptr::null(),
                    &buffer,
                    &mut error,
                )
            };
            // built only for a handle, as its drop frees what pa_simple_new opened
            (!handle.is_null()).then(|| Self { pulse, handle })
        }

        // blocks until the server has room, which is what paces the thread
        fn write(&self, samples: &[f32]) -> bool {
            let mut error = 0;
            // SAFETY: the handle is open and the slice is valid for its byte length
            unsafe {
                (self.pulse.write)(
                    self.handle,
                    samples.as_ptr().cast(),
                    std::mem::size_of_val(samples),
                    &mut error,
                ) >= 0
            }
        }
    }

    impl Drop for PulseStream {
        fn drop(&mut self) {
            // safety: flush drops buffered playback immediately before pa_simple_free releases handle
            unsafe {
                if let Some(flush) = self.pulse.flush {
                    let mut error = 0;
                    let _ = flush(self.handle, &mut error);
                }
                (self.pulse.free)(self.handle);
            }
        }
    }

    // bounded xrun/suspend recovery loop shared between live alsa playback and unit tests
    pub(super) fn alsa_write_loop(
        total_frames: usize,
        mut write_frames: impl FnMut(usize, usize) -> isize,
        mut recover: impl FnMut(c_int) -> c_int,
        should_stop: impl Fn() -> bool,
    ) -> bool {
        let mut offset = 0usize;
        let mut recoveries = 0usize;
        while offset < total_frames {
            if should_stop() {
                return false;
            }
            let remaining = total_frames - offset;
            let written = write_frames(offset, remaining);
            if written < 0 {
                recoveries += 1;
                if recoveries > MAX_ALSA_RECOVERIES || recover(written as c_int) < 0 {
                    return false;
                }
                continue;
            }
            if written == 0 {
                return false;
            }
            recoveries = 0;
            offset += (written as usize).min(remaining);
        }
        true
    }

    fn enumerate_alsa_pcm_devices(exclude_ioid: &[u8]) -> Vec<String> {
        let Some(alsa) = alsa() else {
            return Vec::new();
        };
        let (Some(get_hints), Some(read_hint), Some(free_hints)) = (
            alsa.device_name_hint,
            alsa.device_name_get_hint,
            alsa.device_name_free_hint,
        ) else {
            return Vec::new();
        };
        let mut hints: *mut *mut c_void = std::ptr::null_mut();
        // safety: snd_device_name_hint allocates a null-terminated hint array freed below
        if unsafe { get_hints(-1, c"pcm".as_ptr(), &mut hints) } < 0 || hints.is_null() {
            return Vec::new();
        }
        let mut devices = Vec::new();
        // safety: hints is null-terminated and each string returned by read_hint is freed via libc free
        unsafe {
            let mut cursor = hints;
            while !(*cursor).is_null() {
                let ioid_ptr = read_hint(*cursor, c"IOID".as_ptr());
                let capable = if ioid_ptr.is_null() {
                    true
                } else {
                    let ioid = std::ffi::CStr::from_ptr(ioid_ptr).to_bytes();
                    let ok = ioid != exclude_ioid;
                    free(ioid_ptr.cast());
                    ok
                };
                if capable {
                    let name_ptr = read_hint(*cursor, c"NAME".as_ptr());
                    if !name_ptr.is_null() {
                        if let Ok(name) = std::ffi::CStr::from_ptr(name_ptr).to_str() {
                            let trimmed = name.trim();
                            if !trimmed.is_empty()
                                && !trimmed.eq_ignore_ascii_case("null")
                                && !trimmed.eq_ignore_ascii_case("discard")
                                && !devices.iter().any(|existing| existing == trimmed)
                            {
                                devices.push(trimmed.to_string());
                            }
                        }
                        free(name_ptr.cast());
                    }
                }
                cursor = cursor.add(1);
            }
            let _ = free_hints(hints);
        }
        devices
    }

    // queries alsa pcm device hints and keeps output-capable playback device names
    pub(super) fn enumerate_alsa_playback_devices() -> Vec<String> {
        enumerate_alsa_pcm_devices(b"Input")
    }

    // queries alsa pcm device hints and keeps input-capable capture device names
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn enumerate_alsa_capture_devices() -> Vec<String> {
        enumerate_alsa_pcm_devices(b"Output")
    }

    // prioritizes desktop mixers before enumerated alsa pcms and skips silent/invalid sinks
    pub(super) fn select_alsa_candidates(enumerated: &[String]) -> Vec<String> {
        let mut out = Vec::with_capacity(MAX_ALSA_CANDIDATES);
        for preferred in ["default", "pipewire", "pulse", "sysdefault"] {
            out.push(preferred.to_string());
        }
        for name in enumerated {
            if out.len() >= MAX_ALSA_CANDIDATES {
                break;
            }
            let trimmed = name.trim();
            if trimmed.is_empty()
                || trimmed.bytes().any(|b| b == 0)
                || trimmed.eq_ignore_ascii_case("null")
                || trimmed.eq_ignore_ascii_case("discard")
                || out.iter().any(|existing| existing == trimmed)
            {
                continue;
            }
            out.push(trimmed.to_string());
        }
        out
    }

    pub(super) fn open_alsa_from_candidates<H>(
        candidates: &[String],
        mut try_open: impl FnMut(&str) -> Option<H>,
    ) -> Option<(String, H)> {
        for candidate in candidates {
            if let Some(handle) = try_open(candidate) {
                return Some((candidate.clone(), handle));
            }
        }
        None
    }

    struct AlsaStream {
        alsa: &'static Alsa,
        handle: *mut c_void,
    }

    impl AlsaStream {
        fn open(rate: u32) -> Option<Self> {
            let alsa = alsa()?;
            let enumerated = enumerate_alsa_playback_devices();
            let candidates = select_alsa_candidates(&enumerated);
            let (_, handle) = open_alsa_from_candidates(&candidates, |device| {
                let c_name = std::ffi::CString::new(device).ok()?;
                let mut handle = std::ptr::null_mut();
                // safety: handle receives an owned snd_pcm_t on success and is closed on failure or Drop
                unsafe {
                    if (alsa.open)(&mut handle, c_name.as_ptr(), SND_PCM_STREAM_PLAYBACK, 0) < 0
                        || handle.is_null()
                    {
                        return None;
                    }
                    let configured = (alsa.set_params)(
                        handle,
                        alsa.float_le,
                        SND_PCM_ACCESS_RW_INTERLEAVED,
                        2,
                        rate,
                        1,
                        ALSA_LATENCY_US,
                    );
                    if configured < 0 {
                        (alsa.close)(handle);
                        return None;
                    }
                }
                Some(handle)
            })?;
            Some(Self { alsa, handle })
        }

        fn write(&self, samples: &[f32], stop: &AtomicBool) -> bool {
            let total_frames = samples.len() / 2;
            alsa_write_loop(
                total_frames,
                |offset, remaining| {
                    // safety: handle is open and slice covers remaining stereo f32 frames
                    unsafe {
                        (self.alsa.writei)(
                            self.handle,
                            samples[offset * 2..].as_ptr().cast(),
                            remaining,
                        )
                    }
                },
                |err| {
                    // safety: recover handles xrun/suspend and returns >= 0 when ready to retry
                    unsafe { (self.alsa.recover)(self.handle, err, 1) }
                },
                || stop.load(Ordering::Acquire),
            )
        }
    }

    impl Drop for AlsaStream {
        fn drop(&mut self) {
            // safety: drop stops queued pcm frames immediately before closing the owned handle
            unsafe {
                if let Some(drop_pcm) = self.alsa.drop_pcm {
                    let _ = drop_pcm(self.handle);
                }
                (self.alsa.close)(self.handle);
            }
        }
    }

    enum Stream {
        Pulse(PulseStream),
        Alsa(AlsaStream),
    }

    impl Stream {
        fn open(rate: u32) -> Option<Self> {
            PulseStream::open(rate)
                .map(Self::Pulse)
                .or_else(|| AlsaStream::open(rate).map(Self::Alsa))
        }

        fn write(&self, samples: &[f32], stop: &AtomicBool) -> bool {
            match self {
                Self::Pulse(stream) => stream.write(samples),
                Self::Alsa(stream) => stream.write(samples, stop),
            }
        }
    }

    pub(super) fn play(
        rate: Option<u32>,
        render: &AudioRender,
        stop: &AtomicBool,
        opened: Sender<Result<u32, String>>,
    ) {
        let rate = rate.unwrap_or(48_000);
        let Some(stream) = Stream::open(rate) else {
            let _ = opened.send(Err("no PulseAudio, PipeWire or ALSA output".to_string()));
            return;
        };
        let _ = opened.send(Ok(rate));
        let mut stream = Some(stream);
        let chunk_frames = (rate as usize / 100).max(1);
        let mut chunk = vec![0.0; 2 * chunk_frames];
        let mut ever_ran = false;
        let mut stream_started = Instant::now();
        let mut stream_frames = 0u64;
        while !stop.load(Ordering::Acquire) {
            if !render.is_running() {
                // avoid filling the blocking pulse/alsa prebuffer with uncounted silence before startup
                let wait = if ever_ran {
                    TICK
                } else {
                    Duration::from_millis(1)
                };
                std::thread::park_timeout(wait);
                stream_started = Instant::now();
                stream_frames = 0;
                continue;
            }
            if !ever_ran {
                ever_ran = true;
                stream_started = Instant::now();
                stream_frames = 0;
            }
            match &stream {
                Some(current) => {
                    render.render(&mut chunk, 2);
                    if current.write(&chunk, stop) {
                        stream_frames += chunk_frames as u64;
                        if let Some(wait) =
                            stream_ahead_wait(stream_frames, rate, stream_started.elapsed())
                        {
                            std::thread::park_timeout(wait.min(TICK));
                        }
                    } else if !stop.load(Ordering::Acquire) {
                        // drop failing stream so the next turn paces by wall clock before retrying open
                        drop(stream.take());
                    }
                }
                None => {
                    pace(render, rate, stop, RETRY);
                    if !stop.load(Ordering::Acquire) {
                        stream = Stream::open(rate);
                        stream_started = Instant::now();
                        stream_frames = 0;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DesktopAudio, stream_ahead_wait};
    use ceri_engine::{Browser, ResourceBundle};
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    #[test]
    fn a_context_keeps_time_on_the_speakers_or_by_the_clock_without_them() {
        let mut resources = ResourceBundle::default();
        resources
            .insert(
                "/index.html",
                "text/html",
                b"<script>
                    const context = new AudioContext();
                    console.log(context.sampleRate + ' ' + context.state);
                    let closed = false;
                    setInterval(() => {
                        if (!closed) {
                            console.log(String(context.currentTime));
                        }
                    }, 10);
                    setTimeout(() => {
                        closed = true;
                        context.close().then(() => console.log(context.state));
                    }, 10000);
                </script>"
                    .to_vec(),
            )
            .expect("the page should be accepted");
        let mut browser = Browser::new(resources).with_audio_device(Rc::new(DesktopAudio));
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("the page should load");
        let logs = browser.console_logs();
        let (rate, state) = logs[0].split_once(' ').expect("rate and state");
        assert!((3000..=768_000).contains(&rate.parse::<u32>().expect("a rate")));
        assert_eq!(state, "running");

        let sample_time = |browser: &mut Browser| -> f64 {
            let before = browser.console_logs().len();
            browser
                .advance_time(10)
                .expect("the sample timer should run");
            let logs = browser.console_logs();
            assert!(logs.len() > before, "sample timer did not emit currentTime");
            logs.last().expect("a time").parse().expect("numeric time")
        };

        // synchronize past cold pulse/alsa/wasapi prebuffer startup before measuring steady-state pace
        let warmup_deadline = Instant::now() + Duration::from_secs(3);
        let mut audio_start = sample_time(&mut browser);
        let mut advanced_ms = 10u64;
        while audio_start < 0.06 && Instant::now() < warmup_deadline {
            std::thread::sleep(Duration::from_millis(10));
            audio_start = sample_time(&mut browser);
            advanced_ms += 10;
        }
        assert!(
            audio_start >= 0.06,
            "audio clock failed to advance past startup prebuffer: {audio_start}"
        );

        let wall_start = Instant::now();
        std::thread::sleep(Duration::from_millis(200));
        let audio_end = sample_time(&mut browser);
        advanced_ms += 10;
        let wall_elapsed = wall_start.elapsed().as_secs_f64();
        let audio_delta = audio_end - audio_start;
        let max_expected = wall_elapsed * 2.5 + 0.15;
        assert!(
            (0.08..=max_expected).contains(&audio_delta),
            "audio clock delta {audio_delta:.4}s out of bounds [0.08, {max_expected:.4}] for wall {wall_elapsed:.4}s (start={audio_start:.4}, end={audio_end:.4})"
        );

        let to_close = 10_000u64.saturating_sub(advanced_ms).saturating_add(10);
        browser
            .advance_time(to_close)
            .expect("the close timer should run");
        assert_eq!(
            browser.console_logs().last().map(String::as_str),
            Some("closed")
        );
    }

    #[test]
    fn stream_ahead_wait_bounds_unpaced_sinks_without_slowing_real_hardware() {
        // real hardware within 120ms prebuffer budget incurs zero throttling
        assert_eq!(stream_ahead_wait(4_800, 48_000, Duration::ZERO), None);
        assert_eq!(
            stream_ahead_wait(19_200, 48_000, Duration::from_millis(300)),
            None
        );
        // runaway sink 200ms ahead of wall clock + 120ms headroom is paced by ~80ms
        let wait = stream_ahead_wait(14_400, 48_000, Duration::from_millis(100))
            .expect("runaway sink must be throttled");
        assert!(
            (Duration::from_millis(75)..=Duration::from_millis(85)).contains(&wait),
            "{wait:?}"
        );
        assert_eq!(stream_ahead_wait(480, 0, Duration::ZERO), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn alsa_dynamic_loader_resolves_float_le_format() {
        let alsa = super::speakers::alsa().expect("libasound.so.2 should load on linux");
        assert_eq!(alsa.float_le, 14);
        assert!(alsa.drop_pcm.is_some());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn alsa_write_loop_recovers_xrun_handles_short_writes_and_bounds_retries() {
        use super::speakers::alsa_write_loop;

        // partial write + single epipe underrun recovery + final write succeeds
        let mut calls = 0usize;
        let mut recoveries = 0usize;
        let ok = alsa_write_loop(
            480,
            |offset, remaining| {
                calls += 1;
                match calls {
                    1 => {
                        assert_eq!((offset, remaining), (0, 480));
                        180
                    }
                    2 => -32, // -EPIPE underrun
                    3 => {
                        assert_eq!((offset, remaining), (180, 300));
                        300
                    }
                    _ => unreachable!(),
                }
            },
            |err| {
                assert_eq!(err, -32);
                recoveries += 1;
                0
            },
            || false,
        );
        assert!(ok);
        assert_eq!((calls, recoveries), (3, 1));

        // persistent xrun errors abort cleanly after bounded retry limit
        let mut spin_recoveries = 0usize;
        let bounded = alsa_write_loop(
            480,
            |_, _| -32,
            |_| {
                spin_recoveries += 1;
                0
            },
            || false,
        );
        assert!(!bounded);
        assert_eq!(spin_recoveries, 8);

        // unrecoverable error, zero-frame write, and stop signal each fail fast
        assert!(!alsa_write_loop(480, |_, _| -19, |_| -19, || false));
        assert!(!alsa_write_loop(480, |_, _| 0, |_| 0, || false));
        assert!(!alsa_write_loop(480, |_, _| 480, |_| 0, || true));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn alsa_device_enumeration_and_candidate_fallback_selection() {
        use super::speakers::{
            alsa, enumerate_alsa_capture_devices, enumerate_alsa_playback_devices,
            open_alsa_from_candidates, select_alsa_candidates,
        };

        let api = alsa().expect("libasound.so.2 should load on linux");
        assert!(api.device_name_hint.is_some());
        assert!(api.device_name_get_hint.is_some());
        assert!(api.device_name_free_hint.is_some());

        // live hint queries must never panic and must omit null/discard/empty entries
        for live in [
            enumerate_alsa_playback_devices(),
            enumerate_alsa_capture_devices(),
        ] {
            for name in &live {
                assert!(!name.is_empty());
                assert!(!name.eq_ignore_ascii_case("null"));
                assert!(!name.eq_ignore_ascii_case("discard"));
            }
        }

        let mock_enum: Vec<String> = vec![
            "".into(),
            "null".into(),
            "DISCARD".into(),
            "bad\0name".into(),
            "pulse".into(),
            "plughw:CARD=PCH,DEV=0".into(),
            "plughw:CARD=PCH,DEV=0".into(),
            "hw:CARD=USB,DEV=0".into(),
            "dmix:0".into(),
            "extra1".into(),
            "extra2".into(),
            "extra3".into(),
            "extra4".into(),
            "extra5".into(),
            "extra6".into(),
            "extra7".into(),
        ];
        let candidates = select_alsa_candidates(&mock_enum);
        assert_eq!(candidates.len(), 12);
        assert_eq!(
            &candidates[..6],
            &[
                "default",
                "pipewire",
                "pulse",
                "sysdefault",
                "plughw:CARD=PCH,DEV=0",
                "hw:CARD=USB,DEV=0"
            ]
        );
        assert!(!candidates.iter().any(|c| c == "null" || c == "DISCARD"));

        // multi-device fallback skips failing sinks and selects the first working playback device
        let mut tried = Vec::new();
        let selected = open_alsa_from_candidates(&candidates, |name| {
            tried.push(name.to_string());
            (name == "hw:CARD=USB,DEV=0").then_some(42u32)
        });
        assert_eq!(selected, Some(("hw:CARD=USB,DEV=0".to_string(), 42)));
        assert_eq!(tried.len(), 6);

        // when every candidate fails, fallback returns None so play() uses wall-clock pacing
        assert_eq!(
            open_alsa_from_candidates::<u32>(&candidates, |_| None),
            None
        );
    }
}
