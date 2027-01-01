// the folder each origin's storage has under the browser's own: named by a hash of the whole
// origin, as a site can choose a host name that a shorter or a weaker one would mix up

use crate::disk;
use crate::script::StorageData;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

// holds the origin a folder belongs to, in full
const OWNER: &str = "origin";
const READABLE: usize = 40;

// characters any file system takes
fn readable(origin: &str) -> String {
    let plain = |c: char| match c {
        '.' | '-' => c,
        _ if c.is_ascii_alphanumeric() => c,
        _ => '_',
    };
    origin.chars().map(plain).take(READABLE).collect()
}

fn name(origin: &str) -> String {
    let hash = crate::csp::sha256(origin.as_bytes());
    let hash: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{}_{hash}", readable(origin))
}

// what the folder was called before, by a hash that others can be made to share
fn former_name(origin: &str) -> String {
    let hash = origin
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{}_{hash:016x}", readable(origin))
}

/// what an origin's folder is called, and was before
pub fn storage_folder_names(origin: &str) -> [String; 2] {
    [name(origin), former_name(origin)]
}

// what the pages and workers of an origin keep
pub(crate) fn storage(root: &Path, origin: &str) -> StorageData {
    open(&root.join("origins"), origin)
        .and_then(StorageData::load_from_directory)
        .unwrap_or_else(|_| StorageData::new())
}

// makes the folder or finds it, and refuses one that says it is another origin's
fn open(all: &Path, origin: &str) -> io::Result<PathBuf> {
    let folder = all.join(name(origin));
    let former = all.join(former_name(origin));
    if disk::is_dir(&former) && !disk::is_dir(&folder) {
        disk::rename(&former, &folder)?;
    }
    disk::create_dir_all(&folder)?;
    let owner = folder.join(OWNER);
    match disk::read(&owner) {
        Ok(held) if held == origin.as_bytes() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the storage folder is another origin's",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            disk::write(&owner, origin.as_bytes())?
        }
        Err(error) => return Err(error),
    }
    Ok(folder)
}

/// the origin a storage folder belongs to, with the site it was framed by after a ^, or none for
/// a folder that does not say
pub fn stored_origin(folder: &Path) -> Option<String> {
    fs::read_to_string(folder.join(OWNER)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("ceri-origins-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // two hosts the former names could not tell apart, had the hash been worked on
    #[test]
    fn a_folder_goes_to_the_origin_it_was_made_for_alone() {
        let all = Folder::new("owner");
        let victim = "https://my-bucket-name.s3.eu-central-1.amazonaws.com";
        let attacker = "https://my-bucket-name.s3.eu-central-1.a7k.evil.example";
        assert_eq!(readable(victim), readable(attacker));
        let held = open(&all.0, victim).unwrap();
        fs::write(held.join("storage.bin"), "secret").unwrap();
        assert_ne!(open(&all.0, attacker).unwrap(), held);
        assert_eq!(stored_origin(&held).as_deref(), Some(victim));
        // even one that came to be named alike stays shut
        fs::write(held.join(OWNER), attacker).unwrap();
        assert!(open(&all.0, victim).is_err());
    }

    #[test]
    fn a_former_folder_moves_over_once() {
        let all = Folder::new("former");
        for origin in [
            "https://example.com:8443",
            "https://my-bucket-name.s3.eu-central-1.amazonaws.com",
        ] {
            let former = all.0.join(former_name(origin));
            let make = |text: &str| {
                fs::create_dir(&former).unwrap();
                fs::write(former.join("storage.bin"), text).unwrap();
            };
            make("kept");
            let read = || fs::read_to_string(open(&all.0, origin).unwrap().join("storage.bin"));
            assert_eq!(read().unwrap(), "kept");
            assert!(!former.exists());
            make("late");
            assert_eq!(read().unwrap(), "kept");
        }
    }
}
