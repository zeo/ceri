// the microphones Windows lists, each opened on a thread of its own as float stereo

use ceri_engine::{DeviceError, MicrophoneInfo, MicrophoneInput, MicrophoneSound, Microphones};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, HANDLE, PROPERTYKEY};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    DEVICE_STATE_ACTIVE, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVEFORMATEX, eCapture, eConsole,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{GUID, HSTRING, Result};

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
// PKEY_Device_FriendlyName
const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

pub(crate) struct DesktopMicrophones;

// a microphone that records until this is dropped
pub struct Recording {
    rate: u32,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MicrophoneInput for Recording {
    fn sample_rate(&self) -> u32 {
        self.rate
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(crate) struct Com;

impl Com {
    pub(crate) fn start() -> Result<Self> {
        // SAFETY: balanced by the drop below on the same thread
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        Ok(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: balances the initialization in start
        unsafe { CoUninitialize() };
    }
}

struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateEventW and nothing uses it after this
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn devices() -> Result<IMMDeviceEnumerator> {
    // SAFETY: plain object creation on a thread COM is started on
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn describe(device: &IMMDevice) -> Result<MicrophoneInfo> {
    // SAFETY: GetId hands over a CoTaskMemAlloc string, freed once it is copied
    unsafe {
        let id = device.GetId()?;
        let text = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0 as _));
        let name = device
            .OpenPropertyStore(STGM_READ)?
            .GetValue(&FRIENDLY_NAME)?
            .to_string();
        Ok(MicrophoneInfo { id: text, name })
    }
}

pub(crate) fn found() -> Result<Vec<MicrophoneInfo>> {
    let _com = Com::start()?;
    let devices = devices()?;
    let mut found = Vec::new();
    // SAFETY: the collection is only read, within the count it gives
    unsafe {
        let active = devices.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
        for index in 0..active.GetCount()? {
            if let Ok(info) = active.Item(index).and_then(|device| describe(&device)) {
                found.push(info);
            }
        }
        if let Ok(first) = devices
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .and_then(|device| describe(&device))
        {
            found.sort_by_key(|info| info.id != first.id);
        }
    }
    Ok(found)
}

// what heard gets is interleaved left and right samples from -1 to 1
pub(crate) fn listen(
    id: &str,
    mut heard: impl FnMut(&[f32]) + Send + 'static,
    lost: impl FnOnce() + Send + 'static,
) -> std::result::Result<Recording, DeviceError> {
    let stop = Arc::new(AtomicBool::new(false));
    let (opened, answer) = channel();
    let thread = std::thread::Builder::new()
        .name("ceri-microphone-in".to_string())
        .spawn({
            let (id, stop) = (HSTRING::from(id), stop.clone());
            move || {
                if let Err(error) = record(&id, &mut heard, &stop, &opened) {
                    let _ = opened.send(Err(error));
                    lost();
                }
            }
        })
        .map_err(|_| DeviceError::Failed)?;
    let mut recording = Recording {
        rate: 0,
        stop,
        thread: Some(thread),
    };
    match answer.recv() {
        Ok(Ok(rate)) => {
            recording.rate = rate;
            Ok(recording)
        }
        Ok(Err(error)) if error.code() == E_ACCESSDENIED => Err(DeviceError::Denied),
        _ => Err(DeviceError::Failed),
    }
}

impl Microphones for DesktopMicrophones {
    fn list(&self) -> Vec<MicrophoneInfo> {
        found().unwrap_or_default()
    }

    fn open(
        &self,
        id: &str,
        sound: MicrophoneSound,
    ) -> std::result::Result<Box<dyn MicrophoneInput>, DeviceError> {
        let lost = sound.clone();
        let recording = listen(id, move |samples| sound.write(samples), move || lost.lose())?;
        Ok(Box::new(recording))
    }
}

// runs until stopped, or fails when the device does
fn record(
    id: &HSTRING,
    heard: &mut dyn FnMut(&[f32]),
    stop: &AtomicBool,
    opened: &Sender<Result<u32>>,
) -> Result<()> {
    let _com = Com::start()?;
    // SAFETY: the calls follow WASAPI's documented order, initialize before the rest, and the
    // mix format is freed with the allocator that made it
    let (client, input, event, rate) = unsafe {
        let event = Event(CreateEventW(None, false, false, None)?);
        let client: IAudioClient = devices()?.GetDevice(id)?.Activate(CLSCTX_ALL, None)?;
        let mix = client.GetMixFormat()?;
        let rate = (*mix).nSamplesPerSec;
        CoTaskMemFree(Some(mix as _));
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
        let input: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        (client, input, event, rate)
    };
    let _ = opened.send(Ok(rate));
    let mut read = Ok(());
    while read.is_ok() && !stop.load(Ordering::Acquire) {
        // SAFETY: the event outlives the wait
        unsafe { WaitForSingleObject(event.0, 200) };
        read = take(&input, heard);
    }
    // SAFETY: stopping a started client has no preconditions
    let _ = unsafe { client.Stop() };
    read
}

fn take(input: &IAudioCaptureClient, heard: &mut dyn FnMut(&[f32])) -> Result<()> {
    // SAFETY: GetBuffer lends frames of 8 bytes each until ReleaseBuffer takes them back
    unsafe {
        while input.GetNextPacketSize()? > 0 {
            let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
            input.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
            let samples = 2 * frames as usize;
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                heard(&vec![0.0; samples]);
            } else {
                heard(std::slice::from_raw_parts(data.cast::<f32>(), samples));
            }
            input.ReleaseBuffer(frames)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // lists only, so a test run records nothing
    #[test]
    fn listed_microphones_have_names_and_ids_of_their_own() {
        let found = DesktopMicrophones.list();
        for (index, info) in found.iter().enumerate() {
            assert!(!info.id.is_empty() && !info.name.is_empty());
            assert!(found[..index].iter().all(|other| other.id != info.id));
        }
    }
}
