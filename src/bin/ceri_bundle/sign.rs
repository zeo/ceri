// manifest signing and verification, key loading and detached artifact signing

use super::{app_files, read_regular_file_bounded};
#[allow(unused_imports)]
pub(super) use ceri::signature::{
    DETACHED_SIG_DOMAIN, DETACHED_SIG_VERSION, DetachedSignatureEnvelope, MAX_SIGNATURE_BYTES,
    Sha512, VerifiedDetachedSignature, detached_signing_payload, ed25519_key_id,
    ed25519_public_key, ed25519_sign, ed25519_verify, extract_detached_envelope_public_key,
    hex_decode, hex_encode, sha256, sha512, sign_artifact_bytes_with_meta,
    validate_ed25519_key_metadata, verify_artifact_signature_bytes, verify_detached_envelope,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(super) const MANIFEST_FILENAME: &str = "ceri-manifest.json";
pub(super) const SIGNATURE_FILENAME: &str = "ceri-manifest.sig";
pub(super) const SBOM_FILENAME: &str = "ceri-sbom.json";
pub(super) const DEB_EMBEDDED_SIG_MEMBER: &str = "_ceri.sig";
pub(super) const MACOS_EMBEDDED_SIG_PATH: &str = "ceri-bundle.sig";
const MAX_KEY_FILE_BYTES: u64 = 4096;
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
pub(super) const MAX_ARTIFACT_BYTES: u64 = super::MAX_BUNDLE_TOTAL_BYTES + 64 * 1024 * 1024;

pub(super) fn load_signing_seed(path: &Path) -> Result<[u8; 32], String> {
    let raw = read_regular_file_bounded(path, MAX_KEY_FILE_BYTES, "signing key")?;
    if raw.len() == 32 {
        return Ok(raw.try_into().unwrap());
    }
    let text = std::str::from_utf8(&raw)
        .map_err(|_| "signing key must be 32 raw bytes or 64 hex characters".to_string())?;
    hex_decode::<32>(text)
}

pub(super) fn load_public_key(path: &Path) -> Result<[u8; 32], String> {
    let raw = read_regular_file_bounded(path, MAX_KEY_FILE_BYTES, "public key")?;
    if raw.len() == 32 {
        return Ok(raw.try_into().unwrap());
    }
    let text = std::str::from_utf8(&raw)
        .map_err(|_| "public key must be 32 raw bytes or 64 hex characters".to_string())?;
    hex_decode::<32>(text)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ManifestFileEntry {
    pub(super) path: String,
    pub(super) size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sha256: Option<String>,
    pub(super) sha512: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct BundleManifest {
    pub(super) version: u32,
    pub(super) identifier: String,
    pub(super) app_version: String,
    pub(super) executable: String,
    pub(super) files: Vec<ManifestFileEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SbomComponent {
    pub(super) identifier: String,
    pub(super) version: String,
    pub(super) executable: String,
    pub(super) size: u64,
    pub(super) sha256: String,
    pub(super) sha512: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SbomFileEntry {
    pub(super) path: String,
    pub(super) size: u64,
    pub(super) sha256: String,
    pub(super) sha512: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BundleSbom {
    pub(super) bom_format: String,
    pub(super) spec_version: String,
    pub(super) version: u32,
    pub(super) component: SbomComponent,
    pub(super) files: Vec<SbomFileEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ManifestSignatureEnvelope {
    pub(super) algorithm: String,
    pub(super) key_id: String,
    pub(super) public_key: String,
    pub(super) manifest_sha512: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sbom_sha256: Option<String>,
    pub(super) signature: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct VerifiedManifest {
    pub(super) manifest: BundleManifest,
    pub(super) public_key: [u8; 32],
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) signature: [u8; 64],
    pub(super) sbom_verified: bool,
}

pub(super) fn is_signature_metadata_file(relative: &str) -> bool {
    relative.eq_ignore_ascii_case(MANIFEST_FILENAME)
        || relative.eq_ignore_ascii_case(SIGNATURE_FILENAME)
        || relative.eq_ignore_ascii_case(SBOM_FILENAME)
}

// codesign rewrites the main mach-o after the manifest is sealed into the bundle, so the manifest
// covers that file as it is without its code signature
pub(super) fn signed_content(bytes: &[u8]) -> Cow<'_, [u8]> {
    unsigned_macho(bytes).map_or(Cow::Borrowed(bytes), Cow::Owned)
}

fn unsigned_macho(bytes: &[u8]) -> Option<Vec<u8>> {
    const HEADER: usize = 32;
    const SEGMENT_64: u32 = 0x19;
    const CODE_SIGNATURE: u32 = 0x1d;
    let word = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let long = |at: usize| Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?));
    if word(0)? != 0xfeed_facf {
        return None;
    }
    let (count, commands_size) = (word(16)?, word(20)?);
    let mut at = HEADER;
    let mut linkedit = None;
    let mut signature = None;
    for index in 0..count {
        let (command, size) = (word(at)?, word(at + 4)? as usize);
        if size < 8 {
            return None;
        }
        if command == SEGMENT_64 && bytes.get(at + 8..at + 24)? == b"__LINKEDIT\0\0\0\0\0\0" {
            linkedit = Some(at);
        }
        if command == CODE_SIGNATURE {
            let (start, length) = (word(at + 8)? as usize, word(at + 12)? as usize);
            // only a signature that closes both the commands and the file is left out
            if index + 1 != count || size != 16 || start.checked_add(length)? != bytes.len() {
                return None;
            }
            signature = Some((at, start));
        }
        at = at.checked_add(size)?;
    }
    let linkedit = linkedit?;
    let mut content = match signature {
        Some((command, start)) => {
            let mut content = bytes.get(..start)?.to_vec();
            content.get_mut(command..command + 16)?.fill(0);
            content[16..20].copy_from_slice(&(count - 1).to_le_bytes());
            content[20..24].copy_from_slice(&commands_size.checked_sub(16)?.to_le_bytes());
            content
        }
        // codesign pads the file before it appends
        None => {
            let mut content = bytes.to_vec();
            content.resize(bytes.len().next_multiple_of(16), 0);
            content
        }
    };
    let size = (content.len() as u64).checked_sub(long(linkedit + 40)?)?;
    content[linkedit + 32..linkedit + 40].fill(0);
    content[linkedit + 48..linkedit + 56].copy_from_slice(&size.to_le_bytes());
    Some(content)
}

// signs all regular payload files in the staged app folder and writes manifest, sbom, and signature
#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn sign_app_manifest(
    app: &Path,
    identifier: &str,
    app_version: &str,
    executable: &str,
    seed: &[u8; 32],
) -> Result<ManifestSignatureEnvelope, String> {
    let mut entries = Vec::new();
    let mut sbom_files = Vec::new();
    for (relative, full_path) in app_files(app).map_err(|e| e.to_string())? {
        if is_signature_metadata_file(&relative) {
            continue;
        }
        let bytes =
            read_regular_file_bounded(&full_path, super::MAX_BUNDLE_TOTAL_BYTES, "bundle file")?;
        let bytes = match relative == executable {
            true => signed_content(&bytes),
            false => Cow::Borrowed(bytes.as_slice()),
        };
        let digest256 = hex_encode(&sha256(&bytes));
        let digest512 = hex_encode(&sha512(&bytes));
        let size = bytes.len() as u64;
        entries.push(ManifestFileEntry {
            path: relative.clone(),
            size,
            sha256: Some(digest256.clone()),
            sha512: digest512.clone(),
        });
        sbom_files.push(SbomFileEntry {
            path: relative,
            size,
            sha256: digest256,
            sha512: digest512,
        });
    }
    if entries.is_empty() {
        return Err("cannot sign an empty bundle manifest".to_string());
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    sbom_files.sort_by(|a, b| a.path.cmp(&b.path));
    let main_component = sbom_files
        .iter()
        .find(|f| f.path == executable)
        .ok_or_else(|| format!("cannot sign bundle missing executable {executable:?}"))?
        .clone();
    let manifest = BundleManifest {
        version: 1,
        identifier: identifier.to_string(),
        app_version: app_version.to_string(),
        executable: executable.to_string(),
        files: entries,
    };
    let sbom = BundleSbom {
        bom_format: "CycloneDX".to_string(),
        spec_version: "1.5".to_string(),
        version: 1,
        component: SbomComponent {
            identifier: identifier.to_string(),
            version: app_version.to_string(),
            executable: executable.to_string(),
            size: main_component.size,
            sha256: main_component.sha256,
            sha512: main_component.sha512,
        },
        files: sbom_files,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| format!("failed to serialize bundle manifest: {e}"))?;
    let sbom_bytes = serde_json::to_vec_pretty(&sbom)
        .map_err(|e| format!("failed to serialize bundle sbom: {e}"))?;
    let sbom_digest = hex_encode(&sha256(&sbom_bytes));
    let public_key = ed25519_public_key(seed);
    let key_id = ed25519_key_id(&public_key);
    let signature = ed25519_sign(seed, &manifest_bytes);
    let envelope = ManifestSignatureEnvelope {
        algorithm: "ed25519".to_string(),
        key_id,
        public_key: hex_encode(&public_key),
        manifest_sha512: hex_encode(&sha512(&manifest_bytes)),
        sbom_sha256: Some(sbom_digest),
        signature: hex_encode(&signature),
    };
    let sig_bytes = serde_json::to_vec_pretty(&envelope)
        .map_err(|e| format!("failed to serialize manifest signature: {e}"))?;
    std::fs::write(app.join(MANIFEST_FILENAME), &manifest_bytes)
        .map_err(|e| format!("cannot write {MANIFEST_FILENAME}: {e}"))?;
    std::fs::write(app.join(SBOM_FILENAME), &sbom_bytes)
        .map_err(|e| format!("cannot write {SBOM_FILENAME}: {e}"))?;
    std::fs::write(app.join(SIGNATURE_FILENAME), &sig_bytes)
        .map_err(|e| format!("cannot write {SIGNATURE_FILENAME}: {e}"))?;
    Ok(envelope)
}

pub(super) fn extract_manifest_public_key(sig_bytes: &[u8]) -> Result<[u8; 32], String> {
    if sig_bytes.len() as u64 > MAX_SIGNATURE_BYTES {
        return Err("manifest signature envelope exceeds size limit".to_string());
    }
    let envelope: ManifestSignatureEnvelope = serde_json::from_slice(sig_bytes)
        .map_err(|e| format!("invalid signature envelope json: {e}"))?;
    let pk = hex_decode::<32>(&envelope.public_key)?;
    validate_ed25519_key_metadata("manifest", &envelope.algorithm, &pk, &envelope.key_id)?;
    Ok(pk)
}

// verifies an ed25519 manifest signature and sbom component/file digests against an in-memory map
#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn verify_manifest_signature_entries(
    entries: &BTreeMap<String, Vec<u8>>,
    expected_public_key: &[u8; 32],
) -> Result<VerifiedManifest, String> {
    let manifest_bytes = entries
        .get(MANIFEST_FILENAME)
        .ok_or_else(|| format!("missing signed manifest {MANIFEST_FILENAME}"))?;
    let sig_bytes = entries
        .get(SIGNATURE_FILENAME)
        .ok_or_else(|| format!("missing manifest signature {SIGNATURE_FILENAME}"))?;
    if manifest_bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err("signed manifest exceeds size limit".to_string());
    }
    if sig_bytes.len() as u64 > MAX_SIGNATURE_BYTES {
        return Err("manifest signature envelope exceeds size limit".to_string());
    }
    let envelope: ManifestSignatureEnvelope = serde_json::from_slice(sig_bytes)
        .map_err(|e| format!("invalid signature envelope json: {e}"))?;
    let embedded_pk = hex_decode::<32>(&envelope.public_key)?;
    validate_ed25519_key_metadata(
        "manifest",
        &envelope.algorithm,
        &embedded_pk,
        &envelope.key_id,
    )?;
    if &embedded_pk != expected_public_key {
        return Err("manifest signature public key does not match trusted key".to_string());
    }
    let digest_hex = hex_encode(&sha512(manifest_bytes));
    if envelope.manifest_sha512 != digest_hex {
        return Err("manifest sha-512 digest mismatch".to_string());
    }
    let signature = hex_decode::<64>(&envelope.signature)?;
    ed25519_verify(expected_public_key, manifest_bytes, &signature)?;

    let manifest: BundleManifest = serde_json::from_slice(manifest_bytes)
        .map_err(|e| format!("invalid signed manifest json: {e}"))?;
    if manifest.version != 1 {
        return Err(format!("unsupported manifest version {}", manifest.version));
    }
    let mut actual_payload: BTreeMap<&str, &[u8]> = BTreeMap::new();
    for (rel, data) in entries {
        if !is_signature_metadata_file(rel) {
            actual_payload.insert(rel.as_str(), data.as_slice());
        }
    }
    if manifest.files.len() != actual_payload.len() {
        return Err(format!(
            "signed manifest lists {} files but bundle holds {}",
            manifest.files.len(),
            actual_payload.len()
        ));
    }
    let mut verified_digests: BTreeMap<&str, (u64, String, String)> = BTreeMap::new();
    for file in &manifest.files {
        let Some(bytes) = actual_payload.remove(file.path.as_str()) else {
            return Err(format!("signed bundle missing file {}", file.path));
        };
        let bytes = match file.path == manifest.executable {
            true => signed_content(bytes),
            false => Cow::Borrowed(bytes),
        };
        if bytes.len() as u64 != file.size {
            return Err(format!(
                "signed file {} size {} does not match manifest {}",
                file.path,
                bytes.len(),
                file.size
            ));
        }
        let actual_512 = hex_encode(&sha512(&bytes));
        if actual_512 != file.sha512 {
            return Err(format!("signed file {} sha-512 hash mismatch", file.path));
        }
        let actual_256 = hex_encode(&sha256(&bytes));
        if let Some(expected_256) = file.sha256.as_deref()
            && actual_256 != expected_256
        {
            return Err(format!("signed file {} sha-256 hash mismatch", file.path));
        }
        verified_digests.insert(file.path.as_str(), (file.size, actual_256, actual_512));
    }
    if let Some((extra, _)) = actual_payload.into_iter().next() {
        return Err(format!("unexpected unsigned file {extra} in bundle"));
    }

    let expected_sbom_256 = envelope
        .sbom_sha256
        .as_deref()
        .ok_or_else(|| "manifest signature envelope missing required sbom_sha256".to_string())?;
    let sbom_bytes = entries
        .get(SBOM_FILENAME)
        .ok_or_else(|| format!("missing signed sbom {SBOM_FILENAME}"))?;
    if sbom_bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err("sbom exceeds size limit".to_string());
    }
    let actual_sbom_256 = hex_encode(&sha256(sbom_bytes));
    if actual_sbom_256 != expected_sbom_256 {
        return Err("sbom sha-256 digest mismatch".to_string());
    }
    let sbom: BundleSbom =
        serde_json::from_slice(sbom_bytes).map_err(|e| format!("invalid sbom json: {e}"))?;
    if sbom.version != 1 || sbom.bom_format != "CycloneDX" || sbom.spec_version != "1.5" {
        return Err(format!(
            "unsupported sbom format {:?} {} version {}",
            sbom.bom_format, sbom.spec_version, sbom.version
        ));
    }
    if sbom.component.identifier != manifest.identifier
        || sbom.component.version != manifest.app_version
        || sbom.component.executable != manifest.executable
    {
        return Err("sbom component metadata does not match signed manifest".to_string());
    }
    let Some((comp_size, comp_256, comp_512)) =
        verified_digests.get(sbom.component.executable.as_str())
    else {
        return Err(format!(
            "sbom component executable {:?} missing from payload",
            sbom.component.executable
        ));
    };
    if sbom.component.size != *comp_size
        || &sbom.component.sha256 != comp_256
        || &sbom.component.sha512 != comp_512
    {
        return Err(format!(
            "sbom component hash mismatch for executable {:?}",
            sbom.component.executable
        ));
    }
    if sbom.files.len() != verified_digests.len() {
        return Err(format!(
            "sbom lists {} files but signed manifest lists {}",
            sbom.files.len(),
            verified_digests.len()
        ));
    }
    let mut seen = BTreeMap::new();
    for entry in &sbom.files {
        if seen.insert(entry.path.as_str(), ()).is_some() {
            return Err(format!("duplicate sbom entry {}", entry.path));
        }
        let Some((expected_size, expected_256, expected_512)) =
            verified_digests.get(entry.path.as_str())
        else {
            return Err(format!("sbom references unknown file {}", entry.path));
        };
        if entry.size != *expected_size {
            return Err(format!("sbom file {} size mismatch", entry.path));
        }
        if &entry.sha256 != expected_256 {
            return Err(format!("sbom file {} sha-256 hash mismatch", entry.path));
        }
        if &entry.sha512 != expected_512 {
            return Err(format!("sbom file {} sha-512 hash mismatch", entry.path));
        }
    }

    Ok(VerifiedManifest {
        manifest,
        public_key: *expected_public_key,
        signature,
        sbom_verified: true,
    })
}

// verifies an ed25519 signed manifest directory on disk completely offline
#[cfg_attr(not(test), allow(dead_code))]
#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn verify_manifest_signature(
    app: &Path,
    expected_public_key: &[u8; 32],
) -> Result<VerifiedManifest, String> {
    let mut entries = BTreeMap::new();
    for (relative, full_path) in app_files(app).map_err(|e| e.to_string())? {
        let bytes =
            read_regular_file_bounded(&full_path, super::MAX_BUNDLE_TOTAL_BYTES, "bundle file")?;
        entries.insert(relative, bytes);
    }
    verify_manifest_signature_entries(&entries, expected_public_key)
}

pub(super) fn parse_source_date_epoch(raw: Option<&str>) -> Result<Option<u64>, String> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let parsed = value
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("invalid SOURCE_DATE_EPOCH value {value:?}"))?;
    Ok(Some(parsed))
}

pub(super) fn detached_signature_path(artifact: &Path) -> PathBuf {
    let mut name = artifact.as_os_str().to_os_string();
    name.push(".sig");
    PathBuf::from(name)
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn sign_artifact_detached(
    artifact_path: &Path,
    identifier: &str,
    app_version: &str,
    source_date_epoch: Option<u64>,
    seed: &[u8; 32],
) -> Result<(PathBuf, DetachedSignatureEnvelope), String> {
    let bytes = read_regular_file_bounded(artifact_path, MAX_ARTIFACT_BYTES, "bundle artifact")?;
    let artifact_name = artifact_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            format!(
                "artifact path {} must end in a valid utf-8 filename",
                artifact_path.display()
            )
        })?;
    let (envelope, json) = sign_artifact_bytes_with_meta(
        artifact_name,
        &bytes,
        identifier,
        app_version,
        std::env::consts::OS,
        std::env::consts::ARCH,
        source_date_epoch,
        seed,
    )?;
    let sig_path = detached_signature_path(artifact_path);
    std::fs::write(&sig_path, &json).map_err(|e| {
        format!(
            "cannot write detached signature {}: {e}",
            sig_path.display()
        )
    })?;
    Ok((sig_path, envelope))
}

pub(super) fn extract_detached_public_key(sig_bytes: &[u8]) -> Result<[u8; 32], String> {
    if sig_bytes.len() as u64 > MAX_SIGNATURE_BYTES {
        return Err("detached signature envelope exceeds size limit".to_string());
    }
    let envelope: DetachedSignatureEnvelope = serde_json::from_slice(sig_bytes)
        .map_err(|e| format!("invalid detached signature json: {e}"))?;
    extract_detached_envelope_public_key(&envelope)
}

#[cfg_attr(not(test), allow(dead_code))]
#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn verify_artifact_signature(
    artifact_path: &Path,
    sig_path: &Path,
    expected_public_key: &[u8; 32],
) -> Result<VerifiedDetachedSignature, String> {
    let artifact_bytes =
        read_regular_file_bounded(artifact_path, MAX_ARTIFACT_BYTES, "bundle artifact")?;
    let sig_bytes = read_regular_file_bounded(sig_path, MAX_SIGNATURE_BYTES, "detached signature")?;
    let artifact_name = artifact_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            format!(
                "artifact path {} must end in a valid utf-8 filename",
                artifact_path.display()
            )
        })?;
    verify_artifact_signature_bytes(
        Some(artifact_name),
        &artifact_bytes,
        &sig_bytes,
        expected_public_key,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_detached_sig_tamper_matrix(
        payload: &[u8],
        sig_json: &[u8],
        envelope: &DetachedSignatureEnvelope,
        pub_key: &[u8; 32],
    ) {
        // single bit flip or length change in artifact fails
        let mut flipped_body = payload.to_vec();
        flipped_body[0] ^= 0x01;
        assert!(
            verify_artifact_signature_bytes(
                Some("demo_1.0.0.bin"),
                &flipped_body,
                sig_json,
                pub_key
            )
            .is_err()
        );
        let mut extended = payload.to_vec();
        extended.push(0);
        assert!(
            verify_artifact_signature_bytes(Some("demo_1.0.0.bin"), &extended, sig_json, pub_key)
                .is_err()
        );

        // mismatched expected artifact filename fails
        assert!(
            verify_artifact_signature_bytes(Some("other.bin"), payload, sig_json, pub_key).is_err()
        );

        // wrong trusted public key fails
        let wrong_pk = ed25519_public_key(&[0xab; 32]);
        assert!(
            verify_artifact_signature_bytes(Some("demo_1.0.0.bin"), payload, sig_json, &wrong_pk)
                .is_err()
        );

        // altering any bound metadata field inside the envelope fails
        let mut bad_ver = envelope.clone();
        bad_ver.app_version = "9.9.9".into();
        assert!(verify_detached_envelope(None, payload, bad_ver, pub_key).is_err());

        let mut bad_id = envelope.clone();
        bad_id.identifier = "dev.evil.app".into();
        assert!(verify_detached_envelope(None, payload, bad_id, pub_key).is_err());

        let mut bad_epoch = envelope.clone();
        bad_epoch.source_date_epoch = Some(1_700_000_001);
        assert!(verify_detached_envelope(None, payload, bad_epoch, pub_key).is_err());

        let mut bad_os = envelope.clone();
        bad_os.target_os = "freebsd".into();
        assert!(verify_detached_envelope(None, payload, bad_os, pub_key).is_err());

        let mut bad_arch = envelope.clone();
        bad_arch.target_arch = "riscv64".into();
        assert!(verify_detached_envelope(None, payload, bad_arch, pub_key).is_err());

        let mut bad_alg = envelope.clone();
        bad_alg.algorithm = "rsa-sha256".into();
        assert!(verify_detached_envelope(None, payload, bad_alg, pub_key).is_err());

        let mut bad_key_id = envelope.clone();
        bad_key_id.key_id = "0".repeat(64);
        assert!(verify_detached_envelope(None, payload, bad_key_id, pub_key).is_err());

        assert_eq!(envelope.key_id, ed25519_key_id(pub_key));

        // unknown injected json field and oversized signature envelope fail
        let injected =
            String::from_utf8(sig_json.to_vec())
                .unwrap()
                .replacen('{', "{\"extra\":1,", 1);
        assert!(
            verify_artifact_signature_bytes(
                Some("demo_1.0.0.bin"),
                payload,
                injected.as_bytes(),
                pub_key
            )
            .is_err()
        );
        let huge = vec![b' '; (MAX_SIGNATURE_BYTES as usize) + 1];
        assert!(verify_artifact_signature_bytes(None, payload, &huge, pub_key).is_err());
    }

    #[test]
    fn detached_artifact_signatures_are_deterministic_and_reject_metadata_or_body_tampering() {
        let seed = [0x33u8; 32];
        let pub_key = ed25519_public_key(&seed);
        let payload = b"CERI_DETACHED_ARTIFACT_PAYLOAD_V1";
        let (env1, json1) = sign_artifact_bytes_with_meta(
            "demo_1.0.0.bin",
            payload,
            "dev.ceri.demo",
            "1.0.0",
            "linux",
            "x86_64",
            Some(1_700_000_000),
            &seed,
        )
        .expect("sign detached 1");
        let (env2, json2) = sign_artifact_bytes_with_meta(
            "demo_1.0.0.bin",
            payload,
            "dev.ceri.demo",
            "1.0.0",
            "linux",
            "x86_64",
            Some(1_700_000_000),
            &seed,
        )
        .expect("sign detached 2");
        assert_eq!(env1, env2);
        assert_eq!(json1, json2);

        let verified =
            verify_artifact_signature_bytes(Some("demo_1.0.0.bin"), payload, &json1, &pub_key)
                .expect("detached sig verifies");
        assert_eq!(verified.envelope, env1);
        assert_detached_sig_tamper_matrix(payload, &json1, &env1, &pub_key);

        // reject path separators or control characters in artifact metadata
        assert!(
            sign_artifact_bytes_with_meta(
                "../escape.bin",
                payload,
                "dev.ceri.demo",
                "1.0.0",
                "linux",
                "x86_64",
                None,
                &seed,
            )
            .is_err()
        );
        assert_eq!(parse_source_date_epoch(None).unwrap(), None);
        assert_eq!(
            parse_source_date_epoch(Some(" 1700000000 ")).unwrap(),
            Some(1_700_000_000)
        );
        assert!(parse_source_date_epoch(Some("bad")).is_err());

        // on-disk detached .sig roundtrip and tamper rejection
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("ceri-detached-sig-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let artifact = dir.join("demo_1.0.0.bin");
        std::fs::write(&artifact, payload).unwrap();
        let (sig_path, _) = sign_artifact_detached(
            &artifact,
            "dev.ceri.demo",
            "1.0.0",
            Some(1_700_000_000),
            &seed,
        )
        .expect("write detached .sig");
        assert_eq!(sig_path, detached_signature_path(&artifact));
        assert!(verify_artifact_signature(&artifact, &sig_path, &pub_key).is_ok());

        std::fs::write(&artifact, b"CERI_DETACHED_ARTIFACT_PAYLOAD_V2").unwrap();
        assert!(verify_artifact_signature(&artifact, &sig_path, &pub_key).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
