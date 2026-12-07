// cross-platform offline verifier for ceri_bundle artifacts (.deb, .app, .app.tar.gz, setup.exe):
// validates sbom sha-256 digests, manifest signatures, and embedded/detached ed25519 signatures

use super::sign::{
    self, DEB_EMBEDDED_SIG_MEMBER, DetachedSignatureEnvelope, MACOS_EMBEDDED_SIG_PATH,
    MANIFEST_FILENAME, MAX_ARTIFACT_BYTES, MAX_SIGNATURE_BYTES, SIGNATURE_FILENAME,
    VerifiedDetachedSignature, VerifiedManifest,
};
use super::{MAX_BUNDLE_FILES, MAX_BUNDLE_TOTAL_BYTES, app_files, read_regular_file_bounded};
use ceri_engine::zlib_decompress;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

const SETUP_MAGIC: &[u8; 8] = b"CERIPACK";
const SETUP_TRAILER: usize = 24;
const MAX_SETUP_HEADER_BYTES: usize = 4 * 1024 * 1024;
const UNINSTALLER_NAME: &str = "uninstall.exe";
const MAX_UNPACKED_ARCHIVE_BYTES: usize = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ArtifactKind {
    Deb,
    MacosAppDir,
    MacosAppArchive,
    WindowsSetup,
    AppDirectory,
}

impl ArtifactKind {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Deb => "deb",
            Self::MacosAppDir => "app",
            Self::MacosAppArchive => "app.tar.gz",
            Self::WindowsSetup => "setup.exe",
            Self::AppDirectory => "app-dir",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct VerifyReport {
    pub(super) kind: ArtifactKind,
    pub(super) artifact_sha256: String,
    pub(super) public_key: [u8; 32],
    pub(super) identifier: String,
    pub(super) app_version: String,
    pub(super) detached_verified: bool,
    pub(super) embedded_verified: bool,
    pub(super) manifest_verified: bool,
    pub(super) sbom_verified: bool,
    pub(super) file_count: usize,
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn verify_artifact_path(
    artifact: &Path,
    trusted_key_path: Option<&Path>,
    explicit_sig_path: Option<&Path>,
) -> Result<VerifyReport, String> {
    let trusted_key = match trusted_key_path {
        Some(path) => Some(sign::load_public_key(path)?),
        None => None,
    };
    let meta = std::fs::symlink_metadata(artifact)
        .map_err(|e| format!("cannot inspect {}: {e}", artifact.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "artifact {} cannot be a symbolic link",
            artifact.display()
        ));
    }
    if meta.is_dir() {
        let is_app = artifact
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("app"))
            || artifact.join("Contents").join("Info.plist").is_file();
        return if is_app {
            verify_macos_app_dir(artifact, trusted_key.as_ref(), explicit_sig_path)
        } else {
            verify_staged_app_dir(artifact, trusted_key.as_ref(), explicit_sig_path)
        };
    }
    if !meta.is_file() {
        return Err(format!(
            "artifact {} must be a regular file or bundle directory",
            artifact.display()
        ));
    }

    let bytes = read_regular_file_bounded(artifact, MAX_ARTIFACT_BYTES, "bundle artifact")?;
    let artifact_name = artifact
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("artifact {} must have a utf-8 filename", artifact.display()))?;
    let detached_bytes = load_detached_signature_bytes(artifact, explicit_sig_path)?;
    let kind = detect_file_artifact_kind(artifact, &bytes)?;

    match kind {
        ArtifactKind::Deb => verify_deb_bytes(
            artifact_name,
            &bytes,
            detached_bytes.as_deref(),
            trusted_key.as_ref(),
        ),
        ArtifactKind::MacosAppArchive => verify_macos_archive_bytes(
            artifact_name,
            &bytes,
            detached_bytes.as_deref(),
            trusted_key.as_ref(),
        ),
        ArtifactKind::WindowsSetup => verify_setup_exe_bytes(
            artifact_name,
            &bytes,
            detached_bytes.as_deref(),
            trusted_key.as_ref(),
        ),
        ArtifactKind::MacosAppDir | ArtifactKind::AppDirectory => {
            Err("unexpected directory artifact kind for file".to_string())
        }
    }
}

fn load_detached_signature_bytes(
    artifact: &Path,
    explicit_sig_path: Option<&Path>,
) -> Result<Option<Vec<u8>>, String> {
    if let Some(sig_path) = explicit_sig_path {
        let raw = read_regular_file_bounded(sig_path, MAX_SIGNATURE_BYTES, "detached signature")?;
        return Ok(Some(raw));
    }
    let adjacent = sign::detached_signature_path(artifact);
    if adjacent.exists() {
        let raw = read_regular_file_bounded(&adjacent, MAX_SIGNATURE_BYTES, "detached signature")?;
        return Ok(Some(raw));
    }
    Ok(None)
}

fn detect_file_artifact_kind(path: &Path, bytes: &[u8]) -> Result<ArtifactKind, String> {
    if bytes.starts_with(b"!<arch>\n") {
        return Ok(ArtifactKind::Deb);
    }
    if bytes.starts_with(&[0x1f, 0x8b]) {
        return Ok(ArtifactKind::MacosAppArchive);
    }
    if has_setup_trailer(bytes) {
        return Ok(ArtifactKind::WindowsSetup);
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if name.ends_with(".deb") {
        return Err("file has .deb extension but is missing ar magic header".to_string());
    }
    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        return Err("file has .tar.gz extension but is missing gzip header".to_string());
    }
    if name.ends_with(".exe") {
        return Err("executable does not carry a packed CERIPACK setup payload".to_string());
    }
    Err(format!(
        "unrecognized ceri bundle artifact format: {}",
        path.display()
    ))
}

fn resolve_key(
    trusted: Option<&[u8; 32]>,
    candidate: Option<&[u8; 32]>,
) -> Result<[u8; 32], String> {
    match (trusted, candidate) {
        (Some(t), _) => Ok(*t),
        (None, Some(c)) => Ok(*c),
        (None, None) => {
            Err("artifact carries no embedded, detached, or manifest ed25519 signature".to_string())
        }
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn verify_staged_app_dir(
    app: &Path,
    trusted_key: Option<&[u8; 32]>,
    explicit_sig: Option<&Path>,
) -> Result<VerifyReport, String> {
    if explicit_sig.is_some() {
        return Err("--sig applies to file artifacts, not staged app directories".to_string());
    }
    let mut entries = BTreeMap::new();
    for (relative, full_path) in app_files(app).map_err(|e| e.to_string())? {
        let bytes = read_regular_file_bounded(&full_path, MAX_BUNDLE_TOTAL_BYTES, "bundle file")?;
        entries.insert(relative, bytes);
    }
    let candidate = entries
        .get(SIGNATURE_FILENAME)
        .map(|s| sign::extract_manifest_public_key(s))
        .transpose()?;
    let key = resolve_key(trusted_key, candidate.as_ref())?;
    let verified = sign::verify_manifest_signature_entries(&entries, &key)?;
    let manifest_sha256 = entries
        .get(MANIFEST_FILENAME)
        .map(|b| sign::hex_encode(&sign::sha256(b)))
        .unwrap_or_default();
    Ok(VerifyReport {
        kind: ArtifactKind::AppDirectory,
        artifact_sha256: manifest_sha256,
        public_key: verified.public_key,
        identifier: verified.manifest.identifier,
        app_version: verified.manifest.app_version,
        detached_verified: false,
        embedded_verified: false,
        manifest_verified: true,
        sbom_verified: verified.sbom_verified,
        file_count: verified.manifest.files.len(),
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn verify_macos_app_dir(
    app_dir: &Path,
    trusted_key: Option<&[u8; 32]>,
    explicit_sig: Option<&Path>,
) -> Result<VerifyReport, String> {
    if explicit_sig.is_some() {
        return Err("--sig applies to archive files, not .app directories".to_string());
    }
    let mut raw_entries = BTreeMap::new();
    for (relative, full_path) in app_files(app_dir).map_err(|e| e.to_string())? {
        let bytes = read_regular_file_bounded(&full_path, MAX_BUNDLE_TOTAL_BYTES, "bundle file")?;
        raw_entries.insert(relative, bytes);
    }
    if !raw_entries.contains_key("Contents/Info.plist") {
        return Err("macos .app bundle is missing Contents/Info.plist".to_string());
    }
    let embedded_sig_bytes = raw_entries.get(MACOS_EMBEDDED_SIG_PATH);
    let embedded_pk = embedded_sig_bytes
        .map(|s| sign::extract_detached_public_key(s))
        .transpose()?;
    let manifest_entries = extract_macos_manifest_entries(&raw_entries, "")?;
    let manifest_pk = manifest_entries
        .get(SIGNATURE_FILENAME)
        .map(|s| sign::extract_manifest_public_key(s))
        .transpose()?;
    let key = resolve_key(trusted_key, embedded_pk.as_ref().or(manifest_pk.as_ref()))?;
    if let Some(epk) = embedded_pk
        && epk != key
    {
        return Err("macos embedded signature public key does not match trusted key".to_string());
    }
    let verified = sign::verify_manifest_signature_entries(&manifest_entries, &key)?;
    let manifest_sha256 = manifest_entries
        .get(MANIFEST_FILENAME)
        .map(|b| sign::hex_encode(&sign::sha256(b)))
        .unwrap_or_default();
    Ok(VerifyReport {
        kind: ArtifactKind::MacosAppDir,
        artifact_sha256: manifest_sha256,
        public_key: key,
        identifier: verified.manifest.identifier,
        app_version: verified.manifest.app_version,
        detached_verified: false,
        embedded_verified: false,
        manifest_verified: true,
        sbom_verified: verified.sbom_verified,
        file_count: verified.manifest.files.len(),
    })
}

fn extract_macos_manifest_entries(
    bundle_entries: &BTreeMap<String, Vec<u8>>,
    bundle_prefix: &str,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let res_prefix = format!("{bundle_prefix}Contents/Resources/");
    let macos_prefix = format!("{bundle_prefix}Contents/MacOS/");
    let mut unpacked = BTreeMap::new();
    for (path, bytes) in bundle_entries {
        if let Some(rel) = path.strip_prefix(&res_prefix) {
            unpacked.insert(rel.to_string(), bytes.clone());
        }
    }
    let manifest_bytes = unpacked
        .get(MANIFEST_FILENAME)
        .ok_or_else(|| format!("macos bundle is missing {MANIFEST_FILENAME} under Resources"))?;
    let manifest: sign::BundleManifest = serde_json::from_slice(manifest_bytes)
        .map_err(|e| format!("invalid manifest json in macos bundle: {e}"))?;
    // exclude bundle-synthesized AppIcon.icns unless explicitly listed in the signed manifest
    if !manifest.files.iter().any(|f| f.path == "AppIcon.icns") {
        unpacked.remove("AppIcon.icns");
    }
    let macos_name = manifest
        .executable
        .strip_suffix(".exe")
        .unwrap_or(&manifest.executable);
    let bin_path = format!("{macos_prefix}{macos_name}");
    let bin_bytes = bundle_entries
        .get(&bin_path)
        .or_else(|| bundle_entries.get(&format!("{macos_prefix}{}", manifest.executable)))
        .ok_or_else(|| format!("macos bundle missing executable {bin_path}"))?;
    unpacked.insert(manifest.executable.clone(), bin_bytes.clone());
    Ok(unpacked)
}

#[cfg_attr(debug_assertions, inline(never))]
fn verify_macos_archive_bytes(
    artifact_name: &str,
    archive_bytes: &[u8],
    detached_sig: Option<&[u8]>,
    trusted_key: Option<&[u8; 32]>,
) -> Result<VerifyReport, String> {
    let tar_bytes = gunzip(archive_bytes, MAX_UNPACKED_ARCHIVE_BYTES)?;
    let tar_entries = parse_ustar(&tar_bytes)?;
    let sig_suffix = format!("/{MACOS_EMBEDDED_SIG_PATH}");
    let embedded_sig_bytes = tar_entries
        .iter()
        .find(|(k, _)| k.ends_with(&sig_suffix))
        .map(|(_, v)| v.as_slice());

    let detached_pk = detached_sig
        .map(sign::extract_detached_public_key)
        .transpose()?;
    let embedded_pk = embedded_sig_bytes
        .map(sign::extract_detached_public_key)
        .transpose()?;

    let root_prefix = tar_entries
        .keys()
        .find_map(|p| {
            let idx = p.find(".app/")?;
            Some(p[..idx + 5].to_string())
        })
        .ok_or_else(|| "macos archive does not contain a .app root directory".to_string())?;
    let manifest_entries = extract_macos_manifest_entries(&tar_entries, &root_prefix).ok();
    let manifest_pk = manifest_entries
        .as_ref()
        .and_then(|m| m.get(SIGNATURE_FILENAME))
        .map(|s| sign::extract_manifest_public_key(s))
        .transpose()?;

    let key = resolve_key(
        trusted_key,
        detached_pk
            .as_ref()
            .or(embedded_pk.as_ref())
            .or(manifest_pk.as_ref()),
    )?;

    let mut detached_verified = false;
    let mut embedded_verified = false;
    let mut ident = String::new();
    let mut ver = String::new();

    if let Some(sig) = detached_sig {
        let v =
            sign::verify_artifact_signature_bytes(Some(artifact_name), archive_bytes, sig, &key)?;
        detached_verified = true;
        ident = v.envelope.identifier;
        ver = v.envelope.app_version;
    }
    if embedded_sig_bytes.is_some() {
        let v = super::macos::verify_embedded_tar_signature(&tar_bytes, &key)?;
        embedded_verified = true;
        if ident.is_empty() {
            ident = v.envelope.identifier;
            ver = v.envelope.app_version;
        }
    }
    let mut manifest_verified = false;
    let mut sbom_verified = false;
    let mut file_count = 0usize;
    if let Some(m_entries) = manifest_entries
        && m_entries.contains_key(SIGNATURE_FILENAME)
    {
        let vm = sign::verify_manifest_signature_entries(&m_entries, &key)?;
        manifest_verified = true;
        sbom_verified = vm.sbom_verified;
        file_count = vm.manifest.files.len();
        if ident.is_empty() {
            ident = vm.manifest.identifier;
            ver = vm.manifest.app_version;
        }
    }
    if !detached_verified && !embedded_verified && !manifest_verified {
        return Err("macos archive carries no verifiable ed25519 signature".to_string());
    }
    Ok(VerifyReport {
        kind: ArtifactKind::MacosAppArchive,
        artifact_sha256: sign::hex_encode(&sign::sha256(archive_bytes)),
        public_key: key,
        identifier: ident,
        app_version: ver,
        detached_verified,
        embedded_verified,
        manifest_verified,
        sbom_verified,
        file_count,
    })
}

struct ParsedDeb<'a> {
    data_tar_gz: &'a [u8],
    embedded_sig: Option<(usize, &'a [u8])>,
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_deb_ar(deb_bytes: &[u8]) -> Result<ParsedDeb<'_>, String> {
    if !deb_bytes.starts_with(b"!<arch>\n") {
        return Err("deb archive missing ar magic header".to_string());
    }
    let mut cursor = 8usize;
    let mut member_names = Vec::new();
    let mut data_tar_gz: Option<&[u8]> = None;
    let mut embedded_sig: Option<(usize, &[u8])> = None;
    while cursor < deb_bytes.len() {
        let hdr = deb_bytes
            .get(cursor..cursor + 60)
            .ok_or_else(|| "truncated ar member header in deb".to_string())?;
        if &hdr[58..60] != b"`\n" {
            return Err("corrupt ar member header trailer in deb".to_string());
        }
        let name = std::str::from_utf8(&hdr[0..16])
            .map_err(|_| "non-utf8 ar member name in deb".to_string())?
            .trim_end();
        let size: usize = std::str::from_utf8(&hdr[48..58])
            .map_err(|_| "non-utf8 ar member size in deb".to_string())?
            .trim()
            .parse()
            .map_err(|_| "invalid ar member size in deb".to_string())?;
        let data_start = cursor + 60;
        let data_end = data_start
            .checked_add(size)
            .filter(|&end| end <= deb_bytes.len())
            .ok_or_else(|| format!("truncated ar member {name:?} in deb"))?;
        let next = data_end + (size % 2);
        if next > deb_bytes.len() {
            return Err(format!("truncated ar padding for member {name:?}"));
        }
        let payload = &deb_bytes[data_start..data_end];
        if name == DEB_EMBEDDED_SIG_MEMBER {
            if embedded_sig.is_some() {
                return Err("duplicate embedded signature member in deb".to_string());
            }
            if next != deb_bytes.len() {
                return Err("unexpected trailing data after embedded deb signature".to_string());
            }
            embedded_sig = Some((cursor, payload));
        } else {
            if embedded_sig.is_some() {
                return Err("unexpected ar member after embedded deb signature".to_string());
            }
            if name == "debian-binary" && payload != b"2.0\n" {
                return Err("unexpected debian-binary version in deb".to_string());
            }
            if name == "data.tar.gz" {
                data_tar_gz = Some(payload);
            }
            member_names.push(name);
        }
        cursor = next;
    }
    if member_names.as_slice() != ["debian-binary", "control.tar.gz", "data.tar.gz"] {
        return Err(format!("unexpected deb member order {member_names:?}"));
    }
    Ok(ParsedDeb {
        data_tar_gz: data_tar_gz.ok_or_else(|| "deb missing data.tar.gz".to_string())?,
        embedded_sig,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn verify_deb_bytes(
    artifact_name: &str,
    deb_bytes: &[u8],
    detached_sig: Option<&[u8]>,
    trusted_key: Option<&[u8; 32]>,
) -> Result<VerifyReport, String> {
    let parsed = parse_deb_ar(deb_bytes)?;
    let data_tar = gunzip(parsed.data_tar_gz, MAX_UNPACKED_ARCHIVE_BYTES)?;
    let tar_entries = parse_ustar(&data_tar)?;

    // locate app payload directory under ./usr/lib/<package>/
    let mut lib_prefix: Option<String> = None;
    for path in tar_entries.keys() {
        let norm = path.strip_prefix("./").unwrap_or(path);
        if let Some(rest) = norm.strip_prefix("usr/lib/")
            && let Some((pkg, _)) = rest.split_once('/')
        {
            lib_prefix = Some(format!("usr/lib/{pkg}/"));
            break;
        }
    }
    let mut app_entries = BTreeMap::new();
    if let Some(prefix) = &lib_prefix {
        for (path, data) in &tar_entries {
            let norm = path.strip_prefix("./").unwrap_or(path);
            if let Some(rel) = norm.strip_prefix(prefix.as_str())
                && !rel.is_empty()
            {
                app_entries.insert(rel.to_string(), data.clone());
            }
        }
    }

    let detached_pk = detached_sig
        .map(sign::extract_detached_public_key)
        .transpose()?;
    let embedded_pk = parsed
        .embedded_sig
        .map(|(_, s)| sign::extract_detached_public_key(s))
        .transpose()?;
    let manifest_pk = app_entries
        .get(SIGNATURE_FILENAME)
        .map(|s| sign::extract_manifest_public_key(s))
        .transpose()?;

    let key = resolve_key(
        trusted_key,
        detached_pk
            .as_ref()
            .or(embedded_pk.as_ref())
            .or(manifest_pk.as_ref()),
    )?;

    let mut detached_verified = false;
    let mut embedded_verified = false;
    let mut ident = String::new();
    let mut ver = String::new();

    if let Some(sig) = detached_sig {
        let v = sign::verify_artifact_signature_bytes(Some(artifact_name), deb_bytes, sig, &key)?;
        detached_verified = true;
        ident = v.envelope.identifier;
        ver = v.envelope.app_version;
    }
    if let Some((sig_offset, sig_bytes)) = parsed.embedded_sig {
        let v =
            sign::verify_artifact_signature_bytes(None, &deb_bytes[..sig_offset], sig_bytes, &key)?;
        embedded_verified = true;
        if ident.is_empty() {
            ident = v.envelope.identifier;
            ver = v.envelope.app_version;
        }
    }
    let mut manifest_verified = false;
    let mut sbom_verified = false;
    let mut file_count = 0usize;
    if app_entries.contains_key(SIGNATURE_FILENAME) || app_entries.contains_key(MANIFEST_FILENAME) {
        let vm = sign::verify_manifest_signature_entries(&app_entries, &key)?;
        manifest_verified = true;
        sbom_verified = vm.sbom_verified;
        file_count = vm.manifest.files.len();
        if ident.is_empty() {
            ident = vm.manifest.identifier;
            ver = vm.manifest.app_version;
        }
    }
    if !detached_verified && !embedded_verified && !manifest_verified {
        return Err("deb package carries no verifiable ed25519 signature".to_string());
    }
    Ok(VerifyReport {
        kind: ArtifactKind::Deb,
        artifact_sha256: sign::hex_encode(&sign::sha256(deb_bytes)),
        public_key: key,
        identifier: ident,
        app_version: ver,
        detached_verified,
        embedded_verified,
        manifest_verified,
        sbom_verified,
        file_count,
    })
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum SetupKind {
    Setup,
    Uninstall,
}

#[derive(Clone, Deserialize, Serialize)]
struct SetupHeader {
    kind: SetupKind,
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
    detached_sig: Option<DetachedSignatureEnvelope>,
}

fn pe_signature_start(exe: &[u8]) -> Option<usize> {
    let at = u32::from_le_bytes(exe.get(0x3c..0x40)?.try_into().ok()?) as usize;
    if exe.get(at..at + 4)? != b"PE\0\0" {
        return None;
    }
    let optional = at + 24;
    let entry = match u16::from_le_bytes(exe.get(optional..optional + 2)?.try_into().ok()?) {
        0x10b => optional + 128,
        0x20b => optional + 144,
        _ => return None,
    };
    let start = u32::from_le_bytes(exe.get(entry..entry + 4)?.try_into().ok()?) as usize;
    let size = u32::from_le_bytes(exe.get(entry + 4..entry + 8)?.try_into().ok()?) as usize;
    (size > 0 && start.checked_add(size)? <= exe.len()).then_some(start)
}

fn has_setup_trailer(exe: &[u8]) -> bool {
    let end = pe_signature_start(exe).unwrap_or(exe.len());
    let Some(start) = end.checked_sub(SETUP_TRAILER) else {
        return false;
    };
    exe.get(start + 16..end) == Some(SETUP_MAGIC.as_slice())
}

#[cfg_attr(debug_assertions, inline(never))]
fn unpack_setup_exe(exe: &[u8]) -> Result<(SetupHeader, Vec<u8>), String> {
    let end = pe_signature_start(exe).unwrap_or(exe.len());
    let trailer = exe
        .get(
            end.checked_sub(SETUP_TRAILER)
                .ok_or("truncated setup exe")?..end,
        )
        .ok_or("truncated setup trailer")?;
    if &trailer[16..] != SETUP_MAGIC {
        return Err("executable does not carry a packed setup payload".to_string());
    }
    let word = |at: usize| u64::from_le_bytes(trailer[at..at + 8].try_into().unwrap());
    let packed = usize::try_from(word(0)).map_err(|_| "packed length overflows usize")?;
    let unpacked = usize::try_from(word(8)).map_err(|_| "unpacked length overflows usize")?;
    if packed == 0 || unpacked > MAX_UNPACKED_ARCHIVE_BYTES {
        return Err("invalid setup payload dimensions".to_string());
    }
    let start = (end - SETUP_TRAILER)
        .checked_sub(packed)
        .ok_or("setup payload is cut short")?;
    let mut payload = zlib_decompress(&exe[start..end - SETUP_TRAILER], unpacked)
        .map_err(|e| format!("setup payload decompress failed: {e}"))?;
    let length = payload
        .get(..4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize)
        .ok_or("setup has no header")?;
    if length == 0 || length > MAX_SETUP_HEADER_BYTES {
        return Err(format!("setup header length {length} out of bounds"));
    }
    let header_end = 4usize
        .checked_add(length)
        .filter(|&e| e <= payload.len())
        .ok_or("setup header is cut short")?;
    let body = payload.split_off(header_end);
    let header: SetupHeader =
        serde_json::from_slice(&payload[4..]).map_err(|e| format!("invalid setup header: {e}"))?;
    if header.files.len() > MAX_BUNDLE_FILES {
        return Err("setup manifest exceeds file limit".to_string());
    }
    let mut seen = BTreeSet::new();
    let mut total = 0usize;
    for (rel, len) in &header.files {
        if rel.contains('\\')
            || !Path::new(rel)
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(format!("unsafe setup path {rel:?}"));
        }
        if !seen.insert(rel.to_ascii_lowercase()) {
            return Err(format!("duplicate setup path {rel:?}"));
        }
        let n = usize::try_from(*len).map_err(|_| "setup file length overflow")?;
        total = total
            .checked_add(n)
            .ok_or("setup file length sum overflow")?;
    }
    if total != body.len() {
        return Err(format!(
            "setup payload length {} does not match header sum {total}",
            body.len()
        ));
    }
    Ok((header, body))
}

#[cfg_attr(debug_assertions, inline(never))]
fn verify_setup_exe_bytes(
    artifact_name: &str,
    exe_bytes: &[u8],
    detached_sig: Option<&[u8]>,
    trusted_key: Option<&[u8; 32]>,
) -> Result<VerifyReport, String> {
    let (mut header, body) = unpack_setup_exe(exe_bytes)?;
    let mut app_entries = BTreeMap::new();
    let mut off = 0usize;
    for (rel, len) in &header.files {
        let n = *len as usize;
        if !rel.eq_ignore_ascii_case(UNINSTALLER_NAME) {
            app_entries.insert(rel.clone(), body[off..off + n].to_vec());
        }
        off += n;
    }

    let detached_pk = detached_sig
        .map(sign::extract_detached_public_key)
        .transpose()?;
    let embedded_pk = header
        .detached_sig
        .as_ref()
        .map(|env| sign::hex_decode::<32>(&env.public_key))
        .transpose()?;
    let manifest_pk = app_entries
        .get(SIGNATURE_FILENAME)
        .map(|s| sign::extract_manifest_public_key(s))
        .transpose()?;

    let key = resolve_key(
        trusted_key,
        detached_pk
            .as_ref()
            .or(embedded_pk.as_ref())
            .or(manifest_pk.as_ref()),
    )?;

    let mut detached_verified = false;
    if let Some(sig) = detached_sig {
        sign::verify_artifact_signature_bytes(Some(artifact_name), exe_bytes, sig, &key)?;
        detached_verified = true;
    }

    let mut embedded_verified = false;
    if let Some(envelope) = header.detached_sig.take() {
        let json = serde_json::to_vec(&header).map_err(|e| e.to_string())?;
        let mut unsigned_payload = Vec::with_capacity(4 + json.len() + body.len());
        unsigned_payload.extend((json.len() as u32).to_le_bytes());
        unsigned_payload.extend(json);
        unsigned_payload.extend_from_slice(&body);
        let _: VerifiedDetachedSignature =
            sign::verify_detached_envelope(None, &unsigned_payload, envelope, &key)?;
        embedded_verified = true;
    }

    let mut manifest_verified = false;
    let mut sbom_verified = false;
    let mut file_count = app_entries.len();
    if app_entries.contains_key(SIGNATURE_FILENAME) || app_entries.contains_key(MANIFEST_FILENAME) {
        let vm: VerifiedManifest = sign::verify_manifest_signature_entries(&app_entries, &key)?;
        manifest_verified = true;
        sbom_verified = vm.sbom_verified;
        file_count = vm.manifest.files.len();
    }

    if !detached_verified && !embedded_verified && !manifest_verified {
        return Err("setup executable carries no verifiable ed25519 signature".to_string());
    }
    Ok(VerifyReport {
        kind: ArtifactKind::WindowsSetup,
        artifact_sha256: sign::hex_encode(&sign::sha256(exe_bytes)),
        public_key: key,
        identifier: header.identifier,
        app_version: header.version,
        detached_verified,
        embedded_verified,
        manifest_verified,
        sbom_verified,
        file_count,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_ustar(tar_bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, String> {
    if tar_bytes.len() < 1024 || !tar_bytes.len().is_multiple_of(512) {
        return Err("tar archive is not a valid 512-byte multiple".to_string());
    }
    let mut entries = BTreeMap::new();
    let mut off = 0usize;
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
            return Err(format!("tar checksum mismatch on {path}"));
        }
        let kind = hdr[156];
        off += 512;
        let data_end = off
            .checked_add(size)
            .filter(|&end| end <= tar_bytes.len())
            .ok_or_else(|| format!("truncated tar payload for {path}"))?;
        let data = &tar_bytes[off..data_end];
        off += size.next_multiple_of(512);
        if kind == b'0' || kind == 0 {
            if entries.len() >= MAX_BUNDLE_FILES + 64 {
                return Err("tar archive exceeds entry limit".to_string());
            }
            if entries.insert(path.clone(), data.to_vec()).is_some() {
                return Err(format!("duplicate tar entry {path}"));
            }
        }
    }
    Ok(entries)
}

// pure-rust rfc 1952 gzip + rfc 1951 deflate decoder with crc-32, isize, and hard output bound
#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn gunzip(input: &[u8], limit: usize) -> Result<Vec<u8>, String> {
    if input.len() < 18 || input[0] != 0x1f || input[1] != 0x8b || input[2] != 8 {
        return Err("invalid gzip header".to_string());
    }
    let flags = input[3];
    if flags & 0xe0 != 0 {
        return Err("unsupported reserved gzip flags".to_string());
    }
    let mut pos = 10usize;
    if flags & 0x04 != 0 {
        let xlen = u16::from_le_bytes(
            input
                .get(pos..pos + 2)
                .ok_or("truncated gzip fextra")?
                .try_into()
                .unwrap(),
        ) as usize;
        pos = pos
            .checked_add(2 + xlen)
            .filter(|&p| p <= input.len())
            .ok_or("truncated gzip fextra body")?;
    }
    if flags & 0x08 != 0 {
        while *input.get(pos).ok_or("truncated gzip fname")? != 0 {
            pos += 1;
        }
        pos += 1;
    }
    if flags & 0x10 != 0 {
        while *input.get(pos).ok_or("truncated gzip fcomment")? != 0 {
            pos += 1;
        }
        pos += 1;
    }
    if flags & 0x02 != 0 {
        pos = pos
            .checked_add(2)
            .filter(|&p| p <= input.len())
            .ok_or("truncated gzip fhcrc")?;
    }
    if pos + 8 > input.len() {
        return Err("truncated gzip stream".to_string());
    }
    let deflate_end = input.len() - 8;
    let out = inflate_raw(&input[pos..deflate_end], limit)?;
    let expected_crc = u32::from_le_bytes(input[deflate_end..deflate_end + 4].try_into().unwrap());
    let expected_size =
        u32::from_le_bytes(input[deflate_end + 4..deflate_end + 8].try_into().unwrap());
    if crc32(&out) != expected_crc {
        return Err("gzip crc-32 checksum mismatch".to_string());
    }
    if (out.len() as u32) != expected_size {
        return Err("gzip uncompressed size mismatch".to_string());
    }
    Ok(out)
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            bits: 0,
        }
    }

    fn refill(&mut self) {
        while self.bits <= 56 && self.pos < self.data.len() {
            self.buf |= u64::from(self.data[self.pos]) << self.bits;
            self.bits += 8;
            self.pos += 1;
        }
    }

    fn read_bits(&mut self, n: u32) -> Result<u32, String> {
        if n == 0 {
            return Ok(0);
        }
        self.refill();
        if self.bits < n {
            return Err("unexpected end of deflate stream".to_string());
        }
        let val = (self.buf & ((1u64 << n) - 1)) as u32;
        self.buf >>= n;
        self.bits -= n;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let drop_bits = self.bits % 8;
        self.buf >>= drop_bits;
        self.bits -= drop_bits;
    }

    fn read_u16_le(&mut self) -> Result<u16, String> {
        self.align_byte();
        let lo = self.read_bits(8)? as u16;
        let hi = self.read_bits(8)? as u16;
        Ok(lo | (hi << 8))
    }
}

struct HuffTree {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl HuffTree {
    #[cfg_attr(debug_assertions, inline(never))]
    fn from_lengths(lengths: &[u8]) -> Result<Self, String> {
        let mut counts = [0u16; 16];
        for &len in lengths {
            if len > 15 {
                return Err("huffman code length exceeds 15".to_string());
            }
            if len > 0 {
                counts[len as usize] += 1;
            }
        }
        let mut offsets = [0usize; 16];
        let mut total = 0usize;
        for bits in 1..16 {
            offsets[bits] = total;
            total += counts[bits] as usize;
        }
        let mut symbols = vec![0u16; total];
        for (sym, &len) in lengths.iter().enumerate() {
            if len > 0 {
                let slot = offsets[len as usize];
                symbols[slot] = sym as u16;
                offsets[len as usize] += 1;
            }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16, String> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0usize;
        for bits in 1..16 {
            code |= reader.read_bits(1)? as i32;
            let count = i32::from(self.counts[bits]);
            if code - count < first {
                let slot = index + (code - first) as usize;
                return self
                    .symbols
                    .get(slot)
                    .copied()
                    .ok_or_else(|| "invalid huffman symbol".to_string());
            }
            index += count as usize;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("invalid huffman code".to_string())
    }
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

#[cfg_attr(debug_assertions, inline(never))]
fn read_dynamic_trees(reader: &mut BitReader<'_>) -> Result<(HuffTree, HuffTree), String> {
    let hlit = reader.read_bits(5)? as usize + 257;
    let hdist = reader.read_bits(5)? as usize + 1;
    let hclen = reader.read_bits(4)? as usize + 4;
    let mut cl_lens = [0u8; 19];
    for &idx in CL_ORDER.iter().take(hclen) {
        cl_lens[idx] = reader.read_bits(3)? as u8;
    }
    let cl_tree = HuffTree::from_lengths(&cl_lens)?;
    let total = hlit + hdist;
    let mut lens = Vec::with_capacity(total);
    while lens.len() < total {
        let sym = cl_tree.decode(reader)?;
        match sym {
            0..=15 => lens.push(sym as u8),
            16 => {
                let prev = *lens.last().ok_or("invalid huffman repeat")?;
                let rep = reader.read_bits(2)? as usize + 3;
                lens.resize((lens.len() + rep).min(total), prev);
            }
            17 => {
                let rep = reader.read_bits(3)? as usize + 3;
                lens.resize((lens.len() + rep).min(total), 0);
            }
            18 => {
                let rep = reader.read_bits(7)? as usize + 11;
                lens.resize((lens.len() + rep).min(total), 0);
            }
            _ => return Err("invalid code length symbol".to_string()),
        }
    }
    Ok((
        HuffTree::from_lengths(&lens[..hlit])?,
        HuffTree::from_lengths(&lens[hlit..total])?,
    ))
}

#[cfg_attr(debug_assertions, inline(never))]
fn decode_huffman_block(
    reader: &mut BitReader<'_>,
    lit_tree: &HuffTree,
    dist_tree: &HuffTree,
    out: &mut Vec<u8>,
    limit: usize,
) -> Result<(), String> {
    loop {
        let sym = lit_tree.decode(reader)?;
        if sym < 256 {
            if out.len() >= limit {
                return Err("decompressed gzip payload exceeds limit".to_string());
            }
            out.push(sym as u8);
        } else if sym == 256 {
            return Ok(());
        } else {
            let l_idx = (sym as usize).checked_sub(257).ok_or("bad length sym")?;
            if l_idx >= LEN_BASE.len() {
                return Err("length symbol out of range".to_string());
            }
            let length =
                LEN_BASE[l_idx] as usize + reader.read_bits(u32::from(LEN_EXTRA[l_idx]))? as usize;
            let d_sym = dist_tree.decode(reader)? as usize;
            if d_sym >= DIST_BASE.len() {
                return Err("distance symbol out of range".to_string());
            }
            let dist = DIST_BASE[d_sym] as usize
                + reader.read_bits(u32::from(DIST_EXTRA[d_sym]))? as usize;
            if dist == 0 || dist > out.len() {
                return Err("deflate back-reference out of bounds".to_string());
            }
            if out.len().saturating_add(length) > limit {
                return Err("decompressed gzip payload exceeds limit".to_string());
            }
            for _ in 0..length {
                let b = out[out.len() - dist];
                out.push(b);
            }
        }
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn inflate_raw(input: &[u8], limit: usize) -> Result<Vec<u8>, String> {
    let mut reader = BitReader::new(input);
    let mut out = Vec::new();
    loop {
        let bfinal = reader.read_bits(1)?;
        let btype = reader.read_bits(2)?;
        match btype {
            0 => {
                let len = reader.read_u16_le()? as usize;
                let nlen = reader.read_u16_le()?;
                if (len as u16) != !nlen {
                    return Err("corrupt stored deflate block length".to_string());
                }
                if out.len().saturating_add(len) > limit {
                    return Err("decompressed gzip payload exceeds limit".to_string());
                }
                for _ in 0..len {
                    out.push(reader.read_bits(8)? as u8);
                }
            }
            1 => {
                let mut lit_lens = vec![0u8; 288];
                lit_lens[0..144].fill(8);
                lit_lens[144..256].fill(9);
                lit_lens[256..280].fill(7);
                lit_lens[280..288].fill(8);
                let dist_lens = vec![5u8; 32];
                let lit_tree = HuffTree::from_lengths(&lit_lens)?;
                let dist_tree = HuffTree::from_lengths(&dist_lens)?;
                decode_huffman_block(&mut reader, &lit_tree, &dist_tree, &mut out, limit)?;
            }
            2 => {
                let (lit_tree, dist_tree) = read_dynamic_trees(&mut reader)?;
                decode_huffman_block(&mut reader, &lit_tree, &dist_tree, &mut out, limit)?;
            }
            _ => return Err("invalid deflate block type 3".to_string()),
        }
        if bfinal != 0 {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Project, VerifyOptions, executable_name, macos, run_verify};
    use ceri_engine::{gzip, zlib_compress};
    use std::path::PathBuf;

    fn test_temp_dir(tag: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("ceri-verify-{tag}-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn build_ustar_bytes(files: &BTreeMap<String, Vec<u8>>, mtime: u64) -> Vec<u8> {
        let mut out = Vec::new();
        for (path, data) in files {
            let mut hdr = [0u8; 512];
            let bytes = path.as_bytes();
            hdr[..bytes.len()].copy_from_slice(bytes);
            let write_oct = |slot: &mut [u8], val: u64| {
                let w = slot.len() - 1;
                let s = format!("{val:0w$o}");
                slot[..w].copy_from_slice(&s.as_bytes()[s.len() - w..]);
            };
            write_oct(&mut hdr[100..108], 0o644);
            write_oct(&mut hdr[108..116], 0);
            write_oct(&mut hdr[116..124], 0);
            write_oct(&mut hdr[124..136], data.len() as u64);
            write_oct(&mut hdr[136..148], mtime);
            hdr[148..156].fill(b' ');
            hdr[156] = b'0';
            hdr[257..263].copy_from_slice(b"ustar\0");
            hdr[263..265].copy_from_slice(b"00");
            let sum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
            let cstr = format!("{sum:06o}\0 ");
            hdr[148..156].copy_from_slice(cstr.as_bytes());
            out.extend_from_slice(&hdr);
            out.extend_from_slice(data);
            let pad = (512 - (data.len() % 512)) % 512;
            out.resize(out.len() + pad, 0);
        }
        out.resize(out.len() + 1024, 0);
        out
    }

    fn push_ar(out: &mut Vec<u8>, name: &str, data: &[u8], mtime: u64) {
        let hdr = format!(
            "{name:<16}{mtime:<12}0     0     100644  {:<10}`\n",
            data.len()
        );
        out.extend_from_slice(hdr.as_bytes());
        out.extend_from_slice(data);
        if data.len() % 2 == 1 {
            out.push(b'\n');
        }
    }

    fn build_signed_test_deb(
        app: &Path,
        pkg: &str,
        mtime: u64,
        seed: Option<&[u8; 32]>,
    ) -> Vec<u8> {
        let mut ctrl = BTreeMap::new();
        ctrl.insert(
            "./control".to_string(),
            format!("Package: {pkg}\nVersion: 1.2.3\nArchitecture: amd64\n").into_bytes(),
        );
        let mut data_tree = BTreeMap::new();
        for (rel, full) in app_files(app).unwrap() {
            data_tree.insert(
                format!("./usr/lib/{pkg}/{rel}"),
                std::fs::read(full).unwrap(),
            );
        }
        let mut ar = b"!<arch>\n".to_vec();
        push_ar(&mut ar, "debian-binary", b"2.0\n", mtime);
        push_ar(
            &mut ar,
            "control.tar.gz",
            &gzip(&build_ustar_bytes(&ctrl, mtime)),
            mtime,
        );
        push_ar(
            &mut ar,
            "data.tar.gz",
            &gzip(&build_ustar_bytes(&data_tree, mtime)),
            mtime,
        );
        if let Some(seed) = seed {
            let (_, sig) = sign::sign_artifact_bytes_with_meta(
                &format!("{pkg}_1.2.3_amd64.deb"),
                &ar,
                "dev.ceri.verify",
                "1.2.3",
                "linux",
                "x86_64",
                Some(mtime),
                seed,
            )
            .unwrap();
            push_ar(&mut ar, DEB_EMBEDDED_SIG_MEMBER, &sig, mtime);
        }
        ar
    }

    fn build_signed_test_setup(app: &Path, exe_name: &str, seed: Option<&[u8; 32]>) -> Vec<u8> {
        let mut files = Vec::new();
        let mut body = Vec::new();
        for (rel, full) in app_files(app).unwrap() {
            let bytes = std::fs::read(full).unwrap();
            files.push((rel, bytes.len() as u64));
            body.extend_from_slice(&bytes);
        }
        files.push((UNINSTALLER_NAME.to_string(), 4));
        body.extend_from_slice(b"UNIN");
        let mut header = SetupHeader {
            kind: SetupKind::Setup,
            identifier: "dev.ceri.verify".to_string(),
            name: "VerifyApp".to_string(),
            version: "1.2.3".to_string(),
            publisher: Some("Ceri".to_string()),
            description: Some("Verify test".to_string()),
            executable: exe_name.to_string(),
            files,
            source_date_epoch: Some(1_700_000_000),
            detached_sig: None,
        };
        if let Some(seed) = seed {
            let json = serde_json::to_vec(&header).unwrap();
            let mut unsigned = Vec::with_capacity(4 + json.len() + body.len());
            unsigned.extend((json.len() as u32).to_le_bytes());
            unsigned.extend(json);
            unsigned.extend_from_slice(&body);
            let (env, _) = sign::sign_artifact_bytes_with_meta(
                "VerifyApp_1.2.3_x64-setup.exe",
                &unsigned,
                &header.identifier,
                &header.version,
                "windows",
                "x86_64",
                header.source_date_epoch,
                seed,
            )
            .unwrap();
            header.detached_sig = Some(env);
        }
        let json = serde_json::to_vec(&header).unwrap();
        let mut payload = Vec::with_capacity(4 + json.len() + body.len());
        payload.extend((json.len() as u32).to_le_bytes());
        payload.extend(json);
        payload.extend_from_slice(&body);
        let mut packed = zlib_compress(&payload);
        packed.extend((packed.len() as u64).to_le_bytes());
        packed.extend((payload.len() as u64).to_le_bytes());
        packed.extend(SETUP_MAGIC);
        let mut exe = b"MZ_STUB_BODY_PADDING_0123456789".to_vec();
        exe.extend(packed);
        exe
    }

    #[test]
    fn gunzip_decodes_stored_and_compressed_streams_and_rejects_corruption() {
        for payload in [
            Vec::new(),
            b"short hello world".to_vec(),
            b"ceri-verify-repeated-segment-0123456789abcdef\n".repeat(400),
        ] {
            let gz = gzip(&payload);
            let roundtrip = gunzip(&gz, payload.len() + 64).expect("gunzip valid stream");
            assert_eq!(roundtrip, payload);

            // flip crc byte
            let mut bad_crc = gz.clone();
            let len = bad_crc.len();
            bad_crc[len - 6] ^= 0x01;
            assert!(gunzip(&bad_crc, payload.len() + 64).is_err());
        }
        let big = b"A".repeat(1024);
        let gz_big = gzip(&big);
        assert!(gunzip(&gz_big, 100).is_err());
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_verify_deb_artifact(
        root: &Path,
        app: &Path,
        seed: &[u8; 32],
        pk_path: &Path,
        wrong_pk: &Path,
    ) {
        let deb_path = root.join("demo_1.2.3_amd64.deb");
        let deb_bytes = build_signed_test_deb(app, "demo", 1_700_000_000, Some(seed));
        std::fs::write(&deb_path, &deb_bytes).unwrap();
        let (sig_path, _) = sign::sign_artifact_detached(
            &deb_path,
            "dev.ceri.verify",
            "1.2.3",
            Some(1_700_000_000),
            seed,
        )
        .unwrap();

        let report = verify_artifact_path(&deb_path, Some(pk_path), Some(&sig_path))
            .expect("signed deb verifies");
        assert_eq!(report.kind, ArtifactKind::Deb);
        assert!(report.detached_verified && report.embedded_verified);
        assert!(report.manifest_verified && report.sbom_verified);
        assert_eq!(report.file_count, 2);

        // cli runner formats verified line
        let line = run_verify(&VerifyOptions {
            artifact: deb_path.clone(),
            public_key: Some(pk_path.to_path_buf()),
            sig: None,
        })
        .expect("cli verify deb");
        assert!(line.contains("verified deb dev.ceri.verify 1.2.3"));
        assert!(line.contains("sbom=true"));

        // wrong public key fails
        assert!(verify_artifact_path(&deb_path, Some(wrong_pk), None).is_err());

        // tampered deb fails
        let mut tampered = deb_bytes.clone();
        let mid = tampered.len() / 2;
        tampered[mid] ^= 0xff;
        let bad_deb = root.join("tampered.deb");
        std::fs::write(&bad_deb, tampered).unwrap();
        assert!(verify_artifact_path(&bad_deb, Some(pk_path), Some(&sig_path)).is_err());
        assert!(verify_artifact_path(&bad_deb, Some(pk_path), None).is_err());
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_verify_macos_artifacts(
        root: &Path,
        app: &Path,
        seed: &[u8; 32],
        pk_path: &Path,
        wrong_pk: &Path,
    ) {
        let mac_out = root.join("mac_out");
        std::fs::create_dir_all(&mac_out).unwrap();
        let project = Project {
            manifest: root.join("Cargo.toml"),
            target_directory: root.join("target"),
            identifier: "dev.ceri.verify".to_string(),
            name: "VerifyApp".to_string(),
            version: "1.2.3".to_string(),
            description: Some("Verify macos".to_string()),
            authors: Vec::new(),
            publisher: Some("Ceri".to_string()),
            binary: "demo".to_string(),
            icons: Vec::new(),
            resources: Vec::new(),
            sign_command: Vec::new(),
            mime_types: Vec::new(),
            categories: Vec::new(),
        };
        let app_dir =
            macos::write_with_mtime_and_seed(&project, app, &mac_out, 1_700_000_000, Some(seed))
                .expect("write signed macos bundle");
        let archive = macos::archive_path(&project, &mac_out);
        let (sig_path, _) = sign::sign_artifact_detached(
            &archive,
            &project.identifier,
            &project.version,
            Some(1_700_000_000),
            seed,
        )
        .unwrap();

        // verify .app.tar.gz archive (detached + embedded + manifest + sbom)
        let ar_report = verify_artifact_path(&archive, Some(pk_path), Some(&sig_path))
            .expect("signed macos archive verifies");
        assert_eq!(ar_report.kind, ArtifactKind::MacosAppArchive);
        assert!(ar_report.detached_verified && ar_report.embedded_verified);
        assert!(ar_report.manifest_verified && ar_report.sbom_verified);
        assert_eq!(ar_report.file_count, 2);
        assert!(verify_artifact_path(&archive, Some(wrong_pk), None).is_err());

        // verify unpacked .app directory (manifest + sbom + embedded key check)
        let dir_report =
            verify_artifact_path(&app_dir, Some(pk_path), None).expect("signed .app dir verifies");
        assert_eq!(dir_report.kind, ArtifactKind::MacosAppDir);
        assert!(dir_report.manifest_verified && dir_report.sbom_verified);
        assert_eq!(dir_report.file_count, 2);

        // tamper sbom inside .app dir and verify rejection
        let sbom_file = app_dir.join("Contents/Resources").join(sign::SBOM_FILENAME);
        let orig = std::fs::read(&sbom_file).unwrap();
        std::fs::write(&sbom_file, b"{\"bom_format\":\"bad\"}").unwrap();
        assert!(verify_artifact_path(&app_dir, Some(pk_path), None).is_err());
        std::fs::write(&sbom_file, orig).unwrap();
        assert!(verify_artifact_path(&app_dir, Some(pk_path), None).is_ok());
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_verify_setup_artifact(
        root: &Path,
        app: &Path,
        exe_name: &str,
        seed: &[u8; 32],
        pk_path: &Path,
        wrong_pk: &Path,
    ) {
        let exe_path = root.join("VerifyApp_1.2.3_x64-setup.exe");
        let exe_bytes = build_signed_test_setup(app, exe_name, Some(seed));
        std::fs::write(&exe_path, &exe_bytes).unwrap();
        let (sig_path, _) = sign::sign_artifact_detached(
            &exe_path,
            "dev.ceri.verify",
            "1.2.3",
            Some(1_700_000_000),
            seed,
        )
        .unwrap();

        let report = verify_artifact_path(&exe_path, Some(pk_path), Some(&sig_path))
            .expect("signed setup.exe verifies");
        assert_eq!(report.kind, ArtifactKind::WindowsSetup);
        assert!(report.detached_verified && report.embedded_verified);
        assert!(report.manifest_verified && report.sbom_verified);
        assert_eq!(report.file_count, 2);

        // self-consistent verification without explicit --public-key also succeeds
        let auto = verify_artifact_path(&exe_path, None, None).expect("auto-key setup verify");
        assert_eq!(auto.public_key, report.public_key);

        // wrong key and unsigned exe fail
        assert!(verify_artifact_path(&exe_path, Some(wrong_pk), None).is_err());
        let unsigned_dir = root.join("unsigned_app");
        std::fs::create_dir_all(&unsigned_dir).unwrap();
        std::fs::write(unsigned_dir.join(exe_name), b"UNSIGNED_BIN").unwrap();
        let unsigned_exe = root.join("unsigned-setup.exe");
        std::fs::write(
            &unsigned_exe,
            build_signed_test_setup(&unsigned_dir, exe_name, None),
        )
        .unwrap();
        assert!(verify_artifact_path(&unsigned_exe, None, None).is_err());
    }

    #[test]
    fn verify_cli_validates_deb_app_archive_and_setup_with_sbom_and_ed25519() {
        let root = test_temp_dir("all-formats");
        let app = root.join("app");
        std::fs::create_dir_all(app.join("assets")).unwrap();
        let exe_name = executable_name("demo");
        std::fs::write(app.join(&exe_name), b"\x7fELF_DEMO_BINARY_V1").unwrap();
        std::fs::write(app.join("assets/theme.css"), b"body { color: #112233; }").unwrap();

        let seed = [0x61u8; 32];
        let pub_key = sign::ed25519_public_key(&seed);
        let pk_path = root.join("release.pub");
        std::fs::write(&pk_path, format!("{}\n", sign::hex_encode(&pub_key))).unwrap();
        let wrong_pk_path = root.join("wrong.pub");
        std::fs::write(&wrong_pk_path, sign::ed25519_public_key(&[0x99u8; 32])).unwrap();

        sign::sign_app_manifest(&app, "dev.ceri.verify", "1.2.3", &exe_name, &seed)
            .expect("sign app manifest + sbom");

        assert_verify_deb_artifact(&root, &app, &seed, &pk_path, &wrong_pk_path);
        assert_verify_macos_artifacts(&root, &app, &seed, &pk_path, &wrong_pk_path);
        assert_verify_setup_artifact(&root, &app, &exe_name, &seed, &pk_path, &wrong_pk_path);

        let _ = std::fs::remove_dir_all(&root);
    }
}
