use crate::dialog::{
    FileDialog, FileFilter, InputDialog, MessageButtons, MessageDialog, MessageLevel,
};
use ceri_engine::{
    ClipboardProvider, FilePicker, FilePickerRequest, FileSelection, LinkOpener, NavigationError,
    PathPickerKind, PathPickerRequest, ScriptDialogs, TimeZone, mime_type_for,
};
use std::path::{Path, PathBuf};

const MAX_PICKED_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Default)]
pub struct DesktopClipboard {
    // x11 and wayland serve pasted text from the copying process, so the connection lives as
    // long as the app and hands its text to a clipboard manager when dropped
    #[cfg(all(unix, not(target_os = "macos")))]
    connection: std::cell::RefCell<Option<arboard::Clipboard>>,
}

impl ClipboardProvider for DesktopClipboard {
    fn read_text(&self) -> Result<String, NavigationError> {
        platform::read_clipboard_text(self).map_err(NavigationError::Clipboard)
    }

    fn write_text(&self, text: &str) -> Result<(), NavigationError> {
        platform::write_clipboard_text(self, text).map_err(NavigationError::Clipboard)
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    fn read_image(&self) -> Result<Option<(String, Vec<u8>)>, NavigationError> {
        platform::read_clipboard_image().map_err(NavigationError::Clipboard)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn read_image(&self) -> Result<Option<(String, Vec<u8>)>, NavigationError> {
        platform::read_clipboard_image(self).map_err(NavigationError::Clipboard)
    }

    #[cfg(target_os = "windows")]
    fn write_image(&self, _mime_type: &str, bytes: &[u8]) -> Result<(), NavigationError> {
        let (width, height, rgba) = ceri_engine::decode_rgba(bytes).ok_or_else(|| {
            NavigationError::Clipboard("the picture could not be decoded".to_string())
        })?;
        let png = ceri_engine::png_from_rgba(width, height, &rgba);
        platform::write_clipboard_image(&png, &dib_from_rgba(width, height, &rgba))
            .map_err(NavigationError::Clipboard)
    }

    #[cfg(target_os = "macos")]
    fn write_image(&self, _mime_type: &str, bytes: &[u8]) -> Result<(), NavigationError> {
        let (width, height, rgba) = ceri_engine::decode_rgba(bytes).ok_or_else(|| {
            NavigationError::Clipboard("the picture could not be decoded".to_string())
        })?;
        platform::write_clipboard_image(&ceri_engine::png_from_rgba(width, height, &rgba))
            .map_err(NavigationError::Clipboard)
    }
}

// straight RGBA rows as a device independent bitmap: a forty byte header, then blue, green,
// red and alpha rows from the bottom up, as most programs that paste read them
#[cfg(any(target_os = "windows", test))]
fn dib_from_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let Some(size) = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
    else {
        return Vec::new();
    };
    if size == 0 || rgba.len() < size {
        return Vec::new();
    }
    let mut dib = Vec::with_capacity(40 + size);
    for value in [40, width, height] {
        dib.extend_from_slice(&value.to_le_bytes());
    }
    dib.extend_from_slice(&1_u16.to_le_bytes());
    dib.extend_from_slice(&32_u16.to_le_bytes());
    dib.extend_from_slice(&0_u32.to_le_bytes());
    dib.extend_from_slice(&(size as u32).to_le_bytes());
    dib.extend_from_slice(&[0; 16]);
    let stride = width as usize * 4;
    for row in rgba[..size].chunks_exact(stride).rev() {
        for pixel in row.as_chunks::<4>().0 {
            dib.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    dib
}

#[cfg(any(target_os = "windows", test))]
fn extract_bitfield_channel(word: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    if max_val == 0 {
        return 0;
    }
    let raw = (word & mask) >> shift;
    ((u64::from(raw) * 255 + u64::from(max_val) / 2) / u64::from(max_val)) as u8
}

// the size and RGBA pixels of a device independent bitmap as the clipboard packs one: a
// header, any colour masks, then rows of blue, green, red from the bottom up unless the
// height is negative
#[cfg(any(target_os = "windows", test))]
fn dib_pixels(dib: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let long = |at: usize| Some(i32::from_le_bytes(dib.get(at..at + 4)?.try_into().ok()?));
    let dword = |at: usize| Some(u32::from_le_bytes(dib.get(at..at + 4)?.try_into().ok()?));
    let header = usize::try_from(long(0)?).ok().filter(|size| *size >= 40)?;
    let (width, height) = (long(4)?, long(8)?);
    let bits = u16::from_le_bytes(dib.get(14..16)?.try_into().ok()?);
    let compression = long(16)?;
    // uncompressed rows, or the same with the masks spelled out
    if width <= 0 || height == 0 || !matches!(bits, 24 | 32) || !matches!(compression, 0 | 3) {
        return None;
    }
    let (columns, rows) = (width as usize, height.unsigned_abs() as usize);
    if columns.checked_mul(rows)? > 1 << 26 {
        return None;
    }
    // a forty byte header keeps its three masks after it, and larger ones hold them
    let masks = if compression == 3 && header == 40 {
        12
    } else {
        0
    };
    let bitfield_masks = if compression == 3 && bits == 32 {
        let r = dword(40)?;
        let g = dword(44)?;
        let b = dword(48)?;
        let a = if header >= 56 { dword(52)? } else { 0 };
        (r != 0 && g != 0 && b != 0).then_some((r, g, b, a))
    } else {
        None
    };
    let palette = usize::try_from(long(32)?).ok()?.checked_mul(4)?;
    let each = usize::from(bits / 8);
    let stride = (columns * each + 3) & !3;
    let start = header.checked_add(masks)?.checked_add(palette)?;
    let packed = dib.get(start..start.checked_add(stride.checked_mul(rows)?)?)?;
    let mut rgba = Vec::with_capacity(columns * rows * 4);
    for row in 0..rows {
        let source = if height > 0 { rows - 1 - row } else { row };
        let line = &packed[source * stride..][..columns * each];
        for pixel in line.chunks_exact(each) {
            if let Some((r_mask, g_mask, b_mask, a_mask)) = bitfield_masks {
                let word = u32::from_le_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]);
                let alpha = if a_mask != 0 {
                    extract_bitfield_channel(word, a_mask)
                } else {
                    let used = r_mask | g_mask | b_mask;
                    if used == 0x00ff_ffff { pixel[3] } else { 255 }
                };
                rgba.extend([
                    extract_bitfield_channel(word, r_mask),
                    extract_bitfield_channel(word, g_mask),
                    extract_bitfield_channel(word, b_mask),
                    alpha,
                ]);
            } else {
                let alpha = if each == 4 { pixel[3] } else { 255 };
                rgba.extend([pixel[2], pixel[1], pixel[0], alpha]);
            }
        }
    }
    // thirty two bits with no alpha anywhere is a solid picture, as most screenshots are
    if rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0) {
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
    }
    Some((columns as u32, rows as u32, rgba))
}

#[cfg(any(target_os = "windows", test))]
fn decode_utf16_bounded(units: &[u16]) -> String {
    let end = units
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

// the operating system's time zone rules, so script Date objects show local time
pub struct DesktopTimeZone;

impl TimeZone for DesktopTimeZone {
    fn offset_minutes(&self, utc_milliseconds: f64) -> i32 {
        platform::local_offset_minutes(utc_milliseconds)
    }

    fn name(&self, utc_milliseconds: f64) -> Option<String> {
        platform::zone_name(utc_milliseconds)
    }

    fn worker_copy(&self) -> Option<Box<dyn TimeZone + Send>> {
        Some(Box::new(Self))
    }
}

// the user's region setting as a BCP 47 tag, so Intl formats dates and numbers the way the OS does
pub fn user_locale() -> Option<String> {
    platform::user_locale()
}

// turns a POSIX locale such as en_GB.UTF-8@euro into en-GB
#[cfg(any(not(target_os = "windows"), test))]
fn posix_locale_tag(value: &str) -> Option<String> {
    let name = value.split(['.', '@']).next()?;
    (!name.is_empty() && name != "C" && name != "POSIX").then(|| name.replace('_', "-"))
}

pub struct DesktopLinks;

// a page's links out of the app open in the system's handler, as far as tauri's default opener
// scope goes: web, mail and phone links
impl LinkOpener for DesktopLinks {
    fn open(&self, url: &str) {
        if !crate::opener::page_may_open(url) {
            eprintln!("a page tried to open {url}, which pages may not open");
            return;
        }
        if let Err(error) = crate::opener::open_url(url) {
            eprintln!("could not open {url}: {error}");
        }
    }
}

pub struct DesktopDialogs;

// a page without a title borrows the app's name for the dialog's
fn dialog_title(title: &str) -> String {
    if !title.is_empty() {
        return title.to_string();
    }
    std::env::current_exe()
        .ok()
        .and_then(|path| Some(path.file_stem()?.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

impl ScriptDialogs for DesktopDialogs {
    fn alert(&self, title: &str, message: &str) {
        let shown = MessageDialog {
            title: dialog_title(title),
            text: message.to_string(),
            ..Default::default()
        }
        .show();
        if let Err(error) = shown {
            eprintln!("could not show an alert: {error}");
        }
    }

    fn confirm(&self, title: &str, message: &str) -> bool {
        MessageDialog {
            title: dialog_title(title),
            text: message.to_string(),
            buttons: MessageButtons::OkCancel,
            ..Default::default()
        }
        .show()
        .unwrap_or_else(|error| {
            eprintln!("could not show a confirm: {error}");
            false
        })
    }

    fn prompt(&self, title: &str, message: &str, default: &str) -> Option<String> {
        InputDialog {
            title: dialog_title(title),
            text: message.to_string(),
            default: default.to_string(),
        }
        .show()
        .unwrap_or_else(|error| {
            eprintln!("could not show a prompt: {error}");
            None
        })
    }
}

pub struct DesktopFilePicker;

impl FilePicker for DesktopFilePicker {
    fn pick_files(
        &self,
        request: &FilePickerRequest,
    ) -> Result<Option<Vec<FileSelection>>, NavigationError> {
        let chosen = FileDialog {
            filters: crate::dialog::accept_filters(request.accept()),
            multiple: request.multiple(),
            ..Default::default()
        }
        .open_files()
        .map_err(NavigationError::FilePicker)?;
        let Some(chosen) = chosen else {
            return Ok(None);
        };
        let mut selections = Vec::with_capacity(chosen.len());
        for path in chosen {
            selections.push(read_selection(&path)?);
        }
        Ok(Some(selections))
    }

    fn pick_paths(
        &self,
        request: &PathPickerRequest,
    ) -> Result<Option<Vec<PathBuf>>, NavigationError> {
        let mut filters: Vec<FileFilter> = request
            .types
            .iter()
            .map(|kind| FileFilter {
                name: match kind.description.as_str() {
                    "" => kind.extensions.join(", "),
                    description => description.to_string(),
                },
                extensions: kind.extensions.clone(),
            })
            .collect();
        if request.any_file && !filters.is_empty() {
            filters.push(FileFilter {
                name: "All files".to_string(),
                extensions: vec!["*".to_string()],
            });
        }
        let dialog = FileDialog {
            default_path: request.suggested_name.as_ref().map(PathBuf::from),
            filters,
            multiple: request.multiple,
            ..Default::default()
        };
        match request.kind {
            PathPickerKind::Open => dialog.open_files(),
            PathPickerKind::Save => dialog.save_file().map(|path| path.map(|path| vec![path])),
            PathPickerKind::Directory => dialog.open_folders(),
        }
        .map_err(NavigationError::FilePicker)
    }

    fn confirm_access(&self, path: &Path, write: bool) -> bool {
        let action = if write { "save changes to" } else { "read" };
        MessageDialog {
            title: "Allow file access?".to_string(),
            text: format!(
                "This page wants to {action} {}.",
                path.display().to_string().trim_start_matches(r"\\?\")
            ),
            level: MessageLevel::Warning,
            buttons: MessageButtons::OkCancel,
            ok_label: Some("Allow".to_string()),
            cancel_label: Some("Don't allow".to_string()),
            ..Default::default()
        }
        .show()
        .unwrap_or_else(|error| {
            eprintln!("could not ask for file access: {error}");
            false
        })
    }
}

// the renderer receives bytes and metadata, never the host path
fn read_selection(path: &Path) -> Result<FileSelection, NavigationError> {
    use std::io::Read;

    let file = std::fs::File::open(path).map_err(|error| {
        NavigationError::FilePicker(format!("could not read {}: {error}", path.display()))
    })?;
    let metadata = file.metadata().map_err(|error| {
        NavigationError::FilePicker(format!("could not read {}: {error}", path.display()))
    })?;
    if !metadata.is_file() {
        return Err(NavigationError::FilePicker(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if metadata.len() > MAX_PICKED_BYTES {
        return Err(NavigationError::FilePicker(format!(
            "{} is larger than {} MiB",
            path.display(),
            MAX_PICKED_BYTES / (1024 * 1024)
        )));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_PICKED_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            NavigationError::FilePicker(format!("could not read {}: {error}", path.display()))
        })?;
    if bytes.len() as u64 > MAX_PICKED_BYTES {
        return Err(NavigationError::FilePicker(format!(
            "{} is larger than {} MiB",
            path.display(),
            MAX_PICKED_BYTES / (1024 * 1024)
        )));
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file")
        .to_string();
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or_default();
    FileSelection::new(name, mime_type_for(path), bytes, modified)
}

#[cfg(target_os = "windows")]
mod platform {
    use std::cell::RefCell;
    use windows::Globalization::Calendar;
    use windows::Win32::Foundation::{FILETIME, GlobalFree, HANDLE, HGLOBAL, SYSTEMTIME};
    use windows::Win32::Globalization::GetUserDefaultLocaleName;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable,
        OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows::Win32::System::Ole::{CF_DIB, CF_UNICODETEXT};
    use windows::Win32::System::Time::{
        DYNAMIC_TIME_ZONE_INFORMATION, FileTimeToSystemTime, GetDynamicTimeZoneInformation,
        GetTimeZoneInformation, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime,
        TIME_ZONE_INFORMATION,
    };
    // 100-nanosecond intervals between 1601-01-01 and the Unix epoch
    const EPOCH_IN_FILE_TIME: i64 = 116_444_736_000_000_000;

    fn unicode_text() -> u32 {
        u32::from(CF_UNICODETEXT.0)
    }

    fn zone_information() -> TIME_ZONE_INFORMATION {
        let mut zone = TIME_ZONE_INFORMATION::default();
        // SAFETY: the structure is TIME_ZONE_INFORMATION and lives across the call
        unsafe { GetTimeZoneInformation(&mut zone) };
        zone
    }

    pub(super) fn local_offset_minutes(utc_milliseconds: f64) -> i32 {
        let fallback = || -(zone_information().Bias);
        if !utc_milliseconds.is_finite() {
            return fallback();
        }
        let ticks = (utc_milliseconds as i64)
            .saturating_mul(10_000)
            .saturating_add(EPOCH_IN_FILE_TIME);
        if ticks < 0 {
            return fallback();
        }
        let universal_file = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        let mut universal = SYSTEMTIME::default();
        let mut local = SYSTEMTIME::default();
        let mut local_file = FILETIME::default();
        // SAFETY: each pointer refers to a live, correctly laid out structure for the call
        let converted = unsafe {
            FileTimeToSystemTime(&universal_file, &mut universal).is_ok()
                && SystemTimeToTzSpecificLocalTime(None, &universal, &mut local).is_ok()
                && SystemTimeToFileTime(&local, &mut local_file).is_ok()
        };
        if !converted {
            return fallback();
        }
        let local_ticks =
            (i64::from(local_file.dwHighDateTime) << 32) | i64::from(local_file.dwLowDateTime);
        // whole milliseconds were dropped from the round trip, so compare at minute precision
        ((local_ticks - ticks) as f64 / 600_000_000.0).round() as i32
    }

    pub(super) fn user_locale() -> Option<String> {
        // LOCALE_NAME_MAX_LENGTH, the terminator included
        let mut name = [0u16; 85];
        // SAFETY: the buffer outlives the call and its length bounds the write
        let length = unsafe { GetUserDefaultLocaleName(&mut name) };
        (length > 1).then(|| String::from_utf16_lossy(&name[..length as usize - 1]))
    }

    // the zone's identifier, and its Windows name where the system gives none
    pub(super) fn zone_name(utc_milliseconds: f64) -> Option<String> {
        zone_identifier().or_else(|| zone_display_name(utc_milliseconds))
    }

    fn zone_identifier() -> Option<String> {
        type Known = ([u16; 128], Option<String>);
        thread_local! {
            static KNOWN: RefCell<Option<Known>> = const { RefCell::new(None) };
        }
        let mut zone = DYNAMIC_TIME_ZONE_INFORMATION::default();
        // SAFETY: the structure is DYNAMIC_TIME_ZONE_INFORMATION and lives across the call
        unsafe { GetDynamicTimeZoneInformation(&mut zone) };
        KNOWN.with_borrow_mut(|known| {
            if let Some((key, identifier)) = known
                && *key == zone.TimeZoneKeyName
            {
                return identifier.clone();
            }
            let identifier = Calendar::new()
                .and_then(|calendar| calendar.GetTimeZone())
                .ok()
                .map(|identifier| identifier.to_string())
                .filter(|identifier| !identifier.is_empty());
            *known = Some((zone.TimeZoneKeyName, identifier.clone()));
            identifier
        })
    }

    fn zone_display_name(utc_milliseconds: f64) -> Option<String> {
        let zone = zone_information();
        let standard = -(zone.Bias + zone.StandardBias);
        let name = if local_offset_minutes(utc_milliseconds) == standard {
            &zone.StandardName
        } else {
            &zone.DaylightName
        };
        let length = name
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(name.len());
        let text = String::from_utf16_lossy(&name[..length]);
        (!text.is_empty()).then_some(text)
    }

    struct Clipboard;

    impl Clipboard {
        fn open() -> Result<Self, String> {
            // brief bounded retry absorbs transient locks from clipboard managers or rdp
            for attempt in 0..6 {
                // SAFETY: no clipboard handle is held across the call, and the guard closes it
                if unsafe { OpenClipboard(None) }.is_ok() {
                    return Ok(Self);
                }
                if attempt + 1 < 6 {
                    std::thread::sleep(std::time::Duration::from_millis(4));
                }
            }
            Err("the system clipboard is in use by another window".to_string())
        }
    }

    impl Drop for Clipboard {
        fn drop(&mut self) {
            // SAFETY: the clipboard was opened by this thread
            let _ = unsafe { CloseClipboard() };
        }
    }

    pub(super) fn read_clipboard_text(
        _clipboard: &super::DesktopClipboard,
    ) -> Result<String, String> {
        // SAFETY: the format constant is valid and the call only reports availability
        if unsafe { IsClipboardFormatAvailable(unicode_text()) }.is_err() {
            return Ok(String::new());
        }
        let _clipboard = Clipboard::open()?;
        // SAFETY: the clipboard is open and the returned handle stays owned by the system
        let Ok(handle) = (unsafe { GetClipboardData(unicode_text()) }) else {
            return Ok(String::new());
        };
        let memory = HGLOBAL(handle.0);
        // safety: handle came from the clipboard so global size bounds the locked u16 slice
        let text = unsafe {
            let byte_len = GlobalSize(memory);
            let max_units = (byte_len / 2).min(1 << 22);
            let pointer = GlobalLock(memory) as *const u16;
            if pointer.is_null() {
                return Err("the clipboard text could not be locked".to_string());
            }
            let slice = std::slice::from_raw_parts(pointer, max_units);
            let decoded = super::decode_utf16_bounded(slice);
            // the lock count reaching zero reports as a failure with no error set
            let _ = GlobalUnlock(memory);
            decoded
        };
        Ok(text)
    }

    // a picture as a PNG file: the one an app put there under that name, or the bitmap
    // every screenshot comes with, encoded
    pub(super) fn read_clipboard_image() -> Result<Option<(String, Vec<u8>)>, String> {
        // SAFETY: the name is a terminated wide string
        let png = unsafe { RegisterClipboardFormatW(windows::core::w!("PNG")) };
        let held = [png, u32::from(CF_DIB.0)].into_iter().find(|format| {
            // SAFETY: the call only reports availability
            *format != 0 && unsafe { IsClipboardFormatAvailable(*format) }.is_ok()
        });
        let Some(format) = held else {
            return Ok(None);
        };
        let _clipboard = Clipboard::open()?;
        // SAFETY: the clipboard is open and the returned handle stays owned by the system
        let Ok(handle) = (unsafe { GetClipboardData(format) }) else {
            return Ok(None);
        };
        let memory = HGLOBAL(handle.0);
        // SAFETY: the handle came from the clipboard, so it names global memory of the size
        // GlobalSize gives, which stays locked while it is copied
        let bytes = unsafe {
            let pointer = GlobalLock(memory) as *const u8;
            if pointer.is_null() {
                return Err("the clipboard picture could not be locked".to_string());
            }
            let bytes = std::slice::from_raw_parts(pointer, GlobalSize(memory)).to_vec();
            let _ = GlobalUnlock(memory);
            bytes
        };
        let file = if format == png {
            Some(bytes)
        } else {
            super::dib_pixels(&bytes)
                .map(|(width, height, rgba)| ceri_engine::png_from_rgba(width, height, &rgba))
        };
        Ok(file.map(|file| ("image/png".to_string(), file)))
    }

    // copies bytes into movable global memory the clipboard can take
    fn global_copy(bytes: &[u8]) -> Result<HGLOBAL, String> {
        // SAFETY: the size is the exact byte length copied below
        let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1)) }
            .map_err(|_| "clipboard memory could not be allocated".to_string())?;
        // SAFETY: memory came from GlobalAlloc with at least this length
        unsafe {
            let pointer = GlobalLock(memory) as *mut u8;
            if pointer.is_null() {
                let _ = GlobalFree(Some(memory));
                return Err("clipboard memory could not be locked".to_string());
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer, bytes.len());
            let _ = GlobalUnlock(memory);
        }
        Ok(memory)
    }

    // a picture as PNG and as a bitmap, in place of what the clipboard held
    pub(super) fn write_clipboard_image(png: &[u8], dib: &[u8]) -> Result<(), String> {
        // SAFETY: the name is a terminated wide string
        let png_format = unsafe { RegisterClipboardFormatW(windows::core::w!("PNG")) };
        let pieces = [
            (png_format, global_copy(png)?),
            (u32::from(CF_DIB.0), global_copy(dib)?),
        ];
        let free = |pieces: &[(u32, HGLOBAL)]| {
            for (_, memory) in pieces {
                // SAFETY: the memory is still owned here
                let _ = unsafe { GlobalFree(Some(*memory)) };
            }
        };
        let _clipboard = match Clipboard::open() {
            Ok(clipboard) => clipboard,
            Err(error) => {
                free(&pieces);
                return Err(error);
            }
        };
        // SAFETY: the clipboard is open, and it takes ownership of each handle it accepts
        unsafe {
            let _ = EmptyClipboard();
            for (index, (format, memory)) in pieces.iter().enumerate() {
                if *format == 0 || SetClipboardData(*format, Some(HANDLE(memory.0))).is_err() {
                    free(&pieces[index..]);
                    return Err("the clipboard rejected the picture".to_string());
                }
            }
        }
        Ok(())
    }

    pub(super) fn write_clipboard_text(
        _clipboard: &super::DesktopClipboard,
        text: &str,
    ) -> Result<(), String> {
        let mut units: Vec<u16> = text.encode_utf16().collect();
        units.push(0);
        // SAFETY: the size is the exact byte length of the buffer copied below
        let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, units.len() * 2) }
            .map_err(|_| "clipboard memory could not be allocated".to_string())?;
        let free = || {
            // SAFETY: the memory is still owned here
            let _ = unsafe { GlobalFree(Some(memory)) };
        };
        // SAFETY: memory came from GlobalAlloc with the byte length used here
        unsafe {
            let pointer = GlobalLock(memory) as *mut u16;
            if pointer.is_null() {
                free();
                return Err("clipboard memory could not be locked".to_string());
            }
            std::ptr::copy_nonoverlapping(units.as_ptr(), pointer, units.len());
            let _ = GlobalUnlock(memory);
        }
        let _clipboard = match Clipboard::open() {
            Ok(clipboard) => clipboard,
            Err(error) => {
                free();
                return Err(error);
            }
        };
        // SAFETY: the clipboard is open, and it takes ownership of the handle on success
        unsafe {
            let _ = EmptyClipboard();
            if SetClipboardData(unicode_text(), Some(HANDLE(memory.0))).is_err() {
                free();
                return Err("the clipboard rejected the text".to_string());
            }
        }
        Ok(())
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    #[cfg(unix)]
    mod clock {
        use std::ffi::{CStr, c_char, c_int, c_long};

        // struct tm as glibc and the BSD libc on macOS lay it out
        #[repr(C)]
        struct Tm {
            second: c_int,
            minute: c_int,
            hour: c_int,
            day: c_int,
            month: c_int,
            year: c_int,
            weekday: c_int,
            year_day: c_int,
            daylight: c_int,
            offset: c_long,
            zone: *const c_char,
        }

        unsafe extern "C" {
            fn localtime_r(time: *const i64, result: *mut Tm) -> *mut Tm;
        }

        fn local(utc_milliseconds: f64) -> Option<(i32, Option<String>)> {
            if !utc_milliseconds.is_finite() {
                return None;
            }
            let seconds = (utc_milliseconds / 1000.0).floor() as i64;
            let mut tm = Tm {
                second: 0,
                minute: 0,
                hour: 0,
                day: 0,
                month: 0,
                year: 0,
                weekday: 0,
                year_day: 0,
                daylight: 0,
                offset: 0,
                zone: std::ptr::null(),
            };
            // SAFETY: both pointers refer to live values for the duration of the call
            let result = unsafe { localtime_r(&seconds, &mut tm) };
            if result.is_null() {
                return None;
            }
            let zone = (!tm.zone.is_null())
                // SAFETY: localtime_r sets tm_zone to a static NUL-terminated abbreviation
                .then(|| {
                    unsafe { CStr::from_ptr(tm.zone) }
                        .to_string_lossy()
                        .into_owned()
                });
            Some(((tm.offset / 60) as i32, zone))
        }

        pub(in super::super) fn local_offset_minutes(utc_milliseconds: f64) -> i32 {
            local(utc_milliseconds).map_or(0, |(offset, _)| offset)
        }

        pub(in super::super) fn zone_name(utc_milliseconds: f64) -> Option<String> {
            zone_identifier().or_else(|| local(utc_milliseconds).and_then(|(_, zone)| zone))
        }

        // what localtime itself goes by: TZ, else the zone file /etc/localtime links to
        fn zone_identifier() -> Option<String> {
            let zone = match std::env::var("TZ") {
                Ok(zone) => zone.trim_start_matches(':').to_string(),
                Err(_) => std::fs::read_link("/etc/localtime")
                    .ok()?
                    .to_string_lossy()
                    .into_owned(),
            };
            let name = zone
                .rsplit_once("zoneinfo/")
                .map_or(zone.as_str(), |(_, name)| name);
            // a rule such as CET-1CEST names no zone
            let named = name.contains('/') || !name.contains(|c: char| c.is_ascii_digit());
            (named && !name.is_empty() && !name.starts_with('/')).then(|| name.to_string())
        }
    }

    #[cfg(unix)]
    pub(super) use clock::{local_offset_minutes, zone_name};

    #[cfg(not(unix))]
    pub(super) fn local_offset_minutes(_utc_milliseconds: f64) -> i32 {
        0
    }

    #[cfg(not(unix))]
    pub(super) fn zone_name(_utc_milliseconds: f64) -> Option<String> {
        None
    }

    // an app started from the finder has no locale in its environment
    #[cfg(target_os = "macos")]
    pub(super) fn user_locale() -> Option<String> {
        use crate::objc::{Id, class, msg, pool, text};
        // SAFETY: the current locale and its identifier live in the pool
        pool(|| unsafe {
            let locale = msg!(class(c"NSLocale"), c"currentLocale"; Id);
            text(msg!(locale, c"localeIdentifier"; Id))
        })
        .and_then(|identifier| super::posix_locale_tag(&identifier))
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn user_locale() -> Option<String> {
        ["LC_ALL", "LC_TIME", "LANG"]
            .into_iter()
            .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
            .and_then(|value| super::posix_locale_tag(&value))
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn with_connection<T>(
        clipboard: &super::DesktopClipboard,
        mut action: impl FnMut(&mut arboard::Clipboard) -> Result<T, arboard::Error>,
    ) -> Result<T, String> {
        let mut connection = clipboard.connection.borrow_mut();
        let mut reconnected = false;
        for attempt in 0..4 {
            let conn = match &mut *connection {
                Some(conn) => conn,
                None => {
                    connection.insert(arboard::Clipboard::new().map_err(|error| error.to_string())?)
                }
            };
            match action(conn) {
                Ok(value) => return Ok(value),
                Err(arboard::Error::ClipboardOccupied) if attempt + 1 < 4 => {
                    std::thread::sleep(std::time::Duration::from_millis(4));
                }
                Err(error) if !reconnected => {
                    // drop stale x11/wayland clipboard handle once in case the daemon restarted
                    *connection = None;
                    reconnected = true;
                    if attempt + 1 >= 4 {
                        return Err(error.to_string());
                    }
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        Err("clipboard operation exhausted retries".to_string())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub(super) fn read_clipboard_text(
        clipboard: &super::DesktopClipboard,
    ) -> Result<String, String> {
        // xclip answers a request for text with the picture it holds, and a large one holds up the
        // reader for seconds on each kind of text it asks for
        if matches!(only_pictures(), Ok(true)) {
            return Ok(String::new());
        }
        with_connection(clipboard, |connection| match connection.get_text() {
            // an empty or non-text clipboard reads as empty text, as on windows
            Err(arboard::Error::ContentNotAvailable) => Ok(String::new()),
            result => result,
        })
    }

    // whether an x11 clipboard has pictures on offer and nothing that could be text
    #[cfg(all(unix, not(target_os = "macos")))]
    fn only_pictures() -> Result<bool, Box<dyn std::error::Error>> {
        use x11rb::CURRENT_TIME;
        use x11rb::connection::Connection;
        use x11rb::protocol::Event;
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, CreateWindowAux, WindowClass};

        const PATIENCE: std::time::Duration = std::time::Duration::from_millis(500);
        // the clipboard is read through wayland there, which says what it has
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return Ok(false);
        }
        let (connection, screen) = x11rb::connect(None)?;
        let window = connection.generate_id()?;
        let root = connection.setup().roots[screen].root;
        connection.create_window(
            0,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )?;
        let atom = |name: &[u8]| -> Result<u32, Box<dyn std::error::Error>> {
            Ok(connection.intern_atom(false, name)?.reply()?.atom)
        };
        let (clipboard, targets) = (atom(b"CLIPBOARD")?, atom(b"TARGETS")?);
        connection.convert_selection(window, clipboard, targets, targets, CURRENT_TIME)?;
        connection.flush()?;
        let end = std::time::Instant::now() + PATIENCE;
        let answered = loop {
            match connection.poll_for_event()? {
                Some(Event::SelectionNotify(event)) => break event.property == targets,
                Some(_) => {}
                None if std::time::Instant::now() > end => break false,
                None => std::thread::sleep(std::time::Duration::from_millis(1)),
            }
        };
        if !answered {
            return Ok(false);
        }
        let offered = connection
            .get_property(true, window, targets, AtomEnum::ATOM, 0, 1024)?
            .reply()?;
        let (mut pictures, mut others) = (false, false);
        for kind in offered.value32().into_iter().flatten() {
            let name = connection.get_atom_name(kind)?.reply()?.name;
            pictures |= name.starts_with(b"image/");
            others |= name.starts_with(b"text/")
                || [&b"UTF8_STRING"[..], b"STRING", b"TEXT", b"COMPOUND_TEXT"]
                    .contains(&name.as_slice());
        }
        Ok(pictures && !others)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub(super) fn read_clipboard_image(
        clipboard: &super::DesktopClipboard,
    ) -> Result<Option<(String, Vec<u8>)>, String> {
        let image = with_connection(clipboard, |connection| match connection.get_image() {
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            result => result.map(Some),
        })?;
        Ok(image.map(|image| {
            let (width, height) = (image.width as u32, image.height as u32);
            let png = ceri_engine::png_from_rgba(width, height, &image.bytes);
            ("image/png".to_string(), png)
        }))
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub(super) fn write_clipboard_text(
        clipboard: &super::DesktopClipboard,
        text: &str,
    ) -> Result<(), String> {
        with_connection(clipboard, |connection| connection.set_text(text))
    }

    #[cfg(target_os = "macos")]
    pub(super) use pasteboard::{
        read_clipboard_image, read_clipboard_text, write_clipboard_image, write_clipboard_text,
    };

    #[cfg(target_os = "macos")]
    mod pasteboard {
        use crate::desktop::DesktopClipboard;
        use crate::objc::{Id, class, msg, pool, string, text};
        use std::ffi::c_void;

        const TEXT: &str = "public.utf8-plain-text";
        const PNG: &str = "public.png";
        const TIFF: &str = "public.tiff";
        const PNG_FILE: usize = 4;

        fn general() -> Id {
            // SAFETY: the class method takes no arguments
            unsafe { msg!(class(c"NSPasteboard"), c"generalPasteboard"; Id) }
        }

        pub(in crate::desktop) fn read_clipboard_text(
            _clipboard: &DesktopClipboard,
        ) -> Result<String, String> {
            // SAFETY: the pasteboard answers with nil or an NSString
            Ok(
                pool(|| unsafe {
                    text(msg!(general(), c"stringForType:", string(TEXT) => Id; Id))
                })
                .unwrap_or_default(),
            )
        }

        pub(in crate::desktop) fn write_clipboard_text(
            _clipboard: &DesktopClipboard,
            value: &str,
        ) -> Result<(), String> {
            // SAFETY: the bytes are copied into the string during the call
            pool(|| unsafe {
                let text = msg!(class(c"NSString"), c"alloc"; Id);
                let text = msg!(
                    text,
                    c"initWithBytes:length:encoding:",
                    value.as_ptr().cast() => *const c_void,
                    value.len() => usize,
                    4 => usize;
                    Id
                );
                let text = msg!(text, c"autorelease"; Id);
                msg!(general(), c"clearContents"; isize);
                accepted(
                    msg!(general(), c"setString:forType:", text => Id, string(TEXT) => Id; i8),
                    "text",
                )
            })
        }

        fn accepted(answer: i8, what: &str) -> Result<(), String> {
            match answer != 0 {
                true => Ok(()),
                false => Err(format!("the clipboard rejected the {what}")),
            }
        }

        // a picture as a PNG file: the one an app put there, or its TIFF encoded again
        pub(in crate::desktop) fn read_clipboard_image() -> Result<Option<(String, Vec<u8>)>, String>
        {
            // SAFETY: each call gets nil or a live object, and the bytes are copied out in the pool
            Ok(pool(|| unsafe {
                let held = |kind| msg!(general(), c"dataForType:", string(kind) => Id; Id);
                let mut png = held(PNG);
                if png.is_null() {
                    let tiff = held(TIFF);
                    let bitmap =
                        msg!(class(c"NSBitmapImageRep"), c"imageRepWithData:", tiff => Id; Id);
                    let options = msg!(class(c"NSDictionary"), c"dictionary"; Id);
                    png = msg!(
                        bitmap,
                        c"representationUsingType:properties:",
                        PNG_FILE => usize,
                        options => Id;
                        Id
                    );
                }
                let bytes = msg!(png, c"bytes"; *const u8);
                let length = msg!(png, c"length"; usize);
                (!bytes.is_null())
                    .then(|| std::slice::from_raw_parts(bytes, length).to_vec())
                    .map(|file| ("image/png".to_string(), file))
            }))
        }

        pub(in crate::desktop) fn write_clipboard_image(png: &[u8]) -> Result<(), String> {
            // SAFETY: the bytes are copied into the data during the call
            pool(|| unsafe {
                let data = msg!(
                    class(c"NSData"),
                    c"dataWithBytes:length:",
                    png.as_ptr().cast() => *const c_void,
                    png.len() => usize;
                    Id
                );
                msg!(general(), c"clearContents"; isize);
                accepted(
                    msg!(general(), c"setData:forType:", data => Id, string(PNG) => Id; i8),
                    "picture",
                )
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DesktopClipboard, DesktopFilePicker, DesktopTimeZone, posix_locale_tag, user_locale,
    };
    use ceri_engine::{ClipboardProvider, FilePickerRequest, TimeZone};

    #[test]
    fn desktop_time_zone_is_named_by_identifier() {
        let name = DesktopTimeZone.name(0.0).unwrap();
        assert!(name.contains('/') || name == "UTC", "{name}");
    }

    #[test]
    fn a_clipboard_bitmap_reads_bottom_up_as_rgba() {
        // two by two, 24 bits: rows are padded to four bytes and the last row comes first
        let mut dib = vec![0_u8; 40];
        dib[0] = 40;
        dib[4] = 2;
        dib[8] = 2;
        dib[14] = 24;
        dib.extend([1, 2, 3, 4, 5, 6, 0, 0, 7, 8, 9, 10, 11, 12, 0, 0]);
        let (width, height, rgba) = super::dib_pixels(&dib).expect("bitmap");
        assert_eq!((width, height), (2, 2));
        assert_eq!(
            rgba,
            [9, 8, 7, 255, 12, 11, 10, 255, 3, 2, 1, 255, 6, 5, 4, 255]
        );
        // 32 bits top down with masks after the header, and alpha left at nothing
        let mut dib = vec![0_u8; 40];
        dib[0] = 40;
        dib[4] = 1;
        dib[8..12].copy_from_slice(&(-1_i32).to_le_bytes());
        dib[14] = 32;
        dib[16] = 3;
        dib.extend([0; 12]);
        dib.extend([30, 20, 10, 0]);
        assert_eq!(super::dib_pixels(&dib), Some((1, 1, vec![10, 20, 30, 255])));
        assert_eq!(super::dib_pixels(&dib[..44]), None, "cut short");
        assert_eq!(super::dib_pixels(&[]), None);
        // what is written reads back the same
        let rgba = [1, 2, 3, 255, 4, 5, 6, 128, 7, 8, 9, 255, 10, 11, 12, 64];
        let written = super::dib_from_rgba(2, 2, &rgba);
        assert_eq!(written.len(), 40 + 16);
        assert_eq!(super::dib_pixels(&written), Some((2, 2, rgba.to_vec())));
        // bi_bitfields with swapped red/blue masks extracts rgb channels accurately
        let mut rgba_bf = vec![0_u8; 40];
        rgba_bf[0] = 40;
        rgba_bf[4] = 1;
        rgba_bf[8..12].copy_from_slice(&(-1_i32).to_le_bytes());
        rgba_bf[14] = 32;
        rgba_bf[16] = 3;
        rgba_bf.extend_from_slice(&0x0000_00ff_u32.to_le_bytes()); // red in low byte
        rgba_bf.extend_from_slice(&0x0000_ff00_u32.to_le_bytes()); // green in byte 1
        rgba_bf.extend_from_slice(&0x00ff_0000_u32.to_le_bytes()); // blue in byte 2
        rgba_bf.extend([42, 84, 126, 200]);
        assert_eq!(
            super::dib_pixels(&rgba_bf),
            Some((1, 1, vec![42, 84, 126, 200]))
        );
        // zero dimensions or short buffers return empty instead of panicking
        assert!(super::dib_from_rgba(0, 4, &[]).is_empty());
        assert!(super::dib_from_rgba(2, 2, &[0; 4]).is_empty());
        // bounded utf-16 decoding stops at first nul and safely handles unterminated buffers
        assert_eq!(
            super::decode_utf16_bounded(&[b'h' as u16, b'i' as u16, 0, b'x' as u16]),
            "hi"
        );
        assert_eq!(
            super::decode_utf16_bounded(&[b'o' as u16, b'k' as u16]),
            "ok"
        );
    }

    #[test]
    fn locales_come_out_as_bcp_47_tags() {
        assert_eq!(posix_locale_tag("en_GB.UTF-8").as_deref(), Some("en-GB"));
        assert_eq!(posix_locale_tag("de_DE@euro").as_deref(), Some("de-DE"));
        assert_eq!(posix_locale_tag("C.UTF-8"), None);
        assert_eq!(posix_locale_tag("POSIX"), None);
        assert!(user_locale().is_none_or(|tag| !tag.is_empty() && !tag.contains('_')));
    }

    #[test]
    fn clipboard_round_trips_text_on_the_host() {
        let clipboard = DesktopClipboard::default();
        let sample = "ceri clipboard check";
        match clipboard.write_text(sample) {
            Ok(()) => {
                let read = clipboard
                    .read_text()
                    .expect("a written clipboard should read back");
                assert_eq!(read, sample);
            }
            Err(error) => {
                // a locked or unsupported clipboard has to surface as a typed error
                assert!(!error.to_string().is_empty());
            }
        }
    }

    #[test]
    fn a_file_request_carries_its_accept_list() {
        let request = FilePickerRequest::new("upload", true, Some(".txt,.md".to_string()));
        assert_eq!(request.accept(), Some(".txt,.md"));
        assert!(request.multiple());
        // the dialog itself needs a user, so only the request shape is checked here
        let _picker = DesktopFilePicker;
    }
}
