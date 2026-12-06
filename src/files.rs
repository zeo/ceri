use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

#[derive(Clone)]
struct ScopeEntry {
    raw: PathBuf,
    // pinned canonical directory at grant time when the folder already exists
    canonical: Option<PathBuf>,
}

// the folders whose files pages may load through files URLs, which carry the file's absolute
// path: /D/Videos/a.mp4 for D:\Videos\a.mp4, /UNC/server/share/a.mp4 for a share, and the path
// itself elsewhere
#[derive(Clone, Default)]
pub struct FileScope {
    folders: Arc<RwLock<Vec<ScopeEntry>>>,
}

impl FileScope {
    // the folder and everything under it, whether or not it exists yet
    pub fn allow(&self, folder: impl Into<PathBuf>) -> Result<(), String> {
        let folder = folder.into();
        if !folder.is_absolute()
            || folder
                .components()
                .any(|component| matches!(component, Component::ParentDir))
            || path_has_control_bytes(&folder)
        {
            return Err(format!(
                "a file scope needs a clean absolute folder, not {}",
                folder.display()
            ));
        }
        let canonical = folder.canonicalize().ok();
        let mut folders = self.folders.write().unwrap_or_else(PoisonError::into_inner);
        let duplicate = folders.iter().any(|entry| {
            entry.raw == folder
                || canonical
                    .as_ref()
                    .is_some_and(|canon| entry.canonical.as_ref() == Some(canon))
        });
        if !duplicate {
            folders.push(ScopeEntry {
                raw: folder,
                canonical,
            });
        }
        Ok(())
    }

    pub fn revoke(&self, folder: &Path) {
        let target_canonical = folder.canonicalize().ok();
        self.folders
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|entry| {
                if entry.raw == folder {
                    return false;
                }
                if let Some(canon) = &target_canonical
                    && (entry.canonical.as_ref() == Some(canon)
                        || entry.raw.canonicalize().ok().as_ref() == Some(canon))
                {
                    return false;
                }
                true
            });
    }

    // the file a files URL path names, when it is a file inside an allowed folder
    pub fn resolve(&self, url_path: &str) -> Option<PathBuf> {
        let real = file_path(url_path)?.canonicalize().ok()?;
        let folders = self.folders.read().unwrap_or_else(PoisonError::into_inner);
        // comparing resolved paths keeps links inside a folder from leading out of it
        let inside = folders.iter().any(|entry| {
            entry
                .canonical
                .as_ref()
                .cloned()
                .or_else(|| entry.raw.canonicalize().ok())
                .is_some_and(|folder| real.starts_with(folder))
        });
        (inside && real.is_file()).then_some(real)
    }
}

fn path_has_control_bytes(path: &Path) -> bool {
    path.to_string_lossy()
        .bytes()
        .any(|byte| byte < 0x20 || byte == 0x7f)
}

fn is_unsafe_segment(segment: &str) -> bool {
    if segment.is_empty()
        || segment == "."
        || segment == ".."
        || segment.contains('\\')
        || segment.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
    {
        return true;
    }
    if cfg!(windows) {
        // reject alternate data streams, reserved device names, wildcards, and trailing dots or spaces
        if segment.contains(':')
            || segment.ends_with('.')
            || segment.ends_with(' ')
            || segment
                .bytes()
                .any(|byte| matches!(byte, b'<' | b'>' | b'"' | b'|' | b'?' | b'*'))
            || crate::assets::is_windows_device_name(segment)
        {
            return true;
        }
    }
    false
}

fn file_path(url_path: &str) -> Option<PathBuf> {
    let mut segments = url_path.strip_prefix('/')?.split('/');
    let mut path = root(&mut segments)?;
    for segment in segments {
        if is_unsafe_segment(segment) {
            return None;
        }
        path.push(segment);
    }
    Some(path)
}

#[cfg(windows)]
fn root<'a>(segments: &mut impl Iterator<Item = &'a str>) -> Option<PathBuf> {
    match segments.next()? {
        "UNC" => {
            let (server, share) = (segments.next()?, segments.next()?);
            let usable = |part: &str| {
                !is_unsafe_segment(part)
                    && !part.contains(['@', '/', ' '])
                    && !part.starts_with('.')
            };
            (usable(server) && usable(share))
                .then(|| PathBuf::from(format!(r"\\{server}\{share}\")))
        }
        drive if drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic() => {
            Some(PathBuf::from(format!(r"{drive}:\")))
        }
        _ => None,
    }
}

#[cfg(not(windows))]
fn root<'a>(_segments: &mut impl Iterator<Item = &'a str>) -> Option<PathBuf> {
    Some(PathBuf::from("/"))
}

#[cfg(test)]
mod tests {
    use super::FileScope;
    use ceri_engine::AppUrl;
    use std::fs;
    use std::path::Path;

    // what the sdk's fileSrc builds from a path
    fn file_src(path: &Path) -> String {
        let text = path.to_str().expect("a unicode path");
        let (prefix, rest) = match text.as_bytes() {
            [drive, b':', b'\\', ..] => (vec![(*drive as char).to_string()], &text[3..]),
            _ => (Vec::new(), text.trim_start_matches('/')),
        };
        let parts = prefix
            .into_iter()
            .chain(rest.split(['\\', '/']).map(|part| {
                part.bytes()
                    .map(|byte| match byte {
                        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                            (byte as char).to_string()
                        }
                        _ => format!("%{byte:02X}"),
                    })
                    .collect::<String>()
            }))
            .collect::<Vec<_>>();
        format!("https://files.ceri.invalid/{}", parts.join("/"))
    }

    #[test]
    fn serves_files_inside_allowed_folders_and_nothing_outside() {
        let root = std::env::temp_dir().join(format!("ceri-scope-{}", std::process::id()));
        let shots = root.join("shots");
        fs::create_dir_all(shots.join("2026 11")).expect("allowed folder");
        let file = shots.join("2026 11").join("a#1 é.png");
        fs::write(&file, b"png").expect("allowed file");
        fs::write(root.join("secret.txt"), b"secret").expect("outside file");
        let scope = FileScope::default();
        assert!(scope.allow("relative/folder").is_err());
        scope.allow(&shots).expect("allow");

        let url = AppUrl::parse(&file_src(&file)).expect("the URL parses");
        assert!(url.is_files());
        assert_eq!(
            scope.resolve(url.path()),
            Some(file.canonicalize().unwrap())
        );
        let secret = AppUrl::parse(&file_src(&root.join("secret.txt"))).expect("the URL parses");
        assert_eq!(scope.resolve(secret.path()), None);
        let folder = AppUrl::parse(&file_src(&shots.join("2026 11"))).expect("the URL parses");
        assert_eq!(scope.resolve(folder.path()), None);
        let climb = format!("{}/../../secret.txt", url.path());
        assert_eq!(scope.resolve(&climb), None);

        scope.revoke(&shots);
        assert_eq!(scope.resolve(url.path()), None);
        fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn rejects_control_bytes_parent_traversal_device_names_and_canonical_revoke() {
        let root = std::env::temp_dir().join(format!("ceri-scope-adv-{}", std::process::id()));
        let allowed = root.join("allowed");
        let outside = root.join("outside");
        fs::create_dir_all(&allowed).expect("allowed dir");
        fs::create_dir_all(&outside).expect("outside dir");
        let ok_file = allowed.join("clip.mp4");
        fs::write(&ok_file, b"ok").expect("ok file");
        fs::write(outside.join("secret.txt"), b"secret").expect("secret file");

        let scope = FileScope::default();
        assert!(scope.allow(allowed.join("..").join("outside")).is_err());
        assert!(scope.allow(allowed.join("bad\0dir")).is_err());
        scope.allow(&allowed).expect("allow");

        // control bytes and unsafe segments never resolve
        assert_eq!(scope.resolve("/C/allowed/a\0b.mp4"), None);
        assert_eq!(scope.resolve("/C/allowed/a\nb.mp4"), None);
        assert_eq!(super::file_path("/C/allowed/a\0b"), None);
        #[cfg(windows)]
        {
            assert_eq!(super::file_path("/C/allowed/CON .txt"), None);
            assert_eq!(super::file_path("/C/allowed/NUL.html"), None);
            assert_eq!(super::file_path("/C/allowed/file.txt "), None);
            assert_eq!(super::file_path("/C/allowed/file.txt."), None);
            assert_eq!(super::file_path("/C/allowed/file:stream"), None);
            assert_eq!(super::file_path("/UNC/srv@bad/share/a.txt"), None);
            assert_eq!(super::file_path("/UNC/srv/CON/a.txt"), None);
        }

        // revoking via canonical path removes the grant even when allowed via raw path
        let url = AppUrl::parse(&file_src(&ok_file)).expect("url");
        assert!(scope.resolve(url.path()).is_some());
        let canon = allowed.canonicalize().expect("canon");
        scope.revoke(&canon);
        assert_eq!(scope.resolve(url.path()), None);

        // unix symlink inside allowed folder pointing outside must never resolve
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            scope.allow(&allowed).expect("re-allow");
            let link = allowed.join("escape.txt");
            symlink(outside.join("secret.txt"), &link).expect("symlink");
            let link_url = AppUrl::parse(&file_src(&link)).expect("link url");
            assert_eq!(scope.resolve(link_url.path()), None);
        }

        fs::remove_dir_all(&root).expect("cleanup");
    }
}
