// the cameras Windows lists, each opened on a thread of its own as pictures of four bytes a pixel

use crate::microphones::Com;
use ceri_engine::{
    CameraFacing, CameraInfo, CameraInput, CameraPictures, CameraShape, Cameras, DeviceError,
};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, OnceLock};
use windows::Devices::Enumeration::{DeviceInformation, Panel};
use windows::Win32::Foundation::{E_ACCESSDENIED, E_FAIL, ERROR_NOT_FOUND};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFMediaSource, IMFMediaType, IMFSample, IMFSourceReader,
    MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_ERROR, MF_VERSION, MFMediaType_Video, MFSTARTUP_LITE, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{Error, GUID, HRESULT, HSTRING, Interface, PCSTR, PCWSTR, PWSTR, Result, s, w};

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const TICKS: f64 = 10_000_000.0;
const NO_SUCH_CAMERA: HRESULT = ERROR_NOT_FOUND.to_hresult();

pub(crate) struct DesktopCameras;

type Export = unsafe extern "system" fn() -> isize;
type StartupFn = unsafe extern "system" fn(u32, u32) -> HRESULT;
type CreateFn = unsafe extern "system" fn(*mut *mut c_void, u32) -> HRESULT;
type CreateTypeFn = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
type EnumFn = unsafe extern "system" fn(*mut c_void, *mut *mut *mut c_void, *mut u32) -> HRESULT;
type ReaderFn = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT;

// an edition of windows without media features has none of these libraries
struct MediaFoundation {
    create_attributes: CreateFn,
    create_media_type: CreateTypeFn,
    list_devices: EnumFn,
    create_reader: ReaderFn,
}

fn export(library: PCWSTR, name: PCSTR) -> Result<Export> {
    // SAFETY: both names are literals, and a system library loaded once is never unloaded
    unsafe { GetProcAddress(LoadLibraryW(library)?, name) }.ok_or_else(Error::from_thread)
}

fn media_foundation() -> Result<&'static MediaFoundation> {
    static LOADED: OnceLock<Result<MediaFoundation>> = OnceLock::new();
    let load = || {
        // SAFETY: each export has the signature Windows documents for its name
        unsafe {
            let startup = std::mem::transmute::<Export, StartupFn>(export(
                w!("mfplat.dll"),
                s!("MFStartup"),
            )?);
            startup(MF_VERSION, MFSTARTUP_LITE).ok()?;
            Ok(MediaFoundation {
                create_attributes: std::mem::transmute::<Export, CreateFn>(export(
                    w!("mfplat.dll"),
                    s!("MFCreateAttributes"),
                )?),
                create_media_type: std::mem::transmute::<Export, CreateTypeFn>(export(
                    w!("mfplat.dll"),
                    s!("MFCreateMediaType"),
                )?),
                list_devices: std::mem::transmute::<Export, EnumFn>(export(
                    w!("mf.dll"),
                    s!("MFEnumDeviceSources"),
                )?),
                create_reader: std::mem::transmute::<Export, ReaderFn>(export(
                    w!("mfreadwrite.dll"),
                    s!("MFCreateSourceReaderFromMediaSource"),
                )?),
            })
        }
    };
    LOADED.get_or_init(load).as_ref().map_err(Clone::clone)
}

// what a call that hands an object over through its last parameter gave
fn made<T: Interface>(make: impl FnOnce(*mut *mut c_void) -> HRESULT) -> Result<T> {
    let mut raw = std::ptr::null_mut();
    make(&mut raw).ok()?;
    if raw.is_null() {
        return Err(E_FAIL.into());
    }
    // SAFETY: the call succeeded and passed on the one reference that raw holds
    Ok(unsafe { T::from_raw(raw) })
}

fn attributes() -> Result<IMFAttributes> {
    let api = media_foundation()?;
    // SAFETY: the out pointer is good for the call
    made(|raw| unsafe { (api.create_attributes)(raw, 2) })
}

fn devices() -> Result<Vec<IMFActivate>> {
    let api = media_foundation()?;
    let wanted = attributes()?;
    let (mut list, mut count) = (std::ptr::null_mut(), 0);
    // SAFETY: the list comes from CoTaskMemAlloc and holds count references, each taken over once
    unsafe {
        wanted.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
        (api.list_devices)(wanted.as_raw(), &mut list, &mut count).ok()?;
        if list.is_null() {
            return Ok(Vec::new());
        }
        let found = (0..count as usize)
            .map(|index| *list.add(index))
            .filter(|raw| !raw.is_null())
            .map(|raw| IMFActivate::from_raw(raw))
            .collect();
        CoTaskMemFree(Some(list.cast()));
        Ok(found)
    }
}

fn text(device: &IMFActivate, key: &GUID) -> Result<String> {
    let (mut text, mut length) = (PWSTR::null(), 0);
    // SAFETY: the string is ours once the call succeeds, and freed after it is copied
    unsafe {
        device.GetAllocatedString(key, &mut text, &mut length)?;
        let copied = text.to_string().unwrap_or_default();
        CoTaskMemFree(Some(text.0.cast()));
        Ok(copied)
    }
}

fn id_of(device: &IMFActivate) -> Result<String> {
    text(
        device,
        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
    )
}

// which way a camera built into the computer looks
fn facing(id: &str) -> Option<CameraFacing> {
    let about = DeviceInformation::CreateFromIdAsync(&HSTRING::from(id)).ok()?;
    match about.join().ok()?.EnclosureLocation().ok()?.Panel().ok()? {
        Panel::Front => Some(CameraFacing::User),
        Panel::Back => Some(CameraFacing::Environment),
        _ => None,
    }
}

// lists without opening any
pub(crate) fn found() -> Result<Vec<CameraInfo>> {
    let _com = Com::start()?;
    let mut found = Vec::new();
    for device in devices()? {
        let id = id_of(&device)?;
        found.push(CameraInfo {
            name: text(&device, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)?,
            facing: facing(&id),
            id,
        });
    }
    Ok(found)
}

// a source that lets its camera go when dropped
struct Source(IMFMediaSource);

impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: shutting a source down has no preconditions
        let _ = unsafe { self.0.Shutdown() };
    }
}

fn activate(id: &str) -> Result<Source> {
    for device in devices()? {
        if id_of(&device).is_ok_and(|known| known == id) {
            // SAFETY: a plain call on a live object
            return unsafe { device.ActivateObject() }.map(Source);
        }
    }
    Err(NO_SUCH_CAMERA.into())
}

fn reader(source: &Source) -> Result<IMFSourceReader> {
    let api = media_foundation()?;
    let wanted = attributes()?;
    // SAFETY: both objects outlive the call
    unsafe {
        wanted.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        made(|raw| (api.create_reader)(source.0.as_raw(), wanted.as_raw(), raw))
    }
}

fn pair(kind: &IMFMediaType, key: &GUID) -> Result<(u32, u32)> {
    // SAFETY: a plain read of an attribute
    let packed = unsafe { kind.GetUINT64(key) }?;
    Ok(((packed >> 32) as u32, packed as u32))
}

fn shape_of(kind: &IMFMediaType) -> Result<CameraShape> {
    let (width, height) = pair(kind, &MF_MT_FRAME_SIZE)?;
    let (pictures, seconds) = pair(kind, &MF_MT_FRAME_RATE)?;
    if width == 0 || height == 0 || pictures == 0 || seconds == 0 {
        return Err(E_FAIL.into());
    }
    Ok(CameraShape {
        width,
        height,
        rate: f64::from(pictures) / f64::from(seconds),
    })
}

fn native_shapes(reader: &IMFSourceReader) -> Vec<(u32, CameraShape)> {
    (0..)
        // SAFETY: an index past the last answers with an error
        .map_while(|index| {
            Some((
                index,
                unsafe { reader.GetNativeMediaType(VIDEO, index) }.ok()?,
            ))
        })
        .filter_map(|(index, kind)| Some((index, shape_of(&kind).ok()?)))
        .collect()
}

pub(crate) fn shapes(id: &str) -> Result<Vec<CameraShape>> {
    let _com = Com::start()?;
    let source = activate(id)?;
    let mut shapes: Vec<CameraShape> = Vec::new();
    for (_, shape) in native_shapes(&reader(&source)?) {
        if !shapes.contains(&shape) {
            shapes.push(shape);
        }
    }
    Ok(shapes)
}

pub(crate) fn device_error(error: &Error) -> DeviceError {
    match error.code() {
        E_ACCESSDENIED => DeviceError::Denied,
        NO_SUCH_CAMERA => DeviceError::Missing,
        _ => DeviceError::Failed,
    }
}

// a camera that films until this is dropped. a camera that hangs must not hold up whoever
// drops it, so nobody waits for its thread, which ends with the picture in progress
pub struct Filming(Arc<AtomicBool>);

impl CameraInput for Filming {}

impl Drop for Filming {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

// what seen gets is a picture's width, height and rows, in blue, green, red, unused order
pub(crate) fn film(
    id: &str,
    shape: CameraShape,
    seen: impl FnMut(u32, u32, &[u8]) + Send + 'static,
    lost: impl FnOnce() + Send + 'static,
) -> std::result::Result<Filming, DeviceError> {
    let stop = Arc::new(AtomicBool::new(false));
    let (opened, answer) = channel();
    let filming = Filming(stop.clone());
    std::thread::Builder::new()
        .name("ceri-camera".to_string())
        .spawn({
            let id = id.to_string();
            move || {
                let mut opened = Some(opened);
                let mut ready = || {
                    if let Some(opened) = opened.take() {
                        let _ = opened.send(Ok(()));
                    }
                };
                if let Err(error) = take(&id, shape, seen, &stop, &mut ready) {
                    match opened.take() {
                        Some(opened) => drop(opened.send(Err(error))),
                        None => lost(),
                    }
                }
            }
        })
        .map_err(|_| DeviceError::Failed)?;
    match answer.recv() {
        Ok(Ok(())) => Ok(filming),
        Ok(Err(error)) => Err(device_error(&error)),
        Err(_) => Err(DeviceError::Failed),
    }
}

struct Rows {
    width: u32,
    height: u32,
    // bytes from one row to the next, below zero where the last row comes first
    stride: i32,
}

fn rows_of(reader: &IMFSourceReader) -> Result<Rows> {
    // SAFETY: plain reads of the type the reader now gives
    let kind = unsafe { reader.GetCurrentMediaType(VIDEO) }?;
    let (width, height) = pair(&kind, &MF_MT_FRAME_SIZE)?;
    let stride = unsafe { kind.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map_or(width as i32 * 4, |stride| stride as i32);
    Ok(Rows {
        width,
        height,
        stride,
    })
}

// runs until stopped, or fails when the device does; the first picture says that it works
fn take(
    id: &str,
    shape: CameraShape,
    mut seen: impl FnMut(u32, u32, &[u8]),
    stop: &AtomicBool,
    ready: &mut dyn FnMut(),
) -> Result<()> {
    let _com = Com::start()?;
    let source = activate(id)?;
    let reader = reader(&source)?;
    // the shape asked for may take fewer pictures than the camera does
    let native = native_shapes(&reader)
        .into_iter()
        .filter(|(_, native)| {
            (native.width, native.height) == (shape.width, shape.height)
                && native.rate + 0.01 >= shape.rate
        })
        .min_by(|(_, one), (_, other)| one.rate.total_cmp(&other.rate))
        .map(|(index, _)| index)
        .ok_or(NO_SUCH_CAMERA)?;
    let api = media_foundation()?;
    // SAFETY: the calls set a native type and then the one to convert it to, as documented
    unsafe {
        let taken = reader.GetNativeMediaType(VIDEO, native)?;
        reader.SetCurrentMediaType(VIDEO, None, &taken)?;
        let wanted: IMFMediaType = made(|raw| (api.create_media_type)(raw))?;
        wanted.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        wanted.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        reader.SetCurrentMediaType(VIDEO, None, &wanted)?;
        reader.SetStreamSelection(VIDEO, true)?;
    }
    let mut rows = rows_of(&reader)?;
    let mut picture = Vec::new();
    let mut due = f64::NEG_INFINITY;
    while !stop.load(Ordering::Acquire) {
        let (mut flags, mut time, mut sample) = (0, 0, None);
        // SAFETY: a synchronous read into locals that outlive the call
        unsafe {
            reader.ReadSample(
                VIDEO,
                0,
                None,
                Some(&mut flags),
                Some(&mut time),
                Some(&mut sample),
            )
        }?;
        let flags = flags as i32;
        if flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) != 0 {
            return Err(E_FAIL.into());
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 != 0 {
            rows = rows_of(&reader)?;
        }
        let Some(sample) = sample else {
            continue;
        };
        let time = time as f64 / TICKS;
        // a picture may come a little before its time
        if time + 0.25 / shape.rate < due {
            continue;
        }
        due = due.max(time - 1.0 / shape.rate) + 1.0 / shape.rate;
        copy_picture(&sample, &rows, &mut picture)?;
        ready();
        seen(rows.width, rows.height, &picture);
    }
    Ok(())
}

fn copy_picture(sample: &IMFSample, rows: &Rows, picture: &mut Vec<u8>) -> Result<()> {
    picture.clear();
    let (mut data, mut length) = (std::ptr::null_mut(), 0);
    // SAFETY: the buffer lends length bytes until it is unlocked, and rows are cut from those
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        buffer.Lock(&mut data, None, Some(&mut length))?;
        let bytes = std::slice::from_raw_parts(data, length as usize);
        copy_rows(bytes, rows, picture);
        buffer.Unlock()?;
    }
    if picture.is_empty() {
        return Err(E_FAIL.into());
    }
    Ok(())
}

// rows from the top down, nothing where the bytes do not reach
fn copy_rows(bytes: &[u8], rows: &Rows, picture: &mut Vec<u8>) {
    let (width, height) = (rows.width as usize * 4, rows.height as usize);
    let step = rows.stride.unsigned_abs() as usize;
    if step < width || bytes.len() < step * height {
        return;
    }
    for row in 0..height {
        let at = if rows.stride < 0 {
            height - 1 - row
        } else {
            row
        } * step;
        picture.extend_from_slice(&bytes[at..at + width]);
    }
}

impl Cameras for DesktopCameras {
    fn list(&self) -> Vec<CameraInfo> {
        found().unwrap_or_default()
    }

    fn shapes(&self, id: &str) -> std::result::Result<Vec<CameraShape>, DeviceError> {
        shapes(id).map_err(|error| device_error(&error))
    }

    fn open(
        &self,
        id: &str,
        shape: CameraShape,
        pictures: CameraPictures,
    ) -> std::result::Result<Box<dyn CameraInput>, DeviceError> {
        let lost = pictures.clone();
        let filming = film(
            id,
            shape,
            move |width, height, rows| pictures.show(width, height, rows),
            move || lost.lose(),
        )?;
        Ok(Box::new(filming))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_come_from_the_top_down_whichever_way_a_camera_stores_them() {
        let bytes: Vec<u8> = (0..24).collect();
        let copied = |stride, height| {
            let mut picture = Vec::new();
            let rows = Rows {
                width: 2,
                height,
                stride,
            };
            copy_rows(&bytes, &rows, &mut picture);
            picture
        };
        assert_eq!(
            copied(12, 2),
            [0, 1, 2, 3, 4, 5, 6, 7, 12, 13, 14, 15, 16, 17, 18, 19]
        );
        assert_eq!(
            copied(-8, 3),
            [&bytes[16..], &bytes[8..16], &bytes[..8]].concat()
        );
        assert!(copied(8, 4).is_empty());
        assert!(copied(4, 2).is_empty());
    }
}
