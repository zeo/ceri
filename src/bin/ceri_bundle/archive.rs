// deterministic cross-platform archive builders, parsers, and normalizers for zip, tar.gz, and appimage

use super::sign;
use super::verify::{crc32, gunzip, inflate_raw};
use super::{MAX_BUNDLE_FILES, MAX_BUNDLE_TOTAL_BYTES};
use ceri_engine::{gzip, zlib_compress};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub(super) const MAX_USTAR_MTIME: u64 = 0o77_777_777_777;
pub(super) const APPIMAGE_TYPE2_MAGIC: &[u8; 3] = b"AI\x02";
pub(super) const APPIMAGE_TRAILER_MAGIC: &[u8; 8] = b"CERIAI02";
pub(super) const APPIMAGE_TRAILER_LEN: usize = 24;
const ZIP_LOCAL_SIG: u32 = 0x0403_4b50;
const ZIP_CENTRAL_SIG: u32 = 0x0201_4b50;
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_UTF8_FLAG: u16 = 0x0800;
const MAX_UNPACKED_BYTES: usize = MAX_BUNDLE_TOTAL_BYTES as usize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ArchiveEntry {
    pub(super) bytes: Vec<u8>,
    pub(super) executable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ParsedAppImage {
    pub(super) elf_stub: Vec<u8>,
    pub(super) payload_tar_gz: Vec<u8>,
    pub(super) entries: BTreeMap<String, ArchiveEntry>,
    pub(super) embedded_sig: Option<(usize, Vec<u8>)>,
}

pub(super) fn normalize_archive_path(raw: &str) -> Result<String, String> {
    let replaced = raw.replace('\\', "/");
    let mut trimmed = replaced.as_str();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    let trimmed = trimmed.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("empty archive entry path".to_string());
    }
    if trimmed.starts_with('/') {
        return Err(format!("absolute archive entry path {raw:?} is forbidden"));
    }
    if trimmed.contains('\0') || trimmed.contains('\r') || trimmed.contains('\n') {
        return Err(format!(
            "archive entry path {raw:?} contains control characters"
        ));
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!("unsafe archive path segment in {raw:?}"));
        }
        if parts.is_empty() && seg.contains(':') {
            return Err(format!("drive-qualified archive path {raw:?} is forbidden"));
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

// converts unix seconds to ms-dos packed (time, date) clamped to [1980-01-01, 2107-12-31]
pub(super) fn unix_to_dos_datetime(unix_secs: u64) -> (u16, u16) {
    const MIN_DOS_UNIX: u64 = 315_532_800; // 1980-01-01T00:00:00Z
    const MAX_DOS_UNIX: u64 = 4_354_819_198; // 2107-12-31T23:59:58Z
    let clamped = unix_secs.clamp(MIN_DOS_UNIX, MAX_DOS_UNIX);
    let days = (clamped / 86_400) as i64;
    let rem = (clamped % 86_400) as u32;
    let hour = (rem / 3600) as u16;
    let minute = ((rem % 3600) / 60) as u16;
    let second = (rem % 60) as u16;

    // howard hinnant civil-from-days algorithm for exact utc calendar conversion
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u16;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u16;
    let year = (if month <= 2 { y + 1 } else { y }).clamp(1980, 2107) as u16;

    let dos_time = (hour << 11) | (minute << 5) | (second >> 1);
    let dos_date = ((year - 1980) << 9) | (month << 5) | day;
    (dos_time, dos_date)
}

fn split_ustar_path(path: &str) -> Option<(&str, &str)> {
    if path.len() <= 100 {
        return Some(("", path));
    }
    let split = path.rfind('/')?;
    let prefix = &path[..split];
    let name = &path[split + 1..];
    if !name.is_empty() && name.len() <= 100 && prefix.len() <= 155 {
        Some((prefix, name))
    } else {
        None
    }
}

fn write_tar_octal(slot: &mut [u8], value: u64) {
    let width = slot.len() - 1;
    let encoded = format!("{value:0width$o}");
    slot[..width].copy_from_slice(&encoded.as_bytes()[..width]);
    slot[width] = 0;
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn build_deterministic_tar(
    entries: &BTreeMap<String, ArchiveEntry>,
    mtime: u64,
) -> Result<Vec<u8>, String> {
    if mtime > MAX_USTAR_MTIME {
        return Err(format!("mtime {mtime} exceeds ustar octal limit"));
    }
    if entries.len() > MAX_BUNDLE_FILES + 64 {
        return Err("tar entry count exceeds bundle limit".to_string());
    }
    let mut normalized = BTreeMap::new();
    let mut total_bytes = 0u64;
    for (raw_path, entry) in entries {
        let path = normalize_archive_path(raw_path)?;
        total_bytes = total_bytes
            .checked_add(entry.bytes.len() as u64)
            .filter(|&n| n <= MAX_BUNDLE_TOTAL_BYTES)
            .ok_or_else(|| "tar total payload exceeds bundle limit".to_string())?;
        if normalized.insert(path.clone(), entry).is_some() {
            return Err(format!("duplicate normalized tar entry {path}"));
        }
    }
    let mut out = Vec::with_capacity(normalized.len() * 512 + total_bytes as usize + 1024);
    for (path, entry) in normalized {
        let (prefix, name) = split_ustar_path(&path)
            .ok_or_else(|| format!("tar path {path:?} exceeds ustar limits"))?;
        let mut hdr = [0u8; 512];
        hdr[..name.len()].copy_from_slice(name.as_bytes());
        write_tar_octal(
            &mut hdr[100..108],
            if entry.executable { 0o755 } else { 0o644 },
        );
        write_tar_octal(&mut hdr[108..116], 0);
        write_tar_octal(&mut hdr[116..124], 0);
        write_tar_octal(&mut hdr[124..136], entry.bytes.len() as u64);
        write_tar_octal(&mut hdr[136..148], mtime);
        hdr[148..156].fill(b' ');
        hdr[156] = b'0';
        hdr[257..265].copy_from_slice(b"ustar\x0000");
        hdr[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
        let sum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
        let cstr = format!("{sum:06o}\0 ");
        hdr[148..156].copy_from_slice(cstr.as_bytes());
        out.extend_from_slice(&hdr);
        out.extend_from_slice(&entry.bytes);
        let pad = (512 - (entry.bytes.len() % 512)) % 512;
        out.resize(out.len() + pad, 0);
    }
    out.resize(out.len() + 1024, 0);
    Ok(out)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn parse_ustar_entries(
    tar_bytes: &[u8],
) -> Result<BTreeMap<String, ArchiveEntry>, String> {
    if tar_bytes.len() < 1024 || !tar_bytes.len().is_multiple_of(512) {
        return Err("tar archive is not a valid 512-byte multiple".to_string());
    }
    let mut entries = BTreeMap::new();
    let mut off = 0usize;
    let mut total_bytes = 0usize;
    while off + 512 <= tar_bytes.len() {
        let hdr = &tar_bytes[off..off + 512];
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let name = std::str::from_utf8(&hdr[0..100])
            .map_err(|_| "non-utf8 tar entry name")?
            .trim_end_matches('\0');
        let prefix = std::str::from_utf8(&hdr[345..500])
            .map_err(|_| "non-utf8 tar entry prefix")?
            .trim_end_matches('\0');
        let raw_path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        let parse_oct = |slice: &[u8], label: &str| -> Result<u64, String> {
            let text = std::str::from_utf8(slice)
                .map_err(|_| format!("non-utf8 tar {label}"))?
                .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
            if text.is_empty() {
                return Ok(0);
            }
            u64::from_str_radix(text, 8).map_err(|_| format!("invalid octal tar {label}"))
        };
        let mode = parse_oct(&hdr[100..108], "mode")?;
        let size = parse_oct(&hdr[124..136], "size")? as usize;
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
            return Err(format!("tar checksum mismatch on {raw_path}"));
        }
        let kind = hdr[156];
        off += 512;
        let data_end = off
            .checked_add(size)
            .filter(|&end| end <= tar_bytes.len())
            .ok_or_else(|| format!("truncated tar payload for {raw_path}"))?;
        let data = &tar_bytes[off..data_end];
        off += size.next_multiple_of(512);
        if kind == b'0' || kind == 0 {
            let norm = normalize_archive_path(&raw_path)?;
            if entries.len() >= MAX_BUNDLE_FILES + 64 {
                return Err("tar archive exceeds entry limit".to_string());
            }
            total_bytes = total_bytes
                .checked_add(data.len())
                .filter(|&n| n <= MAX_UNPACKED_BYTES)
                .ok_or_else(|| "tar archive exceeds unpacked size limit".to_string())?;
            let executable = (mode & 0o111) != 0;
            if entries
                .insert(
                    norm.clone(),
                    ArchiveEntry {
                        bytes: data.to_vec(),
                        executable,
                    },
                )
                .is_some()
            {
                return Err(format!("duplicate tar entry {norm}"));
            }
        }
    }
    Ok(entries)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn build_deterministic_tar_gz(
    entries: &BTreeMap<String, ArchiveEntry>,
    mtime: u64,
) -> Result<Vec<u8>, String> {
    let tar = build_deterministic_tar(entries, mtime)?;
    Ok(gzip(&tar))
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn normalize_tar_gz(raw_tar_gz: &[u8], mtime: u64) -> Result<Vec<u8>, String> {
    let tar = gunzip(raw_tar_gz, MAX_UNPACKED_BYTES)?;
    let entries = parse_ustar_entries(&tar)?;
    build_deterministic_tar_gz(&entries, mtime)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn build_deterministic_zip(
    entries: &BTreeMap<String, ArchiveEntry>,
    mtime: u64,
) -> Result<Vec<u8>, String> {
    if entries.len() > MAX_BUNDLE_FILES + 64 {
        return Err("zip entry count exceeds bundle limit".to_string());
    }
    let (dos_time, dos_date) = unix_to_dos_datetime(mtime);
    let mut normalized = BTreeMap::new();
    let mut seen_ci = BTreeSet::new();
    let mut total_bytes = 0u64;
    for (raw_path, entry) in entries {
        let path = normalize_archive_path(raw_path)?;
        if !seen_ci.insert(path.to_ascii_lowercase()) {
            return Err(format!("case-colliding zip entry {path:?}"));
        }
        total_bytes = total_bytes
            .checked_add(entry.bytes.len() as u64)
            .filter(|&n| n <= MAX_BUNDLE_TOTAL_BYTES)
            .ok_or_else(|| "zip total payload exceeds bundle limit".to_string())?;
        normalized.insert(path, entry);
    }

    let mut out = Vec::with_capacity(normalized.len() * 128 + total_bytes as usize + 64);
    struct CdRecord {
        name: Vec<u8>,
        method: u16,
        crc: u32,
        comp_len: u32,
        uncomp_len: u32,
        local_off: u32,
        executable: bool,
    }
    let mut cd = Vec::with_capacity(normalized.len());

    for (path, entry) in normalized {
        let name_bytes = path.as_bytes();
        let name_len =
            u16::try_from(name_bytes.len()).map_err(|_| format!("zip path too long: {path}"))?;
        let uncomp_len = u32::try_from(entry.bytes.len())
            .map_err(|_| format!("zip entry {path} exceeds 4 GiB"))?;
        let crc = crc32(&entry.bytes);
        let zlib = zlib_compress(&entry.bytes);
        let raw_deflate = &zlib[2..zlib.len() - 4];
        let (method, payload): (u16, &[u8]) = if raw_deflate.len() < entry.bytes.len() {
            (8, raw_deflate)
        } else {
            (0, &entry.bytes)
        };
        let comp_len = u32::try_from(payload.len())
            .map_err(|_| format!("compressed zip entry {path} exceeds 4 GiB"))?;
        let local_off =
            u32::try_from(out.len()).map_err(|_| "zip archive offset exceeds 4 GiB".to_string())?;

        out.extend_from_slice(&ZIP_LOCAL_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&ZIP_UTF8_FLAG.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&dos_time.to_le_bytes());
        out.extend_from_slice(&dos_date.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&comp_len.to_le_bytes());
        out.extend_from_slice(&uncomp_len.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(payload);

        cd.push(CdRecord {
            name: name_bytes.to_vec(),
            method,
            crc,
            comp_len,
            uncomp_len,
            local_off,
            executable: entry.executable,
        });
    }

    let cd_offset = u32::try_from(out.len())
        .map_err(|_| "zip central directory offset exceeds 4 GiB".to_string())?;
    for rec in &cd {
        let mode: u32 = if rec.executable { 0o100_755 } else { 0o100_644 };
        let ext_attr = mode << 16;
        out.extend_from_slice(&ZIP_CENTRAL_SIG.to_le_bytes());
        out.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&ZIP_UTF8_FLAG.to_le_bytes());
        out.extend_from_slice(&rec.method.to_le_bytes());
        out.extend_from_slice(&dos_time.to_le_bytes());
        out.extend_from_slice(&dos_date.to_le_bytes());
        out.extend_from_slice(&rec.crc.to_le_bytes());
        out.extend_from_slice(&rec.comp_len.to_le_bytes());
        out.extend_from_slice(&rec.uncomp_len.to_le_bytes());
        out.extend_from_slice(&(rec.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&ext_attr.to_le_bytes());
        out.extend_from_slice(&rec.local_off.to_le_bytes());
        out.extend_from_slice(&rec.name);
    }
    let cd_size = u32::try_from(out.len() - cd_offset as usize)
        .map_err(|_| "zip central directory size exceeds 4 GiB".to_string())?;
    let count = u16::try_from(cd.len())
        .map_err(|_| "zip entry count exceeds 16-bit central directory limit".to_string())?;

    out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok(out)
}

fn read_u16_le(bytes: &[u8], off: usize) -> Result<u16, String> {
    let slice = bytes
        .get(off..off + 2)
        .ok_or_else(|| "truncated zip u16 field".to_string())?;
    Ok(u16::from_le_bytes(slice.try_into().unwrap()))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Result<u32, String> {
    let slice = bytes
        .get(off..off + 4)
        .ok_or_else(|| "truncated zip u32 field".to_string())?;
    Ok(u32::from_le_bytes(slice.try_into().unwrap()))
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn parse_zip(zip_bytes: &[u8]) -> Result<BTreeMap<String, ArchiveEntry>, String> {
    if zip_bytes.len() < 22 {
        return Err("zip archive too small for end of central directory".to_string());
    }
    let search_start = zip_bytes.len().saturating_sub(22 + 65_535);
    let mut eocd_off = None;
    for pos in (search_start..=zip_bytes.len() - 22).rev() {
        if read_u32_le(zip_bytes, pos)? == ZIP_EOCD_SIG {
            let comment_len = read_u16_le(zip_bytes, pos + 20)? as usize;
            if pos + 22 + comment_len == zip_bytes.len() {
                eocd_off = Some(pos);
                break;
            }
        }
    }
    let eocd_off = eocd_off.ok_or_else(|| "zip missing end of central directory".to_string())?;
    let disk_num = read_u16_le(zip_bytes, eocd_off + 4)?;
    let cd_disk = read_u16_le(zip_bytes, eocd_off + 6)?;
    let disk_entries = read_u16_le(zip_bytes, eocd_off + 8)?;
    let total_entries = read_u16_le(zip_bytes, eocd_off + 10)?;
    if disk_num != 0 || cd_disk != 0 || disk_entries != total_entries {
        return Err("multi-disk zip archives are not supported".to_string());
    }
    if usize::from(total_entries) > MAX_BUNDLE_FILES + 64 {
        return Err("zip entry count exceeds bundle limit".to_string());
    }
    let cd_size = read_u32_le(zip_bytes, eocd_off + 12)? as usize;
    let cd_offset = read_u32_le(zip_bytes, eocd_off + 16)? as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .filter(|&e| e <= eocd_off)
        .ok_or_else(|| "zip central directory out of bounds".to_string())?;

    let mut entries = BTreeMap::new();
    let mut pos = cd_offset;
    let mut total_unpacked = 0usize;
    for _ in 0..total_entries {
        if pos + 46 > cd_end || read_u32_le(zip_bytes, pos)? != ZIP_CENTRAL_SIG {
            return Err("invalid zip central directory header".to_string());
        }
        let ver_made = read_u16_le(zip_bytes, pos + 4)?;
        let flags = read_u16_le(zip_bytes, pos + 8)?;
        if flags & 0x0001 != 0 {
            return Err("encrypted zip entries are not supported".to_string());
        }
        let method = read_u16_le(zip_bytes, pos + 10)?;
        let crc = read_u32_le(zip_bytes, pos + 16)?;
        let comp_len = read_u32_le(zip_bytes, pos + 20)? as usize;
        let uncomp_len = read_u32_le(zip_bytes, pos + 24)? as usize;
        let name_len = read_u16_le(zip_bytes, pos + 28)? as usize;
        let extra_len = read_u16_le(zip_bytes, pos + 30)? as usize;
        let comment_len = read_u16_le(zip_bytes, pos + 32)? as usize;
        let ext_attr = read_u32_le(zip_bytes, pos + 38)?;
        let local_off = read_u32_le(zip_bytes, pos + 42)? as usize;

        let name_end = pos + 46 + name_len;
        let next_pos = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .filter(|&e| e <= cd_end)
            .ok_or_else(|| "truncated zip central directory entry".to_string())?;
        let raw_name = std::str::from_utf8(&zip_bytes[pos + 46..name_end])
            .map_err(|_| "non-utf8 zip entry filename")?;
        pos = next_pos;

        // skip explicit directory markers
        if raw_name.ends_with('/') {
            continue;
        }
        let norm = normalize_archive_path(raw_name)?;

        // cross-check local file header against central directory to block polyglot header desync
        if local_off + 30 > cd_offset || read_u32_le(zip_bytes, local_off)? != ZIP_LOCAL_SIG {
            return Err(format!("invalid zip local header for {norm}"));
        }
        let lf_flags = read_u16_le(zip_bytes, local_off + 6)?;
        let lf_method = read_u16_le(zip_bytes, local_off + 8)?;
        let lf_crc = read_u32_le(zip_bytes, local_off + 14)?;
        let lf_comp = read_u32_le(zip_bytes, local_off + 18)? as usize;
        let lf_uncomp = read_u32_le(zip_bytes, local_off + 22)? as usize;
        let lf_name_len = read_u16_le(zip_bytes, local_off + 26)? as usize;
        let lf_extra_len = read_u16_le(zip_bytes, local_off + 28)? as usize;
        if lf_method != method {
            return Err(format!("zip local/central method mismatch on {norm}"));
        }
        if (lf_flags & 0x0008) == 0
            && (lf_crc != crc || lf_comp != comp_len || lf_uncomp != uncomp_len)
        {
            return Err(format!("zip local/central metadata mismatch on {norm}"));
        }
        let lf_name_end = local_off + 30 + lf_name_len;
        let data_start = lf_name_end
            .checked_add(lf_extra_len)
            .filter(|&e| e <= cd_offset)
            .ok_or_else(|| format!("truncated zip local header for {norm}"))?;
        let lf_name = std::str::from_utf8(&zip_bytes[local_off + 30..lf_name_end])
            .map_err(|_| "non-utf8 zip local filename")?;
        if lf_name != raw_name {
            return Err(format!("zip local/central filename mismatch on {norm}"));
        }
        let data_end = data_start
            .checked_add(comp_len)
            .filter(|&e| e <= cd_offset)
            .ok_or_else(|| format!("truncated zip entry payload for {norm}"))?;
        let comp_slice = &zip_bytes[data_start..data_end];
        let remaining = MAX_UNPACKED_BYTES.saturating_sub(total_unpacked);
        if uncomp_len > remaining {
            return Err("zip unpacked payload exceeds bundle size limit".to_string());
        }
        let unpacked = match method {
            0 => {
                if comp_len != uncomp_len {
                    return Err(format!("stored zip entry {norm} size mismatch"));
                }
                comp_slice.to_vec()
            }
            8 => inflate_raw(comp_slice, remaining)?,
            other => return Err(format!("unsupported zip compression method {other}")),
        };
        if unpacked.len() != uncomp_len {
            return Err(format!("zip entry {norm} uncompressed length mismatch"));
        }
        if crc32(&unpacked) != crc {
            return Err(format!("zip entry {norm} crc-32 checksum mismatch"));
        }
        total_unpacked += unpacked.len();
        let unix_mode = (ext_attr >> 16) & 0xffff;
        let executable = if (ver_made >> 8) == 3 && unix_mode != 0 {
            (unix_mode & 0o111) != 0
        } else {
            unpacked.starts_with(b"\x7fELF") || unpacked.starts_with(b"#!")
        };
        if entries
            .insert(
                norm.clone(),
                ArchiveEntry {
                    bytes: unpacked,
                    executable,
                },
            )
            .is_some()
        {
            return Err(format!("duplicate zip entry {norm}"));
        }
    }
    if pos != cd_end {
        return Err("trailing bytes inside zip central directory".to_string());
    }
    Ok(entries)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn normalize_zip(raw_zip: &[u8], mtime: u64) -> Result<Vec<u8>, String> {
    let entries = parse_zip(raw_zip)?;
    build_deterministic_zip(&entries, mtime)
}

// minimal deterministic 64-byte elf64 header carrying appimage type-2 magic AI\x02 in e_ident[8..11]
pub(super) fn build_appimage_elf_stub(arch: &str) -> [u8; 64] {
    let mut hdr = [0u8; 64];
    hdr[0..4].copy_from_slice(b"\x7fELF");
    hdr[4] = 2; // elfclass64
    hdr[5] = 1; // elfdata2lsb
    hdr[6] = 1; // ev_current
    hdr[7] = 0; // elfosabi_none
    hdr[8..11].copy_from_slice(APPIMAGE_TYPE2_MAGIC);
    hdr[16..18].copy_from_slice(&2u16.to_le_bytes()); // et_exec
    let machine: u16 = match arch {
        "aarch64" | "arm64" => 183,
        _ => 62,
    };
    hdr[18..20].copy_from_slice(&machine.to_le_bytes());
    hdr[20..24].copy_from_slice(&1u32.to_le_bytes()); // ev_current
    hdr[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    hdr
}

pub(super) fn is_appimage_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 64 + APPIMAGE_TRAILER_LEN
        && bytes.starts_with(b"\x7fELF")
        && &bytes[8..11] == APPIMAGE_TYPE2_MAGIC
        && &bytes[bytes.len() - 8..] == APPIMAGE_TRAILER_MAGIC
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn build_deterministic_appimage(
    identifier: &str,
    app_version: &str,
    binary: &str,
    app_entries: &BTreeMap<String, Vec<u8>>,
    mtime: u64,
    arch: &str,
    sign_seed: Option<&[u8; 32]>,
) -> Result<Vec<u8>, String> {
    if binary.is_empty() || binary.contains('/') || binary.contains('\\') || binary.contains("..") {
        return Err(format!("invalid appimage binary name {binary:?}"));
    }
    let mut appdir = BTreeMap::new();
    let apprun =
        format!("#!/bin/sh\nexec \"$(dirname \"$0\")/usr/lib/{binary}/{binary}\" \"$@\"\n");
    appdir.insert(
        "AppRun".to_string(),
        ArchiveEntry {
            bytes: apprun.into_bytes(),
            executable: true,
        },
    );
    let desktop = format!(
        "[Desktop Entry]\nType=Application\nName={binary}\nExec={binary}\nCategories=Utility;\n"
    );
    appdir.insert(
        format!("{binary}.desktop"),
        ArchiveEntry {
            bytes: desktop.into_bytes(),
            executable: false,
        },
    );
    let bin_prefix = format!("usr/lib/{binary}/");
    for (rel, data) in app_entries {
        let norm = normalize_archive_path(rel)?;
        let executable = norm == binary || data.starts_with(b"\x7fELF") || data.starts_with(b"#!");
        appdir.insert(
            format!("{bin_prefix}{norm}"),
            ArchiveEntry {
                bytes: data.clone(),
                executable,
            },
        );
    }
    let stub = build_appimage_elf_stub(arch);
    let payload_tar_gz = build_deterministic_tar_gz(&appdir, mtime)?;
    let mut out = Vec::with_capacity(stub.len() + payload_tar_gz.len() + 1024);
    out.extend_from_slice(&stub);
    out.extend_from_slice(&payload_tar_gz);
    let sig_bytes = if let Some(seed) = sign_seed {
        let artifact_name = format!("{binary}-{app_version}-{arch}.AppImage");
        let (_, sig) = sign::sign_artifact_bytes_with_meta(
            &artifact_name,
            &out,
            identifier,
            app_version,
            "linux",
            arch,
            Some(mtime),
            seed,
        )?;
        sig
    } else {
        Vec::new()
    };
    out.extend_from_slice(&sig_bytes);
    out.extend_from_slice(&(payload_tar_gz.len() as u64).to_le_bytes());
    out.extend_from_slice(&(sig_bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(APPIMAGE_TRAILER_MAGIC);
    Ok(out)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn parse_appimage(bytes: &[u8]) -> Result<ParsedAppImage, String> {
    if !bytes.starts_with(b"\x7fELF") || bytes.len() < 64 + APPIMAGE_TRAILER_LEN {
        return Err("appimage missing elf header or trailer".to_string());
    }
    if &bytes[8..11] != APPIMAGE_TYPE2_MAGIC {
        return Err("appimage missing type-2 AI\\x02 magic in elf e_ident[8..11]".to_string());
    }
    let trailer_off = bytes.len() - APPIMAGE_TRAILER_LEN;
    if &bytes[trailer_off + 16..] != APPIMAGE_TRAILER_MAGIC {
        return Err("appimage missing CERIAI02 trailer magic".to_string());
    }
    let payload_len = usize::try_from(u64::from_le_bytes(
        bytes[trailer_off..trailer_off + 8].try_into().unwrap(),
    ))
    .map_err(|_| "appimage payload length overflow")?;
    let sig_len = usize::try_from(u64::from_le_bytes(
        bytes[trailer_off + 8..trailer_off + 16].try_into().unwrap(),
    ))
    .map_err(|_| "appimage signature length overflow")?;
    if payload_len == 0 || sig_len as u64 > sign::MAX_SIGNATURE_BYTES {
        return Err("invalid appimage payload or signature dimensions".to_string());
    }
    let sig_start = trailer_off
        .checked_sub(sig_len)
        .ok_or_else(|| "appimage signature range underflow".to_string())?;
    let payload_start = sig_start
        .checked_sub(payload_len)
        .filter(|&s| s >= 64)
        .ok_or_else(|| "appimage payload range underflow".to_string())?;
    let elf_stub = bytes[..payload_start].to_vec();
    let payload_tar_gz = bytes[payload_start..sig_start].to_vec();
    let tar = gunzip(&payload_tar_gz, MAX_UNPACKED_BYTES)?;
    let entries = parse_ustar_entries(&tar)?;
    if !entries.contains_key("AppRun") {
        return Err("appimage AppDir missing AppRun entrypoint".to_string());
    }
    if !entries
        .keys()
        .any(|k| k.ends_with(".desktop") && !k.contains('/'))
    {
        return Err("appimage AppDir missing root .desktop file".to_string());
    }
    let embedded_sig = (sig_len > 0).then(|| (sig_start, bytes[sig_start..trailer_off].to_vec()));
    Ok(ParsedAppImage {
        elf_stub,
        payload_tar_gz,
        entries,
        embedded_sig,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn normalize_appimage(raw_appimage: &[u8], mtime: u64) -> Result<Vec<u8>, String> {
    let parsed = parse_appimage(raw_appimage)?;
    let mut stub = parsed.elf_stub;
    // zero unused elf e_ident padding bytes 11..16 for reproducible headers
    stub[11..16].fill(0);
    let mut normalized_entries = BTreeMap::new();
    for (path, mut entry) in parsed.entries {
        if path == "AppRun" || path.starts_with("usr/bin/") {
            entry.executable = true;
        }
        normalized_entries.insert(path, entry);
    }
    let payload_tar_gz = build_deterministic_tar_gz(&normalized_entries, mtime)?;
    let mut out = Vec::with_capacity(stub.len() + payload_tar_gz.len() + APPIMAGE_TRAILER_LEN);
    out.extend_from_slice(&stub);
    out.extend_from_slice(&payload_tar_gz);
    out.extend_from_slice(&(payload_tar_gz.len() as u64).to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    out.extend_from_slice(APPIMAGE_TRAILER_MAGIC);
    Ok(out)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn normalize_artifact_file(
    input: &Path,
    output: &Path,
    mtime: u64,
) -> Result<(&'static str, String), String> {
    if input.is_dir() {
        let mut raw_map = BTreeMap::new();
        let mut archive_map = BTreeMap::new();
        for (rel, full) in super::app_files(input).map_err(|e| e.to_string())? {
            let bytes =
                super::read_regular_file_bounded(&full, MAX_BUNDLE_TOTAL_BYTES, "bundle file")?;
            let executable = bytes.starts_with(b"\x7fELF") || bytes.starts_with(b"#!");
            archive_map.insert(
                rel.clone(),
                ArchiveEntry {
                    bytes: bytes.clone(),
                    executable,
                },
            );
            raw_map.insert(rel, bytes);
        }
        let out_name = output
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let (kind, bytes) = if out_name.ends_with(".zip") {
            ("zip", build_deterministic_zip(&archive_map, mtime)?)
        } else if out_name.ends_with(".tar.gz") || out_name.ends_with(".tgz") {
            ("tar.gz", build_deterministic_tar_gz(&archive_map, mtime)?)
        } else if out_name.ends_with(".appimage") {
            let binary = output
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("app");
            (
                "appimage",
                build_deterministic_appimage(
                    "dev.ceri.app",
                    "0.0.0",
                    binary,
                    &raw_map,
                    mtime,
                    std::env::consts::ARCH,
                    None,
                )?,
            )
        } else {
            return Err(format!(
                "directory --normalize output must end with .zip, .tar.gz, .tgz, or .AppImage: {}",
                output.display()
            ));
        };
        if let Some(parent) = output.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create output directory {}: {e}", parent.display()))?;
        }
        std::fs::write(output, &bytes)
            .map_err(|e| format!("cannot write normalized artifact {}: {e}", output.display()))?;
        return Ok((kind, sign::hex_encode(&sign::sha256(&bytes))));
    }
    let raw =
        super::read_regular_file_bounded(input, sign::MAX_ARTIFACT_BYTES, "archive artifact")?;
    let (kind, normalized) = if raw.starts_with(b"PK\x03\x04") || raw.starts_with(b"PK\x05\x06") {
        ("zip", normalize_zip(&raw, mtime)?)
    } else if raw.starts_with(&[0x1f, 0x8b]) {
        ("tar.gz", normalize_tar_gz(&raw, mtime)?)
    } else if is_appimage_bytes(&raw) {
        ("appimage", normalize_appimage(&raw, mtime)?)
    } else {
        return Err(format!(
            "unsupported archive format for --normalize: {}",
            input.display()
        ));
    };
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create output directory {}: {e}", parent.display()))?;
    }
    std::fs::write(output, &normalized)
        .map_err(|e| format!("cannot write normalized artifact {}: {e}", output.display()))?;
    Ok((kind, sign::hex_encode(&sign::sha256(&normalized))))
}
