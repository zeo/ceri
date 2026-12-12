// a per-user windows setup: the bundler's own executable, switched to the windows subsystem and
// given the app's icon, with the app folder packed after it. run, it installs to
// %LOCALAPPDATA%\Programs\<name> with a start menu entry and an entry under installed apps, then
// starts the app; /S installs without starting it or showing errors

use super::verify::{SETUP_MAGIC_X86, x86_branches};
use super::{Project, app_files};
use ceri_engine::{zlib_compress_thorough, zlib_decompress};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::error::Error;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;
use windows::Win32::Foundation::{
    CloseHandle, DUPLICATE_HANDLE_OPTIONS, DuplicateHandle, ERROR_FILE_NOT_FOUND,
    ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, GENERIC_READ, HANDLE, WIN32_ERROR,
};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_DELETE_ON_CLOSE, FILE_SHARE_DELETE, FILE_SHARE_READ, OPEN_EXISTING,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, IPersistFile,
};
use windows::Win32::System::LibraryLoader::{
    BeginUpdateResourceW, EndUpdateResourceW, UpdateResourceW,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD, REG_SZ, RRF_RT_REG_SZ, RegCloseKey,
    RegDeleteKeyValueW, RegDeleteTreeW, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
    RegSetKeyValueW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, GetCurrentProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Programs, FOLDERID_UserProgramFiles, IShellLinkW, KF_FLAG_DEFAULT,
    SHGetKnownFolderPath, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
use windows::core::{GUID, HSTRING, Interface, PCWSTR, PWSTR};

const MAGIC: &[u8; 8] = b"CERIPACK";
// the packed length, the unpacked length, then the magic
const TRAILER: usize = 24;
const MAX_UNPACKED_SETUP_BYTES: usize = 512 * 1024 * 1024;
const MAX_SETUP_HEADER_BYTES: usize = 4 * 1024 * 1024;
const MAX_SHORTCUT_DESC_UTF16: usize = 256;
const UNINSTALLER: &str = "uninstall.exe";
// the uninstaller's copy in the temp folder takes this to finish the work its original cannot
const FINISH: &str = "--ceri-finish-uninstall";
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
const EN_US: u16 = 0x0409;
const SUBSYSTEM_WINDOWS: u16 = 2;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Setup,
    Uninstall,
}

#[derive(Clone, Deserialize, Serialize)]
struct Header {
    kind: Kind,
    identifier: String,
    name: String,
    version: String,
    publisher: Option<String>,
    description: Option<String>,
    executable: String,
    files: Vec<(String, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_date_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detached_sig: Option<super::sign::DetachedSignatureEnvelope>,
}

fn resolve_source_date_epoch(raw: Option<&str>) -> Result<Option<u64>, String> {
    let Some(epoch) = super::sign::parse_source_date_epoch(raw)? else {
        return Ok(None);
    };
    if epoch > u64::from(u32::MAX) {
        return Err(format!(
            "SOURCE_DATE_EPOCH {epoch} exceeds PE 32-bit TimeDateStamp limit"
        ));
    }
    Ok(Some(epoch))
}

pub(super) fn write(
    project: &Project,
    app: &Path,
    output: &Path,
    sign_seed: Option<&[u8; 32]>,
) -> Result<PathBuf, Box<dyn Error>> {
    let source_date_epoch =
        resolve_source_date_epoch(std::env::var("SOURCE_DATE_EPOCH").ok().as_deref())?;
    let own = std::fs::read(std::env::current_exe()?)?;
    let mut stub = without_signature(&own, signature_start(&own).unwrap_or(own.len()));
    set_subsystem(&mut stub, SUBSYSTEM_WINDOWS).ok_or("the bundler is not a PE executable")?;
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    let setup_name = format!("{}_{}_{arch}-setup.exe", project.name, project.version);
    let setup = output.join(&setup_name);
    std::fs::write(&setup, &stub)?;

    let icon = project.icon("ico").map(std::fs::read).transpose()?;
    let description = format!("{} setup", project.name);
    let resources = ceri_build::Resources {
        product_name: Some(&project.name),
        description: Some(&description),
        company: project.publisher.as_deref(),
        ..Default::default()
    };
    let entries =
        ceri_build::resource_entries(&resources, icon.as_deref(), &project.name, &project.version);
    update_resources(&setup, &entries)
        .map_err(|error| format!("cannot give the setup its icon: {}", error.message()))?;
    let mut stub = std::fs::read(&setup)?;
    if let Some(epoch) = source_date_epoch {
        set_pe_timestamp(&mut stub, epoch as u32).ok_or("the setup stub is not a PE executable")?;
    }

    let header = Header {
        kind: Kind::Uninstall,
        identifier: project.identifier.clone(),
        name: project.name.clone(),
        version: project.version.clone(),
        publisher: project.publisher.clone(),
        description: project.description.clone(),
        executable: super::executable_name(&project.binary),
        files: Vec::new(),
        source_date_epoch,
        detached_sig: None,
    };
    // the uninstaller is the same stub, built and signed here so it ships signed like the setup
    let uninstaller = output.join(UNINSTALLER);
    std::fs::write(&uninstaller, [&stub[..], &pack(&header, &[])].concat())?;
    project.sign(&uninstaller)?;
    let uninstaller_bytes = std::fs::read(&uninstaller)?;
    std::fs::remove_file(&uninstaller)?;

    let mut files = Vec::new();
    let mut body = Vec::new();
    for (relative, path) in app_files(app)? {
        if relative.eq_ignore_ascii_case(UNINSTALLER) {
            return Err(
                format!("the app cannot ship a file of its own named {UNINSTALLER}").into(),
            );
        }
        let bytes = std::fs::read(path)?;
        files.push((relative, bytes.len() as u64));
        body.extend(bytes);
    }
    files.push((UNINSTALLER.to_owned(), uninstaller_bytes.len() as u64));
    body.extend(uninstaller_bytes);
    let header = Header {
        kind: Kind::Setup,
        files,
        ..header
    };
    let packed = match sign_seed {
        Some(seed) => pack_signed(&header, &body, &setup_name, seed)?,
        None => pack(&header, &body),
    };
    std::fs::write(&setup, [&stub[..], &packed].concat())?;
    project.sign(&setup)?;
    Ok(setup)
}

fn update_resources(file: &Path, entries: &[(u16, u16, Vec<u8>)]) -> windows::core::Result<()> {
    // the bundler's own resources go first, so a setup without an icon shows no ceri icon
    // SAFETY: the update handle is used only between its begin and end, each resource is named
    // by an integer id as MAKEINTRESOURCE does, and its data outlives the call that copies it
    unsafe {
        let update = BeginUpdateResourceW(&HSTRING::from(file.as_os_str()), true)?;
        for (kind, id, data) in entries {
            let written = UpdateResourceW(
                update,
                PCWSTR(usize::from(*kind) as *const u16),
                PCWSTR(usize::from(*id) as *const u16),
                EN_US,
                Some(data.as_ptr().cast()),
                data.len() as u32,
            );
            if let Err(error) = written {
                let _ = EndUpdateResourceW(update, true);
                return Err(error);
            }
        }
        EndUpdateResourceW(update, false)
    }
}

fn canonical_pack_payload(header: &Header, body: &[u8]) -> Vec<u8> {
    let json = serde_json::to_vec(header).expect("the header is plain data");
    let mut payload = Vec::with_capacity(4 + json.len() + body.len());
    payload.extend((json.len() as u32).to_le_bytes());
    payload.extend(json);
    payload.extend_from_slice(body);
    payload
}

fn pack(header: &Header, body: &[u8]) -> Vec<u8> {
    let mut payload = canonical_pack_payload(header, body);
    // the filter only pays where the files are x86 code, which is what this build packs
    let filtered = cfg!(any(target_arch = "x86_64", target_arch = "x86"));
    if filtered {
        x86_branches(&mut payload, true);
    }
    let mut packed = zlib_compress_thorough(&payload);
    packed.extend((packed.len() as u64).to_le_bytes());
    packed.extend((payload.len() as u64).to_le_bytes());
    packed.extend(if filtered { SETUP_MAGIC_X86 } else { MAGIC });
    packed
}

// embeds an ed25519 detached signature covering the canonical unsigned setup header and body
#[cfg_attr(debug_assertions, inline(never))]
fn pack_signed(
    header: &Header,
    body: &[u8],
    artifact_name: &str,
    seed: &[u8; 32],
) -> Result<Vec<u8>, String> {
    let mut unsigned = header.clone();
    unsigned.detached_sig = None;
    let unsigned_payload = canonical_pack_payload(&unsigned, body);
    let (envelope, _) = super::sign::sign_artifact_bytes_with_meta(
        artifact_name,
        &unsigned_payload,
        &header.identifier,
        &header.version,
        "windows",
        std::env::consts::ARCH,
        header.source_date_epoch,
        seed,
    )?;
    let mut signed = unsigned;
    signed.detached_sig = Some(envelope);
    Ok(pack(&signed, body))
}

#[cfg_attr(not(test), allow(dead_code))]
#[cfg_attr(debug_assertions, inline(never))]
fn verify_embedded_signature(
    exe: &[u8],
    expected_public_key: &[u8; 32],
) -> Result<super::sign::VerifiedDetachedSignature, String> {
    let (mut header, body) = unpack(exe)
        .ok_or_else(|| "executable does not carry a packed setup payload".to_string())??;
    let envelope = header
        .detached_sig
        .take()
        .ok_or_else(|| "setup payload is missing embedded detached signature".to_string())?;
    let unsigned_payload = canonical_pack_payload(&header, &body);
    super::sign::verify_detached_envelope(None, &unsigned_payload, envelope, expected_public_key)
}

// the header and files a setup or uninstaller carries, when it carries any
fn unpack(exe: &[u8]) -> Option<Result<(Header, Vec<u8>), String>> {
    let end = signature_start(exe).unwrap_or(exe.len());
    let trailer = exe.get(end.checked_sub(TRAILER)?..end)?;
    let filtered = trailer[16..] == SETUP_MAGIC_X86[..];
    if !filtered && trailer[16..] != MAGIC[..] {
        return None;
    }
    let word = |at: usize| u64::from_le_bytes(trailer[at..at + 8].try_into().unwrap());
    let (packed_u64, unpacked_u64) = (word(0), word(8));
    let unpack = || -> Result<(Header, Vec<u8>), String> {
        let packed = usize::try_from(packed_u64).map_err(|_| "packed length overflows usize")?;
        let unpacked =
            usize::try_from(unpacked_u64).map_err(|_| "unpacked length overflows usize")?;
        if packed == 0 {
            return Err("the setup payload is empty".to_string());
        }
        if unpacked > MAX_UNPACKED_SETUP_BYTES {
            return Err(format!(
                "the setup unpacked size {unpacked} exceeds {MAX_UNPACKED_SETUP_BYTES} byte limit"
            ));
        }
        let start = (end - TRAILER)
            .checked_sub(packed)
            .ok_or("the setup is cut short")?;
        let mut payload = zlib_decompress(&exe[start..end - TRAILER], unpacked)
            .map_err(|error| error.to_string())?;
        if filtered {
            x86_branches(&mut payload, false);
        }
        let length = payload
            .get(..4)
            .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()) as usize)
            .ok_or("the setup has no header")?;
        if length == 0 || length > MAX_SETUP_HEADER_BYTES {
            return Err(format!(
                "the setup header length {length} is outside 1..={MAX_SETUP_HEADER_BYTES}"
            ));
        }
        let header_end = 4usize
            .checked_add(length)
            .filter(|&end_at| end_at <= payload.len())
            .ok_or("the setup header is cut short")?;
        let body = payload.split_off(header_end);
        let header: Header =
            serde_json::from_slice(&payload[4..]).map_err(|error| error.to_string())?;
        validate_header(&header, body.len())?;
        Ok((header, body))
    };
    Some(unpack())
}

fn validate_header(header: &Header, body_len: usize) -> Result<(), String> {
    super::check_identifier(&header.identifier)?;
    super::check_name(&header.name)?;
    if header.version.trim().is_empty() || header.version.chars().any(char::is_control) {
        return Err(format!("invalid setup version {:?}", header.version));
    }
    if header.executable.is_empty()
        || header.executable.contains(['/', '\\'])
        || super::is_windows_reserved_name(&header.executable)
        || !Path::new(&header.executable)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(format!("invalid setup executable {:?}", header.executable));
    }
    if header.files.len() > super::MAX_BUNDLE_FILES {
        return Err(format!(
            "the setup manifest lists {} files, exceeding {} limit",
            header.files.len(),
            super::MAX_BUNDLE_FILES
        ));
    }
    let mut seen = BTreeSet::new();
    let mut total: usize = 0;
    let mut exe_size: Option<u64> = None;
    for (relative, length) in &header.files {
        if relative.contains('\\') {
            return Err(format!("the setup holds a backslash path {relative:?}"));
        }
        super::check_relative_bundle_path(Path::new(relative))?;
        let lower = relative.to_ascii_lowercase();
        if !seen.insert(lower) {
            return Err(format!(
                "the setup holds duplicate case-insensitive path {relative}"
            ));
        }
        let len = usize::try_from(*length).map_err(|_| "setup entry length overflows usize")?;
        total = total
            .checked_add(len)
            .ok_or_else(|| "setup file length sum overflows".to_string())?;
        if (total as u64) > super::MAX_BUNDLE_TOTAL_BYTES {
            return Err(format!(
                "the setup total size {total} exceeds {} byte limit",
                super::MAX_BUNDLE_TOTAL_BYTES
            ));
        }
        if relative.eq_ignore_ascii_case(&header.executable) {
            exe_size = Some(*length);
        }
    }
    if matches!(header.kind, Kind::Setup) {
        if total != body_len {
            return Err(format!(
                "the setup body size {body_len} does not match manifest total {total}"
            ));
        }
        let Some(bytes) = exe_size else {
            return Err(format!(
                "the setup manifest is missing executable {}",
                header.executable
            ));
        };
        if bytes == 0 {
            return Err(format!(
                "the setup executable {} is empty",
                header.executable
            ));
        }
    } else if body_len != 0 {
        return Err(format!(
            "the uninstaller carries unexpected trailing body ({body_len} bytes)"
        ));
    }
    Ok(())
}

// normalizes control characters and caps length to windows shell link infotip limits
fn shortcut_description(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let collapsed = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut utf16_len = 0usize;
    for ch in collapsed.chars() {
        let units = ch.len_utf16();
        if utf16_len + units > MAX_SHORTCUT_DESC_UTF16 {
            break;
        }
        out.push(ch);
        utf16_len += units;
    }
    (!out.is_empty()).then_some(out)
}

fn optional_header(exe: &[u8]) -> Option<usize> {
    let pe = u32::from_le_bytes(exe.get(0x3c..0x40)?.try_into().ok()?) as usize;
    (exe.get(pe..pe + 4)? == b"PE\0\0").then_some(pe + 24)
}

// where the security directory entry sits, which locates an authenticode signature
fn security_entry(exe: &[u8]) -> Option<usize> {
    let optional = optional_header(exe)?;
    let directories = match u16::from_le_bytes(exe.get(optional..optional + 2)?.try_into().ok()?) {
        0x10b => optional + 96,
        0x20b => optional + 112,
        _ => return None,
    };
    let entry = directories + 4 * 8;
    exe.get(entry..entry + 8).map(|_| entry)
}

// a signature sits after everything else in the file, so a signed setup's trailer ends there
fn signature_start(exe: &[u8]) -> Option<usize> {
    let entry = security_entry(exe)?;
    let offset = u32::from_le_bytes(exe[entry..entry + 4].try_into().unwrap()) as usize;
    let size = u32::from_le_bytes(exe[entry + 4..entry + 8].try_into().unwrap()) as usize;
    let end = offset.checked_add(size)?;
    (offset != 0 && size != 0 && end <= exe.len()).then_some(offset)
}

fn without_signature(exe: &[u8], end: usize) -> Vec<u8> {
    let mut stub = exe[..end].to_vec();
    if let Some(entry) = security_entry(&stub) {
        stub[entry..entry + 8].fill(0);
    }
    stub
}

fn set_subsystem(exe: &mut [u8], subsystem: u16) -> Option<()> {
    let at = optional_header(exe)? + 68;
    exe.get_mut(at..at + 2)?
        .copy_from_slice(&subsystem.to_le_bytes());
    Some(())
}

// reads or stamps the coff file header timedatestamp at pe + 8 for reproducible setup stubs
#[cfg_attr(not(test), allow(dead_code))]
fn pe_timestamp(exe: &[u8]) -> Option<u32> {
    let at = optional_header(exe)?.checked_sub(16)?;
    Some(u32::from_le_bytes(exe.get(at..at + 4)?.try_into().ok()?))
}

fn set_pe_timestamp(exe: &mut [u8], timestamp: u32) -> Option<()> {
    let at = optional_header(exe)?.checked_sub(16)?;
    exe.get_mut(at..at + 4)?
        .copy_from_slice(&timestamp.to_le_bytes());
    Some(())
}

pub(super) fn run_packed() -> Option<ExitCode> {
    let exe = std::fs::read(std::env::current_exe().ok()?).ok()?;
    let unpacked = unpack(&exe)?;
    let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    let silent = arguments
        .iter()
        .any(|argument| argument == "/S" || argument == "--silent");
    let finishing = arguments.first().is_some_and(|first| first == FINISH);
    let result = unpacked.and_then(|(header, body)| {
        match header.kind {
            Kind::Setup => install(&header, &body, silent),
            Kind::Uninstall if finishing => {
                let process = arguments
                    .get(1)
                    .and_then(|value| value.to_str()?.parse().ok());
                match (process, arguments.get(2)) {
                    (Some(process), Some(root)) => {
                        finish_uninstall(&header, process, Path::new(root))
                    }
                    _ => Err("the uninstaller was started without its folder".into()),
                }
            }
            Kind::Uninstall => begin_uninstall(&header, silent),
        }
        .map_err(|error| format!("{}: {error}", header.name))
    });
    let code = match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if !silent {
                // SAFETY: both strings outlive the call and there is no owner window
                unsafe {
                    MessageBoxW(
                        None,
                        &HSTRING::from(error.as_str()),
                        &HSTRING::from("Setup"),
                        MB_OK | MB_ICONERROR,
                    )
                };
            }
            ExitCode::FAILURE
        }
    };
    if finishing {
        // this copy's delete on close handle passes on once more, so it closes after this
        // process is gone and its image no longer pins the file, whether or not it succeeded
        let _ = Command::new("cmd.exe")
            .args(["/c", "exit"])
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn();
    }
    Some(code)
}

fn install(header: &Header, body: &[u8], silent: bool) -> Result<(), String> {
    let root = install_folder(header)?;
    let mut at = 0;
    let mut size = 0;
    for (relative, length) in &header.files {
        let length = *length as usize;
        let bytes = body.get(at..at + length).ok_or("the setup is cut short")?;
        at += length;
        size += length;
        let relative = Path::new(relative);
        if !relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        {
            return Err(format!(
                "the setup holds a stray path {}",
                relative.display()
            ));
        }
        place(&root.join(relative), bytes)?;
    }

    let executable = root.join(&header.executable);
    let shortcut = known_folder(&FOLDERID_Programs)?.join(format!("{}.lnk", header.name));
    write_shortcut(&shortcut, &executable, &root, header.description.as_deref())
        .map_err(|error| format!("cannot add the start menu entry: {}", error.message()))?;
    register(header, &root, &executable, size)?;
    if !silent {
        Command::new(&executable)
            .current_dir(&root)
            .spawn()
            .map_err(|error| format!("installed, but cannot start: {error}"))?;
    }
    Ok(())
}

fn install_folder(header: &Header) -> Result<PathBuf, String> {
    Ok(known_folder(&FOLDERID_UserProgramFiles)?.join(&header.name))
}

// an uninstaller copied anywhere else would otherwise empty the folder it was copied to
fn check_install_folder(header: &Header, root: &Path) -> Result<(), String> {
    let expected = install_folder(header)?;
    match root.as_os_str().eq_ignore_ascii_case(expected.as_os_str()) {
        true => Ok(()),
        false => Err(format!(
            "{} is not where {} is installed",
            root.display(),
            header.name
        )),
    }
}

// a running copy of the app keeps its executable from being written, but not from being renamed
fn place(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let failed = |error: std::io::Error| format!("cannot write {}: {error}", target.display());
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(failed)?;
    }
    if std::fs::write(target, bytes).is_ok() {
        return Ok(());
    }
    let mut aside = target.as_os_str().to_owned();
    aside.push(".old");
    let _ = std::fs::remove_file(&aside);
    std::fs::rename(target, &aside).map_err(failed)?;
    std::fs::write(target, bytes).map_err(failed)
}

fn register(header: &Header, root: &Path, executable: &Path, size: usize) -> Result<(), String> {
    let key = format!(r"{UNINSTALL_KEY}\{}", header.identifier);
    let uninstaller = root.join(UNINSTALLER);
    let strings = [
        ("DisplayName", Some(header.name.clone())),
        ("DisplayVersion", Some(header.version.clone())),
        ("Publisher", header.publisher.clone()),
        ("DisplayIcon", Some(executable.display().to_string())),
        ("InstallLocation", Some(root.display().to_string())),
        (
            "UninstallString",
            Some(format!("\"{}\"", uninstaller.display())),
        ),
        (
            "QuietUninstallString",
            Some(format!("\"{}\" /S", uninstaller.display())),
        ),
    ];
    for (name, value) in strings {
        if let Some(value) = value {
            let wide: Vec<u16> = value.encode_utf16().chain([0]).collect();
            set_value(&key, name, REG_SZ.0, bytes_of(&wide))?;
        }
    }
    let dwords = [
        ("NoModify", 1),
        ("NoRepair", 1),
        ("EstimatedSize", size.div_ceil(1024) as u32),
    ];
    for (name, value) in dwords {
        set_value(&key, name, REG_DWORD.0, &value.to_le_bytes())?;
    }
    Ok(())
}

fn bytes_of(wide: &[u16]) -> &[u8] {
    // SAFETY: a u16 slice is twice as many initialized bytes at the same address
    unsafe { std::slice::from_raw_parts(wide.as_ptr().cast(), wide.len() * 2) }
}

fn set_value(key: &str, name: &str, kind: u32, data: &[u8]) -> Result<(), String> {
    // SAFETY: the key and name are terminated wide strings and the size counts the data's bytes
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(name),
            kind,
            Some(data.as_ptr().cast()),
            data.len() as u32,
        )
    }
    .ok()
    .map_err(|error| format!("cannot register the app: {}", error.message()))
}

fn write_shortcut(
    shortcut: &Path,
    target: &Path,
    directory: &Path,
    description: Option<&str>,
) -> windows::core::Result<()> {
    // SAFETY: com is set up on this thread before the shell link is made, and every string
    // outlives the call it is passed to
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(target.as_os_str()))?;
        link.SetWorkingDirectory(&HSTRING::from(directory.as_os_str()))?;
        if let Some(description) = shortcut_description(description) {
            link.SetDescription(&HSTRING::from(description.as_str()))?;
        }
        link.cast::<IPersistFile>()?
            .Save(&HSTRING::from(shortcut.as_os_str()), true)
    }
}

fn known_folder(id: &GUID) -> Result<PathBuf, String> {
    // SAFETY: the returned string is read, then freed with the allocator that made it
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)
            .map_err(|error| format!("cannot find a known folder: {}", error.message()))?;
        let folder = PathBuf::from(OsString::from_wide(path.as_wide()));
        CoTaskMemFree(Some(path.0.cast()));
        Ok(folder)
    }
}

// a running executable cannot delete itself, so the installed uninstaller hands the work to a
// copy in the temp folder and exits; that copy is opened for deletion on close and the handle
// passes to it, so the file goes once nothing holds it anymore
fn begin_uninstall(header: &Header, silent: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let root = exe.parent().ok_or("the uninstaller has no folder")?;
    check_install_folder(header, root)?;
    let temp = std::env::temp_dir();
    let helper = temp.join(format!(
        "{}-uninstall-{}.exe",
        header.identifier,
        std::process::id()
    ));
    std::fs::copy(&exe, &helper).map_err(|error| error.to_string())?;
    let inherited = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: true.into(),
    };
    // SAFETY: the path is a terminated wide string and the attributes live through the call
    let file = unsafe {
        CreateFileW(
            &HSTRING::from(helper.as_os_str()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
            Some(&inherited),
            OPEN_EXISTING,
            FILE_FLAG_DELETE_ON_CLOSE,
            None,
        )
    }
    .map_err(|error| error.message())?;
    let mut process = HANDLE::default();
    // SAFETY: the pseudo handle for this process is duplicated into a real, inheritable one
    let duplicated = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            GetCurrentProcess(),
            GetCurrentProcess(),
            &mut process,
            PROCESS_SYNCHRONIZE.0,
            true,
            DUPLICATE_HANDLE_OPTIONS(0),
        )
    };
    let spawned = duplicated.map_err(|error| error.message()).and_then(|()| {
        Command::new(&helper)
            .arg(FINISH)
            .arg((process.0 as usize).to_string())
            .arg(root)
            .args(silent.then_some("/S"))
            .current_dir(&temp)
            .spawn()
            .map(drop)
            .map_err(|error| error.to_string())
    });
    // SAFETY: both handles are this process's own, and the helper holds its inherited copies
    unsafe {
        let _ = CloseHandle(file);
        if !process.is_invalid() {
            let _ = CloseHandle(process);
        }
    }
    spawned
}

fn finish_uninstall(header: &Header, process: usize, root: &Path) -> Result<(), String> {
    // SAFETY: the handle was inherited from the uninstaller, which passed its value
    unsafe {
        let process = HANDLE(process as *mut _);
        WaitForSingleObject(process, 30_000);
        let _ = CloseHandle(process);
    }
    check_install_folder(header, root)?;
    let executable = root.join(&header.executable);
    // the app's executable goes first, so a running app stops the uninstall before anything is
    // removed
    retry(|| match std::fs::remove_file(&executable) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    })
    .map_err(|_| format!("close {} and uninstall it again", header.name))?;
    retry(|| std::fs::remove_dir_all(root))
        .map_err(|error| format!("cannot remove {}: {error}", root.display()))?;
    let shortcut = known_folder(&FOLDERID_Programs)?.join(format!("{}.lnk", header.name));
    let _ = std::fs::remove_file(shortcut);

    let identifier = HSTRING::from(header.identifier.as_str());
    // SAFETY: each key and value name is a terminated wide string
    unsafe {
        let _ = RegDeleteTreeW(
            HKEY_CURRENT_USER,
            &HSTRING::from(format!(r"{UNINSTALL_KEY}\{}", header.identifier)),
        );
        // what the runtime registers under the identifier: its notification app id and its
        // start at login value
        let _ = RegDeleteTreeW(
            HKEY_CURRENT_USER,
            &HSTRING::from(format!(
                r"Software\Classes\AppUserModelId\{}",
                header.identifier
            )),
        );
        let _ = RegDeleteKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(r"Software\Microsoft\Windows\CurrentVersion\Run"),
            &identifier,
        );
    }
    remove_schemes(&executable);
    Ok(())
}

fn retry<T>(mut attempt: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut tries = 0;
    loop {
        match attempt() {
            Err(_) if tries < 20 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

// the url schemes the runtime registered to open the app, found by the command they run
fn remove_schemes(executable: &Path) {
    let command = format!("\"{}\"", executable.display()).to_lowercase();
    let mut classes = HKEY::default();
    // SAFETY: the key is opened for reading, enumerated with a buffer of the longest key name,
    // and closed before the matching keys are deleted
    let schemes = unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(r"Software\Classes"),
            None,
            KEY_READ,
            &mut classes,
        ) != ERROR_SUCCESS
        {
            return;
        }
        let mut names = Vec::new();
        let mut buffer = [0_u16; 256];
        for index in 0.. {
            let mut length = buffer.len() as u32;
            let status: WIN32_ERROR = RegEnumKeyExW(
                classes,
                index,
                Some(PWSTR(buffer.as_mut_ptr())),
                &mut length,
                None,
                None,
                None,
                None,
            );
            if status == ERROR_NO_MORE_ITEMS {
                break;
            }
            if status == ERROR_SUCCESS && buffer[0] != u16::from(b'.') {
                names.push(String::from_utf16_lossy(&buffer[..length as usize]));
            }
        }
        let _ = RegCloseKey(classes);
        names
    };
    for scheme in schemes {
        let key = format!(r"Software\Classes\{scheme}");
        let opens = read_string(&format!(r"{key}\shell\open\command"))
            .is_some_and(|value| value.to_lowercase().starts_with(&command));
        if opens {
            // SAFETY: the key name is a terminated wide string
            let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(key)) };
        }
    }
}

fn read_string(key: &str) -> Option<String> {
    let key = HSTRING::from(key);
    let mut size = 0_u32;
    // SAFETY: the first call only measures, the second fills a buffer of the measured size
    unsafe {
        let measured = RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            PCWSTR::null(),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        );
        if measured != ERROR_SUCCESS {
            return None;
        }
        let mut buffer = vec![0_u16; size.div_ceil(2) as usize];
        let read = RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            PCWSTR::null(),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        );
        if read == ERROR_FILE_NOT_FOUND || read != ERROR_SUCCESS {
            return None;
        }
        let text = &buffer[..(size / 2) as usize];
        Some(String::from_utf16_lossy(
            text.strip_suffix(&[0]).unwrap_or(text),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // the smallest shape the PE helpers read: a dos stub pointing at the PE signature, then a
    // 64-bit optional header with its sixteen data directories
    fn image() -> Vec<u8> {
        let mut exe = vec![0; 0x200];
        exe[0x3c..0x40].copy_from_slice(&0x80_u32.to_le_bytes());
        exe[0x80..0x84].copy_from_slice(b"PE\0\0");
        exe[0x98..0x9a].copy_from_slice(&0x20b_u16.to_le_bytes());
        exe[0x98 + 68..0x98 + 70].copy_from_slice(&3_u16.to_le_bytes());
        exe
    }

    fn header(kind: Kind) -> Header {
        Header {
            kind,
            identifier: "lt.rot.clip".into(),
            name: "clip".into(),
            version: "0.1.4".into(),
            publisher: Some("zeo".into()),
            description: None,
            executable: "clip.exe".into(),
            files: vec![("clip.exe".into(), 3), ("assets/a.txt".into(), 2)],
            source_date_epoch: None,
            detached_sig: None,
        }
    }

    #[test]
    fn a_packed_setup_unpacks_its_header_and_files_after_the_stub() {
        let mut exe = image();
        assert!(unpack(&exe).is_none());
        set_subsystem(&mut exe, SUBSYSTEM_WINDOWS).unwrap();
        assert_eq!(exe[0x98 + 68..0x98 + 70], [2, 0]);
        exe.extend(pack(&header(Kind::Setup), b"exeab"));
        let (unpacked, body) = unpack(&exe).unwrap().unwrap();
        assert_eq!(unpacked.files, header(Kind::Setup).files);
        assert_eq!(body, b"exeab");
    }

    #[test]
    fn calls_and_jumps_come_back_as_they_went_in() {
        // a call, a jump straight after it, a call cut short by the end, and a call whose
        // target wraps
        let code = [
            0x90, 0xe8, 0x10, 0, 0, 0, 0xe9, 0xfb, 0xff, 0xff, 0xff, 0xe8, 0xe8, 0xff, 0xff, 0xff,
            0xff, 0x41, 0xe8, 1, 2,
        ];
        let mut filtered = code;
        x86_branches(&mut filtered, true);
        assert_eq!(filtered[1..6], [0xe8, 0x11, 0, 0, 0]);
        assert_eq!(filtered[6..11], [0xe9, 1, 0, 0, 0]);
        assert_eq!(filtered[18..], code[18..]);
        x86_branches(&mut filtered, false);
        assert_eq!(filtered, code);
    }

    #[test]
    fn a_signature_after_the_trailer_is_skipped_and_dropped_from_the_stub() {
        let mut exe = image();
        exe.extend(pack(&header(Kind::Uninstall), &[]));
        let signed_at = exe.len();
        exe.extend([0xaa; 64]);
        let entry = security_entry(&exe).unwrap();
        exe[entry..entry + 4].copy_from_slice(&(signed_at as u32).to_le_bytes());
        exe[entry + 4..entry + 8].copy_from_slice(&64_u32.to_le_bytes());

        let (unpacked, _) = unpack(&exe).unwrap().unwrap();
        assert!(matches!(unpacked.kind, Kind::Uninstall));
        assert_eq!(signature_start(&exe), Some(signed_at));
        let stub = without_signature(&exe, signed_at);
        assert_eq!(stub.len(), signed_at);
        assert_eq!(signature_start(&stub), None);
    }

    #[test]
    fn rejects_tampered_manifests_zip_bombs_bad_pe_signatures_and_normalizes_shortcut_text() {
        // uninstall header has empty files list when packed with empty body
        let mut uninstall_hdr = header(Kind::Uninstall);
        uninstall_hdr.files.clear();
        let mut ok_uninstall = image();
        ok_uninstall.extend(pack(&uninstall_hdr, &[]));
        assert!(unpack(&ok_uninstall).unwrap().is_ok());

        // body size mismatch (trailing or missing bytes) must fail
        let mut mismatched = image();
        mismatched.extend(pack(&header(Kind::Setup), b"exeab_extra"));
        assert!(unpack(&mismatched).unwrap().is_err());

        // zip-bomb unpacked size exceeding limit is rejected before inflating
        let mut bomb = image();
        let mut payload = pack(&header(Kind::Setup), b"exeab");
        let len = payload.len();
        payload[len - 16..len - 8]
            .copy_from_slice(&((MAX_UNPACKED_SETUP_BYTES as u64) + 1).to_le_bytes());
        bomb.extend(payload);
        assert!(unpack(&bomb).unwrap().is_err());

        // path traversal, backslash, reserved names, duplicate case-insensitive paths, and missing exe
        let mut bad_traversal = header(Kind::Setup);
        bad_traversal.files = vec![("clip.exe".into(), 3), ("../evil.txt".into(), 2)];
        let mut exe = image();
        exe.extend(pack(&bad_traversal, b"exeab"));
        assert!(unpack(&exe).unwrap().is_err());

        let mut bad_backslash = header(Kind::Setup);
        bad_backslash.files = vec![("clip.exe".into(), 3), ("sub\\a.txt".into(), 2)];
        let mut exe = image();
        exe.extend(pack(&bad_backslash, b"exeab"));
        assert!(unpack(&exe).unwrap().is_err());

        let mut bad_reserved = header(Kind::Setup);
        bad_reserved.files = vec![("clip.exe".into(), 3), ("assets/CON.txt".into(), 2)];
        let mut exe = image();
        exe.extend(pack(&bad_reserved, b"exeab"));
        assert!(unpack(&exe).unwrap().is_err());

        let mut bad_dup = header(Kind::Setup);
        bad_dup.files = vec![
            ("clip.exe".into(), 3),
            ("assets/A.txt".into(), 1),
            ("assets/a.txt".into(), 1),
        ];
        let mut exe = image();
        exe.extend(pack(&bad_dup, b"exeab"));
        assert!(unpack(&exe).unwrap().is_err());

        let mut missing_exe = header(Kind::Setup);
        missing_exe.files = vec![("assets/a.txt".into(), 5)];
        let mut exe = image();
        exe.extend(pack(&missing_exe, b"exeab"));
        assert!(unpack(&exe).unwrap().is_err());

        // empty executable, file-count cap, bad version/exe name, and non-empty uninstaller body fail
        let mut empty_exe = header(Kind::Setup);
        empty_exe.files = vec![("clip.exe".into(), 0), ("assets/a.txt".into(), 5)];
        let mut exe = image();
        exe.extend(pack(&empty_exe, b"exeab"));
        assert!(unpack(&exe).unwrap().is_err());

        let mut too_many = header(Kind::Setup);
        too_many.files = (0..=crate::MAX_BUNDLE_FILES)
            .map(|i| (format!("f{i}.txt"), 0u64))
            .collect();
        too_many.files[0] = ("clip.exe".into(), 1);
        assert!(validate_header(&too_many, 1).is_err());

        let mut bad_ver = header(Kind::Setup);
        bad_ver.version = "1.0\n0".into();
        assert!(validate_header(&bad_ver, 5).is_err());

        let mut bad_exe_name = header(Kind::Setup);
        bad_exe_name.executable = "sub/clip.exe".into();
        assert!(validate_header(&bad_exe_name, 5).is_err());

        let mut non_empty_uninst = header(Kind::Uninstall);
        non_empty_uninst.files.clear();
        assert!(validate_header(&non_empty_uninst, 1).is_err());

        // pe signature directory extending past file end must be ignored
        let mut bad_sig = image();
        let entry = security_entry(&bad_sig).unwrap();
        let len_u32 = bad_sig.len() as u32;
        bad_sig[entry..entry + 4].copy_from_slice(&(len_u32 - 8).to_le_bytes());
        bad_sig[entry + 4..entry + 8].copy_from_slice(&64_u32.to_le_bytes());
        assert_eq!(signature_start(&bad_sig), None);

        // shortcut description collapses newlines/control chars and caps utf-16 units cleanly
        assert_eq!(shortcut_description(Some("  \r\n\t  ")), None);
        assert_eq!(
            shortcut_description(Some("Line 1\r\n\tLine 2\x07")),
            Some("Line 1 Line 2".to_string())
        );
        let long = format!("{}😀", "a".repeat(255));
        let capped = shortcut_description(Some(&long)).unwrap();
        assert_eq!(capped.len(), 255);
        assert!(capped.encode_utf16().count() <= MAX_SHORTCUT_DESC_UTF16);
    }

    #[test]
    fn setup_signed_payload_verifies_offline_and_rejects_tampering() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ceri-setup-sign-{}-{nonce}", std::process::id()));
        let app = root.join("app");
        std::fs::create_dir_all(app.join("assets")).unwrap();
        std::fs::write(app.join("clip.exe"), b"MZ_SETUP_BIN").unwrap();
        std::fs::write(app.join("assets/a.txt"), b"hello-win").unwrap();

        let seed = [0x99u8; 32];
        let pub_key = crate::sign::ed25519_public_key(&seed);
        crate::sign::sign_app_manifest(&app, "lt.rot.clip", "1.0.0", "clip.exe", &seed)
            .expect("sign setup manifest");

        let mut files = Vec::new();
        let mut body = Vec::new();
        for (rel, path) in crate::app_files(&app).unwrap() {
            let data = std::fs::read(path).unwrap();
            files.push((rel, data.len() as u64));
            body.extend_from_slice(&data);
        }
        files.push((UNINSTALLER.to_string(), 4));
        body.extend_from_slice(b"UNIN");

        let mut hdr = header(Kind::Setup);
        hdr.files = files;
        let mut exe = image();
        exe.extend(pack(&hdr, &body));

        let (unpacked_hdr, unpacked_body) = unpack(&exe).unwrap().expect("unpack signed setup");
        let mut entries = std::collections::BTreeMap::new();
        let mut cursor = 0usize;
        for (rel, len) in unpacked_hdr.files {
            let end = cursor + len as usize;
            if !rel.eq_ignore_ascii_case(UNINSTALLER) {
                entries.insert(rel, unpacked_body[cursor..end].to_vec());
            }
            cursor = end;
        }
        let verified = crate::sign::verify_manifest_signature_entries(&entries, &pub_key)
            .expect("windows setup signed manifest verifies");
        assert_eq!(verified.manifest.files.len(), 2);

        // flip one byte in packed clip.exe and confirm offline verification rejects it
        let mut tampered = entries;
        tampered.get_mut("clip.exe").unwrap()[0] ^= 0x80;
        assert!(crate::sign::verify_manifest_signature_entries(&tampered, &pub_key).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_setup_signature_tamper_rejection(
        stub: &[u8],
        signed_hdr: &Header,
        body: &[u8],
        exe_path: &Path,
        sig_path: &Path,
        pub_key: &[u8; 32],
    ) {
        let wrong_pk = crate::sign::ed25519_public_key(&[0x12u8; 32]);
        let mut signed_exe = stub.to_vec();
        signed_exe.extend(pack(signed_hdr, body));
        assert!(verify_embedded_signature(&signed_exe, &wrong_pk).is_err());

        // unsigned setup fails embedded signature verification
        let mut stripped_hdr = signed_hdr.clone();
        stripped_hdr.detached_sig = None;
        let mut unsigned_exe = stub.to_vec();
        unsigned_exe.extend(pack(&stripped_hdr, body));
        assert!(verify_embedded_signature(&unsigned_exe, pub_key).is_err());

        // mutating body bytes without re-signing fails embedded verification
        let mut bad_body = body.to_vec();
        bad_body[0] ^= 0x01;
        let mut bad_body_exe = stub.to_vec();
        bad_body_exe.extend(pack(signed_hdr, &bad_body));
        assert!(verify_embedded_signature(&bad_body_exe, pub_key).is_err());

        // mutating header metadata (version, publisher, epoch) fails embedded verification
        let mut bad_ver = signed_hdr.clone();
        bad_ver.version = "9.9.9".into();
        let mut bad_ver_exe = stub.to_vec();
        bad_ver_exe.extend(pack(&bad_ver, body));
        assert!(verify_embedded_signature(&bad_ver_exe, pub_key).is_err());

        let mut bad_pub = signed_hdr.clone();
        bad_pub.publisher = Some("spoofed".into());
        let mut bad_pub_exe = stub.to_vec();
        bad_pub_exe.extend(pack(&bad_pub, body));
        assert!(verify_embedded_signature(&bad_pub_exe, pub_key).is_err());

        let mut bad_epoch = signed_hdr.clone();
        bad_epoch.source_date_epoch = Some(1_700_000_001);
        let mut bad_epoch_exe = stub.to_vec();
        bad_epoch_exe.extend(pack(&bad_epoch, body));
        assert!(verify_embedded_signature(&bad_epoch_exe, pub_key).is_err());

        // mutating setup.exe or detached .sig on disk fails offline verification
        let orig_exe = std::fs::read(exe_path).unwrap();
        let mut flipped = orig_exe.clone();
        flipped[0] ^= 0x01;
        std::fs::write(exe_path, &flipped).unwrap();
        assert!(crate::sign::verify_artifact_signature(exe_path, sig_path, pub_key).is_err());
        std::fs::write(exe_path, &orig_exe).unwrap();

        let orig_sig = std::fs::read(sig_path).unwrap();
        let mutated_sig = String::from_utf8(orig_sig.clone())
            .unwrap()
            .replace("1.0.0", "1.0.1");
        std::fs::write(sig_path, mutated_sig).unwrap();
        assert!(crate::sign::verify_artifact_signature(exe_path, sig_path, pub_key).is_err());
        std::fs::write(sig_path, orig_sig).unwrap();
        assert!(crate::sign::verify_artifact_signature(exe_path, sig_path, pub_key).is_ok());
    }

    #[test]
    fn setup_embedded_and_detached_signatures_are_deterministic_and_reject_tampering() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ceri-setup-detached-{}-{nonce}",
            std::process::id()
        ));
        let app = root.join("app");
        std::fs::create_dir_all(app.join("assets")).unwrap();
        std::fs::write(app.join("clip.exe"), b"MZ_SETUP_DETACHED").unwrap();
        std::fs::write(app.join("assets/a.txt"), b"deterministic-win").unwrap();

        let epoch = resolve_source_date_epoch(Some("1700000000"))
            .unwrap()
            .unwrap();
        assert!(resolve_source_date_epoch(Some("4294967296")).is_err());
        assert!(resolve_source_date_epoch(Some("invalid")).is_err());

        let seed = [0x84u8; 32];
        let pub_key = crate::sign::ed25519_public_key(&seed);
        crate::sign::sign_app_manifest(&app, "lt.rot.clip", "1.0.0", "clip.exe", &seed)
            .expect("sign setup manifest");

        let mut files = Vec::new();
        let mut body = Vec::new();
        for (rel, path) in crate::app_files(&app).unwrap() {
            let data = std::fs::read(path).unwrap();
            files.push((rel, data.len() as u64));
            body.extend_from_slice(&data);
        }
        files.push((UNINSTALLER.to_string(), 4));
        body.extend_from_slice(b"UNIN");

        let mut stub = image();
        set_subsystem(&mut stub, SUBSYSTEM_WINDOWS).unwrap();
        set_pe_timestamp(&mut stub, epoch as u32).unwrap();
        assert_eq!(pe_timestamp(&stub), Some(epoch as u32));

        let mut hdr = header(Kind::Setup);
        hdr.version = "1.0.0".into();
        hdr.files = files;
        hdr.source_date_epoch = Some(epoch);
        let artifact_name = "clip_1.0.0_x64-setup.exe";

        let packed1 = pack_signed(&hdr, &body, artifact_name, &seed).expect("pack signed 1");
        let packed2 = pack_signed(&hdr, &body, artifact_name, &seed).expect("pack signed 2");
        assert_eq!(
            packed1, packed2,
            "signed setup payload must be bit-exact reproducible"
        );

        let mut exe1 = stub.clone();
        exe1.extend(&packed1);
        let verified =
            verify_embedded_signature(&exe1, &pub_key).expect("embedded setup signature verifies");
        assert_eq!(verified.envelope.artifact, artifact_name);
        assert_eq!(verified.envelope.source_date_epoch, Some(epoch));

        // appending an authenticode security directory after the trailer preserves embedded verification
        let mut auth_exe = exe1.clone();
        let signed_at = auth_exe.len();
        auth_exe.extend([0xbb; 64]);
        let entry = security_entry(&auth_exe).unwrap();
        auth_exe[entry..entry + 4].copy_from_slice(&(signed_at as u32).to_le_bytes());
        auth_exe[entry + 4..entry + 8].copy_from_slice(&64_u32.to_le_bytes());
        assert!(verify_embedded_signature(&auth_exe, &pub_key).is_ok());

        // on-disk detached setup.exe.sig is deterministic and verifies offline
        let exe_path = root.join(artifact_name);
        std::fs::write(&exe_path, &exe1).unwrap();
        let (sig1_path, env1) = crate::sign::sign_artifact_detached(
            &exe_path,
            &hdr.identifier,
            &hdr.version,
            Some(epoch),
            &seed,
        )
        .expect("write detached setup sig 1");
        let sig1_bytes = std::fs::read(&sig1_path).unwrap();
        let (sig2_path, env2) = crate::sign::sign_artifact_detached(
            &exe_path,
            &hdr.identifier,
            &hdr.version,
            Some(epoch),
            &seed,
        )
        .expect("write detached setup sig 2");
        assert_eq!(env1, env2);
        assert_eq!(sig1_bytes, std::fs::read(&sig2_path).unwrap());
        let detached = crate::sign::verify_artifact_signature(&exe_path, &sig1_path, &pub_key)
            .expect("detached setup.exe.sig verifies");
        assert_eq!(detached.envelope.source_date_epoch, Some(epoch));

        let (signed_hdr, _) = unpack(&exe1).unwrap().unwrap();
        assert_setup_signature_tamper_rejection(
            &stub,
            &signed_hdr,
            &body,
            &exe_path,
            &sig1_path,
            &pub_key,
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
