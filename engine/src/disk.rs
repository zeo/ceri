// the files that pages keep their storage in. a process without rights to the disk is lent
// them by its host, which opens each one and hands it over; anywhere else this is std::fs
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileOpening {
    pub read: bool,
    pub write: bool,
    pub append: bool,
    // makes the file, or empties the one that is there
    pub create: bool,
    // makes the file, and fails when there is one
    pub create_new: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStatus {
    pub directory: bool,
    pub length: u64,
    pub modified: Option<SystemTime>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Removal {
    File,
    EmptyDirectory,
    Directory,
}

// the folder a host lends, by paths inside of it
pub trait LentStorage: Send + Sync {
    fn open(&self, path: &Path, opening: FileOpening) -> io::Result<File>;
    fn status(&self, path: &Path) -> io::Result<FileStatus>;
    fn list(&self, path: &Path) -> io::Result<Vec<(String, FileStatus)>>;
    fn make_directory(&self, path: &Path, with_parents: bool) -> io::Result<()>;
    fn remove(&self, path: &Path, what: Removal) -> io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
}

static LENT: OnceLock<(PathBuf, Box<dyn LentStorage>)> = OnceLock::new();

// has everything under a path, which need not exist, go to the host; once for the process
pub fn lend_storage(root: PathBuf, storage: Box<dyn LentStorage>) {
    let _ = LENT.set((root, storage));
}

fn lent(path: &Path) -> Option<(&'static dyn LentStorage, &Path)> {
    let (root, storage) = LENT.get()?;
    Some((&**storage, path.strip_prefix(root).ok()?))
}

#[derive(Clone, Debug)]
pub(crate) struct Metadata {
    status: FileStatus,
    symlink: bool,
    readonly: bool,
}

impl From<FileStatus> for Metadata {
    fn from(status: FileStatus) -> Self {
        Self {
            status,
            symlink: false,
            readonly: false,
        }
    }
}

impl From<fs::Metadata> for Metadata {
    fn from(found: fs::Metadata) -> Self {
        Self {
            symlink: found.is_symlink(),
            readonly: found.permissions().readonly(),
            status: FileStatus {
                directory: found.is_dir(),
                length: found.len(),
                modified: found.modified().ok(),
            },
        }
    }
}

impl Metadata {
    pub(crate) fn is_dir(&self) -> bool {
        self.status.directory
    }

    pub(crate) fn is_file(&self) -> bool {
        !self.status.directory && !self.symlink
    }

    pub(crate) fn len(&self) -> u64 {
        self.status.length
    }

    pub(crate) fn readonly(&self) -> bool {
        self.readonly
    }

    pub(crate) fn modified(&self) -> Option<SystemTime> {
        self.status.modified
    }
}

pub(crate) struct DirEntry {
    pub(crate) path: PathBuf,
    // none for a name that is not unicode
    pub(crate) name: Option<String>,
    pub(crate) metadata: Metadata,
}

pub(crate) fn open(path: &Path, opening: FileOpening) -> io::Result<File> {
    if let Some((storage, path)) = lent(path) {
        return storage.open(path, opening);
    }
    fs::OpenOptions::new()
        .read(opening.read)
        .write(opening.write)
        .append(opening.append)
        .create(opening.create)
        .truncate(opening.create)
        .create_new(opening.create_new)
        .open(path)
}

// keeps others who ask for the same until the file it gives is dropped, in this process and in
// all that share the folder
pub(crate) fn hold(path: &Path) -> Option<File> {
    create_dir_all(path.parent()?).ok()?;
    let opening = FileOpening {
        write: true,
        create: true,
        ..FileOpening::default()
    };
    let file = open(path, opening).ok()?;
    file.lock().ok()?;
    Some(file)
}

pub(crate) fn read(path: &Path) -> io::Result<Vec<u8>> {
    let Some((storage, inner)) = lent(path) else {
        return fs::read(path);
    };
    let opening = FileOpening {
        read: true,
        ..FileOpening::default()
    };
    let mut file = storage.open(inner, opening)?;
    let mut bytes = Vec::with_capacity(file.metadata().map_or(0, |found| found.len() as usize));
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let opening = FileOpening {
        write: true,
        create: true,
        ..FileOpening::default()
    };
    open(path, opening)?.write_all(bytes)
}

pub(crate) fn metadata(path: &Path) -> io::Result<Metadata> {
    match lent(path) {
        Some((storage, path)) => storage.status(path).map(Metadata::from),
        None => fs::metadata(path).map(Metadata::from),
    }
}

pub(crate) fn symlink_metadata(path: &Path) -> io::Result<Metadata> {
    match lent(path) {
        Some((storage, path)) => storage.status(path).map(Metadata::from),
        None => fs::symlink_metadata(path).map(Metadata::from),
    }
}

pub(crate) fn is_dir(path: &Path) -> bool {
    metadata(path).is_ok_and(|found| found.is_dir())
}

pub(crate) fn read_dir(path: &Path) -> io::Result<Vec<DirEntry>> {
    if let Some((storage, inner)) = lent(path) {
        let entries = storage.list(inner)?.into_iter();
        return Ok(entries
            .map(|(name, status)| DirEntry {
                path: path.join(&name),
                name: Some(name),
                metadata: status.into(),
            })
            .collect());
    }
    fs::read_dir(path)?
        .map(|entry| {
            let entry = entry?;
            Ok(DirEntry {
                path: entry.path(),
                name: entry.file_name().into_string().ok(),
                metadata: fs::symlink_metadata(entry.path())?.into(),
            })
        })
        .collect()
}

pub(crate) fn create_dir_all(path: &Path) -> io::Result<()> {
    match lent(path) {
        Some((storage, path)) => storage.make_directory(path, true),
        None => fs::create_dir_all(path),
    }
}

pub(crate) fn create_dir(path: &Path) -> io::Result<()> {
    match lent(path) {
        Some((storage, path)) => storage.make_directory(path, false),
        None => fs::create_dir(path),
    }
}

pub(crate) fn remove(path: &Path, what: Removal) -> io::Result<()> {
    match (lent(path), what) {
        (Some((storage, path)), _) => storage.remove(path, what),
        (None, Removal::File) => fs::remove_file(path),
        (None, Removal::EmptyDirectory) => fs::remove_dir(path),
        (None, Removal::Directory) => fs::remove_dir_all(path),
    }
}

pub(crate) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    match (lent(from), lent(to)) {
        (Some((storage, from)), Some((_, to))) => storage.rename(from, to),
        _ => fs::rename(from, to),
    }
}

// a path with the links in it followed, of which a lent one has none. windows tells a process in
// an app container no final name unless it may read every folder above, so there the path stands
// as it was given
pub(crate) fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    if lent(path).is_some() {
        return Ok(path.to_path_buf());
    }
    match fs::canonicalize(path) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => std::path::absolute(path),
        resolved => resolved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppUrl, Browser, NavigationError, Resource, ResourceBundle, ResourceProvider};
    use std::rc::Rc;

    // keeps what it is asked for in a folder that the engine is not told of
    struct Elsewhere(PathBuf);

    impl LentStorage for Elsewhere {
        fn open(&self, path: &Path, opening: FileOpening) -> io::Result<File> {
            super::open(&self.0.join(path), opening)
        }

        fn status(&self, path: &Path) -> io::Result<FileStatus> {
            super::metadata(&self.0.join(path)).map(|found| found.status)
        }

        fn list(&self, path: &Path) -> io::Result<Vec<(String, FileStatus)>> {
            let entries = super::read_dir(&self.0.join(path))?.into_iter();
            Ok(entries
                .filter_map(|entry| Some((entry.name?, entry.metadata.status)))
                .collect())
        }

        fn make_directory(&self, path: &Path, with_parents: bool) -> io::Result<()> {
            match with_parents {
                true => super::create_dir_all(&self.0.join(path)),
                false => super::create_dir(&self.0.join(path)),
            }
        }

        fn remove(&self, path: &Path, what: Removal) -> io::Result<()> {
            super::remove(&self.0.join(path), what)
        }

        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            super::rename(&self.0.join(from), &self.0.join(to))
        }
    }

    struct Page;

    impl ResourceProvider for Page {
        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(Some(Resource::new("text/html", "<p>page</p>")))
        }
    }

    #[test]
    fn storage_that_is_lent_is_kept_where_the_host_keeps_it() {
        let kept = std::env::temp_dir().join(format!("ceri-lent-{}", std::process::id()));
        fs::create_dir_all(&kept).unwrap();
        // no path of this machine
        let root = std::env::temp_dir().join("ceri-lent-nowhere");
        lend_storage(root.clone(), Box::new(Elsewhere(kept.clone())));
        let run = |source: &str| {
            let mut browser =
                Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Page))
                    .with_web_mode(true)
                    .with_lent_storage(&root);
            browser.navigate("https://shop.test/").unwrap();
            let said = browser.evaluate_script(source).unwrap();
            for _ in 0..20 {
                browser.advance_time(10).unwrap();
            }
            let later = browser.evaluate_script("String(window.later)").unwrap();
            browser.close_page().unwrap();
            (said, later)
        };
        run("localStorage.cart = 'full';
            const asked = indexedDB.open('shop', 1);
            asked.onupgradeneeded = () => asked.result.createObjectStore('items').put('shoe', 1);
            caches.open('v1').then(cache => cache.put('/a', new Response('cached')))");
        let (cart, later) = run("const asked = indexedDB.open('shop', 1);
            asked.onsuccess = () => {
                const read = asked.result.transaction('items').objectStore('items').get(1);
                read.onsuccess = () => caches.match('/a').then(found => found.text())
                    .then(text => window.later = read.result + ' ' + text);
            };
            localStorage.cart");
        assert_eq!((cart.as_str(), later.as_str()), ("full", "shoe cached"));
        assert!(!root.exists());
        assert_eq!(fs::read_dir(kept.join("origins")).unwrap().count(), 1);
        fs::remove_dir_all(kept).unwrap();
    }
}
