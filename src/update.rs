// finds, checks and installs a newer signed build of the app

use crate::signature::{DetachedSignatureEnvelope, MAX_SIGNATURE_BYTES, verify_detached_envelope};
use ceri_engine::ExternalRequest;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

// reads the detached signature the bundler writes beside a signed setup or package, which
// names the version it was built from, and takes the build only when the app's own key signed
// exactly the bytes that were downloaded
pub struct Updater {
    identifier: String,
    version: String,
    signature_url: String,
    public_key: [u8; 32],
}

// a newer build, checked and waiting on disk
#[derive(Debug)]
pub struct Update {
    version: String,
    path: PathBuf,
}

impl Updater {
    // the app's identifier and running version, the https address of the newest build's .sig
    // file, with the build itself beside it under the same name less .sig, and the public
    // half of the bundler's signing key as 64 hex characters
    pub fn new(
        identifier: impl Into<String>,
        version: impl Into<String>,
        signature_url: impl Into<String>,
        public_key: &str,
    ) -> Result<Self, String> {
        let signature_url = signature_url.into();
        if !signature_url.starts_with("https://") || !signature_url.ends_with(".sig") {
            return Err(format!(
                "the update address {signature_url} must be an https address ending in .sig"
            ));
        }
        let version = version.into();
        parse_version(&version)?;
        Ok(Self {
            identifier: identifier.into(),
            version,
            signature_url,
            public_key: crate::signature::hex_decode::<32>(public_key.trim())?,
        })
    }

    // asks the address for a newer build and downloads and checks it, none when the app is
    // up to date; it waits on the network, so call it off the engine thread
    pub fn check(&self) -> Result<Option<Update>, String> {
        let signature = download(&self.signature_url, MAX_SIGNATURE_BYTES)?;
        let Some(envelope) = self.newer(&signature)? else {
            return Ok(None);
        };
        let artifact_url = self.signature_url.trim_end_matches(".sig");
        let artifact = download(artifact_url, envelope.size)?;
        let folder = crate::launch::profile_path(&self.identifier)?.join("updates");
        self.stage(envelope, &artifact, &folder).map(Some)
    }

    // the signature's own account of the build, when it is for this app on this kind of
    // machine and newer than the one running; nothing here is trusted until stage has
    // checked the signature over the same fields
    fn newer(&self, signature: &[u8]) -> Result<Option<DetachedSignatureEnvelope>, String> {
        if signature.len() as u64 > MAX_SIGNATURE_BYTES {
            return Err("the update signature is too large".to_string());
        }
        let envelope: DetachedSignatureEnvelope = serde_json::from_slice(signature)
            .map_err(|error| format!("the update signature is not readable: {error}"))?;
        if envelope.identifier != self.identifier {
            return Err(format!(
                "the update is for {}, not {}",
                envelope.identifier, self.identifier
            ));
        }
        if envelope.target_os != std::env::consts::OS
            || envelope.target_arch != std::env::consts::ARCH
        {
            return Err(format!(
                "the update is built for {} {}",
                envelope.target_os, envelope.target_arch
            ));
        }
        let expected_name = self
            .signature_url
            .trim_end_matches(".sig")
            .rsplit('/')
            .next()
            .unwrap_or_default();
        if envelope.artifact != expected_name {
            return Err(format!(
                "the update signature is for {}, not {expected_name}",
                envelope.artifact
            ));
        }
        let newer = parse_version(&envelope.app_version)? > parse_version(&self.version)?;
        Ok(newer.then_some(envelope))
    }

    // checks the build against the signature and the app's key, then writes it where
    // install finds it; a build that fails leaves nothing behind
    fn stage(
        &self,
        envelope: DetachedSignatureEnvelope,
        artifact: &[u8],
        folder: &Path,
    ) -> Result<Update, String> {
        let name = envelope.artifact.clone();
        let verified = verify_detached_envelope(Some(&name), artifact, envelope, &self.public_key)
            .map_err(|error| format!("the update was refused: {error}"))?;
        let _ = std::fs::remove_dir_all(folder);
        std::fs::create_dir_all(folder)
            .map_err(|error| format!("cannot create {}: {error}", folder.display()))?;
        let path = folder.join(&name);
        std::fs::write(&path, artifact)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        Ok(Update {
            version: verified.envelope.app_version,
            path,
        })
    }
}

impl Update {
    pub fn version(&self) -> &str {
        &self.version
    }

    // the checked setup or package on disk
    pub fn path(&self) -> &Path {
        &self.path
    }

    // runs the setup without its windows and waits for it; the files of the running app are
    // replaced under it, so the new version is what starts next
    #[cfg(target_os = "windows")]
    pub fn install(&self) -> Result<(), String> {
        let status = std::process::Command::new(&self.path)
            .arg("/S")
            .status()
            .map_err(|error| format!("cannot run {}: {error}", self.path.display()))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("the setup ended with {status}"))
        }
    }

    // a package is installed by the system's package manager, which asks for the right to
    #[cfg(not(target_os = "windows"))]
    pub fn install(&self) -> Result<(), String> {
        let path = self.path.display();
        Err(match cfg!(target_os = "macos") {
            true => format!("unpack {path} over the installed app"),
            false => format!("install {path} with the system's package manager"),
        })
    }
}

fn download(url: &str, most: u64) -> Result<Vec<u8>, String> {
    let request = ExternalRequest::new(url, "GET", BTreeMap::new(), Vec::new())
        .map_err(|error| error.to_string())?;
    let response = crate::http::request(&request).map_err(|error| error.to_string())?;
    if response.status() != 200 {
        return Err(format!("{url} answered {}", response.status()));
    }
    if response.body().len() as u64 > most {
        return Err(format!("{url} is larger than it was signed as"));
    }
    Ok(response.body().to_vec())
}

// dotted numbers only, so that newer has one meaning
fn parse_version(version: &str) -> Result<Vec<u64>, String> {
    let mut numbers = version
        .split('.')
        .map(|part| part.parse::<u64>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| format!("the version {version:?} is not numbers joined by dots"))?;
    // 1.4 and 1.4.0 are one version
    while numbers.last() == Some(&0) {
        numbers.pop();
    }
    Ok(numbers)
}

#[cfg(test)]
mod tests {
    use super::{Updater, parse_version};
    use crate::signature::{ed25519_public_key, hex_encode, sign_artifact_bytes_with_meta};

    const SEED: [u8; 32] = [7; 32];
    const BUILD: &[u8] = b"the next build";

    fn updater(key: &[u8; 32]) -> Updater {
        Updater::new(
            "Notes",
            "1.4.0",
            "https://updates.example.test/notes/Notes-setup.exe.sig",
            &hex_encode(key),
        )
        .expect("the updater should build")
    }

    fn signature(identifier: &str, version: &str, os: &str, seed: &[u8; 32]) -> Vec<u8> {
        sign_artifact_bytes_with_meta(
            "Notes-setup.exe",
            BUILD,
            identifier,
            version,
            os,
            std::env::consts::ARCH,
            None,
            seed,
        )
        .expect("the build should sign")
        .1
    }

    fn folder(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("ceri-update-{name}-{}", std::process::id()))
    }

    #[test]
    fn a_newer_signed_build_is_staged_and_anything_else_is_not() {
        let os = std::env::consts::OS;
        let updater = updater(&ed25519_public_key(&SEED));

        let envelope = updater
            .newer(&signature("Notes", "1.10.0", os, &SEED))
            .expect("the signature should read")
            .expect("1.10.0 is newer than 1.4.0");
        let staged = folder("good");
        let update = updater
            .stage(envelope.clone(), BUILD, &staged)
            .expect("a build its key signed is taken");
        assert_eq!(update.version(), "1.10.0");
        assert_eq!(std::fs::read(update.path()).expect("staged"), BUILD);
        std::fs::remove_dir_all(&staged).expect("clean up");

        for same_or_older in ["1.4.0", "1.4", "1.4.0.0", "1.3.9", "0.9"] {
            assert!(
                updater
                    .newer(&signature("Notes", same_or_older, os, &SEED))
                    .expect("the signature should read")
                    .is_none(),
                "{same_or_older}"
            );
        }
        assert!(
            updater
                .newer(&signature("Other", "2.0.0", os, &SEED))
                .is_err()
        );
        assert!(
            updater
                .newer(&signature("Notes", "2.0.0", "plan9", &SEED))
                .is_err()
        );
        assert!(
            updater
                .newer(&signature("Notes", "2.0.0-beta", os, &SEED))
                .is_err()
        );
        assert!(updater.newer(b"not json").is_err());

        // one changed byte, a claimed version the key never signed, and a stranger's key
        let refused = folder("refused");
        assert!(
            updater
                .stage(envelope.clone(), b"the next buil!", &refused)
                .is_err()
        );
        let mut relabeled = envelope.clone();
        relabeled.app_version = "9.0.0".to_string();
        assert!(updater.stage(relabeled, BUILD, &refused).is_err());
        let stranger = updater
            .newer(&signature("Notes", "2.0.0", os, &[9; 32]))
            .expect("the signature should read")
            .expect("it claims to be newer");
        assert!(updater.stage(stranger, BUILD, &refused).is_err());
        assert!(!refused.exists());
    }

    #[test]
    fn an_updater_needs_https_a_sig_address_and_a_numbered_version() {
        let key = hex_encode(&ed25519_public_key(&SEED));
        let build = |version: &str, url: &str, key: &str| Updater::new("Notes", version, url, key);
        assert!(build("1.0", "https://u.example.test/a.exe.sig", &key).is_ok());
        assert!(build("1.0", "http://u.example.test/a.exe.sig", &key).is_err());
        assert!(build("1.0", "https://u.example.test/a.exe", &key).is_err());
        assert!(build("one", "https://u.example.test/a.exe.sig", &key).is_err());
        assert!(build("1.0", "https://u.example.test/a.exe.sig", "abcd").is_err());
        assert!(parse_version("1.10") > parse_version("1.9"));
    }
}
