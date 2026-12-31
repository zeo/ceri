// the files the File System API works with. what lies under a folder of new_folder is held
// in memory and never reaches a disk, for an origin whose files are not to outlast the browser,
// however that ends

use super::filesystem::locked;
use crate::disk::{self, FileOpening, Metadata, Removal};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

// no path a user can pick starts with this, as those are absolute
const HELD: &str = "ceri-held-files";

pub(super) struct Contents {
    bytes: Vec<u8>,
    modified: SystemTime,
}

type HeldFile = Arc<Mutex<Contents>>;

// none for a folder
static NODES: Mutex<BTreeMap<PathBuf, Option<HeldFile>>> = Mutex::new(BTreeMap::new());

pub(super) fn is_held(path: &Path) -> bool {
    path.starts_with(HELD)
}

pub(super) fn new_folder(name: &str) -> io::Result<PathBuf> {
    let path = Path::new(HELD).join(name);
    match locked(&NODES).insert(path.clone(), None) {
        None => Ok(path),
        Some(_) => Err(io::ErrorKind::AlreadyExists.into()),
    }
}

pub(super) struct Found {
    pub(super) folder: bool,
    pub(super) file: bool,
    pub(super) size: u64,
    pub(super) read_only: bool,
    pub(super) modified: Option<SystemTime>,
}

impl Found {
    fn on_disk(metadata: &Metadata) -> Self {
        Self {
            folder: metadata.is_dir(),
            file: metadata.is_file(),
            size: metadata.len(),
            read_only: metadata.readonly(),
            modified: metadata.modified(),
        }
    }

    fn held(node: Option<&HeldFile>) -> Self {
        let contents = node.map(|file| locked(file));
        Self {
            folder: node.is_none(),
            file: node.is_some(),
            size: contents.as_ref().map_or(0, |held| held.bytes.len() as u64),
            read_only: false,
            modified: contents.map(|held| held.modified),
        }
    }
}

pub(super) fn find(path: &Path) -> io::Result<Found> {
    if !is_held(path) {
        return disk::metadata(path).map(|metadata| Found::on_disk(&metadata));
    }
    let nodes = locked(&NODES);
    let node = nodes.get(path).ok_or(io::ErrorKind::NotFound)?;
    Ok(Found::held(node.as_ref()))
}

pub(super) fn is_folder(path: &Path) -> bool {
    find(path).is_ok_and(|found| found.folder)
}

// the names in a folder, none for one that is not unicode, and whether each is a file or a
// folder, or neither
pub(super) fn list(path: &Path) -> io::Result<Vec<(Option<String>, bool, bool)>> {
    if !is_held(path) {
        return Ok((disk::read_dir(path)?.into_iter())
            .map(|entry| {
                (
                    entry.name,
                    entry.metadata.is_file(),
                    entry.metadata.is_dir(),
                )
            })
            .collect());
    }
    let nodes = locked(&NODES);
    match nodes.get(path) {
        None => Err(io::ErrorKind::NotFound.into()),
        Some(Some(_)) => Err(io::ErrorKind::NotADirectory.into()),
        Some(None) => Ok(nodes
            .iter()
            .filter(|(inside, _)| inside.parent() == Some(path))
            .filter_map(|(inside, node)| {
                let name = inside.file_name()?.to_str()?.to_string();
                Some((Some(name), node.is_some(), node.is_none()))
            })
            .collect()),
    }
}

fn add(path: &Path, node: Option<HeldFile>) -> io::Result<()> {
    let mut nodes = locked(&NODES);
    let inside = path.parent().and_then(|parent| nodes.get(parent));
    match inside {
        None => return Err(io::ErrorKind::NotFound.into()),
        Some(Some(_)) => return Err(io::ErrorKind::NotADirectory.into()),
        Some(None) => {}
    }
    if nodes.contains_key(path) {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    nodes.insert(path.to_path_buf(), node);
    Ok(())
}

pub(super) fn create_folder(path: &Path) -> io::Result<()> {
    match is_held(path) {
        true => add(path, None),
        false => disk::create_dir(path),
    }
}

pub(super) fn remove_file(path: &Path) -> io::Result<()> {
    if !is_held(path) {
        return disk::remove(path, Removal::File);
    }
    let mut nodes = locked(&NODES);
    match nodes.get(path) {
        None => Err(io::ErrorKind::NotFound.into()),
        Some(None) => Err(io::ErrorKind::IsADirectory.into()),
        Some(Some(_)) => {
            nodes.remove(path);
            Ok(())
        }
    }
}

pub(super) fn remove_folder(path: &Path, with_contents: bool) -> io::Result<()> {
    if !is_held(path) {
        let what = match with_contents {
            true => Removal::Directory,
            false => Removal::EmptyDirectory,
        };
        return disk::remove(path, what);
    }
    let mut nodes = locked(&NODES);
    match nodes.get(path) {
        None => return Err(io::ErrorKind::NotFound.into()),
        Some(Some(_)) => return Err(io::ErrorKind::NotADirectory.into()),
        Some(None) => {}
    }
    let filled = nodes.keys().any(|inside| inside.parent() == Some(path));
    if filled && !with_contents {
        return Err(io::ErrorKind::DirectoryNotEmpty.into());
    }
    nodes.retain(|inside, _| !inside.starts_with(path));
    Ok(())
}

// puts a file in the place of another or where there was none
pub(super) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    if !is_held(from) && !is_held(to) {
        return disk::rename(from, to);
    }
    let mut nodes = locked(&NODES);
    let parent = to.parent().and_then(|parent| nodes.get(parent));
    if !matches!(parent, Some(None)) {
        return Err(io::ErrorKind::NotFound.into());
    }
    match (nodes.get(from), nodes.get(to)) {
        (None, _) => Err(io::ErrorKind::NotFound.into()),
        (Some(None), _) | (_, Some(None)) => Err(io::ErrorKind::IsADirectory.into()),
        _ => {
            let file = nodes.remove(from).flatten();
            nodes.insert(to.to_path_buf(), file);
            Ok(())
        }
    }
}

// the bytes of a file, or of all in a folder
pub(super) fn size(path: &Path) -> u64 {
    if is_held(path) {
        return (locked(&NODES).iter())
            .filter(|(inside, _)| inside.starts_with(path))
            .map(|(_, node)| Found::held(node.as_ref()).size)
            .sum();
    }
    disk::symlink_metadata(path).map_or(0, |metadata| size_on_disk(path, &metadata))
}

fn size_on_disk(path: &Path, metadata: &Metadata) -> u64 {
    if metadata.is_file() {
        return metadata.len();
    }
    if !metadata.is_dir() {
        return 0;
    }
    (disk::read_dir(path).into_iter().flatten())
        .map(|entry| size_on_disk(&entry.path, &entry.metadata))
        .sum()
}

pub(super) enum File {
    Disk(fs::File),
    Held { file: HeldFile, at: u64 },
}

impl File {
    pub(super) fn open(path: &Path, write: bool) -> io::Result<Self> {
        if !is_held(path) {
            let opening = FileOpening {
                read: true,
                write,
                ..FileOpening::default()
            };
            return disk::open(path, opening).map(Self::Disk);
        }
        match locked(&NODES).get(path) {
            None => Err(io::ErrorKind::NotFound.into()),
            Some(None) => Err(io::ErrorKind::IsADirectory.into()),
            Some(Some(file)) => Ok(Self::Held {
                file: file.clone(),
                at: 0,
            }),
        }
    }

    pub(super) fn create_new(path: &Path) -> io::Result<Self> {
        if !is_held(path) {
            let opening = FileOpening {
                read: true,
                write: true,
                create_new: true,
                ..FileOpening::default()
            };
            return disk::open(path, opening).map(Self::Disk);
        }
        let file = Arc::new(Mutex::new(Contents {
            bytes: Vec::new(),
            modified: SystemTime::now(),
        }));
        add(path, Some(file.clone()))?;
        Ok(Self::Held { file, at: 0 })
    }

    pub(super) fn find(&self) -> io::Result<Found> {
        match self {
            Self::Disk(file) => file.metadata().map(|found| Found::on_disk(&found.into())),
            Self::Held { file, .. } => Ok(Found::held(Some(file))),
        }
    }

    pub(super) fn set_len(&self, size: u64) -> io::Result<()> {
        match self {
            Self::Disk(file) => file.set_len(size),
            Self::Held { file, .. } => {
                let mut held = locked(file);
                held.bytes.resize(size as usize, 0);
                held.modified = SystemTime::now();
                Ok(())
            }
        }
    }

    pub(super) fn sync_all(&self) -> io::Result<()> {
        match self {
            Self::Disk(file) => file.sync_all(),
            Self::Held { .. } => Ok(()),
        }
    }
}

impl Read for File {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Disk(file) => file.read(into),
            Self::Held { file, at } => {
                let held = locked(file);
                let rest = held.bytes.get(*at as usize..).unwrap_or_default();
                let count = rest.len().min(into.len());
                into[..count].copy_from_slice(&rest[..count]);
                *at += count as u64;
                Ok(count)
            }
        }
    }
}

impl Write for File {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Disk(file) => file.write(bytes),
            Self::Held { file, at } => {
                let mut held = locked(file);
                let start = *at as usize;
                let end = start + bytes.len();
                if held.bytes.len() < end && !bytes.is_empty() {
                    held.bytes.resize(end, 0);
                }
                if !bytes.is_empty() {
                    held.bytes[start..end].copy_from_slice(bytes);
                    held.modified = SystemTime::now();
                }
                *at = end as u64;
                Ok(bytes.len())
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Disk(file) => file.flush(),
            Self::Held { .. } => Ok(()),
        }
    }
}

impl Seek for File {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Disk(file) => file.seek(to),
            Self::Held { file, at } => {
                let length = locked(file).bytes.len() as u64;
                let place = match to {
                    SeekFrom::Start(place) => Some(place),
                    SeekFrom::End(by) => length.checked_add_signed(by),
                    SeekFrom::Current(by) => at.checked_add_signed(by),
                };
                *at = place.ok_or(io::ErrorKind::InvalidInput)?;
                Ok(*at)
            }
        }
    }
}
