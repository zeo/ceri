// macos .app bundle generator: validated info.plist xml, 0o755 executable permissions,
// validated or png-synthesized .icns icons, and deterministic reproducible ustar archives

use super::{Project, app_files, check_name, executable_name};
use ceri_engine::gzip;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_ICNS_BYTES: usize = 32 * 1024 * 1024;
const MAX_ICON_DIM: u32 = 4096;
const MAX_USTAR_MTIME: u64 = 0o77_777_777_777;
const APP_ICON_FILENAME: &str = "AppIcon.icns";

#[derive(Clone, Debug, PartialEq, Eq)]
struct BundleEntry {
    bytes: Vec<u8>,
    executable: bool,
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(super) fn archive_path(project: &Project, output: &Path) -> PathBuf {
    output.join(format!("{}-{}.app.tar.gz", project.binary, project.version))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn write(
    project: &Project,
    app: &Path,
    output: &Path,
    sign_seed: Option<&[u8; 32]>,
) -> Result<PathBuf, Box<dyn Error>> {
    let mtime = resolve_mtime(std::env::var("SOURCE_DATE_EPOCH").ok().as_deref())?;
    let mut entries = collect_bundle_entries(project, app)?;
    let bundle_root = format!("{}.app", project.name);
    let app_dir = write_app_dir(&entries, output, &bundle_root)?;
    seal(project, &app_dir)?;
    for (relative, path) in app_files(&app_dir)? {
        let bytes = std::fs::read(path)?;
        entries
            .entry(format!("{bundle_root}/{relative}"))
            .and_modify(|entry| entry.bytes.clone_from(&bytes))
            .or_insert(BundleEntry {
                bytes,
                executable: false,
            });
    }
    write_entries(project, entries, output, mtime, sign_seed)
}

// the notification center refuses a bundle whose signature leaves out its info.plist, as the
// linker's does, so one without an identity to sign with is sealed ad hoc
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn seal(project: &Project, app_dir: &Path) -> Result<(), Box<dyn Error>> {
    if !project.sign_command.is_empty() {
        return project.sign(app_dir);
    }
    let sealed = std::process::Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-"])
        .arg(app_dir)
        .output()?;
    match sealed.status.success() {
        true => Ok(()),
        false => Err(format!(
            "codesign failed on {}: {}",
            app_dir.display(),
            String::from_utf8_lossy(&sealed.stderr).trim()
        )
        .into()),
    }
}

#[cfg(test)]
fn write_with_mtime(
    project: &Project,
    app: &Path,
    output: &Path,
    mtime: u64,
) -> Result<PathBuf, Box<dyn Error>> {
    write_with_mtime_and_seed(project, app, output, mtime, None)
}

#[cfg(test)]
#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn write_with_mtime_and_seed(
    project: &Project,
    app: &Path,
    output: &Path,
    mtime: u64,
    sign_seed: Option<&[u8; 32]>,
) -> Result<PathBuf, Box<dyn Error>> {
    let entries = collect_bundle_entries(project, app)?;
    write_entries(project, entries, output, mtime, sign_seed)
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn write_entries(
    project: &Project,
    mut entries: BTreeMap<String, BundleEntry>,
    output: &Path,
    mtime: u64,
    sign_seed: Option<&[u8; 32]>,
) -> Result<PathBuf, Box<dyn Error>> {
    let bundle_root = format!("{}.app", project.name);
    let archive = archive_path(project, output);
    let app_dir = write_app_dir(&entries, output, &bundle_root)?;
    if let Some(seed) = sign_seed {
        let core_tar = build_reproducible_tar(&entries, mtime)?;
        let archive_name = format!("{}-{}.app.tar.gz", project.binary, project.version);
        let (_, sig_bytes) = super::sign::sign_artifact_bytes_with_meta(
            &archive_name,
            &core_tar,
            &project.identifier,
            &project.version,
            "macos",
            std::env::consts::ARCH,
            Some(mtime),
            seed,
        )?;
        entries.insert(
            super::sign::MACOS_EMBEDDED_SIG_PATH.to_string(),
            BundleEntry {
                bytes: sig_bytes,
                executable: false,
            },
        );
    }
    let archive_bytes = build_reproducible_tar_gz(&entries, mtime)?;
    std::fs::write(&archive, archive_bytes)?;
    Ok(app_dir)
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn resolve_mtime(source_date_epoch: Option<&str>) -> Result<u64, Box<dyn Error>> {
    let raw = match source_date_epoch {
        Some(value) => value
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("invalid SOURCE_DATE_EPOCH {value:?}"))?,
        None => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
    };
    if raw > MAX_USTAR_MTIME {
        return Err(format!("mtime {raw} exceeds ustar octal range").into());
    }
    Ok(raw)
}

// escapes xml 1.0 text and rejects illegal control characters that break plist parsers
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn xml_escape(input: &str) -> Result<String, String> {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        let code = ch as u32;
        if (code < 0x20 && !matches!(ch, '\t' | '\n' | '\r')) || code == 0x7f {
            return Err(format!(
                "plist string contains illegal control byte 0x{code:02x}"
            ));
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    Ok(out)
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn info_plist(project: &Project, icon_file: Option<&str>) -> Result<String, String> {
    if project.binary.is_empty()
        || project
            .binary
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
    {
        return Err(format!(
            "invalid macos bundle executable {:?}",
            project.binary
        ));
    }
    if project.version.trim().is_empty() || project.version.chars().any(char::is_control) {
        return Err(format!(
            "invalid macos bundle version {:?}",
            project.version
        ));
    }
    let name = xml_escape(&project.name)?;
    let executable = xml_escape(&project.binary)?;
    let identifier = xml_escape(&project.identifier)?;
    let version = xml_escape(&project.version)?;

    let mut plist = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n",
    );
    fn push_string(plist: &mut String, key: &str, escaped_value: &str) {
        plist.push_str(&format!(
            "    <key>{key}</key>\n    <string>{escaped_value}</string>\n"
        ));
    }
    push_string(&mut plist, "CFBundleDevelopmentRegion", "en");
    push_string(&mut plist, "CFBundleDisplayName", &name);
    push_string(&mut plist, "CFBundleExecutable", &executable);
    if let Some(icon) = icon_file {
        let escaped_icon = xml_escape(icon)?;
        push_string(&mut plist, "CFBundleIconFile", &escaped_icon);
    }
    push_string(&mut plist, "CFBundleIdentifier", &identifier);
    push_string(&mut plist, "CFBundleInfoDictionaryVersion", "6.0");
    push_string(&mut plist, "CFBundleName", &name);
    push_string(&mut plist, "CFBundlePackageType", "APPL");
    push_string(&mut plist, "CFBundleShortVersionString", &version);
    push_string(&mut plist, "CFBundleVersion", &version);
    push_string(&mut plist, "LSMinimumSystemVersion", "12.0");
    plist.push_str("    <key>NSHighResolutionCapable</key>\n    <true/>\n");

    let copyright = project
        .publisher
        .as_deref()
        .or(project.description.as_deref())
        .map(str::trim)
        .filter(|text| !text.is_empty());
    if let Some(text) = copyright {
        let escaped = xml_escape(text)?;
        push_string(&mut plist, "NSHumanReadableCopyright", &escaped);
    }

    if !project.mime_types.is_empty() {
        plist.push_str("    <key>CFBundleDocumentTypes</key>\n    <array>\n        <dict>\n");
        plist.push_str(&format!(
            "            <key>CFBundleTypeName</key>\n            <string>{name} Document</string>\n"
        ));
        plist.push_str(
            "            <key>CFBundleTypeRole</key>\n            <string>Viewer</string>\n",
        );
        plist.push_str("            <key>CFBundleTypeMIMETypes</key>\n            <array>\n");
        for mime in &project.mime_types {
            let escaped = xml_escape(mime)?;
            plist.push_str(&format!("                <string>{escaped}</string>\n"));
        }
        plist.push_str("            </array>\n        </dict>\n    </array>\n");
    }

    if !project.url_schemes.is_empty() {
        plist.push_str(&format!(
            "    <key>CFBundleURLTypes</key>\n    <array>\n        <dict>\n\
             \x20           <key>CFBundleURLName</key>\n            <string>{identifier}</string>\n\
             \x20           <key>CFBundleURLSchemes</key>\n            <array>\n"
        ));
        for scheme in &project.url_schemes {
            let escaped = xml_escape(scheme)?;
            plist.push_str(&format!("                <string>{escaped}</string>\n"));
        }
        plist.push_str("            </array>\n        </dict>\n    </array>\n");
    }

    plist.push_str("</dict>\n</plist>\n");
    Ok(plist)
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn validate_icns(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 16 || bytes.len() > MAX_ICNS_BYTES {
        return Err(format!(
            "icns byte length {} outside 16..={MAX_ICNS_BYTES}",
            bytes.len()
        ));
    }
    if &bytes[0..4] != b"icns" {
        return Err("icns file missing 'icns' magic header".to_string());
    }
    let declared = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    if declared != bytes.len() {
        return Err(format!(
            "icns header size {declared} does not match file length {}",
            bytes.len()
        ));
    }
    let mut offset = 8usize;
    let mut elements = 0usize;
    while offset < bytes.len() {
        if offset + 8 > bytes.len() {
            return Err("truncated icns element header".to_string());
        }
        let tag = &bytes[offset..offset + 4];
        if !tag.iter().all(|b| b.is_ascii_graphic()) {
            return Err("icns element contains non-ascii type tag".to_string());
        }
        let len = u32::from_be_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        if len < 8 || offset.checked_add(len).is_none_or(|end| end > bytes.len()) {
            return Err(format!(
                "invalid icns element length {len} at offset {offset}"
            ));
        }
        if len > 8 {
            elements += 1;
        }
        offset += len;
    }
    if elements == 0 {
        return Err("icns container has no icon elements".to_string());
    }
    Ok(())
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 || width > MAX_ICON_DIM || height > MAX_ICON_DIM {
        return None;
    }
    Some((width, height))
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn png_icns_type(width: u32, height: u32) -> Option<[u8; 4]> {
    if width != height {
        return None;
    }
    match width {
        16 => Some(*b"icp4"),
        32 => Some(*b"icp5"),
        64 => Some(*b"icp6"),
        128 => Some(*b"ic07"),
        256 => Some(*b"ic08"),
        512 => Some(*b"ic09"),
        1024 => Some(*b"ic10"),
        _ => None,
    }
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn resolve_app_icon(icons: &[PathBuf]) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
    let mut direct_icns: Option<Vec<u8>> = None;
    let mut png_slots: BTreeMap<[u8; 4], Vec<u8>> = BTreeMap::new();
    for icon in icons {
        let ext = icon
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("icns") => {
                if direct_icns.is_some() {
                    return Err(format!("duplicate .icns icon at {}", icon.display()).into());
                }
                let bytes =
                    super::read_regular_file_bounded(icon, MAX_ICNS_BYTES as u64, "macos icns")?;
                validate_icns(&bytes)?;
                direct_icns = Some(bytes);
            }
            Some("png") => {
                let bytes =
                    super::read_regular_file_bounded(icon, MAX_ICNS_BYTES as u64, "macos png")?;
                let (w, h) = png_dimensions(&bytes).ok_or_else(|| {
                    format!(
                        "{} is not a valid png icon (1..={MAX_ICON_DIM})",
                        icon.display()
                    )
                })?;
                if let Some(tag) = png_icns_type(w, h)
                    && png_slots.insert(tag, bytes).is_some()
                {
                    return Err(format!(
                        "duplicate macos png icon size {w}x{h} at {}",
                        icon.display()
                    )
                    .into());
                }
            }
            _ => {}
        }
    }
    if let Some(icns) = direct_icns {
        return Ok(Some(icns));
    }
    if png_slots.is_empty() {
        return Ok(None);
    }
    let total_len: usize = 8 + png_slots.values().map(|png| 8 + png.len()).sum::<usize>();
    if total_len > MAX_ICNS_BYTES {
        return Err(format!("synthesized icns size {total_len} exceeds {MAX_ICNS_BYTES}").into());
    }
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(b"icns");
    out.extend_from_slice(&(total_len as u32).to_be_bytes());
    for (tag, png) in png_slots {
        out.extend_from_slice(&tag);
        out.extend_from_slice(&((8 + png.len()) as u32).to_be_bytes());
        out.extend_from_slice(&png);
    }
    validate_icns(&out)?;
    Ok(Some(out))
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn is_executable_payload(bytes: &[u8]) -> bool {
    bytes.starts_with(b"#!")
        || bytes.starts_with(&[0xcf, 0xfa, 0xed, 0xfe])
        || bytes.starts_with(&[0xce, 0xfa, 0xed, 0xfe])
        || bytes.starts_with(&[0xca, 0xfe, 0xba, 0xbe])
        || bytes.starts_with(b"\x7fELF")
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn collect_bundle_entries(
    project: &Project,
    app: &Path,
) -> Result<BTreeMap<String, BundleEntry>, Box<dyn Error>> {
    check_name(&project.name)?;
    let root = format!("{}.app", project.name);
    let staged_exec = executable_name(&project.binary);
    let icon_bytes = resolve_app_icon(&project.icons)?;
    let icon_name = icon_bytes.as_ref().map(|_| APP_ICON_FILENAME);
    let plist_text = info_plist(project, icon_name)?;

    let mut entries = BTreeMap::new();
    entries.insert(
        format!("{root}/Contents/Info.plist"),
        BundleEntry {
            bytes: plist_text.into_bytes(),
            executable: false,
        },
    );
    entries.insert(
        format!("{root}/Contents/PkgInfo"),
        BundleEntry {
            bytes: b"APPL????".to_vec(),
            executable: false,
        },
    );
    if let Some(icon) = icon_bytes {
        entries.insert(
            format!("{root}/Contents/Resources/{APP_ICON_FILENAME}"),
            BundleEntry {
                bytes: icon,
                executable: false,
            },
        );
    }

    let mut found_main = false;
    for (relative, full_path) in app_files(app)? {
        let bytes = std::fs::read(&full_path)?;
        if relative == project.binary || relative.eq_ignore_ascii_case(&staged_exec) {
            if bytes.is_empty() {
                return Err(format!("macos bundle main binary {} is empty", project.binary).into());
            }
            found_main = true;
            entries.insert(
                format!("{root}/Contents/MacOS/{}", project.binary),
                BundleEntry {
                    bytes,
                    executable: true,
                },
            );
        } else {
            let target = format!("{root}/Contents/Resources/{relative}");
            if entries
                .keys()
                .any(|existing| existing.eq_ignore_ascii_case(&target))
            {
                return Err(format!("macos bundle resource collision at {target}").into());
            }
            let executable = is_executable_payload(&bytes) && file_has_exec_bit(&full_path);
            entries.insert(target, BundleEntry { bytes, executable });
        }
    }
    if !found_main {
        return Err(format!("macos bundle is missing main binary {}", project.binary).into());
    }
    Ok(entries)
}

#[cfg(unix)]
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn file_has_exec_bit(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn file_has_exec_bit(_path: &Path) -> bool {
    false
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn write_app_dir(
    entries: &BTreeMap<String, BundleEntry>,
    output: &Path,
    bundle_root: &str,
) -> Result<PathBuf, Box<dyn Error>> {
    std::fs::create_dir_all(output)?;
    let app_dir = output.join(bundle_root);
    for (relative, entry) in entries {
        let dest = output.join(relative);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&dest, &entry.bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if entry.executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(app_dir)
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn build_reproducible_tar(
    entries: &BTreeMap<String, BundleEntry>,
    mtime: u64,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mtime = mtime.min(MAX_USTAR_MTIME);
    let mut dirs = BTreeSet::new();
    for path in entries.keys() {
        let mut cursor = path.as_str();
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            dirs.insert(parent.to_string());
            cursor = parent;
        }
    }
    let mut archive = Vec::new();
    for dir in &dirs {
        push_tar_entry(&mut archive, &format!("{dir}/"), b'5', 0o755, mtime, &[])?;
    }
    for (path, entry) in entries {
        let mode = if entry.executable { 0o755 } else { 0o644 };
        push_tar_entry(&mut archive, path, b'0', mode, mtime, &entry.bytes)?;
    }
    archive.resize(archive.len() + 1024, 0);
    Ok(archive)
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn build_reproducible_tar_gz(
    entries: &BTreeMap<String, BundleEntry>,
    mtime: u64,
) -> Result<Vec<u8>, Box<dyn Error>> {
    Ok(gzip(&build_reproducible_tar(entries, mtime)?))
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn split_ustar_path(path: &str) -> Result<(&str, &str), String> {
    if path.len() <= 100 {
        return Ok(("", path));
    }
    for (idx, ch) in path.char_indices() {
        if ch == '/' && idx <= 155 && path.len() - idx - 1 <= 100 {
            return Ok((&path[..idx], &path[idx + 1..]));
        }
    }
    Err(format!(
        "macos bundle path {path:?} exceeds ustar header limits"
    ))
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn push_tar_entry(
    out: &mut Vec<u8>,
    path: &str,
    kind: u8,
    mode: u32,
    mtime: u64,
    data: &[u8],
) -> Result<(), String> {
    let (prefix, name) = split_ustar_path(path)?;
    let mut header = [0u8; 512];
    header[..name.len()].copy_from_slice(name.as_bytes());
    write_octal(&mut header[100..108], u64::from(mode));
    write_octal(&mut header[108..116], 0);
    write_octal(&mut header[116..124], 0);
    write_octal(&mut header[124..136], data.len() as u64);
    write_octal(&mut header[136..148], mtime);
    header[148..156].fill(b' ');
    header[156] = kind;
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    header[265..269].copy_from_slice(b"root");
    header[297..302].copy_from_slice(b"wheel");
    header[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());

    let checksum: u64 = header.iter().map(|&b| u64::from(b)).sum();
    let check_str = format!("{checksum:06o}\0 ");
    header[148..156].copy_from_slice(check_str.as_bytes());

    out.extend_from_slice(&header);
    out.extend_from_slice(data);
    let pad = (512 - (data.len() % 512)) % 512;
    out.resize(out.len() + pad, 0);
    Ok(())
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn write_octal(slot: &mut [u8], value: u64) {
    let width = slot.len() - 1;
    let formatted = format!("{value:0width$o}");
    let start = formatted.len().saturating_sub(width);
    slot[..width].copy_from_slice(&formatted.as_bytes()[start..]);
    slot[width] = 0;
}

// verifies the embedded bundle signature against the canonical bundle tar
#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn verify_embedded_tar_signature(
    tar_bytes: &[u8],
    expected_public_key: &[u8; 32],
) -> Result<super::sign::VerifiedDetachedSignature, String> {
    if tar_bytes.len() < 1024 || !tar_bytes.len().is_multiple_of(512) {
        return Err("macos bundle tar length is not a valid 512-byte multiple".to_string());
    }
    let mut core_entries: BTreeMap<String, BundleEntry> = BTreeMap::new();
    let mut sig_bytes: Option<Vec<u8>> = None;
    let mut uniform_mtime: Option<u64> = None;
    let mut off = 0usize;
    while off + 512 <= tar_bytes.len() {
        let hdr = &tar_bytes[off..off + 512];
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let name = std::str::from_utf8(&hdr[0..100])
            .map_err(|_| "non-utf8 tar entry name".to_string())?
            .trim_end_matches('\0');
        let prefix = std::str::from_utf8(&hdr[345..500])
            .map_err(|_| "non-utf8 tar entry prefix".to_string())?
            .trim_end_matches('\0');
        let path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        let parse_oct = |slice: &[u8], label: &str| -> Result<u64, String> {
            let text = std::str::from_utf8(slice)
                .map_err(|_| format!("non-utf8 tar {label}"))?
                .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
            u64::from_str_radix(text, 8).map_err(|_| format!("invalid octal tar {label}"))
        };
        let mode = parse_oct(&hdr[100..108], "mode")? as u32;
        let size = parse_oct(&hdr[124..136], "size")? as usize;
        let entry_mtime = parse_oct(&hdr[136..148], "mtime")?;
        let stored_sum = parse_oct(&hdr[148..156], "checksum")?;
        let computed_sum: u64 = hdr
            .iter()
            .enumerate()
            .map(|(i, &b)| {
                if (148..156).contains(&i) {
                    u64::from(b' ')
                } else {
                    u64::from(b)
                }
            })
            .sum();
        if stored_sum != computed_sum {
            return Err(format!("tar header checksum mismatch on {path}"));
        }
        if let Some(expected_mtime) = uniform_mtime {
            if entry_mtime != expected_mtime {
                return Err(format!(
                    "non-deterministic tar mtime {entry_mtime} on {path} (expected {expected_mtime})"
                ));
            }
        } else {
            uniform_mtime = Some(entry_mtime);
        }
        let kind = hdr[156];
        off += 512;
        let data_end = off
            .checked_add(size)
            .filter(|&end| end <= tar_bytes.len())
            .ok_or_else(|| format!("truncated tar payload for {path}"))?;
        let data = tar_bytes[off..data_end].to_vec();
        off += size.next_multiple_of(512);
        if kind == b'0' {
            if path == super::sign::MACOS_EMBEDDED_SIG_PATH {
                if sig_bytes.is_some() {
                    return Err("duplicate embedded macos bundle signature".to_string());
                }
                sig_bytes = Some(data);
            } else {
                let executable = mode & 0o111 != 0;
                if core_entries
                    .insert(
                        path.clone(),
                        BundleEntry {
                            bytes: data,
                            executable,
                        },
                    )
                    .is_some()
                {
                    return Err(format!("duplicate tar entry {path}"));
                }
            }
        } else if kind != b'5' {
            return Err(format!("unexpected tar entry kind 0x{kind:02x} for {path}"));
        }
    }
    let sig_bytes = sig_bytes
        .ok_or_else(|| "macos bundle archive is missing embedded signature".to_string())?;
    let mtime = uniform_mtime.ok_or_else(|| "macos bundle tar is empty".to_string())?;
    let core_tar = build_reproducible_tar(&core_entries, mtime).map_err(|e| e.to_string())?;
    super::sign::verify_artifact_signature_bytes(None, &core_tar, &sig_bytes, expected_public_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_png(width: u32, height: u32) -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&width.to_be_bytes());
        png.extend_from_slice(&height.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        png
    }

    fn test_icns(tag: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let total = 8 + 8 + payload.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(b"icns");
        out.extend_from_slice(&(total as u32).to_be_bytes());
        out.extend_from_slice(&tag);
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn parse_tar_entries(tar: &[u8]) -> BTreeMap<String, (u8, u32, u64, Vec<u8>)> {
        let mut out = BTreeMap::new();
        let mut off = 0usize;
        while off + 512 <= tar.len() {
            let hdr = &tar[off..off + 512];
            if hdr.iter().all(|&b| b == 0) {
                break;
            }
            let name = std::str::from_utf8(&hdr[0..100])
                .unwrap()
                .trim_end_matches('\0');
            let prefix = std::str::from_utf8(&hdr[345..500])
                .unwrap()
                .trim_end_matches('\0');
            let full = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            let mode = u32::from_str_radix(
                std::str::from_utf8(&hdr[100..108])
                    .unwrap()
                    .trim_end_matches('\0')
                    .trim(),
                8,
            )
            .unwrap();
            let size = usize::from_str_radix(
                std::str::from_utf8(&hdr[124..136])
                    .unwrap()
                    .trim_end_matches('\0')
                    .trim(),
                8,
            )
            .unwrap();
            let mtime = u64::from_str_radix(
                std::str::from_utf8(&hdr[136..148])
                    .unwrap()
                    .trim_end_matches('\0')
                    .trim(),
                8,
            )
            .unwrap();
            let kind = hdr[156];
            off += 512;
            let data = tar[off..off + size].to_vec();
            off += size.next_multiple_of(512);
            out.insert(full, (kind, mode, mtime, data));
        }
        out
    }

    #[test]
    fn macos_info_plist_escapes_xml_and_validates_icns_and_png_icons() {
        assert_eq!(
            xml_escape("A & B <tag> \"q\" 's'").unwrap(),
            "A &amp; B &lt;tag&gt; &quot;q&quot; &apos;s&apos;"
        );
        assert!(xml_escape("bad\x00nul").is_err());
        assert!(xml_escape("bell\x07char").is_err());

        let project = Project {
            manifest: PathBuf::from("Cargo.toml"),
            target_directory: PathBuf::from("target"),
            identifier: "dev.ceri.demo".into(),
            name: "Demo & Friends' App".into(),
            version: "1.2.3".into(),
            description: Some("A <fast> \"desktop\" app".into()),
            authors: Vec::new(),
            publisher: Some("Alice & Bob's <Lab>".into()),
            binary: "demo_app".into(),
            icons: Vec::new(),
            resources: Vec::new(),
            sign_command: Vec::new(),
            mime_types: vec!["text/plain".into(), "application/vnd.ceri+json".into()],
            url_schemes: vec!["clip".into(), "x-clip".into()],
            categories: Vec::new(),
            cargo_features: Vec::new(),
        };
        let plist = info_plist(&project, Some(APP_ICON_FILENAME)).expect("plist renders");
        assert!(plist.contains("<key>CFBundleExecutable</key>\n    <string>demo_app</string>"));
        assert!(plist.contains(
            "<key>CFBundleName</key>\n    <string>Demo &amp; Friends&apos; App</string>"
        ));
        assert!(plist.contains("<key>CFBundlePackageType</key>\n    <string>APPL</string>"));
        assert!(plist.contains("<key>CFBundleIconFile</key>\n    <string>AppIcon.icns</string>"));
        assert!(plist.contains("<key>NSHumanReadableCopyright</key>\n    <string>Alice &amp; Bob&apos;s &lt;Lab&gt;</string>"));
        assert!(plist.contains("<string>application/vnd.ceri+json</string>"));
        assert!(plist.contains(
            "<key>CFBundleURLSchemes</key>\n            <array>\n                <string>clip</string>\n                <string>x-clip</string>\n"
        ));
        assert!(plist.contains("<key>NSHighResolutionCapable</key>\n    <true/>"));

        // icns validator catches corrupt headers, length mismatch, empty containers, bad tags
        let good = test_icns(*b"ic08", &test_png(256, 256));
        assert!(validate_icns(&good).is_ok());
        assert!(validate_icns(b"NOTI\x00\x00\x00\x10ic08\x00\x00\x00\x08").is_err());
        assert!(validate_icns(&good[..good.len() - 1]).is_err());
        assert!(validate_icns(b"icns\x00\x00\x00\x10ic08\x00\x00\x00\x08").is_err());
        assert!(validate_icns(b"icns\x00\x00\x00\x11\x01\x02\x03\x04\x00\x00\x00\x09x").is_err());
    }

    #[test]
    fn macos_app_bundle_sets_executable_perms_synthesizes_icns_and_is_reproducible() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ceri-macos-bundle-test-{}-{nonce}",
            std::process::id()
        ));
        let app = root.join("app");
        std::fs::create_dir_all(app.join("assets")).unwrap();
        let bin_name = executable_name("demo_app");
        std::fs::write(app.join(&bin_name), b"\xcf\xfa\xed\xfeMACH-O-PAYLOAD").unwrap();
        std::fs::write(app.join("assets/readme.txt"), b"hello bundle").unwrap();

        let png16 = root.join("icon16.png");
        let png256 = root.join("icon256.png");
        std::fs::write(&png16, test_png(16, 16)).unwrap();
        std::fs::write(&png256, test_png(256, 256)).unwrap();

        let project = Project {
            manifest: root.join("Cargo.toml"),
            target_directory: root.join("target"),
            identifier: "dev.ceri.demo".into(),
            name: "Demo & App".into(),
            version: "2.0.1".into(),
            description: Some("Cross-OS macOS bundle".into()),
            authors: Vec::new(),
            publisher: Some("Ceri Labs".into()),
            binary: "demo_app".into(),
            icons: vec![png256.clone(), png16.clone()],
            resources: Vec::new(),
            sign_command: Vec::new(),
            mime_types: vec!["text/plain".into()],
            url_schemes: Vec::new(),
            categories: Vec::new(),
            cargo_features: Vec::new(),
        };

        let mtime = 1_700_000_000u64;
        let out1 = root.join("out1");
        let out2 = root.join("out2");
        let dir1 = write_with_mtime(&project, &app, &out1, mtime).expect("first macos bundle");
        let dir2 = write_with_mtime(&project, &app, &out2, mtime).expect("second macos bundle");
        assert!(dir1.join("Contents/Info.plist").is_file());
        assert!(dir1.join("Contents/MacOS/demo_app").is_file());
        assert!(dir1.join("Contents/Resources/AppIcon.icns").is_file());
        assert!(dir1.join("Contents/Resources/assets/readme.txt").is_file());
        assert_eq!(
            std::fs::read(dir1.join("Contents/PkgInfo")).unwrap(),
            b"APPL????"
        );
        let built_icns = std::fs::read(dir1.join("Contents/Resources/AppIcon.icns")).unwrap();
        validate_icns(&built_icns).expect("synthesized icns must validate");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bin_mode = std::fs::metadata(dir1.join("Contents/MacOS/demo_app"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let plist_mode = std::fs::metadata(dir1.join("Contents/Info.plist"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(bin_mode, 0o755);
            assert_eq!(plist_mode, 0o644);
        }

        // reproducible archive output is byte-identical across repeated runs with same mtime
        let tgz1 = std::fs::read(out1.join("demo_app-2.0.1.app.tar.gz")).unwrap();
        let tgz2 = std::fs::read(out2.join("demo_app-2.0.1.app.tar.gz")).unwrap();
        assert_eq!(tgz1, tgz2, "macos .app.tar.gz must be deterministic");
        assert!(tgz1.starts_with(&[0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00]));
        assert_eq!(
            std::fs::read(dir1.join("Contents/Info.plist")).unwrap(),
            std::fs::read(dir2.join("Contents/Info.plist")).unwrap()
        );

        let entries = collect_bundle_entries(&project, &app).expect("collect entries");
        let tar_bytes = build_reproducible_tar(&entries, mtime).expect("build raw tar");
        assert_eq!(gzip(&tar_bytes), tgz1);
        #[cfg(target_os = "linux")]
        {
            use std::io::Write;
            use std::process::{Command, Stdio};
            let mut child = Command::new("gzip")
                .arg("-dc")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("gzip binary available on linux");
            child.stdin.take().unwrap().write_all(&tgz1).unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "gzip -dc failed");
            assert_eq!(output.stdout, tar_bytes);
        }
        let tar = parse_tar_entries(&tar_bytes);
        let (bin_kind, bin_mode, bin_mtime, bin_data) =
            tar.get("Demo & App.app/Contents/MacOS/demo_app").unwrap();
        assert_eq!(*bin_kind, b'0');
        assert_eq!(*bin_mode, 0o755);
        assert_eq!(*bin_mtime, mtime);
        assert_eq!(bin_data, b"\xcf\xfa\xed\xfeMACH-O-PAYLOAD");
        assert_eq!(
            tar.get("Demo & App.app/Contents/Info.plist").unwrap().1,
            0o644
        );
        assert_eq!(
            tar.get("Demo & App.app/Contents/Resources/assets/readme.txt")
                .unwrap()
                .1,
            0o644
        );
        assert_eq!(
            tar.get("Demo & App.app/Contents/Resources/AppIcon.icns")
                .unwrap()
                .1,
            0o644
        );

        // duplicate png icon size and corrupt icns file are rejected
        let dup_project = Project {
            icons: vec![png16.clone(), png16],
            ..project
        };
        assert!(write_with_mtime(&dup_project, &app, &root.join("out3"), mtime).is_err());

        let bad_icns = root.join("broken.icns");
        std::fs::write(&bad_icns, b"not-an-icns").unwrap();
        let bad_project = Project {
            icons: vec![bad_icns],
            ..dup_project
        };
        assert!(write_with_mtime(&bad_project, &app, &root.join("out4"), mtime).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn macos_bundle_rejects_empty_binary_icon_collision_and_symlink_inputs() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ceri-macos-edge-{}-{nonce}", std::process::id()));
        let app = root.join("app");
        std::fs::create_dir_all(&app).unwrap();
        let png16 = root.join("icon16.png");
        std::fs::write(&png16, test_png(16, 16)).unwrap();

        let base_project = Project {
            manifest: root.join("Cargo.toml"),
            target_directory: root.join("target"),
            identifier: "dev.ceri.edge".into(),
            name: "EdgeApp".into(),
            version: "1.0.0".into(),
            description: None,
            authors: Vec::new(),
            publisher: None,
            binary: "edge_app".into(),
            icons: vec![png16.clone()],
            resources: Vec::new(),
            sign_command: Vec::new(),
            mime_types: Vec::new(),
            url_schemes: Vec::new(),
            categories: Vec::new(),
            cargo_features: Vec::new(),
        };

        // missing and empty main binary are rejected
        assert!(collect_bundle_entries(&base_project, &app).is_err());
        let exec = super::executable_name(&base_project.binary);
        std::fs::write(app.join(&exec), b"").unwrap();
        assert!(collect_bundle_entries(&base_project, &app).is_err());

        // case-insensitive collision with synthesized app icon file is rejected
        std::fs::write(app.join(&exec), b"\xcf\xfa\xed\xfeBIN").unwrap();
        std::fs::write(app.join("appicon.icns"), b"override").unwrap();
        assert!(collect_bundle_entries(&base_project, &app).is_err());
        let _ = std::fs::remove_file(app.join("appicon.icns"));
        assert!(collect_bundle_entries(&base_project, &app).is_ok());

        #[cfg(unix)]
        {
            // symlinked icon and symlinked resource inside app dir are rejected
            let sym_icon = root.join("link16.png");
            std::os::unix::fs::symlink(&png16, &sym_icon).unwrap();
            let sym_proj = Project {
                icons: vec![sym_icon],
                ..base_project.clone()
            };
            assert!(collect_bundle_entries(&sym_proj, &app).is_err());

            let sym_res = app.join("linked.txt");
            std::os::unix::fs::symlink(&png16, &sym_res).unwrap();
            assert!(collect_bundle_entries(&base_project, &app).is_err());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn macos_signed_app_bundle_verifies_offline_and_rejects_tampering() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ceri-macos-sign-{}-{nonce}", std::process::id()));
        let app = root.join("app");
        std::fs::create_dir_all(app.join("assets")).unwrap();

        let project = Project {
            manifest: root.join("Cargo.toml"),
            target_directory: root.join("target"),
            identifier: "dev.ceri.macsigned".into(),
            name: "SignedMac".into(),
            version: "2.1.0".into(),
            description: None,
            authors: Vec::new(),
            publisher: None,
            binary: "signed_mac".into(),
            icons: Vec::new(),
            resources: Vec::new(),
            sign_command: Vec::new(),
            mime_types: Vec::new(),
            url_schemes: Vec::new(),
            categories: Vec::new(),
            cargo_features: Vec::new(),
        };
        let exec = super::executable_name(&project.binary);
        std::fs::write(app.join(&exec), b"\xcf\xfa\xed\xfeMAC_SIGNED_BIN").unwrap();
        std::fs::write(app.join("assets/ui.css"), b"body{color:#fff}").unwrap();

        let seed = [0x42u8; 32];
        let pub_key = super::super::sign::ed25519_public_key(&seed);
        super::super::sign::sign_app_manifest(
            &app,
            &project.identifier,
            &project.version,
            &exec,
            &seed,
        )
        .expect("sign macos app");

        let entries = collect_bundle_entries(&project, &app).expect("collect signed app");
        let mut unpacked = BTreeMap::new();
        let bundle_prefix = format!("{}.app/", project.name);
        let bin_key = format!("{bundle_prefix}Contents/MacOS/{}", project.binary);
        unpacked.insert(exec.clone(), entries.get(&bin_key).unwrap().bytes.clone());
        let res_prefix = format!("{bundle_prefix}Contents/Resources/");
        for (path, entry) in &entries {
            if let Some(rel) = path.strip_prefix(&res_prefix) {
                unpacked.insert(rel.to_string(), entry.bytes.clone());
            }
        }
        let verified = super::super::sign::verify_manifest_signature_entries(&unpacked, &pub_key)
            .expect("macos signed manifest verifies");
        assert_eq!(verified.manifest.files.len(), 2);

        // tamper packed macos binary and confirm offline verification fails
        let mut tampered = unpacked.clone();
        tampered.get_mut(&exec).unwrap()[4] ^= 0xff;
        assert!(
            super::super::sign::verify_manifest_signature_entries(&tampered, &pub_key).is_err()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_sealed_bundle_verifies_for_codesign_and_for_its_manifest() {
        let root = std::env::temp_dir().join(format!("ceri-macos-seal-{}", std::process::id()));
        let app = root.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::copy(std::env::current_exe().unwrap(), app.join("sealed")).unwrap();
        let project = Project {
            manifest: root.join("Cargo.toml"),
            target_directory: root.join("target"),
            identifier: "dev.ceri.sealed".into(),
            name: "Sealed".into(),
            version: "1.0.0".into(),
            description: None,
            authors: Vec::new(),
            publisher: None,
            binary: "sealed".into(),
            icons: Vec::new(),
            resources: Vec::new(),
            sign_command: Vec::new(),
            mime_types: Vec::new(),
            url_schemes: Vec::new(),
            categories: Vec::new(),
            cargo_features: Vec::new(),
        };
        let seed = [0x31u8; 32];
        crate::sign::sign_app_manifest(&app, "dev.ceri.sealed", "1.0.0", "sealed", &seed).unwrap();
        let bundle = write(&project, &app, &root.join("out"), Some(&seed)).unwrap();
        let codesign = |arguments: &[&str]| {
            std::process::Command::new("/usr/bin/codesign")
                .args(arguments)
                .arg(&bundle)
                .status()
                .unwrap()
                .success()
        };
        assert!(codesign(&["--verify", "--strict"]));

        let binary = bundle.join("Contents/MacOS/sealed");
        let sealed = std::fs::read(&binary).unwrap();
        let staged = std::fs::read(app.join("sealed")).unwrap();
        assert_ne!(sealed, staged);
        let content = crate::sign::signed_content(&sealed).into_owned();
        assert_eq!(content, *crate::sign::signed_content(&staged));
        let mut tampered = sealed.clone();
        tampered[sealed.len() / 2] ^= 1;
        assert_ne!(content, *crate::sign::signed_content(&tampered));
        // a file that was never signed has the same content
        assert!(codesign(&["--remove-signature"]));
        let bare = std::fs::read(&binary).unwrap();
        assert_eq!(content, *crate::sign::signed_content(&bare));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_macos_signature_tamper_rejection(
        entries: &BTreeMap<String, BundleEntry>,
        mtime: u64,
        archive: &Path,
        sig_path: &Path,
        pub_key: &[u8; 32],
    ) {
        let wrong_pk = super::super::sign::ed25519_public_key(&[0x24u8; 32]);
        let signed_tar = build_reproducible_tar(entries, mtime).unwrap();
        assert!(verify_embedded_tar_signature(&signed_tar, &wrong_pk).is_err());

        // tampered plist inside .app fails embedded signature verification
        let mut bad_plist = entries.clone();
        bad_plist
            .get_mut("SignedMac.app/Contents/Info.plist")
            .unwrap()
            .bytes
            .push(b' ');
        let bad_plist_tar = build_reproducible_tar(&bad_plist, mtime).unwrap();
        assert!(verify_embedded_tar_signature(&bad_plist_tar, pub_key).is_err());

        // flipping executable mode bit on the main binary fails embedded verification
        let mut bad_mode = entries.clone();
        bad_mode
            .get_mut("SignedMac.app/Contents/MacOS/signed_mac")
            .unwrap()
            .executable = false;
        let bad_mode_tar = build_reproducible_tar(&bad_mode, mtime).unwrap();
        assert!(verify_embedded_tar_signature(&bad_mode_tar, pub_key).is_err());

        // tampering with embedded ceri-bundle.sig metadata fails verification
        let mut bad_sig = entries.clone();
        let sig_key = crate::sign::MACOS_EMBEDDED_SIG_PATH.to_string();
        let orig = String::from_utf8(bad_sig.get(&sig_key).unwrap().bytes.clone()).unwrap();
        bad_sig.get_mut(&sig_key).unwrap().bytes = orig.replace("2.2.0", "2.2.1").into_bytes();
        let bad_sig_tar = build_reproducible_tar(&bad_sig, mtime).unwrap();
        assert!(verify_embedded_tar_signature(&bad_sig_tar, pub_key).is_err());

        // tampering with detached .app.tar.gz or its .sig fails offline verification
        let orig_archive = std::fs::read(archive).unwrap();
        let mut flipped_archive = orig_archive.clone();
        let idx = flipped_archive.len() - 1;
        flipped_archive[idx] ^= 0x01;
        std::fs::write(archive, &flipped_archive).unwrap();
        assert!(super::super::sign::verify_artifact_signature(archive, sig_path, pub_key).is_err());
        std::fs::write(archive, &orig_archive).unwrap();
        assert!(super::super::sign::verify_artifact_signature(archive, sig_path, pub_key).is_ok());
    }

    #[test]
    fn macos_embedded_and_detached_signatures_are_deterministic_and_reject_tampering() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ceri-macos-detached-{}-{nonce}",
            std::process::id()
        ));
        let app = root.join("app");
        let out1 = root.join("out1");
        let out2 = root.join("out2");
        std::fs::create_dir_all(app.join("assets")).unwrap();
        let project = Project {
            manifest: root.join("Cargo.toml"),
            target_directory: root.join("target"),
            identifier: "dev.ceri.macdetached".into(),
            name: "SignedMac".into(),
            version: "2.2.0".into(),
            description: Some("Deterministic macOS bundle".into()),
            authors: Vec::new(),
            publisher: Some("Ceri Labs".into()),
            binary: "signed_mac".into(),
            icons: Vec::new(),
            resources: Vec::new(),
            sign_command: Vec::new(),
            mime_types: vec!["text/plain".into()],
            url_schemes: Vec::new(),
            categories: Vec::new(),
            cargo_features: Vec::new(),
        };
        let exec = super::executable_name(&project.binary);
        std::fs::write(app.join(&exec), b"\xcf\xfa\xed\xfeMAC_DETACHED_BIN").unwrap();
        std::fs::write(app.join("assets/style.css"), b"body{margin:0}").unwrap();

        let seed = [0x58u8; 32];
        let pub_key = super::super::sign::ed25519_public_key(&seed);
        let mtime = 1_700_000_000u64;
        super::super::sign::sign_app_manifest(
            &app,
            &project.identifier,
            &project.version,
            &exec,
            &seed,
        )
        .expect("sign macos manifest");

        let app_dir1 = write_with_mtime_and_seed(&project, &app, &out1, mtime, Some(&seed))
            .expect("write signed macos 1");
        write_with_mtime_and_seed(&project, &app, &out2, mtime, Some(&seed))
            .expect("write signed macos 2");
        let archive1 = archive_path(&project, &out1);
        let archive2 = archive_path(&project, &out2);
        let gz1 = std::fs::read(&archive1).unwrap();
        let gz2 = std::fs::read(&archive2).unwrap();
        assert_eq!(
            gz1, gz2,
            "signed .app.tar.gz must be bit-exact reproducible"
        );

        assert!(!app_dir1.join(crate::sign::MACOS_EMBEDDED_SIG_PATH).exists());
        let core_tar =
            build_reproducible_tar(&collect_bundle_entries(&project, &app).unwrap(), mtime)
                .unwrap();
        let (_, embedded_sig1) = super::super::sign::sign_artifact_bytes_with_meta(
            "signed_mac-2.2.0.app.tar.gz",
            &core_tar,
            &project.identifier,
            &project.version,
            "macos",
            std::env::consts::ARCH,
            Some(mtime),
            &seed,
        )
        .unwrap();

        let (sig1_path, env1) = super::super::sign::sign_artifact_detached(
            &archive1,
            &project.identifier,
            &project.version,
            Some(mtime),
            &seed,
        )
        .expect("write detached macos sig 1");
        let (sig2_path, env2) = super::super::sign::sign_artifact_detached(
            &archive2,
            &project.identifier,
            &project.version,
            Some(mtime),
            &seed,
        )
        .expect("write detached macos sig 2");
        assert_eq!(env1, env2);
        assert_eq!(
            std::fs::read(&sig1_path).unwrap(),
            std::fs::read(&sig2_path).unwrap()
        );
        let detached =
            super::super::sign::verify_artifact_signature(&archive1, &sig1_path, &pub_key)
                .expect("detached .app.tar.gz.sig verifies");
        assert_eq!(detached.envelope.source_date_epoch, Some(mtime));

        // reconstruct signed tar directly and verify embedded bundle signature
        let mut entries = collect_bundle_entries(&project, &app).unwrap();
        entries.insert(
            crate::sign::MACOS_EMBEDDED_SIG_PATH.to_string(),
            BundleEntry {
                bytes: embedded_sig1,
                executable: false,
            },
        );
        let signed_tar = build_reproducible_tar(&entries, mtime).unwrap();
        let verified = verify_embedded_tar_signature(&signed_tar, &pub_key)
            .expect("embedded macos bundle signature verifies");
        assert_eq!(verified.envelope.identifier, project.identifier);
        assert_eq!(verified.envelope.source_date_epoch, Some(mtime));

        // unsigned tar fails embedded signature verification
        let unsigned_entries = collect_bundle_entries(&project, &app).unwrap();
        let unsigned_tar = build_reproducible_tar(&unsigned_entries, mtime).unwrap();
        assert!(verify_embedded_tar_signature(&unsigned_tar, &pub_key).is_err());

        assert_macos_signature_tamper_rejection(&entries, mtime, &archive1, &sig1_path, &pub_key);

        let _ = std::fs::remove_dir_all(&root);
    }
}
