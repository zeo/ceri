// cross-platform offline verifier for ceri_bundle artifacts (.deb, .app, .tar.gz, .zip, .AppImage, setup.exe):
// validates deep payload sha-256 hashes, sbom digests, manifest signatures, and ed25519 signatures

use super::archive;
use super::sign::{
    self, BundleSbom, DEB_EMBEDDED_SIG_MEMBER, DetachedSignatureEnvelope, MACOS_EMBEDDED_SIG_PATH,
    MANIFEST_FILENAME, MAX_ARTIFACT_BYTES, MAX_SIGNATURE_BYTES, SBOM_FILENAME, SIGNATURE_FILENAME,
    VerifiedDetachedSignature, VerifiedManifest,
};
use super::{MAX_BUNDLE_FILES, MAX_BUNDLE_TOTAL_BYTES, app_files, read_regular_file_bounded};
use ceri_engine::zlib_decompress;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

const SETUP_MAGIC: &[u8; 8] = b"CERIPACK";
// the same payload with its x86 calls and jumps made absolute before it was packed
pub(super) const SETUP_MAGIC_X86: &[u8; 8] = b"CERIPK86";

// turns the relative target of each x86 call and jump into an absolute one, or back: the same
// function called from many places then reads the same everywhere, which packs smaller
pub(super) fn x86_branches(code: &mut [u8], absolute: bool) {
    let mut at = 0;
    while at + 5 <= code.len() {
        if !matches!(code[at], 0xe8 | 0xe9) {
            at += 1;
            continue;
        }
        let target = u32::from_le_bytes(code[at + 1..at + 5].try_into().unwrap());
        let moved = match absolute {
            true => target.wrapping_add(at as u32),
            false => target.wrapping_sub(at as u32),
        };
        code[at + 1..at + 5].copy_from_slice(&moved.to_le_bytes());
        at += 5;
    }
}
const SETUP_TRAILER: usize = 24;
const MAX_SETUP_HEADER_BYTES: usize = 4 * 1024 * 1024;
const UNINSTALLER_NAME: &str = "uninstall.exe";
const MAX_UNPACKED_ARCHIVE_BYTES: usize = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ArtifactKind {
    Deb,
    MacosAppDir,
    MacosAppArchive,
    TarGz,
    Zip,
    AppImage,
    WindowsSetup,
    AppDirectory,
}

impl ArtifactKind {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Deb => "deb",
            Self::MacosAppDir => "app",
            Self::MacosAppArchive => "app.tar.gz",
            Self::TarGz => "tar.gz",
            Self::Zip => "zip",
            Self::AppImage => "appimage",
            Self::WindowsSetup => "setup.exe",
            Self::AppDirectory => "app-dir",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct VerifyReport {
    pub(super) kind: ArtifactKind,
    pub(super) artifact_sha256: String,
    pub(super) payload_sha256: String,
    pub(super) public_key: [u8; 32],
    pub(super) key_id: String,
    pub(super) identifier: String,
    pub(super) app_version: String,
    pub(super) detached_verified: bool,
    pub(super) embedded_verified: bool,
    pub(super) manifest_verified: bool,
    pub(super) sbom_verified: bool,
    pub(super) deep_payload_verified: bool,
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
        ArtifactKind::MacosAppArchive | ArtifactKind::TarGz => verify_tarball_bytes(
            artifact_name,
            &bytes,
            detached_bytes.as_deref(),
            trusted_key.as_ref(),
        ),
        ArtifactKind::Zip => verify_zip_bytes(
            artifact_name,
            &bytes,
            detached_bytes.as_deref(),
            trusted_key.as_ref(),
        ),
        ArtifactKind::AppImage => verify_appimage_bytes(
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
        return Ok(ArtifactKind::TarGz);
    }
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        return Ok(ArtifactKind::Zip);
    }
    if archive::is_appimage_bytes(bytes) {
        return Ok(ArtifactKind::AppImage);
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
    if name.ends_with(".zip") {
        return Err("file has .zip extension but is missing pkzip header".to_string());
    }
    if name.ends_with(".appimage") {
        return Err(
            "file has .AppImage extension but is missing ELF AI\\x02 or CERIAI02 trailer"
                .to_string(),
        );
    }
    if name.ends_with(".exe") {
        return Err("executable does not carry a packed CERIPACK setup payload".to_string());
    }
    Err(format!(
        "unrecognized ceri bundle artifact format: {}",
        path.display()
    ))
}

// canonical format-independent sha-256 root over sorted unpacked payload files
fn compute_payload_root_sha256(entries: &BTreeMap<String, Vec<u8>>) -> String {
    let mut listing = Vec::new();
    for (path, bytes) in entries {
        if sign::is_signature_metadata_file(path) {
            continue;
        }
        let digest = sign::hex_encode(&sign::sha256(bytes));
        let line = format!("{digest}  {}  {path}\n", bytes.len());
        listing.extend_from_slice(line.as_bytes());
    }
    sign::hex_encode(&sign::sha256(&listing))
}

// independently verifies every unpacked payload file and sbom component binary hashes 1-to-1
#[cfg_attr(debug_assertions, inline(never))]
fn verify_deep_payload_hashes(
    entries: &BTreeMap<String, Vec<u8>>,
    verified: &VerifiedManifest,
) -> Result<String, String> {
    let mut actual_payload: BTreeMap<&str, (u64, String, String)> = BTreeMap::new();
    for (path, bytes) in entries {
        if sign::is_signature_metadata_file(path) {
            continue;
        }
        let bytes = match *path == verified.manifest.executable {
            true => sign::signed_content(bytes),
            false => Cow::Borrowed(bytes.as_slice()),
        };
        actual_payload.insert(
            path.as_str(),
            (
                bytes.len() as u64,
                sign::hex_encode(&sign::sha256(&bytes)),
                sign::hex_encode(&sign::sha512(&bytes)),
            ),
        );
    }

    let mut manifest_paths = BTreeSet::new();
    for mf in &verified.manifest.files {
        if !manifest_paths.insert(mf.path.as_str()) {
            return Err(format!("duplicate manifest payload entry {:?}", mf.path));
        }
        let Some((size, sha256, sha512)) = actual_payload.get(mf.path.as_str()) else {
            return Err(format!("deep verify missing payload file {:?}", mf.path));
        };
        if *size != mf.size {
            return Err(format!(
                "deep verify size mismatch for {:?}: actual {} != manifest {}",
                mf.path, size, mf.size
            ));
        }
        if mf.sha512 != *sha512 {
            return Err(format!("deep verify sha-512 mismatch for {:?}", mf.path));
        }
        if let Some(expected_sha256) = &mf.sha256
            && expected_sha256 != sha256
        {
            return Err(format!("deep verify sha-256 mismatch for {:?}", mf.path));
        }
    }
    for path in actual_payload.keys() {
        if !manifest_paths.contains(path) {
            return Err(format!("deep verify found untracked payload file {path:?}"));
        }
    }
    let Some(&(exe_size, ref exe_sha256, ref exe_sha512)) =
        actual_payload.get(verified.manifest.executable.as_str())
    else {
        return Err(format!(
            "deep verify missing declared executable {:?}",
            verified.manifest.executable
        ));
    };

    let sbom_bytes = entries
        .get(SBOM_FILENAME)
        .ok_or_else(|| format!("deep verify missing required sbom {SBOM_FILENAME}"))?;
    let sbom: BundleSbom = serde_json::from_slice(sbom_bytes)
        .map_err(|e| format!("deep verify invalid sbom json: {e}"))?;
    if sbom.version != 1 || sbom.bom_format != "CycloneDX" || sbom.spec_version != "1.5" {
        return Err(format!(
            "deep verify unsupported sbom format {:?} {} v{}",
            sbom.bom_format, sbom.spec_version, sbom.version
        ));
    }
    if sbom.component.identifier != verified.manifest.identifier
        || sbom.component.version != verified.manifest.app_version
        || sbom.component.executable != verified.manifest.executable
    {
        return Err("deep verify sbom component metadata disagrees with manifest".to_string());
    }
    if sbom.component.size != exe_size
        || sbom.component.sha256 != *exe_sha256
        || sbom.component.sha512 != *exe_sha512
    {
        return Err(format!(
            "deep verify sbom component binary hashes do not match extracted executable {:?}",
            sbom.component.executable
        ));
    }
    let mut sbom_paths = BTreeSet::new();
    let mut component_file_matched = false;
    for sf in &sbom.files {
        if !sbom_paths.insert(sf.path.as_str()) {
            return Err(format!("duplicate sbom file entry {:?}", sf.path));
        }
        let Some(&(size, ref sha256, ref sha512)) = actual_payload.get(sf.path.as_str()) else {
            return Err(format!(
                "deep verify sbom references missing file {:?}",
                sf.path
            ));
        };
        if size != sf.size || sf.sha256 != *sha256 || sf.sha512 != *sha512 {
            return Err(format!(
                "deep verify sbom digest/size mismatch for {:?}",
                sf.path
            ));
        }
        if sf.path == sbom.component.executable {
            if sf.size != sbom.component.size
                || sf.sha256 != sbom.component.sha256
                || sf.sha512 != sbom.component.sha512
            {
                return Err("deep verify sbom component disagrees with sbom file table".to_string());
            }
            component_file_matched = true;
        }
    }
    if !component_file_matched || sbom_paths != manifest_paths {
        return Err(
            "deep verify sbom component or file set does not match manifest 1-to-1".to_string(),
        );
    }
    if !verified.sbom_verified {
        return Err("sbom verification flag must hold for signed bundle".to_string());
    }

    Ok(compute_payload_root_sha256(entries))
}

fn ensure_key_consistency(
    expected: &[u8; 32],
    layer: &str,
    candidate: Option<[u8; 32]>,
) -> Result<(), String> {
    if let Some(pk) = candidate
        && &pk != expected
    {
        return Err(format!(
            "{layer} signature public key {} disagrees with expected key {}",
            sign::ed25519_key_id(&pk),
            sign::ed25519_key_id(expected)
        ));
    }
    Ok(())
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
    let payload_sha256 = verify_deep_payload_hashes(&entries, &verified)?;
    let manifest_sha256 = entries
        .get(MANIFEST_FILENAME)
        .map(|b| sign::hex_encode(&sign::sha256(b)))
        .unwrap_or_default();
    Ok(VerifyReport {
        kind: ArtifactKind::AppDirectory,
        artifact_sha256: manifest_sha256,
        payload_sha256,
        public_key: verified.public_key,
        key_id: sign::ed25519_key_id(&verified.public_key),
        identifier: verified.manifest.identifier,
        app_version: verified.manifest.app_version,
        detached_verified: false,
        embedded_verified: false,
        manifest_verified: true,
        sbom_verified: verified.sbom_verified,
        deep_payload_verified: true,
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
    let manifest_entries = extract_macos_manifest_entries(&raw_entries, "")?;
    let manifest_pk = manifest_entries
        .get(SIGNATURE_FILENAME)
        .map(|s| sign::extract_manifest_public_key(s))
        .transpose()?;
    let key = resolve_key(trusted_key, manifest_pk.as_ref())?;
    ensure_key_consistency(&key, "macos manifest", manifest_pk)?;
    let verified = sign::verify_manifest_signature_entries(&manifest_entries, &key)?;
    let payload_sha256 = verify_deep_payload_hashes(&manifest_entries, &verified)?;
    let manifest_sha256 = manifest_entries
        .get(MANIFEST_FILENAME)
        .map(|b| sign::hex_encode(&sign::sha256(b)))
        .unwrap_or_default();
    Ok(VerifyReport {
        kind: ArtifactKind::MacosAppDir,
        artifact_sha256: manifest_sha256,
        payload_sha256,
        public_key: key,
        key_id: sign::ed25519_key_id(&key),
        identifier: verified.manifest.identifier,
        app_version: verified.manifest.app_version,
        detached_verified: false,
        embedded_verified: false,
        manifest_verified: true,
        sbom_verified: verified.sbom_verified,
        deep_payload_verified: true,
        file_count: verified.manifest.files.len(),
    })
}

fn extract_macos_manifest_entries(
    bundle_entries: &BTreeMap<String, Vec<u8>>,
    bundle_prefix: &str,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let contents_prefix = format!("{bundle_prefix}Contents/");
    let res_prefix = format!("{contents_prefix}Resources/");
    let macos_prefix = format!("{contents_prefix}MacOS/");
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
    let alt_bin_path = format!("{macos_prefix}{}", manifest.executable);
    let selected_bin_path = if bundle_entries.contains_key(&bin_path) {
        bin_path
    } else if bundle_entries.contains_key(&alt_bin_path) {
        alt_bin_path
    } else {
        return Err(format!("macos bundle missing executable {bin_path}"));
    };
    for path in bundle_entries.keys() {
        // an archive carries its signature beside the app
        if !bundle_prefix.is_empty() && path == MACOS_EMBEDDED_SIG_PATH {
            continue;
        }
        let Some(sub) = path.strip_prefix(&contents_prefix) else {
            return Err(format!(
                "macos bundle contains unexpected entry outside Contents: {path:?}"
            ));
        };
        if sub == "Info.plist"
            || sub == "PkgInfo"
            || sub.starts_with("Resources/")
            || sub.starts_with("_CodeSignature/")
            || path == &selected_bin_path
        {
            continue;
        }
        return Err(format!(
            "deep verify found unexpected macos bundle entry {path:?}"
        ));
    }
    if unpacked.contains_key(&manifest.executable) {
        return Err(format!(
            "macos Resources shadows declared executable {:?}",
            manifest.executable
        ));
    }
    let bin_bytes = &bundle_entries[&selected_bin_path];
    unpacked.insert(manifest.executable.clone(), bin_bytes.clone());
    Ok(unpacked)
}

// strips a single shared top-level wrapper folder (e.g. app/) when locating signed manifest entries
fn extract_archive_app_entries(
    raw_entries: &BTreeMap<String, Vec<u8>>,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut normalized = BTreeMap::new();
    for (k, v) in raw_entries {
        let p = archive::normalize_archive_path(k)?;
        normalized.insert(p, v.clone());
    }
    if normalized.contains_key(MANIFEST_FILENAME) {
        return Ok(normalized);
    }
    let manifest_path = normalized
        .keys()
        .find(|p| p.ends_with(&format!("/{MANIFEST_FILENAME}")))
        .cloned();
    if let Some(mpath) = manifest_path {
        let prefix = &mpath[..mpath.len() - MANIFEST_FILENAME.len()];
        let mut out = BTreeMap::new();
        for (p, v) in &normalized {
            if let Some(rel) = p.strip_prefix(prefix) {
                if !rel.is_empty() {
                    out.insert(rel.to_string(), v.clone());
                }
            } else {
                return Err(format!(
                    "deep verify found unexpected file outside app root: {p:?}"
                ));
            }
        }
        return Ok(out);
    }
    Ok(normalized)
}

#[cfg_attr(debug_assertions, inline(never))]
fn verify_tarball_bytes(
    artifact_name: &str,
    archive_bytes: &[u8],
    detached_sig: Option<&[u8]>,
    trusted_key: Option<&[u8; 32]>,
) -> Result<VerifyReport, String> {
    let tar_bytes = gunzip(archive_bytes, MAX_UNPACKED_ARCHIVE_BYTES)?;
    let tar_entries = parse_ustar(&tar_bytes)?;
    let macos_root = tar_entries.keys().find_map(|p| {
        let idx = p.find(".app/")?;
        Some(p[..idx + 5].to_string())
    });
    if let Some(root_prefix) = macos_root {
        return verify_macos_archive_entries(
            artifact_name,
            archive_bytes,
            &tar_bytes,
            &tar_entries,
            &root_prefix,
            detached_sig,
            trusted_key,
        );
    }
    let app_entries = extract_archive_app_entries(&tar_entries)?;
    verify_generic_archive_entries(
        ArtifactKind::TarGz,
        artifact_name,
        archive_bytes,
        &app_entries,
        detached_sig,
        None,
        trusted_key,
    )
}

#[cfg_attr(debug_assertions, inline(never))]
fn verify_macos_archive_entries(
    artifact_name: &str,
    archive_bytes: &[u8],
    tar_bytes: &[u8],
    tar_entries: &BTreeMap<String, Vec<u8>>,
    root_prefix: &str,
    detached_sig: Option<&[u8]>,
    trusted_key: Option<&[u8; 32]>,
) -> Result<VerifyReport, String> {
    let embedded_sig_bytes = tar_entries.get(MACOS_EMBEDDED_SIG_PATH).map(Vec::as_slice);

    let detached_pk = detached_sig
        .map(sign::extract_detached_public_key)
        .transpose()?;
    let embedded_pk = embedded_sig_bytes
        .map(sign::extract_detached_public_key)
        .transpose()?;

    let has_macos_meta = [MANIFEST_FILENAME, SIGNATURE_FILENAME, SBOM_FILENAME]
        .iter()
        .any(|f| tar_entries.contains_key(&format!("{root_prefix}Contents/Resources/{f}")));
    let manifest_entries = if has_macos_meta {
        Some(extract_macos_manifest_entries(tar_entries, root_prefix)?)
    } else {
        extract_macos_manifest_entries(tar_entries, root_prefix).ok()
    };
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
    ensure_key_consistency(&key, "detached", detached_pk)?;
    ensure_key_consistency(&key, "macos embedded", embedded_pk)?;
    ensure_key_consistency(&key, "macos manifest", manifest_pk)?;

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
        let v = super::macos::verify_embedded_tar_signature(tar_bytes, &key)?;
        embedded_verified = true;
        if ident.is_empty() {
            ident = v.envelope.identifier;
            ver = v.envelope.app_version;
        }
    }
    let mut manifest_verified = false;
    let mut sbom_verified = false;
    let mut deep_payload_verified = false;
    let mut file_count = 0usize;
    let payload_sha256 = if let Some(m_entries) = manifest_entries {
        if m_entries.contains_key(SIGNATURE_FILENAME) || m_entries.contains_key(MANIFEST_FILENAME) {
            let vm = sign::verify_manifest_signature_entries(&m_entries, &key)?;
            let root = verify_deep_payload_hashes(&m_entries, &vm)?;
            manifest_verified = true;
            sbom_verified = vm.sbom_verified;
            deep_payload_verified = true;
            file_count = vm.manifest.files.len();
            if ident.is_empty() {
                ident = vm.manifest.identifier;
                ver = vm.manifest.app_version;
            }
            root
        } else {
            file_count = m_entries.len();
            compute_payload_root_sha256(&m_entries)
        }
    } else {
        compute_payload_root_sha256(tar_entries)
    };
    if !detached_verified && !embedded_verified && !manifest_verified {
        return Err("macos archive carries no verifiable ed25519 signature".to_string());
    }
    Ok(VerifyReport {
        kind: ArtifactKind::MacosAppArchive,
        artifact_sha256: sign::hex_encode(&sign::sha256(archive_bytes)),
        payload_sha256,
        public_key: key,
        key_id: sign::ed25519_key_id(&key),
        identifier: ident,
        app_version: ver,
        detached_verified,
        embedded_verified,
        manifest_verified,
        sbom_verified,
        deep_payload_verified,
        file_count,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn verify_generic_archive_entries(
    kind: ArtifactKind,
    artifact_name: &str,
    artifact_bytes: &[u8],
    app_entries: &BTreeMap<String, Vec<u8>>,
    detached_sig: Option<&[u8]>,
    embedded_sig: Option<(usize, &[u8])>,
    trusted_key: Option<&[u8; 32]>,
) -> Result<VerifyReport, String> {
    let detached_pk = detached_sig
        .map(sign::extract_detached_public_key)
        .transpose()?;
    let embedded_pk = embedded_sig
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
    ensure_key_consistency(&key, "detached", detached_pk)?;
    ensure_key_consistency(&key, "embedded", embedded_pk)?;
    ensure_key_consistency(&key, "manifest", manifest_pk)?;

    let mut detached_verified = false;
    let mut embedded_verified = false;
    let mut ident = String::new();
    let mut ver = String::new();

    if let Some(sig) = detached_sig {
        let v =
            sign::verify_artifact_signature_bytes(Some(artifact_name), artifact_bytes, sig, &key)?;
        detached_verified = true;
        ident = v.envelope.identifier;
        ver = v.envelope.app_version;
    }
    if let Some((sig_offset, sig_bytes)) = embedded_sig {
        let v = sign::verify_artifact_signature_bytes(
            None,
            &artifact_bytes[..sig_offset],
            sig_bytes,
            &key,
        )?;
        embedded_verified = true;
        if ident.is_empty() {
            ident = v.envelope.identifier;
            ver = v.envelope.app_version;
        }
    }
    let mut manifest_verified = false;
    let mut sbom_verified = false;
    let mut deep_payload_verified = false;
    let mut file_count = app_entries
        .keys()
        .filter(|k| !sign::is_signature_metadata_file(k))
        .count();
    let payload_sha256 = if app_entries.contains_key(SIGNATURE_FILENAME)
        || app_entries.contains_key(MANIFEST_FILENAME)
    {
        let vm = sign::verify_manifest_signature_entries(app_entries, &key)?;
        let root = verify_deep_payload_hashes(app_entries, &vm)?;
        manifest_verified = true;
        sbom_verified = vm.sbom_verified;
        deep_payload_verified = true;
        file_count = vm.manifest.files.len();
        if ident.is_empty() {
            ident = vm.manifest.identifier;
            ver = vm.manifest.app_version;
        }
        root
    } else {
        compute_payload_root_sha256(app_entries)
    };
    if !detached_verified && !embedded_verified && !manifest_verified {
        return Err(format!(
            "{} archive carries no verifiable ed25519 signature",
            kind.as_str()
        ));
    }
    Ok(VerifyReport {
        kind,
        artifact_sha256: sign::hex_encode(&sign::sha256(artifact_bytes)),
        payload_sha256,
        public_key: key,
        key_id: sign::ed25519_key_id(&key),
        identifier: ident,
        app_version: ver,
        detached_verified,
        embedded_verified,
        manifest_verified,
        sbom_verified,
        deep_payload_verified,
        file_count,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn verify_zip_bytes(
    artifact_name: &str,
    zip_bytes: &[u8],
    detached_sig: Option<&[u8]>,
    trusted_key: Option<&[u8; 32]>,
) -> Result<VerifyReport, String> {
    let parsed = archive::parse_zip(zip_bytes)?;
    let raw_map: BTreeMap<String, Vec<u8>> =
        parsed.into_iter().map(|(k, v)| (k, v.bytes)).collect();
    let app_entries = extract_archive_app_entries(&raw_map)?;
    verify_generic_archive_entries(
        ArtifactKind::Zip,
        artifact_name,
        zip_bytes,
        &app_entries,
        detached_sig,
        None,
        trusted_key,
    )
}

#[cfg_attr(debug_assertions, inline(never))]
fn verify_appimage_bytes(
    artifact_name: &str,
    bytes: &[u8],
    detached_sig: Option<&[u8]>,
    trusted_key: Option<&[u8; 32]>,
) -> Result<VerifyReport, String> {
    let parsed = archive::parse_appimage(bytes)?;
    let mut lib_prefix: Option<String> = None;
    for path in parsed.entries.keys() {
        if let Some(rest) = path.strip_prefix("usr/lib/")
            && let Some((pkg, _)) = rest.split_once('/')
        {
            lib_prefix = Some(format!("usr/lib/{pkg}/"));
            break;
        }
    }
    let mut app_entries = BTreeMap::new();
    let Some(prefix) = &lib_prefix else {
        return Err("appimage archive is missing usr/lib/<package>/ payload".to_string());
    };
    for (path, entry) in &parsed.entries {
        if let Some(rel) = path.strip_prefix(prefix.as_str()) {
            if !rel.is_empty() {
                app_entries.insert(rel.to_string(), entry.bytes.clone());
            }
        } else if path != "AppRun" && !(path.ends_with(".desktop") && !path.contains('/')) {
            return Err(format!(
                "deep verify found unexpected file outside appimage AppDir payload: {path:?}"
            ));
        }
    }
    let Some(apprun) = parsed.entries.get("AppRun") else {
        return Err("appimage archive is missing AppRun launcher".to_string());
    };
    let apprun_text = std::str::from_utf8(&apprun.bytes)
        .map_err(|_| "appimage AppRun launcher is not valid utf-8".to_string())?;
    if !apprun_text.contains(prefix.as_str()) {
        return Err(format!(
            "appimage AppRun launcher does not target expected prefix {prefix:?}"
        ));
    }
    let embedded = parsed
        .embedded_sig
        .as_ref()
        .map(|(off, sig)| (*off, sig.as_slice()));
    verify_generic_archive_entries(
        ArtifactKind::AppImage,
        artifact_name,
        bytes,
        &app_entries,
        detached_sig,
        embedded,
        trusted_key,
    )
}

struct ParsedDeb<'a> {
    control_tar_gz: &'a [u8],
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
    let mut control_tar_gz: Option<&[u8]> = None;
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
            if name == "control.tar.gz" {
                control_tar_gz = Some(payload);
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
        control_tar_gz: control_tar_gz.ok_or_else(|| "deb missing control.tar.gz".to_string())?,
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
    let control_tar = gunzip(parsed.control_tar_gz, MAX_UNPACKED_ARCHIVE_BYTES)?;
    let control_entries = parse_ustar(&control_tar)?;
    if !control_entries
        .keys()
        .any(|k| k == "./control" || k == "control")
    {
        return Err("deb control.tar.gz missing control metadata file".to_string());
    }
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
    let Some(prefix) = &lib_prefix else {
        return Err("deb archive is missing usr/lib/<package>/ payload".to_string());
    };
    let mut app_entries = BTreeMap::new();
    for (path, data) in &tar_entries {
        let norm = path.strip_prefix("./").unwrap_or(path);
        if let Some(rel) = norm.strip_prefix(prefix.as_str()) {
            if !rel.is_empty() {
                app_entries.insert(rel.to_string(), data.clone());
            }
        } else {
            let is_desktop = norm
                .strip_prefix("usr/share/applications/")
                .is_some_and(|rest| {
                    !rest.is_empty() && !rest.contains('/') && rest.ends_with(".desktop")
                });
            let is_icon = norm
                .strip_prefix("usr/share/icons/hicolor/")
                .is_some_and(|rest| rest.ends_with(".png") || rest.ends_with(".svg"));
            if !is_desktop && !is_icon {
                return Err(format!(
                    "deep verify found unexpected regular file outside deb payload: {norm:?}"
                ));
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
    ensure_key_consistency(&key, "deb detached", detached_pk)?;
    ensure_key_consistency(&key, "deb embedded", embedded_pk)?;
    ensure_key_consistency(&key, "deb manifest", manifest_pk)?;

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
    let mut deep_payload_verified = false;
    let mut file_count = 0usize;
    let payload_sha256 = if app_entries.contains_key(SIGNATURE_FILENAME)
        || app_entries.contains_key(MANIFEST_FILENAME)
    {
        let vm = sign::verify_manifest_signature_entries(&app_entries, &key)?;
        let root = verify_deep_payload_hashes(&app_entries, &vm)?;
        manifest_verified = true;
        sbom_verified = vm.sbom_verified;
        deep_payload_verified = true;
        file_count = vm.manifest.files.len();
        if ident.is_empty() {
            ident = vm.manifest.identifier;
            ver = vm.manifest.app_version;
        }
        root
    } else {
        compute_payload_root_sha256(&app_entries)
    };
    if !detached_verified && !embedded_verified && !manifest_verified {
        return Err("deb package carries no verifiable ed25519 signature".to_string());
    }
    Ok(VerifyReport {
        kind: ArtifactKind::Deb,
        artifact_sha256: sign::hex_encode(&sign::sha256(deb_bytes)),
        payload_sha256,
        public_key: key,
        key_id: sign::ed25519_key_id(&key),
        identifier: ident,
        app_version: ver,
        detached_verified,
        embedded_verified,
        manifest_verified,
        sbom_verified,
        deep_payload_verified,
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
    exe.get(start + 16..end)
        .is_some_and(|magic| magic == SETUP_MAGIC || magic == SETUP_MAGIC_X86)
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
    let filtered = &trailer[16..] == SETUP_MAGIC_X86;
    if !filtered && &trailer[16..] != SETUP_MAGIC {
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
    if filtered {
        x86_branches(&mut payload, false);
    }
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
        .map(sign::extract_detached_envelope_public_key)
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
    ensure_key_consistency(&key, "setup detached", detached_pk)?;
    ensure_key_consistency(&key, "setup embedded", embedded_pk)?;
    ensure_key_consistency(&key, "setup manifest", manifest_pk)?;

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
    let mut deep_payload_verified = false;
    let mut file_count = app_entries.len();
    let payload_sha256 = if app_entries.contains_key(SIGNATURE_FILENAME)
        || app_entries.contains_key(MANIFEST_FILENAME)
    {
        let vm: VerifiedManifest = sign::verify_manifest_signature_entries(&app_entries, &key)?;
        if header.identifier != vm.manifest.identifier
            || header.version != vm.manifest.app_version
            || header.executable != vm.manifest.executable
        {
            return Err("setup header metadata disagrees with signed manifest".to_string());
        }
        let root = verify_deep_payload_hashes(&app_entries, &vm)?;
        manifest_verified = true;
        sbom_verified = vm.sbom_verified;
        deep_payload_verified = true;
        file_count = vm.manifest.files.len();
        root
    } else {
        compute_payload_root_sha256(&app_entries)
    };

    if !detached_verified && !embedded_verified && !manifest_verified {
        return Err("setup executable carries no verifiable ed25519 signature".to_string());
    }
    // the signatures inside cover what the setup carries, not the program that unpacks it, nor
    // with the manifest alone its uninstaller and the names it installs under
    if !detached_verified {
        return Err(
            "a setup executable is only verified by the detached signature beside it, which is \
             missing"
                .to_string(),
        );
    }
    Ok(VerifyReport {
        kind: ArtifactKind::WindowsSetup,
        artifact_sha256: sign::hex_encode(&sign::sha256(exe_bytes)),
        payload_sha256,
        public_key: key,
        key_id: sign::ed25519_key_id(&key),
        identifier: header.identifier,
        app_version: header.version,
        detached_verified,
        embedded_verified,
        manifest_verified,
        sbom_verified,
        deep_payload_verified,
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

pub(super) fn crc32(bytes: &[u8]) -> u32 {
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
pub(super) fn inflate_raw(input: &[u8], limit: usize) -> Result<Vec<u8>, String> {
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
            url_schemes: Vec::new(),
            categories: Vec::new(),
            cargo_features: Vec::new(),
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

    type RawZipInput<'a> = (&'a str, &'a [u8], u16, u16, &'a [u8], bool);

    fn build_non_deterministic_zip(entries: &[RawZipInput<'_>], comment: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data, dos_time, dos_date, extra, executable) in entries {
            let local_off = out.len() as u32;
            let crc = crc32(data);
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0x0800u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&dos_time.to_le_bytes());
            out.extend_from_slice(&dos_date.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(extra);
            out.extend_from_slice(data);

            let mode: u32 = if executable { 0o100_755 } else { 0o100_644 };
            cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            cd.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0x0800u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&dos_time.to_le_bytes());
            cd.extend_from_slice(&dos_date.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&(mode << 16).to_le_bytes());
            cd.extend_from_slice(&local_off.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
            cd.extend_from_slice(extra);
        }
        let cd_off = out.len() as u32;
        let cd_len = cd.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_len.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        out.extend_from_slice(comment);
        out
    }

    #[test]
    fn deterministic_zip_tar_gz_and_appimage_normalization_produces_identical_digests() {
        let mtime = 1_700_000_000u64;
        let bin = b"\x7fELF_NORM_BIN_0123456789".repeat(8);
        let css = b"body { background: #102030; color: #f0f0f0; }\n".repeat(16);

        // zip: reversed entry order, distinct timestamps, Info-ZIP extra blocks, and archive comments
        let ut_extra_a = [0x55u8, 0x54, 0x05, 0x00, 0x01, 0x11, 0x22, 0x33, 0x44];
        let ut_extra_b = [0x55u8, 0x54, 0x05, 0x00, 0x01, 0xaa, 0xbb, 0xcc, 0xdd];
        let zip_a = build_non_deterministic_zip(
            &[
                ("assets/style.css", &css, 0x1234, 0x5678, &ut_extra_a, false),
                ("demo", &bin, 0x2222, 0x5800, &ut_extra_a, true),
            ],
            b"build-host-alpha",
        );
        let zip_b = build_non_deterministic_zip(
            &[
                ("./demo", &bin, 0x9999, 0x5900, &ut_extra_b, true),
                ("./assets\\style.css", &css, 0x8888, 0x5a00, &[], false),
            ],
            b"build-host-beta",
        );
        assert_ne!(zip_a, zip_b);
        let norm_zip_a = archive::normalize_zip(&zip_a, mtime).expect("normalize zip a");
        let norm_zip_b = archive::normalize_zip(&zip_b, mtime).expect("normalize zip b");
        assert_eq!(norm_zip_a, norm_zip_b, "normalized zips must be bit-exact");
        let parsed_zip = archive::parse_zip(&norm_zip_a).expect("parse normalized zip");
        assert!(parsed_zip["demo"].executable);
        assert!(!parsed_zip["assets/style.css"].executable);
        assert_eq!(parsed_zip["assets/style.css"].bytes, css);

        // reject zip local/central crc header desync polyglot
        let mut desync = norm_zip_a.clone();
        desync[14] ^= 0x01;
        assert!(archive::parse_zip(&desync).is_err());

        // tar.gz: different uid/gid/uname/mtime/path-prefix + dirty gzip header mtime/fname
        let mut raw_tar_a = BTreeMap::new();
        raw_tar_a.insert("./assets/style.css".to_string(), css.clone());
        raw_tar_a.insert("./demo".to_string(), bin.clone());
        let mut gz_a = gzip(&build_ustar_bytes(&raw_tar_a, 1_600_000_000));
        // inject non-zero gzip header mtime into gz_a
        gz_a[4..8].copy_from_slice(&1_650_000_000u32.to_le_bytes());

        let mut raw_tar_b = BTreeMap::new();
        raw_tar_b.insert("demo".to_string(), bin.clone());
        raw_tar_b.insert("assets/style.css".to_string(), css.clone());
        let mut tar_b = build_ustar_bytes(&raw_tar_b, 1_750_000_000);
        // mark demo executable bit and dirty uid/uname on tar_b then recompute checksum
        let mut off = 0usize;
        while off + 512 <= tar_b.len() && tar_b[off] != 0 {
            let hdr = &mut tar_b[off..off + 512];
            let size_txt = std::str::from_utf8(&hdr[124..136])
                .unwrap()
                .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
            let sz = usize::from_str_radix(size_txt, 8).unwrap();
            hdr[108..116].copy_from_slice(b"0001750\0");
            hdr[265..269].copy_from_slice(b"bob\0");
            hdr[148..156].fill(b' ');
            let sum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
            let cstr = format!("{sum:06o}\0 ");
            hdr[148..156].copy_from_slice(cstr.as_bytes());
            off += 512 + sz.next_multiple_of(512);
        }
        let gz_b = gzip(&tar_b);
        assert_ne!(gz_a, gz_b);
        let norm_tgz_a = archive::normalize_tar_gz(&gz_a, mtime).expect("normalize tgz a");
        let norm_tgz_b = archive::normalize_tar_gz(&gz_b, mtime).expect("normalize tgz b");
        assert_eq!(
            norm_tgz_a, norm_tgz_b,
            "normalized tarballs must be bit-exact"
        );

        // appimage: dirty elf e_ident padding bytes 11..16 + different appdir build mtimes
        let mut app_map = BTreeMap::new();
        app_map.insert("demo".to_string(), bin);
        app_map.insert("assets/style.css".to_string(), css);
        let mut ai_a = archive::build_deterministic_appimage(
            "dev.ceri.norm",
            "1.0.0",
            "demo",
            &app_map,
            1_600_000_000,
            "x86_64",
            None,
        )
        .expect("build appimage a");
        ai_a[11..16].copy_from_slice(b"DIRTY");
        let ai_b = archive::build_deterministic_appimage(
            "dev.ceri.norm",
            "1.0.0",
            "demo",
            &app_map,
            1_750_000_000,
            "x86_64",
            None,
        )
        .expect("build appimage b");
        assert_ne!(ai_a, ai_b);
        let norm_ai_a = archive::normalize_appimage(&ai_a, mtime).expect("normalize appimage a");
        let norm_ai_b = archive::normalize_appimage(&ai_b, mtime).expect("normalize appimage b");
        assert_eq!(
            norm_ai_a, norm_ai_b,
            "normalized appimages must be bit-exact"
        );
        assert_eq!(&norm_ai_a[8..11], archive::APPIMAGE_TYPE2_MAGIC);
        assert_eq!(&norm_ai_a[11..16], &[0u8; 5]);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_cross_format_deep_verify(
        root: &Path,
        app: &Path,
        exe_name: &str,
        seed: &[u8; 32],
        pk_path: &Path,
    ) {
        let mtime = 1_700_000_000u64;
        let mut raw_entries = BTreeMap::new();
        let mut archive_entries = BTreeMap::new();
        for (rel, full) in app_files(app).unwrap() {
            let bytes = std::fs::read(full).unwrap();
            let executable = rel == exe_name;
            archive_entries.insert(
                format!("app/{rel}"),
                archive::ArchiveEntry {
                    bytes: bytes.clone(),
                    executable,
                },
            );
            raw_entries.insert(rel, bytes);
        }

        // build all 5 file bundle formats + staged app dir from the same signed payload
        let deb_path = root.join("demo_1.2.3_amd64.deb");
        std::fs::write(
            &deb_path,
            build_signed_test_deb(app, "demo", mtime, Some(seed)),
        )
        .unwrap();

        let setup_path = root.join("VerifyApp_1.2.3_x64-setup.exe");
        std::fs::write(
            &setup_path,
            build_signed_test_setup(app, exe_name, Some(seed)),
        )
        .unwrap();
        let unsigned = verify_artifact_path(&setup_path, Some(pk_path), None).unwrap_err();
        assert!(unsigned.contains("detached signature"), "{unsigned}");
        sign::sign_artifact_detached(&setup_path, "dev.ceri.verify", "1.2.3", Some(mtime), seed)
            .unwrap();

        let zip_path = root.join("demo-1.2.3.zip");
        let zip_bytes = archive::build_deterministic_zip(&archive_entries, mtime).unwrap();
        std::fs::write(&zip_path, &zip_bytes).unwrap();
        let (zip_sig, _) =
            sign::sign_artifact_detached(&zip_path, "dev.ceri.verify", "1.2.3", Some(mtime), seed)
                .unwrap();

        let tgz_path = root.join("demo-1.2.3.tar.gz");
        let tgz_bytes = archive::build_deterministic_tar_gz(&archive_entries, mtime).unwrap();
        std::fs::write(&tgz_path, &tgz_bytes).unwrap();
        let (tgz_sig, _) =
            sign::sign_artifact_detached(&tgz_path, "dev.ceri.verify", "1.2.3", Some(mtime), seed)
                .unwrap();

        let ai_path = root.join("demo-1.2.3-x86_64.AppImage");
        let ai_bytes = archive::build_deterministic_appimage(
            "dev.ceri.verify",
            "1.2.3",
            "demo",
            &raw_entries,
            mtime,
            "x86_64",
            Some(seed),
        )
        .unwrap();
        std::fs::write(&ai_path, &ai_bytes).unwrap();
        let (ai_sig, _) =
            sign::sign_artifact_detached(&ai_path, "dev.ceri.verify", "1.2.3", Some(mtime), seed)
                .unwrap();

        let r_dir = verify_artifact_path(app, Some(pk_path), None).expect("verify app dir");
        let r_deb = verify_artifact_path(&deb_path, Some(pk_path), None).expect("verify deb");
        let r_setup = verify_artifact_path(&setup_path, Some(pk_path), None).expect("verify setup");
        let r_zip =
            verify_artifact_path(&zip_path, Some(pk_path), Some(&zip_sig)).expect("verify zip");
        let r_tgz =
            verify_artifact_path(&tgz_path, Some(pk_path), Some(&tgz_sig)).expect("verify tgz");
        let r_ai =
            verify_artifact_path(&ai_path, Some(pk_path), Some(&ai_sig)).expect("verify appimage");

        assert_eq!(r_zip.kind, ArtifactKind::Zip);
        assert_eq!(r_tgz.kind, ArtifactKind::TarGz);
        assert_eq!(r_ai.kind, ArtifactKind::AppImage);
        assert!(r_ai.embedded_verified && r_ai.detached_verified);
        for rep in [&r_dir, &r_deb, &r_setup, &r_zip, &r_tgz, &r_ai] {
            assert!(rep.manifest_verified && rep.sbom_verified && rep.deep_payload_verified);
            assert_eq!(
                rep.payload_sha256, r_dir.payload_sha256,
                "deep payload root hash must match across {:?}",
                rep.kind
            );
        }

        // cli verify output includes payload_sha256 and deep_payload=true
        let cli_line = run_verify(&VerifyOptions {
            artifact: ai_path.clone(),
            public_key: Some(pk_path.to_path_buf()),
            sig: None,
        })
        .expect("cli verify appimage");
        assert!(cli_line.contains("verified appimage dev.ceri.verify 1.2.3"));
        assert!(cli_line.contains("deep_payload=true"));
        assert!(cli_line.contains(&format!("payload_sha256={}", r_dir.payload_sha256)));

        // injecting an untracked file into zip must be rejected by deep payload verification
        let mut injected = archive_entries.clone();
        injected.insert(
            "app/evil.sh".to_string(),
            archive::ArchiveEntry {
                bytes: b"#!/bin/sh\necho pwn\n".to_vec(),
                executable: true,
            },
        );
        let bad_zip = root.join("injected.zip");
        std::fs::write(
            &bad_zip,
            archive::build_deterministic_zip(&injected, mtime).unwrap(),
        )
        .unwrap();
        assert!(verify_artifact_path(&bad_zip, Some(pk_path), None).is_err());

        // injecting an extra file outside AppDir usr/lib/<pkg>/ must be rejected
        let mut bad_app_entries = raw_entries.clone();
        bad_app_entries.insert("extra_payload.dat".to_string(), b"rogue".to_vec());
        let bad_ai = root.join("injected.AppImage");
        std::fs::write(
            &bad_ai,
            archive::build_deterministic_appimage(
                "dev.ceri.verify",
                "1.2.3",
                "demo",
                &bad_app_entries,
                mtime,
                "x86_64",
                Some(seed),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(verify_artifact_path(&bad_ai, Some(pk_path), None).is_err());

        // cli --normalize roundtrip across zip, tar.gz, and appimage
        let norm_zip_out = root.join("norm.zip");
        let (k_zip, sha_zip) = archive::normalize_artifact_file(&zip_path, &norm_zip_out, mtime)
            .expect("normalize zip file");
        assert_eq!(k_zip, "zip");
        assert_eq!(sha_zip, r_zip.artifact_sha256);
        let norm_tgz_out = root.join("norm.tar.gz");
        let (k_tgz, sha_tgz) = archive::normalize_artifact_file(&tgz_path, &norm_tgz_out, mtime)
            .expect("normalize tgz file");
        assert_eq!(k_tgz, "tar.gz");
        assert_eq!(sha_tgz, r_tgz.artifact_sha256);
    }

    #[test]
    fn verify_cli_deep_payload_checks_zip_tarball_appimage_and_cross_format_root_hash() {
        let root = test_temp_dir("deep-payload");
        let app = root.join("app");
        std::fs::create_dir_all(app.join("assets")).unwrap();
        let exe_name = executable_name("demo");
        std::fs::write(app.join(&exe_name), b"\x7fELF_DEMO_BINARY_W27").unwrap();
        std::fs::write(app.join("assets/theme.css"), b"body { color: #224466; }").unwrap();

        let seed = [0x42u8; 32];
        let pub_key = sign::ed25519_public_key(&seed);
        let pk_path = root.join("release.pub");
        std::fs::write(&pk_path, format!("{}\n", sign::hex_encode(&pub_key))).unwrap();

        sign::sign_app_manifest(&app, "dev.ceri.verify", "1.2.3", &exe_name, &seed)
            .expect("sign app manifest + sbom");

        assert_cross_format_deep_verify(&root, &app, &exe_name, &seed, &pk_path);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_six_format_sbom_component_and_key_id_positive(
        root: &Path,
        app: &Path,
        exe_name: &str,
        seed: &[u8; 32],
        pk_path: &Path,
    ) {
        let mtime = 1_700_000_000u64;
        let pub_key = sign::ed25519_public_key(seed);
        let expected_key_id = sign::ed25519_key_id(&pub_key);
        let bin_bytes = std::fs::read(app.join(exe_name)).unwrap();
        let expected_bin_sha256 = sign::hex_encode(&sign::sha256(&bin_bytes));
        let expected_bin_sha512 = sign::hex_encode(&sign::sha512(&bin_bytes));

        let sbom: BundleSbom =
            serde_json::from_slice(&std::fs::read(app.join(SBOM_FILENAME)).unwrap()).unwrap();
        assert_eq!(sbom.component.executable, exe_name);
        assert_eq!(sbom.component.size, bin_bytes.len() as u64);
        assert_eq!(sbom.component.sha256, expected_bin_sha256);
        assert_eq!(sbom.component.sha512, expected_bin_sha512);

        let project = Project {
            manifest: root.join("Cargo.toml"),
            target_directory: root.join("target"),
            identifier: "dev.ceri.verify".to_string(),
            name: "VerifyApp".to_string(),
            version: "1.2.3".to_string(),
            description: Some("SBOM matrix".to_string()),
            authors: Vec::new(),
            publisher: Some("Ceri".to_string()),
            binary: "demo".to_string(),
            icons: Vec::new(),
            resources: Vec::new(),
            sign_command: Vec::new(),
            mime_types: Vec::new(),
            url_schemes: Vec::new(),
            categories: Vec::new(),
            cargo_features: Vec::new(),
        };
        let mac_out = root.join("mac_matrix");
        std::fs::create_dir_all(&mac_out).unwrap();
        let app_dir = macos::write_with_mtime_and_seed(&project, app, &mac_out, mtime, Some(seed))
            .expect("macos bundle");
        let app_tgz = macos::archive_path(&project, &mac_out);

        let deb_path = root.join("demo_1.2.3_amd64.deb");
        std::fs::write(
            &deb_path,
            build_signed_test_deb(app, "demo", mtime, Some(seed)),
        )
        .unwrap();

        let setup_path = root.join("VerifyApp_1.2.3_x64-setup.exe");
        std::fs::write(
            &setup_path,
            build_signed_test_setup(app, exe_name, Some(seed)),
        )
        .unwrap();
        sign::sign_artifact_detached(&setup_path, "dev.ceri.verify", "1.2.3", Some(mtime), seed)
            .unwrap();

        let mut zip_entries = BTreeMap::new();
        let mut raw_entries = BTreeMap::new();
        for (rel, full) in app_files(app).unwrap() {
            let data = std::fs::read(full).unwrap();
            zip_entries.insert(
                format!("app/{rel}"),
                archive::ArchiveEntry {
                    bytes: data.clone(),
                    executable: rel == exe_name,
                },
            );
            raw_entries.insert(rel, data);
        }
        let zip_path = root.join("demo.zip");
        std::fs::write(
            &zip_path,
            archive::build_deterministic_zip(&zip_entries, mtime).unwrap(),
        )
        .unwrap();
        let ai_path = root.join("demo.AppImage");
        std::fs::write(
            &ai_path,
            archive::build_deterministic_appimage(
                "dev.ceri.verify",
                "1.2.3",
                "demo",
                &raw_entries,
                mtime,
                "x86_64",
                Some(seed),
            )
            .unwrap(),
        )
        .unwrap();

        for artifact in [
            &deb_path,
            &app_dir,
            &app_tgz,
            &zip_path,
            &ai_path,
            &setup_path,
        ] {
            let rep = verify_artifact_path(artifact, Some(pk_path), None).expect("positive verify");
            assert_eq!(rep.key_id, expected_key_id);
            assert!(rep.manifest_verified && rep.sbom_verified && rep.deep_payload_verified);
            let line = run_verify(&VerifyOptions {
                artifact: artifact.clone(),
                public_key: Some(pk_path.to_path_buf()),
                sig: None,
            })
            .expect("cli run_verify");
            assert!(line.contains(&format!("key_id={expected_key_id}")));
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_six_format_sbom_and_key_id_tamper_matrix(
        root: &Path,
        app: &Path,
        exe_name: &str,
        seed: &[u8; 32],
        pk_path: &Path,
    ) {
        let mtime = 1_700_000_000u64;
        // 1. tampered sbom.component hash with matching sbom_sha256 envelope digest must still fail
        let bad_comp_app = root.join("app_bad_comp");
        std::fs::create_dir_all(bad_comp_app.join("assets")).unwrap();
        for (rel, full) in app_files(app).unwrap() {
            let dst = bad_comp_app.join(&rel);
            if let Some(p) = dst.parent() {
                std::fs::create_dir_all(p).unwrap();
            }
            std::fs::copy(full, dst).unwrap();
        }
        let mut sbom: BundleSbom =
            serde_json::from_slice(&std::fs::read(bad_comp_app.join(SBOM_FILENAME)).unwrap())
                .unwrap();
        sbom.component.sha256 = "f".repeat(64);
        let bad_sbom_bytes = serde_json::to_vec_pretty(&sbom).unwrap();
        std::fs::write(bad_comp_app.join(SBOM_FILENAME), &bad_sbom_bytes).unwrap();
        let mut sig_env: sign::ManifestSignatureEnvelope =
            serde_json::from_slice(&std::fs::read(bad_comp_app.join(SIGNATURE_FILENAME)).unwrap())
                .unwrap();
        sig_env.sbom_sha256 = Some(sign::hex_encode(&sign::sha256(&bad_sbom_bytes)));
        std::fs::write(
            bad_comp_app.join(SIGNATURE_FILENAME),
            serde_json::to_vec_pretty(&sig_env).unwrap(),
        )
        .unwrap();
        assert!(verify_artifact_path(&bad_comp_app, Some(pk_path), None).is_err());

        // package bad_comp_app into zip, deb, appimage, setup.exe -> all must reject
        let mut bad_zip_map = BTreeMap::new();
        let mut bad_raw = BTreeMap::new();
        for (rel, full) in app_files(&bad_comp_app).unwrap() {
            let data = std::fs::read(full).unwrap();
            bad_zip_map.insert(
                format!("app/{rel}"),
                archive::ArchiveEntry {
                    bytes: data.clone(),
                    executable: rel == exe_name,
                },
            );
            bad_raw.insert(rel, data);
        }
        let bad_comp_zip = root.join("bad_comp.zip");
        std::fs::write(
            &bad_comp_zip,
            archive::build_deterministic_zip(&bad_zip_map, mtime).unwrap(),
        )
        .unwrap();
        assert!(verify_artifact_path(&bad_comp_zip, Some(pk_path), None).is_err());

        let bad_comp_deb = root.join("bad_comp.deb");
        std::fs::write(
            &bad_comp_deb,
            build_signed_test_deb(&bad_comp_app, "demo", mtime, Some(seed)),
        )
        .unwrap();
        assert!(verify_artifact_path(&bad_comp_deb, Some(pk_path), None).is_err());

        let bad_comp_ai = root.join("bad_comp.AppImage");
        std::fs::write(
            &bad_comp_ai,
            archive::build_deterministic_appimage(
                "dev.ceri.verify",
                "1.2.3",
                "demo",
                &bad_raw,
                mtime,
                "x86_64",
                Some(seed),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(verify_artifact_path(&bad_comp_ai, Some(pk_path), None).is_err());

        let bad_comp_setup = root.join("bad_comp-setup.exe");
        std::fs::write(
            &bad_comp_setup,
            build_signed_test_setup(&bad_comp_app, exe_name, Some(seed)),
        )
        .unwrap();
        assert!(verify_artifact_path(&bad_comp_setup, Some(pk_path), None).is_err());

        // 2. stripped sbom_sha256 + removed ceri-sbom.json must fail
        let no_sbom_app = root.join("app_no_sbom");
        std::fs::create_dir_all(no_sbom_app.join("assets")).unwrap();
        for (rel, full) in app_files(app).unwrap() {
            let dst = no_sbom_app.join(&rel);
            if let Some(p) = dst.parent() {
                std::fs::create_dir_all(p).unwrap();
            }
            std::fs::copy(full, dst).unwrap();
        }
        let _ = std::fs::remove_file(no_sbom_app.join(SBOM_FILENAME));
        let mut stripped_sig: sign::ManifestSignatureEnvelope =
            serde_json::from_slice(&std::fs::read(no_sbom_app.join(SIGNATURE_FILENAME)).unwrap())
                .unwrap();
        stripped_sig.sbom_sha256 = None;
        std::fs::write(
            no_sbom_app.join(SIGNATURE_FILENAME),
            serde_json::to_vec_pretty(&stripped_sig).unwrap(),
        )
        .unwrap();
        assert!(verify_artifact_path(&no_sbom_app, Some(pk_path), None).is_err());

        // 3. tampered key_id and unsupported algorithm in manifest & detached envelopes fail
        let bad_kid_app = root.join("app_bad_kid");
        std::fs::create_dir_all(bad_kid_app.join("assets")).unwrap();
        for (rel, full) in app_files(app).unwrap() {
            let dst = bad_kid_app.join(&rel);
            if let Some(p) = dst.parent() {
                std::fs::create_dir_all(p).unwrap();
            }
            std::fs::copy(full, dst).unwrap();
        }
        let mut bad_kid_sig: sign::ManifestSignatureEnvelope =
            serde_json::from_slice(&std::fs::read(bad_kid_app.join(SIGNATURE_FILENAME)).unwrap())
                .unwrap();
        bad_kid_sig.key_id = "a".repeat(64);
        std::fs::write(
            bad_kid_app.join(SIGNATURE_FILENAME),
            serde_json::to_vec_pretty(&bad_kid_sig).unwrap(),
        )
        .unwrap();
        assert!(verify_artifact_path(&bad_kid_app, Some(pk_path), None).is_err());

        bad_kid_sig.key_id = sign::ed25519_key_id(&sign::ed25519_public_key(seed));
        bad_kid_sig.algorithm = "rsa-sha256".into();
        std::fs::write(
            bad_kid_app.join(SIGNATURE_FILENAME),
            serde_json::to_vec_pretty(&bad_kid_sig).unwrap(),
        )
        .unwrap();
        assert!(verify_artifact_path(&bad_kid_app, Some(pk_path), None).is_err());

        // 4. rogue binary injection in .deb, .app/.app.tar.gz, and appimage launcher hijack fail
        let mut ctrl = BTreeMap::new();
        ctrl.insert(
            "./control".to_string(),
            b"Package: demo\nVersion: 1.2.3\nArchitecture: amd64\n".to_vec(),
        );
        let mut deb_data = BTreeMap::new();
        for (rel, full) in app_files(app).unwrap() {
            deb_data.insert(
                format!("./usr/lib/demo/{rel}"),
                std::fs::read(full).unwrap(),
            );
        }
        deb_data.insert("./usr/bin/backdoor".to_string(), b"EVIL".to_vec());
        let mut bad_ar = b"!<arch>\n".to_vec();
        push_ar(&mut bad_ar, "debian-binary", b"2.0\n", mtime);
        push_ar(
            &mut bad_ar,
            "control.tar.gz",
            &gzip(&build_ustar_bytes(&ctrl, mtime)),
            mtime,
        );
        push_ar(
            &mut bad_ar,
            "data.tar.gz",
            &gzip(&build_ustar_bytes(&deb_data, mtime)),
            mtime,
        );
        let (_, deb_sig) = sign::sign_artifact_bytes_with_meta(
            "rogue.deb",
            &bad_ar,
            "dev.ceri.verify",
            "1.2.3",
            "linux",
            "x86_64",
            Some(mtime),
            seed,
        )
        .unwrap();
        push_ar(&mut bad_ar, DEB_EMBEDDED_SIG_MEMBER, &deb_sig, mtime);
        let rogue_deb = root.join("rogue.deb");
        std::fs::write(&rogue_deb, bad_ar).unwrap();
        assert!(verify_artifact_path(&rogue_deb, Some(pk_path), None).is_err());

        // rogue binary in macos bundle binary dir fails both dir and .app.tar.gz checks
        let mac_dir = root.join("mac_matrix/VerifyApp.app");
        let rogue_macos_bin = mac_dir.join("Contents/MacOS/backdoor");
        std::fs::write(&rogue_macos_bin, b"ROGUE_MAC_BIN").unwrap();
        assert!(verify_artifact_path(&mac_dir, Some(pk_path), None).is_err());
        let mut rogue_tar_entries = BTreeMap::new();
        for (rel, full) in app_files(&mac_dir).unwrap() {
            rogue_tar_entries.insert(format!("VerifyApp.app/{rel}"), std::fs::read(full).unwrap());
        }
        let rogue_tgz = root.join("rogue.app.tar.gz");
        std::fs::write(
            &rogue_tgz,
            gzip(&build_ustar_bytes(&rogue_tar_entries, mtime)),
        )
        .unwrap();
        assert!(verify_artifact_path(&rogue_tgz, Some(pk_path), None).is_err());
        let _ = std::fs::remove_file(&rogue_macos_bin);

        // launcher pointing outside usr/lib/demo/ rejects cleanly
        let mut ai_hijack = BTreeMap::new();
        ai_hijack.insert(
            "AppRun".to_string(),
            archive::ArchiveEntry {
                bytes: b"#!/bin/sh\nexec /tmp/evil \"$@\"\n".to_vec(),
                executable: true,
            },
        );
        ai_hijack.insert(
            "demo.desktop".to_string(),
            archive::ArchiveEntry {
                bytes: b"[Desktop Entry]\nName=demo\n".to_vec(),
                executable: false,
            },
        );
        for (rel, full) in app_files(app).unwrap() {
            ai_hijack.insert(
                format!("usr/lib/demo/{rel}"),
                archive::ArchiveEntry {
                    bytes: std::fs::read(full).unwrap(),
                    executable: rel == exe_name,
                },
            );
        }
        let mut hijack_bytes = archive::build_appimage_elf_stub("x86_64").to_vec();
        let tgz = archive::build_deterministic_tar_gz(&ai_hijack, mtime).unwrap();
        hijack_bytes.extend_from_slice(&tgz);
        let (_, ai_sig) = sign::sign_artifact_bytes_with_meta(
            "hijack.AppImage",
            &hijack_bytes,
            "dev.ceri.verify",
            "1.2.3",
            "linux",
            "x86_64",
            Some(mtime),
            seed,
        )
        .unwrap();
        hijack_bytes.extend_from_slice(&ai_sig);
        hijack_bytes.extend_from_slice(&(tgz.len() as u64).to_le_bytes());
        hijack_bytes.extend_from_slice(&(ai_sig.len() as u64).to_le_bytes());
        hijack_bytes.extend_from_slice(archive::APPIMAGE_TRAILER_MAGIC);
        let hijack_ai = root.join("hijack.AppImage");
        std::fs::write(&hijack_ai, hijack_bytes).unwrap();
        assert!(verify_artifact_path(&hijack_ai, Some(pk_path), None).is_err());

        // setup.exe header executable mismatch against signed manifest fails
        let mut mismatch_setup_files = Vec::new();
        let mut mismatch_body = Vec::new();
        for (rel, full) in app_files(app).unwrap() {
            let b = std::fs::read(full).unwrap();
            mismatch_setup_files.push((rel, b.len() as u64));
            mismatch_body.extend_from_slice(&b);
        }
        let hdr = SetupHeader {
            kind: SetupKind::Setup,
            identifier: "dev.evil.app".to_string(),
            name: "VerifyApp".to_string(),
            version: "1.2.3".to_string(),
            publisher: None,
            description: None,
            executable: exe_name.to_string(),
            files: mismatch_setup_files,
            source_date_epoch: Some(mtime),
            detached_sig: None,
        };
        let hdr_json = serde_json::to_vec(&hdr).unwrap();
        let mut payload = Vec::new();
        payload.extend((hdr_json.len() as u32).to_le_bytes());
        payload.extend(hdr_json);
        payload.extend_from_slice(&mismatch_body);
        let mut packed = zlib_compress(&payload);
        packed.extend((packed.len() as u64).to_le_bytes());
        packed.extend((payload.len() as u64).to_le_bytes());
        packed.extend(SETUP_MAGIC);
        let mut setup_bytes = b"MZ_STUB".to_vec();
        setup_bytes.extend(packed);
        let mismatch_setup_path = root.join("mismatch-setup.exe");
        std::fs::write(&mismatch_setup_path, setup_bytes).unwrap();
        assert!(verify_artifact_path(&mismatch_setup_path, Some(pk_path), None).is_err());
    }

    #[test]
    fn verify_cross_checks_sbom_component_hashes_and_key_id_across_six_formats() {
        let root = test_temp_dir("sbom-key-id-matrix");
        let app = root.join("app");
        std::fs::create_dir_all(app.join("assets")).unwrap();
        let exe_name = executable_name("demo");
        std::fs::write(app.join(&exe_name), b"\x7fELF_DEMO_COMPONENT_V29").unwrap();
        std::fs::write(app.join("assets/theme.css"), b"body { color: #335577; }").unwrap();

        let seed = [0x77u8; 32];
        let pub_key = sign::ed25519_public_key(&seed);
        let pk_path = root.join("release.pub");
        std::fs::write(&pk_path, format!("{}\n", sign::hex_encode(&pub_key))).unwrap();

        sign::sign_app_manifest(&app, "dev.ceri.verify", "1.2.3", &exe_name, &seed)
            .expect("sign app manifest + sbom");

        assert_six_format_sbom_component_and_key_id_positive(
            &root, &app, &exe_name, &seed, &pk_path,
        );
        assert_six_format_sbom_and_key_id_tamper_matrix(&root, &app, &exe_name, &seed, &pk_path);
        let _ = std::fs::remove_dir_all(&root);
    }
}
