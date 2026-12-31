// the File System API: a private folder of files for every origin, the open, save and folder
// pickers, and the handles a page reads and writes files through. A page only ever sees names;
// where a file is on disk stays on this side

use super::disk;
use super::object::{
    DataViewRange, JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object,
};
use super::operations::{is_primitive, plain_object};
use super::realm::{Builder, Native};
use super::*;
use crate::navigation::{PathPickerKind, PathPickerRequest, PickerFileType, mime_type_for};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Mutex, MutexGuard, PoisonError};

const MAX_ORIGIN_BYTES: u64 = 10 * 1024 * 1024 * 1024;
// for files that are held in memory
const MAX_HELD_BYTES: u64 = 512 * 1024 * 1024;
// getFile() holds the whole file in memory
const MAX_READ_BYTES: u64 = 512 * 1024 * 1024;
const MAX_NAMES: usize = 256;
const MAX_NAME_BYTES: usize = 1024;
const MAX_PATH_BYTES: usize = 32 * 1024;

#[derive(Debug)]
struct Refusal(&'static str, &'static str);

const NOT_FOUND: Refusal = Refusal(
    "NotFoundError",
    "A requested file or directory could not be found at the time an operation was processed.",
);
const WRONG_KIND: Refusal = Refusal(
    "TypeMismatchError",
    "The path supplied exists, but was not an entry of requested type.",
);
const LOCKED: Refusal = Refusal(
    "NoModificationAllowedError",
    "An attempt was made to modify an object where modifications are not allowed.",
);
const NOT_MODIFIABLE: Refusal = Refusal(
    "InvalidModificationError",
    "The object can not be modified in this way.",
);
const FULL: Refusal = Refusal("QuotaExceededError", "There is no room left for this file.");
const BAD_NAME: Refusal = Refusal("TypeError", "Name is not allowed.");
const HANDLE_BUSY: Refusal = Refusal(
    "NoModificationAllowedError",
    "Access Handles cannot be created if there is another open Access Handle or Writable stream associated with the same file.",
);

impl From<io::Error> for Refusal {
    fn from(error: io::Error) -> Self {
        use io::ErrorKind as Kind;
        match error.kind() {
            Kind::NotFound => NOT_FOUND,
            Kind::PermissionDenied | Kind::ReadOnlyFilesystem => LOCKED,
            Kind::DirectoryNotEmpty => NOT_MODIFIABLE,
            Kind::NotADirectory | Kind::IsADirectory => WRONG_KIND,
            Kind::StorageFull | Kind::QuotaExceeded | Kind::FileTooLarge => FULL,
            _ => Refusal("InvalidStateError", "The file could not be used."),
        }
    }
}

pub(super) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// the folder navigator.storage.getDirectory() gives an origin, shared with its workers
pub(crate) struct OriginFiles {
    temporary: bool,
    state: Mutex<OriginState>,
}

#[derive(Default)]
struct OriginState {
    path: Option<PathBuf>,
    // the bytes in the folder, counted when first asked for
    used: Option<u64>,
}

impl OriginState {
    fn used(&mut self) -> u64 {
        let path = &self.path;
        *self
            .used
            .get_or_insert_with(|| path.as_deref().map_or(0, disk::size))
    }
}

impl OriginFiles {
    pub(super) fn under(directory: &Path) -> Self {
        Self {
            temporary: false,
            state: Mutex::new(OriginState {
                path: Some(directory.join("files")),
                used: None,
            }),
        }
    }

    // files that last as long as the browser does and are in memory alone, so that nothing of a
    // private window is left on the disk where it ends without warning
    pub(super) fn temporary() -> Self {
        Self {
            temporary: true,
            state: Mutex::default(),
        }
    }

    fn folder(&self) -> io::Result<PathBuf> {
        let mut state = locked(&self.state);
        match &state.path {
            Some(path) if disk::is_folder(path) => return Ok(path.clone()),
            Some(path) if !self.temporary => {
                fs::create_dir_all(path)?;
                return Ok(path.clone());
            }
            _ => {}
        }
        let mut seed = [0; 16];
        fill_random(&mut seed)?;
        let path = disk::new_folder(&uuid_v4(seed))?;
        state.path = Some(path.clone());
        Ok(path)
    }

    pub(super) fn used(&self) -> u64 {
        locked(&self.state).used()
    }

    fn charge(&self, bytes: u64) -> Result<(), Refusal> {
        let mut state = locked(&self.state);
        let used = state.used().saturating_add(bytes);
        let most = match self.temporary {
            true => MAX_HELD_BYTES,
            false => MAX_ORIGIN_BYTES,
        };
        if used > most {
            return Err(FULL);
        }
        state.used = Some(used);
        Ok(())
    }

    fn release(&self, bytes: u64) {
        if let Some(used) = &mut locked(&self.state).used {
            *used = used.saturating_sub(bytes);
        }
    }
}

impl Drop for OriginFiles {
    fn drop(&mut self) {
        if self.temporary
            && let Some(path) = &locked(&self.state).path
        {
            let _ = disk::remove_folder(path, true);
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Grant {
    // none until the user has been asked
    read: Option<bool>,
    write: Option<bool>,
}

// what a page and its workers may reach on disk
#[derive(Clone)]
pub(super) struct FileAccess {
    origin: Arc<OriginFiles>,
    grants: Arc<Mutex<HashMap<PathBuf, Grant>>>,
}

impl FileAccess {
    pub(super) fn new(origin: Arc<OriginFiles>) -> Self {
        Self {
            origin,
            grants: Arc::default(),
        }
    }

    // the bytes the origin's own files take and how many they may
    pub(super) fn usage(&self) -> (u64, u64) {
        (self.origin.used(), MAX_ORIGIN_BYTES)
    }

    fn granted(&self, entry: &Entry, write: bool) -> Option<bool> {
        let Root::Picked(root) = &entry.root else {
            return Some(true);
        };
        let grant = locked(&self.grants).get(root).copied().unwrap_or_default();
        if write && grant.read == Some(true) {
            grant.write
        } else {
            grant.read
        }
    }

    fn locate(&self, entry: &Entry) -> Result<PathBuf, Refusal> {
        let mut path = match &entry.root {
            Root::Origin => self.origin.folder()?,
            Root::Picked(root) => root.clone(),
        };
        for name in &entry.names {
            match entry.root {
                Root::Origin => path.push(disk_name(name)),
                Root::Picked(_) => {
                    path.push(name);
                    // a link could lead out of the folder the user picked
                    if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_symlink()) {
                        return Err(NOT_FOUND);
                    }
                }
            }
        }
        Ok(path)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Root {
    Origin,
    Picked(PathBuf),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Entry {
    root: Root,
    names: Vec<String>,
    directory: bool,
}

impl Entry {
    fn name(&self) -> String {
        match (self.names.last(), &self.root) {
            (Some(name), _) => name.clone(),
            (None, Root::Origin) => String::new(),
            (None, Root::Picked(path)) => path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        }
    }

    fn child(&self, name: String, directory: bool) -> Self {
        let mut names = self.names.clone();
        names.push(name);
        Self {
            root: self.root.clone(),
            names,
            directory,
        }
    }

    pub(super) fn write_clone(&self, writer: &mut StorageWriter) -> io::Result<()> {
        writer.write_bool(self.directory);
        let root = match &self.root {
            Root::Origin => None,
            Root::Picked(path) => Some(
                path.to_str()
                    .ok_or_else(|| storage_invalid("file path is not unicode"))?,
            ),
        };
        writer.write_optional_string(root, MAX_PATH_BYTES, "file path")?;
        writer.write_count(self.names.len(), MAX_NAMES, "file path")?;
        for name in &self.names {
            writer.write_string(name, MAX_NAME_BYTES, "file name")?;
        }
        Ok(())
    }

    pub(super) fn read_clone(reader: &mut StorageReader<'_>) -> io::Result<Self> {
        let directory = reader.read_bool()?;
        let root = match reader.read_optional_string(MAX_PATH_BYTES, "file path")? {
            Some(path) => Root::Picked(PathBuf::from(path)),
            None => Root::Origin,
        };
        let names = (0..reader.read_count(MAX_NAMES, "file path")?)
            .map(|_| reader.read_string(MAX_NAME_BYTES, "file name"))
            .collect::<io::Result<Vec<_>>>()?;
        let picked = root != Root::Origin;
        if !names.iter().all(|name| allowed_name(name, picked)) {
            return Err(storage_invalid("file name is not allowed"));
        }
        Ok(Self {
            root,
            names,
            directory,
        })
    }
}

fn allowed_name(name: &str, picked: bool) -> bool {
    if matches!(name, "" | "." | "..")
        || name.len() > MAX_NAME_BYTES
        || name.contains(['/', '\\', '\0'])
    {
        return false;
    }
    if !(picked && cfg!(windows)) {
        return true;
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let numbered = |prefix: &str| {
        stem.get(..3)
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
            && stem[3..].chars().count() == 1
            && stem[3..].contains(|last: char| last.is_ascii_digit() || "¹²³".contains(last))
    };
    !name.contains(|character: char| character < ' ' || ":<>\"|?*".contains(character))
        && !name.ends_with(['.', ' '])
        && !["con", "prn", "aux", "nul", "conin$", "conout$"]
            .iter()
            .any(|device| stem.eq_ignore_ascii_case(device))
        && !numbered("com")
        && !numbered("lpt")
}

// a name that every file system keeps apart from any other, whatever its case or characters
fn disk_name(name: &str) -> String {
    let mut encoded = String::from("-");
    for byte in name.bytes() {
        match byte {
            b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' => encoded.push(byte as char),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

// none for files that are not the page's, such as the one a stream writes into until it closes
fn page_name(disk: &str) -> Option<String> {
    let mut bytes = Vec::new();
    let mut rest = disk.strip_prefix('-')?.as_bytes();
    while let [first, tail @ ..] = rest {
        rest = tail;
        if *first != b'%' {
            bytes.push(*first);
            continue;
        }
        let digits = std::str::from_utf8(rest.get(..2)?).ok()?;
        bytes.push(u8::from_str_radix(digits, 16).ok()?);
        rest = &rest[2..];
    }
    String::from_utf8(bytes).ok()
}

#[derive(Clone, Copy, PartialEq)]
enum LockMode {
    Siloed,
    Exclusive,
    Sync,
    SyncReadOnly,
    SyncUnsafe,
}

static LOCKS: Mutex<BTreeMap<PathBuf, (LockMode, usize)>> = Mutex::new(BTreeMap::new());

struct Lock(PathBuf);

fn lock_key(path: &Path) -> PathBuf {
    if disk::is_held(path) {
        return path.to_path_buf();
    }
    fs::canonicalize(path).unwrap_or_else(|_| {
        let parent = path.parent().and_then(|parent| parent.canonicalize().ok());
        match (parent, path.file_name()) {
            (Some(parent), Some(name)) => parent.join(name),
            _ => path.to_path_buf(),
        }
    })
}

impl Lock {
    fn take(path: &Path, mode: LockMode) -> Option<Self> {
        let key = lock_key(path);
        let mut locks = locked(&LOCKS);
        let held = locks.entry(key.clone()).or_insert((mode, 0));
        let shared = !matches!(mode, LockMode::Exclusive | LockMode::Sync);
        if held.1 > 0 && (held.0 != mode || !shared) {
            return None;
        }
        held.1 += 1;
        Some(Self(key))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let mut locks = locked(&LOCKS);
        if let Some(held) = locks.get_mut(&self.0) {
            held.1 -= 1;
            if held.1 == 0 {
                locks.remove(&self.0);
            }
        }
    }
}

// whether anything writes to the file, or to one inside the folder
fn in_use(path: &Path) -> bool {
    let key = lock_key(path);
    locked(&LOCKS).keys().any(|held| held.starts_with(&key))
}

// the file a writable stream fills, which takes the place of the real one when it closes
pub(super) struct Swap {
    // none once the stream has closed or failed
    open: Option<(disk::File, Lock)>,
    path: PathBuf,
    target: PathBuf,
    position: u64,
    size: u64,
    origin: Option<Arc<OriginFiles>>,
}

fn resize_charge(origin: Option<&OriginFiles>, from: u64, to: u64) -> Result<(), Refusal> {
    if to > i64::MAX as u64 {
        return Err(FULL);
    }
    match origin {
        Some(origin) if to > from => origin.charge(to - from),
        Some(origin) => {
            origin.release(from - to);
            Ok(())
        }
        None => Ok(()),
    }
}

impl Swap {
    fn run(&mut self, command: Command) -> Result<(), Refusal> {
        let (file, _) = self.open.as_mut().ok_or(NOT_FOUND)?;
        match command {
            Command::Write { data, position } => {
                let start = position.unwrap_or(self.position);
                let end = start.checked_add(data.len() as u64).ok_or(FULL)?;
                if end > self.size {
                    resize_charge(self.origin.as_deref(), self.size, end)?;
                    self.size = end;
                }
                file.seek(SeekFrom::Start(start))?;
                file.write_all(&data)?;
                self.position = end;
            }
            Command::Seek(position) => self.position = position,
            Command::Truncate(size) => {
                resize_charge(self.origin.as_deref(), self.size, size)?;
                self.size = size;
                file.set_len(size)?;
                self.position = self.position.min(size);
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), Refusal> {
        let (file, _lock) = self.open.take().ok_or(NOT_FOUND)?;
        drop(file);
        let replaced = match disk::find(&self.target) {
            Ok(found) if found.folder => return Err(WRONG_KIND),
            Ok(found) => {
                #[cfg(unix)]
                if !disk::is_held(&self.target) {
                    let permissions = fs::metadata(&self.target)?.permissions();
                    fs::set_permissions(&self.path, permissions)?;
                }
                found.size
            }
            Err(_) => 0,
        };
        disk::rename(&self.path, &self.target)?;
        self.path = PathBuf::new();
        if let Some(origin) = &self.origin {
            origin.release(replaced);
        }
        Ok(())
    }

    fn discard(&mut self) {
        self.open = None;
        if self.path.as_os_str().is_empty() {
            return;
        }
        let _ = disk::remove_file(&std::mem::take(&mut self.path));
        if let Some(origin) = &self.origin {
            origin.release(self.size);
        }
    }
}

impl Drop for Swap {
    fn drop(&mut self) {
        self.discard();
    }
}

enum Command {
    Write {
        data: Vec<u8>,
        position: Option<u64>,
    },
    Seek(u64),
    Truncate(u64),
}

pub(super) struct SyncHandle {
    // none once closed
    open: Option<(disk::File, Lock)>,
    mode: &'static str,
    position: u64,
    origin: Arc<OriginFiles>,
}

#[derive(Clone, Copy)]
enum Listed {
    Keys,
    Values,
    Entries,
}

pub(super) struct Listing {
    directory: Entry,
    listed: Listed,
    // read when the first entry is asked for
    rest: Option<std::vec::IntoIter<Entry>>,
}

pub(super) enum FileSystemObject {
    Handle(RefCell<Entry>),
    Sync(RefCell<SyncHandle>),
    Listing(RefCell<Listing>),
}

impl FileSystemObject {
    pub(super) fn entry(&self) -> Option<Entry> {
        match self {
            Self::Handle(entry) => Some(entry.borrow().clone()),
            _ => None,
        }
    }

    pub(super) fn prototype(&self, interfaces: &FileSystemInterfaces) -> ObjectHandle {
        match self {
            Self::Handle(entry) if entry.borrow().directory => &interfaces.directory,
            Self::Handle(_) => &interfaces.file,
            Self::Sync(_) => &interfaces.sync,
            Self::Listing(_) => &interfaces.listing,
        }
        .clone()
    }
}

#[derive(Clone)]
pub(super) enum FileMember {
    Root,
    Kind,
    Name,
    IsSameEntry,
    QueryPermission,
    RequestPermission,
    Remove,
    GetFile,
    CreateWritable,
    CreateSync,
    Move,
    GetFileHandle,
    GetDirectoryHandle,
    RemoveEntry,
    Resolve,
    Keys,
    Values,
    Entries,
    Next,
    StreamMode,
    StreamWrite,
    StreamSeek,
    StreamTruncate,
    SinkWrite(Rc<RefCell<Swap>>),
    SinkClose(Rc<RefCell<Swap>>),
    SinkAbort(Rc<RefCell<Swap>>),
    SyncMode,
    SyncRead,
    SyncWrite,
    SyncTruncate,
    SyncGetSize,
    SyncFlush,
    SyncClose,
    Pick(PathPickerKind),
}

#[derive(Clone)]
pub(super) struct FileSystemInterfaces {
    file: ObjectHandle,
    directory: ObjectHandle,
    pub(super) writable: ObjectHandle,
    sync: ObjectHandle,
    listing: ObjectHandle,
    sync_constructor: ObjectHandle,
}

impl FileSystemInterfaces {
    pub(super) fn collect_roots(&self, out: &mut Vec<ObjectHandle>) {
        out.extend(
            [
                &self.file,
                &self.directory,
                &self.writable,
                &self.sync,
                &self.listing,
                &self.sync_constructor,
            ]
            .map(Clone::clone),
        );
    }
}

const STREAM_MODE: &str = "\u{10ffff}#file stream mode";

const PICKERS: [(&str, PathPickerKind); 3] = [
    ("showOpenFilePicker", PathPickerKind::Open),
    ("showSaveFilePicker", PathPickerKind::Save),
    ("showDirectoryPicker", PathPickerKind::Directory),
];

pub(super) fn is_picker(name: &str) -> bool {
    PICKERS.iter().any(|(picker, _)| *picker == name)
}

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    async_iterator_prototype: &ObjectHandle,
    writable_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> FileSystemInterfaces {
    use FileMember as F;
    let plain = |parent: &ObjectHandle, name: &str| {
        let prototype = new_object(JsObject::with_prototype(
            Some(parent.clone()),
            ObjectClass::Ordinary,
        ));
        build.value(
            &prototype,
            symbol_key!(toStringTag),
            Value::String(name.into()),
        );
        prototype
    };
    let methods = |target: &ObjectHandle, members: &[(&str, F, u32)]| {
        for (name, member, length) in members {
            let function = build.function(Native::FileSystem(member.clone()), name, *length);
            target.borrow_mut().define(
                name.to_string(),
                Property::data(Value::Object(function.clone())),
            );
            if matches!(member, F::Entries) {
                target.borrow_mut().define(
                    symbol_key!(asyncIterator).to_string(),
                    Property::hidden(Value::Object(function)),
                );
            }
        }
    };
    let getter = |target: &ObjectHandle, name: &str, member: F| {
        let get = build.function(Native::FileSystem(member), &format!("get {name}"), 0);
        target.borrow_mut().define(
            name.to_string(),
            Property {
                slot: Slot::accessor(Some(Value::Object(get)), None),
                ..Property::data(Value::Undefined)
            },
        );
    };

    let handle = plain(object_prototype, "FileSystemHandle");
    getter(&handle, "kind", F::Kind);
    getter(&handle, "name", F::Name);
    methods(
        &handle,
        &[
            ("isSameEntry", F::IsSameEntry, 1),
            ("queryPermission", F::QueryPermission, 0),
            ("remove", F::Remove, 0),
            ("requestPermission", F::RequestPermission, 0),
        ],
    );
    let file = plain(&handle, "FileSystemFileHandle");
    methods(
        &file,
        &[
            ("createWritable", F::CreateWritable, 0),
            ("getFile", F::GetFile, 0),
            ("move", F::Move, 1),
        ],
    );
    let directory = plain(&handle, "FileSystemDirectoryHandle");
    methods(
        &directory,
        &[
            ("entries", F::Entries, 0),
            ("getDirectoryHandle", F::GetDirectoryHandle, 1),
            ("getFileHandle", F::GetFileHandle, 1),
            ("keys", F::Keys, 0),
            ("removeEntry", F::RemoveEntry, 1),
            ("resolve", F::Resolve, 1),
            ("values", F::Values, 0),
        ],
    );
    let writable = plain(writable_prototype, "FileSystemWritableFileStream");
    getter(&writable, "mode", F::StreamMode);
    methods(
        &writable,
        &[
            ("seek", F::StreamSeek, 1),
            ("truncate", F::StreamTruncate, 1),
            ("write", F::StreamWrite, 1),
        ],
    );
    let sync = plain(object_prototype, "FileSystemSyncAccessHandle");
    getter(&sync, "mode", F::SyncMode);
    methods(
        &sync,
        &[
            ("close", F::SyncClose, 0),
            ("flush", F::SyncFlush, 0),
            ("getSize", F::SyncGetSize, 0),
            ("read", F::SyncRead, 1),
            ("truncate", F::SyncTruncate, 1),
            ("write", F::SyncWrite, 1),
        ],
    );
    let listing = plain(
        async_iterator_prototype,
        "FileSystemDirectoryHandle AsyncIterator",
    );
    methods(&listing, &[("next", F::Next, 0)]);

    let constructor = |name: &str, prototype: &ObjectHandle| {
        build.constructor(Native::IllegalConstructor, name, 0, prototype)
    };
    for (name, prototype) in [
        ("FileSystemHandle", &handle),
        ("FileSystemFileHandle", &file),
        ("FileSystemDirectoryHandle", &directory),
        ("FileSystemWritableFileStream", &writable),
    ] {
        globals.push((name, Value::Object(constructor(name, prototype))));
    }
    for (name, kind) in PICKERS {
        let function = build.function(Native::FileSystem(F::Pick(kind)), name, 0);
        globals.push((name, Value::Object(function)));
    }
    FileSystemInterfaces {
        sync_constructor: constructor("FileSystemSyncAccessHandle", &sync),
        file,
        directory,
        writable,
        sync,
        listing,
    }
}

fn object_of(value: &Value) -> Option<Rc<FileSystemObject>> {
    let Value::Object(object) = value else {
        return None;
    };
    match &object.borrow().class {
        ObjectClass::FileSystem(object) => Some(object.clone()),
        _ => None,
    }
}

fn entry_of(value: &Value) -> Option<Entry> {
    object_of(value)?.entry()
}

fn wrap(object: FileSystemObject) -> Value {
    Value::Object(new_object(JsObject::with_class(ObjectClass::FileSystem(
        Rc::new(object),
    ))))
}

pub(super) fn new_handle(entry: Entry) -> Value {
    wrap(FileSystemObject::Handle(RefCell::new(entry)))
}

fn list(files: &FileAccess, directory: &Entry) -> Result<Vec<Entry>, Refusal> {
    let mut entries = Vec::new();
    for (name, is_file, is_folder) in disk::list(&files.locate(directory)?)? {
        let name = name.into_string().ok();
        let name = match directory.root {
            Root::Origin => name.and_then(|name| page_name(&name)),
            Root::Picked(_) => name.filter(|name| allowed_name(name, true)),
        };
        if let Some(name) = name
            && (is_file || is_folder)
        {
            entries.push(directory.child(name, is_folder));
        }
    }
    entries.sort_by(|a, b| a.names.last().cmp(&b.names.last()));
    Ok(entries)
}

// makes the file a stream writes into, next to the one it will replace
fn new_swap(path: &Path, origin: Option<&OriginFiles>) -> Result<(disk::File, PathBuf), Refusal> {
    if let Some(origin) = origin {
        if !path.parent().is_some_and(disk::is_folder) {
            return Err(NOT_FOUND);
        }
        let mut seed = [0; 16];
        fill_random(&mut seed)?;
        let swap = origin.folder()?.join(format!("swap-{}", uuid_v4(seed)));
        return Ok((disk::File::create_new(&swap)?, swap));
    }
    let name = path.file_name().ok_or(NOT_FOUND)?;
    for attempt in 0..100 {
        let mut swap_name = name.to_os_string();
        match attempt {
            0 => swap_name.push(".crswap"),
            _ => swap_name.push(format!(".{attempt}.crswap")),
        }
        let swap = path.with_file_name(swap_name);
        match disk::File::create_new(&swap) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            made => return Ok((made?, swap)),
        }
    }
    Err(LOCKED)
}

fn file_type(name: &str) -> &'static str {
    let path = Path::new(name);
    let extension = path.extension().and_then(|extension| extension.to_str());
    match extension.map(str::to_ascii_lowercase).as_deref() {
        Some("txt") => "text/plain",
        Some("md") => "text/markdown",
        Some("csv") => "text/csv",
        Some("xml") => "text/xml",
        Some("pdf") => "application/pdf",
        Some("webp") => "image/webp",
        _ => match mime_type_for(path) {
            "application/octet-stream" => "",
            known => known,
        },
    }
}

fn read_file(path: &Path, name: String) -> Result<FileData, Refusal> {
    // a folder does not open as a file everywhere, and a pipe would block
    if !disk::find(path)?.file {
        return Err(WRONG_KIND);
    }
    let file = disk::File::open(path, false)?;
    let found = file.find()?;
    let too_large = Refusal("NotReadableError", "The file is too large to read.");
    if found.size > MAX_READ_BYTES {
        return Err(too_large);
    }
    let mut bytes = Vec::with_capacity(found.size as usize);
    file.take(MAX_READ_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_READ_BYTES {
        return Err(too_large);
    }
    let last_modified = (found.modified)
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_millis() as i64);
    Ok(FileData {
        bytes,
        mime_type: file_type(&name).to_string(),
        name,
        last_modified,
    })
}

// a file held over the page, which hears its type but reads it only once it is let go
pub(super) fn held_file(path: &Path) -> Option<FileData> {
    let name = path.file_name()?.to_string_lossy().into_owned();
    // the word of the host stands for one that this process may not look at
    let is_file = match fs::metadata(path) {
        Ok(metadata) => metadata.is_file(),
        Err(error) => error.kind() == io::ErrorKind::PermissionDenied,
    };
    is_file.then(|| FileData {
        bytes: Vec::new(),
        mime_type: file_type(&name).to_string(),
        name,
        last_modified: 0,
    })
}

pub(super) fn dropped_file(path: &Path) -> Result<FileData, String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    read_file(path, name.clone().into_owned())
        .map_err(|Refusal(_, reason)| format!("{name} was not dropped: {reason}"))
}

// an unsigned long long as WebIDL converts one that need not be in range
fn wrapped(number: f64) -> u64 {
    if number.is_finite() {
        (number % 18_446_744_073_709_551_616.0) as i128 as u64
    } else {
        0
    }
}

fn valid_extension(extension: &str) -> bool {
    extension.len() > 1
        && extension.len() <= 16
        && !extension.ends_with('.')
        && extension
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "+.".contains(character))
}

// the buffer behind an ArrayBuffer or a view, and the part of it that is meant
fn buffer_window(value: &Value) -> Option<(BytesHandle, std::ops::Range<usize>)> {
    match value {
        Value::Bytes(bytes) => Some((bytes.clone(), 0..bytes.borrow().len())),
        Value::TypedArray(array) => {
            let array = array.borrow();
            Some((array.buffer.clone(), typed::byte_range(&array)))
        }
        Value::Object(object) => match &object.borrow().class {
            ObjectClass::DataView(view) => {
                let DataViewRange {
                    buffer,
                    start,
                    end,
                    tracking,
                } = &**view;
                let range = typed::view_range(&buffer.borrow(), *start, *end, *tracking, 1);
                Some((
                    buffer.clone(),
                    range.map_or(0..0, |(start, end)| start..end),
                ))
            }
            _ => None,
        },
        _ => None,
    }
}

fn window_bytes((buffer, range): &(BytesHandle, std::ops::Range<usize>)) -> Vec<u8> {
    let buffer = buffer.borrow();
    buffer.slice(range.clone()).unwrap_or_default().into_owned()
}

impl ScriptRuntime {
    fn refuse(&mut self, refusal: Refusal) -> ScriptError {
        match refusal {
            Refusal("TypeError", message) => self.type_error(message),
            Refusal(name, message) => self.throw_value(dom_exception(name, message)),
        }
    }

    // a worker shares its page's files and may lock one for itself, but has no window to ask in
    pub(super) fn enter_worker_files(&mut self, files: FileAccess) {
        self.files = files;
        let interfaces = self.intrinsics.file_system.clone();
        {
            let values = &mut self.global.borrow_mut().values;
            for (name, _) in PICKERS {
                values.remove(name);
            }
            values.insert(
                "FileSystemSyncAccessHandle".to_string(),
                Value::Object(interfaces.sync_constructor),
            );
        }
        let name = "createSyncAccessHandle";
        let function = self.native_function(Native::FileSystem(FileMember::CreateSync), name, 0);
        interfaces
            .file
            .borrow_mut()
            .define(name.to_string(), Property::data(function));
    }

    pub(super) fn call_file_system(
        &mut self,
        member: FileMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        use FileMember as F;
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let promise = match member {
            F::Kind | F::Name => {
                let Some(entry) = entry_of(&this) else {
                    return Err(self.type_error("Illegal invocation"));
                };
                return Ok(Value::String(match (member, entry.directory) {
                    (F::Name, _) => entry.name().into(),
                    (_, true) => "directory".into(),
                    (_, false) => "file".into(),
                }));
            }
            F::Keys | F::Values | F::Entries => {
                let Some(directory) = entry_of(&this).filter(|entry| entry.directory) else {
                    return Err(self.type_error("Illegal invocation"));
                };
                return Ok(wrap(FileSystemObject::Listing(RefCell::new(Listing {
                    directory,
                    listed: match member {
                        F::Keys => Listed::Keys,
                        F::Values => Listed::Values,
                        _ => Listed::Entries,
                    },
                    rest: None,
                }))));
            }
            F::StreamMode => return self.get_property(&this, STREAM_MODE),
            F::SinkWrite(swap) => {
                let command = self.file_command(&first);
                let ran = match command {
                    Ok(Ok(command)) => swap
                        .borrow_mut()
                        .run(command)
                        .map_err(|refusal| self.refuse(refusal)),
                    Ok(Err(refusal)) => Err(self.refuse(refusal)),
                    Err(error) => Err(error),
                };
                if ran.is_err() {
                    // the stream is broken for good, so its file need not stay locked
                    swap.borrow_mut().discard();
                }
                return ran.map(|()| Value::Undefined);
            }
            F::SinkClose(swap) => {
                let ran = swap.borrow_mut().finish();
                swap.borrow_mut().discard();
                return ran
                    .map(|()| Value::Undefined)
                    .map_err(|refusal| self.refuse(refusal));
            }
            F::SinkAbort(swap) => {
                swap.borrow_mut().discard();
                return Ok(Value::Undefined);
            }
            F::SyncMode
            | F::SyncRead
            | F::SyncWrite
            | F::SyncTruncate
            | F::SyncGetSize
            | F::SyncFlush
            | F::SyncClose => return self.sync_member(member, &this, arguments),
            F::StreamWrite | F::StreamSeek | F::StreamTruncate => {
                self.write_file_stream(member, &this, arguments)
            }
            _ => self
                .file_task(member, &this, arguments)
                .map(|value| self.fulfilled_promise(value)),
        };
        Ok(Value::Promise(match promise {
            Ok(promise) => promise,
            Err(error) => {
                let reason = self.take_thrown(error);
                self.rejected_promise_value(reason)
            }
        }))
    }

    fn file_task(
        &mut self,
        member: FileMember,
        this: &Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        use FileMember as F;
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        match member {
            F::Root => {
                if let Err(error) = self.files.origin.folder() {
                    return Err(self.refuse(error.into()));
                }
                return Ok(new_handle(Entry {
                    root: Root::Origin,
                    names: Vec::new(),
                    directory: true,
                }));
            }
            F::Pick(kind) => return self.pick_paths(kind, &argument(0)),
            F::Next => return self.next_listed(this),
            _ => {}
        }
        let needs_file = matches!(
            member,
            F::GetFile | F::CreateWritable | F::CreateSync | F::Move
        );
        let needs_directory = matches!(
            member,
            F::GetFileHandle | F::GetDirectoryHandle | F::RemoveEntry | F::Resolve
        );
        let Some(entry) = entry_of(this).filter(|entry| match entry.directory {
            true => !needs_file,
            false => !needs_directory,
        }) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let required = needs_directory || matches!(member, F::IsSameEntry | F::Move);
        if required && arguments.is_empty() {
            return Err(self.type_error("1 argument required, but only 0 present."));
        }
        match member {
            F::IsSameEntry => {
                let other = self.handle_argument(&argument(0))?;
                let same_path = || {
                    let paths = (self.files.locate(&entry), self.files.locate(&other));
                    matches!(paths, (Ok(a), Ok(b)) if a == b)
                };
                Ok(Value::Bool(
                    entry == other || entry.directory == other.directory && same_path(),
                ))
            }
            F::Resolve => {
                let other = self.handle_argument(&argument(0))?;
                let names = if entry.root == other.root {
                    other
                        .names
                        .strip_prefix(entry.names.as_slice())
                        .map(<[String]>::to_vec)
                } else if entry.root == Root::Origin || other.root == Root::Origin {
                    None
                } else {
                    self.path_below(&entry, &other)
                };
                Ok(names.map_or(Value::Null, |names| {
                    let names = names.into_iter().map(|name| Value::String(name.into()));
                    Self::new_array(names.collect())
                }))
            }
            F::QueryPermission | F::RequestPermission => {
                let write = self.permission_mode(&argument(0))?;
                if matches!(member, F::RequestPermission)
                    && self.files.granted(&entry, write).is_none()
                {
                    if !self.transiently_active() {
                        return Err(self.refuse(Refusal(
                            "SecurityError",
                            "User activation is required to request permissions.",
                        )));
                    }
                    self.ask_for_access(&entry, write);
                }
                let state = match self.files.granted(&entry, write) {
                    Some(true) => "granted",
                    Some(false) => "denied",
                    None => "prompt",
                };
                Ok(Value::String(state.into()))
            }
            F::Remove => {
                let recursive = self.flag_option(&argument(0), "recursive")?;
                self.remove_file_entry(&entry, recursive)
            }
            F::RemoveEntry => {
                let name = self.file_name_argument(&entry, argument(0))?;
                let recursive = self.flag_option(&argument(1), "recursive")?;
                let mut child = entry.child(name, false);
                child.directory = self
                    .files
                    .locate(&child)
                    .is_ok_and(|path| disk::is_folder(&path));
                self.remove_file_entry(&child, recursive)
            }
            F::GetFileHandle | F::GetDirectoryHandle => {
                let name = self.file_name_argument(&entry, argument(0))?;
                let create = self.flag_option(&argument(1), "create")?;
                let child = entry.child(name, matches!(member, F::GetDirectoryHandle));
                self.open_child(child, create)
            }
            F::GetFile => {
                self.require_access(&entry, false)?;
                let path = self.files.locate(&entry);
                match path.and_then(|path| read_file(&path, entry.name())) {
                    Ok(file) => Ok(Value::File(Rc::new(file))),
                    Err(refusal) => Err(self.refuse(refusal)),
                }
            }
            F::CreateWritable => self.create_writable(&entry, &argument(0)),
            F::CreateSync => self.create_sync(&entry, &argument(0)),
            F::Move => {
                let moved = self.move_file(&entry, &arguments)?;
                if let Some(FileSystemObject::Handle(held)) = object_of(this).as_deref() {
                    *held.borrow_mut() = moved;
                }
                Ok(Value::Undefined)
            }
            _ => Err(self.type_error("Illegal invocation")),
        }
    }

    // the names that lead from one picked folder to an entry picked separately
    fn path_below(&self, folder: &Entry, entry: &Entry) -> Option<Vec<String>> {
        let path = self.files.locate(entry).ok()?;
        let rest = path.strip_prefix(self.files.locate(folder).ok()?).ok()?;
        rest.iter()
            .map(|name| name.to_str().map(str::to_string))
            .collect()
    }

    fn handle_argument(&mut self, value: &Value) -> Result<Entry, ScriptError> {
        entry_of(value)
            .ok_or_else(|| self.type_error("parameter 1 is not of type 'FileSystemHandle'."))
    }

    fn file_name_argument(&mut self, parent: &Entry, name: Value) -> Result<String, ScriptError> {
        let name = self.coerce_string(name)?;
        if allowed_name(&name, parent.root != Root::Origin) && parent.names.len() < MAX_NAMES {
            Ok(name)
        } else {
            Err(self.refuse(BAD_NAME))
        }
    }

    // a member of an options object, undefined where there is no object
    fn file_option(&mut self, options: &Value, name: &str) -> Result<Value, ScriptError> {
        match options {
            Value::Undefined | Value::Null => Ok(Value::Undefined),
            options if is_primitive(options) => {
                Err(self.type_error("The provided value is not of type 'object'."))
            }
            options => self.get_property(options, name),
        }
    }

    fn flag_option(&mut self, options: &Value, name: &str) -> Result<bool, ScriptError> {
        Ok(self.file_option(options, name)?.truthy())
    }

    // one of the allowed names, the first of them where none is given
    fn choice_option(
        &mut self,
        options: &Value,
        name: &str,
        allowed: &[&'static str],
    ) -> Result<&'static str, ScriptError> {
        let value = self.file_option(options, name)?;
        if matches!(value, Value::Undefined) {
            return Ok(allowed[0]);
        }
        let value = self.coerce_string(value)?;
        match allowed.iter().find(|candidate| **candidate == value) {
            Some(found) => Ok(found),
            None => Err(self.type_error(format!(
                "Failed to read the '{name}' property: The provided value '{value}' is not a valid enum value."
            ))),
        }
    }

    fn permission_mode(&mut self, options: &Value) -> Result<bool, ScriptError> {
        Ok(self.choice_option(options, "mode", &["read", "readwrite"])? == "readwrite")
    }

    fn ask_for_access(&mut self, entry: &Entry, write: bool) {
        let (Root::Picked(root), Some(picker)) = (&entry.root, self.file_picker.clone()) else {
            return;
        };
        let allowed = picker.confirm_access(root, write);
        let mut grants = locked(&self.files.grants);
        let grant = grants.entry(root.clone()).or_default();
        if write {
            grant.write = Some(allowed);
        }
        if allowed || !write {
            grant.read = Some(allowed);
        }
    }

    fn require_access(&mut self, entry: &Entry, write: bool) -> Result<(), ScriptError> {
        if self.files.granted(entry, write).is_none() && self.transiently_active() {
            self.ask_for_access(entry, write);
        }
        match self.files.granted(entry, write) {
            Some(true) => Ok(()),
            _ => Err(self.refuse(Refusal(
                "NotAllowedError",
                "The request is not allowed by the user agent or the platform in the current context.",
            ))),
        }
    }

    fn open_child(&mut self, child: Entry, create: bool) -> Result<Value, ScriptError> {
        self.require_access(&child, false)?;
        let path = match self.files.locate(&child) {
            Ok(path) => path,
            Err(refusal) => return Err(self.refuse(refusal)),
        };
        let opened = match disk::find(&path) {
            Ok(found) if child.directory && found.folder => Ok(()),
            Ok(found) if !child.directory && found.file => Ok(()),
            Ok(_) => Err(WRONG_KIND),
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                self.require_access(&child, true)?;
                let made = if child.directory {
                    disk::create_folder(&path)
                } else {
                    disk::File::create_new(&path).map(drop)
                };
                made.map_err(Refusal::from)
            }
            Err(error) => Err(error.into()),
        };
        match opened {
            Ok(()) => Ok(new_handle(child)),
            Err(refusal) => Err(self.refuse(refusal)),
        }
    }

    fn remove_file_entry(&mut self, entry: &Entry, recursive: bool) -> Result<Value, ScriptError> {
        self.require_access(entry, true)?;
        let remove = |files: &FileAccess| -> Result<(), Refusal> {
            let path = files.locate(entry)?;
            if in_use(&path) {
                return Err(LOCKED);
            }
            let size = match entry.root {
                Root::Origin => disk::size(&path),
                Root::Picked(_) => 0,
            };
            match entry.directory {
                true => disk::remove_folder(&path, recursive)?,
                false => disk::remove_file(&path)?,
            }
            files.origin.release(size);
            Ok(())
        };
        match remove(&self.files) {
            Ok(()) => Ok(Value::Undefined),
            Err(refusal) => Err(self.refuse(refusal)),
        }
    }

    // move(name), move(folder) or move(folder, name)
    fn move_file(&mut self, entry: &Entry, arguments: &[Value]) -> Result<Entry, ScriptError> {
        let (folder, name) = match entry_of(&arguments[0]) {
            Some(folder) if folder.directory => (folder, arguments.get(1).cloned()),
            Some(_) => return Err(self.type_error("The destination is not a directory.")),
            // a file picked by itself says nothing about the folder it is in
            None if entry.names.is_empty() => return Err(self.refuse(NOT_MODIFIABLE)),
            None => (
                Entry {
                    root: entry.root.clone(),
                    names: entry.names[..entry.names.len() - 1].to_vec(),
                    directory: true,
                },
                Some(arguments[0].clone()),
            ),
        };
        let name = name.unwrap_or_else(|| Value::String(entry.name().into()));
        let name = self.file_name_argument(&folder, name)?;
        let target = folder.child(name, false);
        self.require_access(entry, true)?;
        self.require_access(&target, true)?;
        let rename = |files: &FileAccess| -> Result<(), Refusal> {
            if (entry.root == Root::Origin) != (target.root == Root::Origin) {
                return Err(NOT_MODIFIABLE);
            }
            let (from, to) = (files.locate(entry)?, files.locate(&target)?);
            if !disk::find(&from)?.file || disk::is_folder(&to) {
                return Err(WRONG_KIND);
            }
            if from == to {
                return Ok(());
            }
            if in_use(&from) || in_use(&to) {
                return Err(LOCKED);
            }
            let replaced = disk::size(&to);
            disk::rename(&from, &to)?;
            if target.root == Root::Origin {
                files.origin.release(replaced);
            }
            Ok(())
        };
        match rename(&self.files) {
            Ok(()) => Ok(target),
            Err(refusal) => Err(self.refuse(refusal)),
        }
    }

    fn next_listed(&mut self, this: &Value) -> Result<Value, ScriptError> {
        let object = object_of(this);
        let Some(FileSystemObject::Listing(listing)) = object.as_deref() else {
            return Err(self.type_error("Illegal invocation"));
        };
        let mut listing = listing.borrow_mut();
        if listing.rest.is_none() {
            self.require_access(&listing.directory, false)?;
            match list(&self.files, &listing.directory) {
                Ok(entries) => listing.rest = Some(entries.into_iter()),
                Err(refusal) => return Err(self.refuse(refusal)),
            }
        }
        let Some(entry) = listing.rest.as_mut().and_then(Iterator::next) else {
            return Ok(read_result(Value::Undefined, true));
        };
        let name = Value::String(entry.name().into());
        let value = match listing.listed {
            Listed::Keys => name,
            Listed::Values => new_handle(entry),
            Listed::Entries => Self::new_array(vec![name, new_handle(entry)]),
        };
        Ok(read_result(value, false))
    }

    fn create_writable(&mut self, entry: &Entry, options: &Value) -> Result<Value, ScriptError> {
        let keep = self.flag_option(options, "keepExistingData")?;
        let mode = self.choice_option(options, "mode", &["siloed", "exclusive"])?;
        self.require_access(entry, true)?;
        let open = |files: &FileAccess| -> Result<Swap, Refusal> {
            let target = files.locate(entry)?;
            match disk::find(&target) {
                Ok(found) if !found.file => return Err(WRONG_KIND),
                Ok(found) if found.read_only => return Err(LOCKED),
                _ => {}
            }
            let lock_mode = match mode {
                "exclusive" => LockMode::Exclusive,
                _ => LockMode::Siloed,
            };
            let lock = Lock::take(&target, lock_mode).ok_or(LOCKED)?;
            let origin = (entry.root == Root::Origin).then(|| files.origin.clone());
            let (file, path) = new_swap(&target, origin.as_deref())?;
            let mut swap = Swap {
                open: Some((file, lock)),
                path,
                target,
                position: 0,
                size: 0,
                origin,
            };
            if keep
                && let Ok(mut existing) = disk::File::open(&swap.target, false)
                && let Some((file, _)) = &mut swap.open
            {
                let size = existing.find()?.size;
                resize_charge(swap.origin.as_deref(), 0, size)?;
                swap.size = size;
                io::copy(&mut existing, file)?;
            }
            Ok(swap)
        };
        let swap = match open(&self.files) {
            Ok(swap) => Rc::new(RefCell::new(swap)),
            Err(refusal) => return Err(self.refuse(refusal)),
        };
        let steps = [
            ("write", FileMember::SinkWrite(swap.clone())),
            ("close", FileMember::SinkClose(swap.clone())),
            ("abort", FileMember::SinkAbort(swap)),
        ];
        let sink = plain_object(steps.map(|(name, step)| {
            let function = self.native_function(Native::FileSystem(step), name, 1);
            (name.to_string(), function)
        }));
        let prototype = self.intrinsics.file_system.writable.clone();
        let stream = self.construct_writable(sink, None, Some(prototype))?;
        if let Value::Object(object) = &stream {
            object.borrow_mut().define(
                STREAM_MODE.to_string(),
                Property::hidden(Value::String(mode.into())),
            );
        }
        Ok(stream)
    }

    fn write_file_stream(
        &mut self,
        member: FileMember,
        this: &Value,
        arguments: Vec<Value>,
    ) -> Result<PromiseHandle, ScriptError> {
        let stream = self.writable_of(this)?;
        let Some(first) = arguments.into_iter().next() else {
            return Err(self.type_error("1 argument required, but only 0 present."));
        };
        let command = |kind: &str, key: &str, value: f64| {
            plain_object([
                ("type".to_string(), Value::String(kind.into())),
                (key.to_string(), Value::Number(value)),
            ])
        };
        let chunk = match member {
            FileMember::StreamSeek => command("seek", "position", self.coerce_number(first)?),
            FileMember::StreamTruncate => command("truncate", "size", self.coerce_number(first)?),
            _ => {
                // a value of the wrong type is turned away here, before it can break the stream
                let _ = self.file_command(&first)?;
                first
            }
        };
        if stream.borrow().is_locked() {
            return Err(self.type_error("Cannot create writer when WritableStream is locked"));
        }
        self.write_chunk(&stream, chunk)
    }

    // the bytes a value stands for, none for an object that is not data
    fn file_data(&mut self, value: &Value) -> Result<Option<Vec<u8>>, ScriptError> {
        Ok(match value {
            Value::Blob(blob) => Some(blob.bytes.clone()),
            Value::File(file) => Some(file.bytes.clone()),
            Value::Undefined | Value::Null => None,
            value if is_primitive(value) => Some(self.coerce_string(value.clone())?.into_bytes()),
            value => buffer_window(value).as_ref().map(window_bytes),
        })
    }

    // what a stream was given to write; the inner error is one only the stream itself reports
    fn file_command(&mut self, value: &Value) -> Result<Result<Command, Refusal>, ScriptError> {
        if let Some(data) = self.file_data(value)? {
            return Ok(Ok(Command::Write {
                data,
                position: None,
            }));
        }
        if matches!(value, Value::Undefined | Value::Null) {
            return Err(self.type_error("The provided value is not of type 'WriteParams'."));
        }
        let kind = match self.get_property(value, "type")? {
            Value::Undefined => {
                return Err(self.type_error(
                    "Failed to read the 'type' property from 'WriteParams': Required member is undefined.",
                ));
            }
            kind => self.coerce_string(kind)?,
        };
        let (key, missing) = match kind.as_str() {
            "write" => (
                "position",
                "Invalid params passed. write requires a data argument",
            ),
            "seek" => (
                "position",
                "Invalid params passed. seek requires a position argument",
            ),
            "truncate" => (
                "size",
                "Invalid params passed. truncate requires a size argument",
            ),
            other => {
                return Err(self.type_error(format!(
                    "Failed to read the 'type' property from 'WriteParams': The provided value '{other}' is not a valid enum value of type WriteCommandType."
                )));
            }
        };
        let number = match self.get_property(value, key)? {
            Value::Undefined | Value::Null => None,
            given => Some(wrapped(self.coerce_number(given)?)),
        };
        let missing = Refusal("SyntaxError", missing);
        if kind != "write" {
            return Ok(match number {
                None => Err(missing),
                Some(position) if kind == "seek" => Ok(Command::Seek(position)),
                Some(size) => Ok(Command::Truncate(size)),
            });
        }
        let data = self.get_property(value, "data")?;
        if matches!(data, Value::Undefined) {
            return Ok(Err(missing));
        }
        if matches!(data, Value::Null) {
            return Ok(Err(Refusal(
                "TypeError",
                "Invalid params passed. write requires a non-null data",
            )));
        }
        let data = match self.file_data(&data)? {
            Some(data) => data,
            None => self.coerce_string(data)?.into_bytes(),
        };
        Ok(Ok(Command::Write {
            data,
            position: number,
        }))
    }

    fn create_sync(&mut self, entry: &Entry, options: &Value) -> Result<Value, ScriptError> {
        let modes = ["readwrite", "read-only", "readwrite-unsafe"];
        let mode = self.choice_option(options, "mode", &modes)?;
        let open = |files: &FileAccess| -> Result<SyncHandle, Refusal> {
            if entry.root != Root::Origin {
                return Err(Refusal(
                    "InvalidStateError",
                    "Access Handles can only be created for files in the origin's own folder.",
                ));
            }
            let path = files.locate(entry)?;
            let lock_mode = match mode {
                "read-only" => LockMode::SyncReadOnly,
                "readwrite-unsafe" => LockMode::SyncUnsafe,
                _ => LockMode::Sync,
            };
            let lock = Lock::take(&path, lock_mode).ok_or(HANDLE_BUSY)?;
            let file = disk::File::open(&path, mode != "read-only")?;
            Ok(SyncHandle {
                open: Some((file, lock)),
                mode,
                position: 0,
                origin: files.origin.clone(),
            })
        };
        match open(&self.files) {
            Ok(handle) => Ok(wrap(FileSystemObject::Sync(RefCell::new(handle)))),
            Err(refusal) => Err(self.refuse(refusal)),
        }
    }

    // an unsigned long long that throws when out of range
    fn file_offset(&mut self, value: Value) -> Result<u64, ScriptError> {
        let number = self.coerce_number(value)?.trunc();
        if (0.0..=9_007_199_254_740_991.0).contains(&number) {
            Ok(number as u64)
        } else {
            Err(self.type_error("Value is outside the 'unsigned long long' value range."))
        }
    }

    fn sync_member(
        &mut self,
        member: FileMember,
        this: &Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        use FileMember as F;
        let object = object_of(this);
        let Some(FileSystemObject::Sync(handle)) = object.as_deref() else {
            return Err(self.type_error("Illegal invocation"));
        };
        let transfer = matches!(member, F::SyncRead | F::SyncWrite);
        let truncate = matches!(member, F::SyncTruncate);
        if (transfer || truncate) && arguments.is_empty() {
            return Err(self.type_error("1 argument required, but only 0 present."));
        }
        let size = match truncate {
            true => self.file_offset(arguments[0].clone())?,
            false => 0,
        };
        let mut window = None;
        let mut at = None;
        if transfer {
            window = buffer_window(&arguments[0]);
            if window.is_none() {
                return Err(self.type_error(
                    "The provided value is not of type '(ArrayBuffer or ArrayBufferView)'",
                ));
            }
            let options = arguments.get(1).unwrap_or(&Value::Undefined);
            at = match self.file_option(options, "at")? {
                Value::Undefined => None,
                at => Some(self.file_offset(at)?),
            };
        }
        let mut handle = handle.borrow_mut();
        let SyncHandle {
            open,
            mode,
            position,
            origin,
        } = &mut *handle;
        match member {
            F::SyncMode => return Ok(Value::String((*mode).into())),
            F::SyncClose => {
                *open = None;
                return Ok(Value::Undefined);
            }
            _ => {}
        }
        let Some((file, _)) = open else {
            return Err(self.refuse(Refusal(
                "InvalidStateError",
                "The access handle was already closed",
            )));
        };
        if *mode == "read-only" && matches!(member, F::SyncWrite | F::SyncTruncate | F::SyncFlush) {
            return Err(self.refuse(Refusal(
                "NoModificationAllowedError",
                "Cannot write to access handle in 'read-only' mode",
            )));
        }
        let mut run = || -> Result<Value, Refusal> {
            // asked each time, as another handle in readwrite-unsafe mode may have changed it
            let length = file.find()?.size;
            let start = at.unwrap_or(*position);
            Ok(match (&member, &window) {
                (F::SyncGetSize, _) => Value::Number(length as f64),
                (F::SyncTruncate, _) => {
                    resize_charge(Some(origin), length, size)?;
                    file.set_len(size)?;
                    *position = (*position).min(size);
                    Value::Undefined
                }
                (F::SyncWrite, Some(window)) => {
                    let bytes = window_bytes(window);
                    let end = start.checked_add(bytes.len() as u64).ok_or(FULL)?;
                    if end > length {
                        resize_charge(Some(origin), length, end)?;
                    }
                    file.seek(SeekFrom::Start(start))?;
                    file.write_all(&bytes)?;
                    *position = end;
                    Value::Number(bytes.len() as f64)
                }
                (F::SyncRead, Some((buffer, range))) => {
                    let mut bytes = Vec::new();
                    file.seek(SeekFrom::Start(start))?;
                    Read::by_ref(file)
                        .take(range.len() as u64)
                        .read_to_end(&mut bytes)?;
                    buffer.borrow_mut().write(range.start, &bytes);
                    *position = start + bytes.len() as u64;
                    Value::Number(bytes.len() as f64)
                }
                _ => {
                    file.sync_all()?;
                    Value::Undefined
                }
            })
        };
        run().map_err(|refusal| self.refuse(refusal))
    }

    fn picker_types(&mut self, options: &Value) -> Result<Vec<PickerFileType>, ScriptError> {
        let given = match self.file_option(options, "types")? {
            Value::Undefined => return Ok(Vec::new()),
            given => self.iterate_to_vec(given)?,
        };
        let mut types = Vec::with_capacity(given.len());
        for entry in given {
            let description = match self.file_option(&entry, "description")? {
                Value::Undefined => String::new(),
                description => self.coerce_string(description)?,
            };
            let accepted = match self.file_option(&entry, "accept")? {
                Value::Undefined => Vec::new(),
                accept => self.own_enumerable_entries(&accept)?,
            };
            let mut extensions = Vec::new();
            for (mime_type, listed) in accepted {
                let valid = mime_type.split_once('/').is_some_and(|(kind, subtype)| {
                    !kind.is_empty() && !subtype.is_empty() && !subtype.contains('/')
                });
                if !valid {
                    return Err(self.type_error(format!("Invalid type: {mime_type}")));
                }
                let listed = match listed {
                    Value::String(_) => vec![listed],
                    listed => self.iterate_to_vec(listed)?,
                };
                for extension in listed {
                    let extension = self.coerce_string(extension)?;
                    let Some(bare) = extension.strip_prefix('.') else {
                        return Err(self
                            .type_error(format!("Extension '{extension}' must start with '.'.")));
                    };
                    if !valid_extension(&extension) {
                        return Err(self.type_error(format!(
                            "Extension '{extension}' contains invalid characters."
                        )));
                    }
                    extensions.push(bare.to_string());
                }
            }
            types.push(PickerFileType {
                description,
                extensions,
            });
        }
        Ok(types)
    }

    fn picker_request(
        &mut self,
        kind: PathPickerKind,
        options: &Value,
    ) -> Result<PathPickerRequest, ScriptError> {
        let id = match self.file_option(options, "id")? {
            Value::Undefined => String::new(),
            id => self.coerce_string(id)?,
        };
        if id.len() > 32
            || !id
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || "_-".contains(character))
        {
            return Err(self.type_error(format!("ID '{id}' contains invalid characters.")));
        }
        let start_in = self.file_option(options, "startIn")?;
        if entry_of(&start_in).is_none() {
            let folders = [
                "documents",
                "desktop",
                "downloads",
                "music",
                "pictures",
                "videos",
            ];
            self.choice_option(options, "startIn", &folders)?;
        }
        let mut request = PathPickerRequest {
            kind,
            multiple: false,
            types: Vec::new(),
            any_file: true,
            suggested_name: None,
        };
        if kind == PathPickerKind::Directory {
            return Ok(request);
        }
        request.types = self.picker_types(options)?;
        request.any_file = !self.flag_option(options, "excludeAcceptAllOption")?;
        if request.types.is_empty() && !request.any_file {
            return Err(self.type_error("Need at least one accepted type"));
        }
        if kind == PathPickerKind::Open {
            request.multiple = self.flag_option(options, "multiple")?;
        } else {
            let name = self.file_option(options, "suggestedName")?;
            if !matches!(name, Value::Undefined | Value::Null) {
                let name = self.coerce_string(name)?.replace(['/', '\\'], "_");
                request.suggested_name = Some(name).filter(|name| allowed_name(name, true));
            }
        }
        Ok(request)
    }

    fn pick_paths(&mut self, kind: PathPickerKind, options: &Value) -> Result<Value, ScriptError> {
        let directory = kind == PathPickerKind::Directory;
        let write = directory && self.permission_mode(options)?;
        let request = self.picker_request(kind, options)?;
        if !self.transiently_active() {
            return Err(self.refuse(Refusal(
                "SecurityError",
                "Must be handling a user gesture to show a file picker.",
            )));
        }
        let picked = match self.file_picker.clone() {
            Some(picker) => picker
                .pick_paths(&request)
                .map_err(|error| runtime_error(error.to_string()))?,
            None => None,
        };
        let aborted = Refusal("AbortError", "The user aborted a request.");
        let Some(paths) = picked.filter(|paths| !paths.is_empty()) else {
            return Err(self.refuse(aborted));
        };
        let mut entries = Vec::with_capacity(paths.len());
        for path in paths {
            let open = || -> Result<PathBuf, Refusal> {
                if kind == PathPickerKind::Save {
                    if in_use(&path) {
                        return Err(LOCKED);
                    }
                    fs::File::create(&path)?;
                }
                let path = fs::canonicalize(&path)?;
                let found = fs::metadata(&path)?;
                if directory && found.is_dir() || !directory && found.is_file() {
                    Ok(path)
                } else {
                    Err(WRONG_KIND)
                }
            };
            let path = match open() {
                Ok(path) => path,
                Err(refusal) => return Err(self.refuse(refusal)),
            };
            {
                let mut grants = locked(&self.files.grants);
                let grant = grants.entry(path.clone()).or_default();
                grant.read = Some(true);
                if kind == PathPickerKind::Save {
                    grant.write = Some(true);
                } else if grant.write == Some(false) {
                    grant.write = None;
                }
            }
            entries.push(Entry {
                root: Root::Picked(path),
                names: Vec::new(),
                directory,
            });
        }
        if write && self.files.granted(&entries[0], true).is_none() {
            self.ask_for_access(&entries[0], true);
            if self.files.granted(&entries[0], true) != Some(true) {
                return Err(self.refuse(aborted));
            }
        }
        let mut handles = entries.into_iter().map(new_handle);
        Ok(match kind {
            PathPickerKind::Open => Self::new_array(handles.collect()),
            _ => handles.next().unwrap_or(Value::Undefined),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::navigation::{FilePickerRequest, FileSelection};

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("ceri-fs-test-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn storage(&self) -> StorageHandle {
            Rc::new(RefCell::new(
                StorageData::load_from_directory(&self.0).unwrap(),
            ))
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn page(storage: Option<StorageHandle>) -> ScriptRuntime {
        let document = Document::parse("<!DOCTYPE html><body></body>").unwrap();
        let document = Rc::new(RefCell::new(document));
        ScriptRuntime::with_context(document, None, None, None, storage, None, None)
    }

    // runs an async body and gives what it logged, with errors shown by name
    fn run(runtime: &mut ScriptRuntime, body: &str) -> Vec<String> {
        let before = runtime.logs().len();
        runtime
            .execute(&format!(
                r#"(async () => {{
                    const log = (...parts) => console.log(parts.join(" "));
                    const fails = async work => {{
                        try {{ await work(); log("no error"); }} catch (error) {{ log(error.name); }}
                    }};
                    const text = async handle => (await handle.getFile()).text();
                    const names = async folder => {{
                        const found = [];
                        for await (const name of folder.keys()) found.push(name);
                        return found.sort().join();
                    }};
                    {body}
                }})().catch(error => console.log("uncaught " + error.name + " " + error.message));"#
            ))
            .unwrap();
        for _ in 0..20 {
            runtime.advance_time(1).unwrap();
        }
        runtime.logs()[before..].to_vec()
    }

    struct Picker {
        paths: Option<Vec<PathBuf>>,
        allow: bool,
        asked: RefCell<Vec<(String, bool)>>,
        requests: RefCell<Vec<PathPickerRequest>>,
    }

    impl FilePicker for Picker {
        fn pick_files(
            &self,
            _request: &FilePickerRequest,
        ) -> Result<Option<Vec<FileSelection>>, NavigationError> {
            Ok(None)
        }

        fn pick_paths(
            &self,
            request: &PathPickerRequest,
        ) -> Result<Option<Vec<PathBuf>>, NavigationError> {
            self.requests.borrow_mut().push(request.clone());
            Ok(self.paths.clone())
        }

        fn confirm_access(&self, path: &Path, write: bool) -> bool {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            self.asked.borrow_mut().push((name, write));
            self.allow
        }
    }

    fn picking(paths: Option<Vec<PathBuf>>, allow: bool) -> (ScriptRuntime, Rc<Picker>) {
        let picker = Rc::new(Picker {
            paths,
            allow,
            asked: RefCell::default(),
            requests: RefCell::default(),
        });
        let mut runtime = page(None);
        runtime.set_file_picker(Some(picker.clone()));
        runtime.activated_at = Some(runtime.clock);
        (runtime, picker)
    }

    #[test]
    fn names_survive_the_disk_and_stay_apart() {
        for name in ["a", "A", "con", "x.", "a:b", "é", "%41", "..."] {
            let disk = disk_name(name);
            assert!(!disk.contains([':', '.', 'A']) || disk.contains('%'));
            assert_eq!(page_name(&disk).as_deref(), Some(name));
        }
        assert_ne!(disk_name("a").to_lowercase(), disk_name("A").to_lowercase());
        assert_eq!(page_name("a.swap"), None);
        for name in ["", ".", "..", "a/b", "a\\b", "a\0"] {
            assert!(!allowed_name(name, false), "{name:?}");
        }
        for name in ["con", "NUL.txt", "com1", "x.", "a:b", "x "] {
            assert!(allowed_name(name, false));
            assert_eq!(allowed_name(name, true), !cfg!(windows), "{name}");
        }
        assert!(allowed_name("console.log", true));
    }

    #[test]
    fn an_origin_keeps_its_files_across_visits() {
        let folder = Folder::new("keep");
        let mut first = page(Some(folder.storage()));
        let logs = run(
            &mut first,
            r#"
            const root = await navigator.storage.getDirectory();
            log(root.kind, JSON.stringify(root.name));
            await fails(() => root.getFileHandle("../up", { create: true }));
            await fails(() => root.getFileHandle("notes"));
            const file = await root.getFileHandle("Notes.txt", { create: true });
            const writer = await file.createWritable();
            await writer.write("hello world");
            await writer.write({ type: "write", position: 0, data: new Uint8Array([74]) });
            await writer.seek(5);
            await writer.write(new Blob(["!"]));
            log("before close:", await text(file), "|", await names(root));
            await writer.truncate(6);
            await writer.close();
            log(await text(file));
            const sub = await root.getDirectoryHandle("sub", { create: true });
            await sub.getFileHandle("inner", { create: true });
            await fails(() => root.getFileHandle("sub"));
            await fails(() => root.removeEntry("sub"));
            log(await root.resolve(await sub.getFileHandle("inner")));
            const { usage, quota } = await navigator.storage.estimate();
            log(usage >= 6, quota > usage);
            "#,
        );
        assert_eq!(
            logs,
            [
                "directory \"\"",
                "TypeError",
                "NotFoundError",
                "before close:  | Notes.txt",
                "Jello!",
                "TypeMismatchError",
                "InvalidModificationError",
                "sub,inner",
                "true true",
            ]
        );
        drop(first);
        let mut second = page(Some(folder.storage()));
        let logs = run(
            &mut second,
            r#"
            const root = await navigator.storage.getDirectory();
            log(await names(root), await text(await root.getFileHandle("Notes.txt")));
            const file = await root.getFileHandle("Notes.txt");
            await file.move("other");
            log(file.name, await names(root));
            await root.removeEntry("sub", { recursive: true });
            await file.remove();
            log("[" + await names(root) + "]");
            await fails(() => file.getFile());
            "#,
        );
        assert_eq!(
            logs,
            [
                "Notes.txt,sub Jello!",
                "other other,sub",
                "[]",
                "NotFoundError"
            ]
        );
    }

    #[test]
    fn an_open_stream_locks_its_file_and_an_abort_keeps_the_old_content() {
        let mut runtime = page(None);
        let logs = run(
            &mut runtime,
            r#"
            const root = await navigator.storage.getDirectory();
            const file = await root.getFileHandle("a", { create: true });
            const first = await file.createWritable();
            await first.write("old");
            await first.close();
            const second = await file.createWritable({ keepExistingData: true });
            await fails(() => root.removeEntry("a"));
            await fails(() => file.createWritable({ mode: "exclusive" }));
            await second.write("new");
            await second.abort();
            log(await text(file));
            const third = await file.createWritable({ mode: "exclusive" });
            await fails(() => file.createWritable());
            await third.close();
            log("[" + await text(file) + "]");
            await fails(() => third.write("x"));
            await root.removeEntry("a");
            log("[" + await names(root) + "]");
            "#,
        );
        assert_eq!(
            logs,
            [
                "NoModificationAllowedError",
                "NoModificationAllowedError",
                "old",
                "NoModificationAllowedError",
                "[]",
                "TypeError",
                "[]"
            ]
        );
    }

    #[test]
    fn interfaces_inherit_statics_and_pickers_are_window_methods() {
        let mut runtime = page(None);
        let logs = run(
            &mut runtime,
            r#"
            const parent = made => Object.getPrototypeOf(made);
            log(
                parent(FileSystemFileHandle) === FileSystemHandle,
                parent(FileSystemWritableFileStream) === WritableStream,
                parent(CSSUnitValue) === CSSNumericValue,
                parent(MediaStreamTrack) === EventTarget,
                parent(DOMException) === Function.prototype,
                parent(FileSystemHandle) === Function.prototype,
            );
            const listed = Object.keys(window);
            log(["showOpenFilePicker", "reportError", "parseInt", "FileSystemHandle"]
                .map(name => listed.includes(name)));
            "#,
        );
        assert_eq!(
            logs,
            ["true true true true true true", "true,true,false,false"]
        );
    }

    #[test]
    fn a_private_window_puts_no_file_on_the_disk() {
        let on_disk = || {
            (fs::read_dir(std::env::temp_dir()).unwrap().flatten())
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("ceri-files-")
                })
                .count()
        };
        let before = on_disk();
        let mut runtime = page(None);
        let logs = run(
            &mut runtime,
            r#"
            const root = await navigator.storage.getDirectory();
            const inner = await root.getDirectoryHandle("in", { create: true });
            const file = await inner.getFileHandle("a", { create: true });
            let writer = await file.createWritable();
            await writer.write("secret words");
            await writer.close();
            writer = await file.createWritable({ keepExistingData: true });
            await writer.write({ type: "write", position: 7, data: "names" });
            await writer.close();
            log(await (await file.getFile()).text());
            await file.move("b");
            const held = [];
            for await (const name of inner.keys()) held.push(name);
            log(held.join());
            await fails(() => inner.getFileHandle("a"));
            await fails(() => root.removeEntry("in"));
            await root.removeEntry("in", { recursive: true });
            await fails(() => root.getDirectoryHandle("in"));
            "#,
        );
        assert_eq!(
            logs,
            [
                "secret names",
                "b",
                "NotFoundError",
                "InvalidModificationError",
                "NotFoundError"
            ]
        );
        assert!(disk::is_held(&runtime.files.origin.folder().unwrap()));
        assert_eq!(on_disk(), before);
    }

    #[test]
    fn temporary_files_leave_with_the_browser() {
        let mut runtime = page(None);
        run(
            &mut runtime,
            r#"
            const root = await navigator.storage.getDirectory();
            await root.getFileHandle("a", { create: true });
            "#,
        );
        let folder = runtime.files.origin.folder().unwrap();
        assert!(disk::find(&folder.join("-a")).is_ok_and(|found| found.file));
        drop(runtime);
        assert!(disk::find(&folder).is_err());
    }

    #[test]
    fn a_handle_can_be_cloned_and_stored() {
        let folder = Folder::new("clone");
        let mut runtime = page(Some(folder.storage()));
        let logs = run(
            &mut runtime,
            r#"
            const root = await navigator.storage.getDirectory();
            const file = await root.getFileHandle("a", { create: true });
            const copy = structuredClone({ file }).file;
            log(copy instanceof FileSystemFileHandle, await copy.isSameEntry(file), await copy.isSameEntry(root));
            const values = root.values();
            await fails(() => structuredClone(values));
            const open = indexedDB.open("handles", 1);
            open.onupgradeneeded = () => open.result.createObjectStore("s");
            await new Promise(done => open.onsuccess = done);
            open.result.transaction("s", "readwrite").objectStore("s").put(file, 1);
            const get = open.result.transaction("s").objectStore("s").get(1);
            await new Promise(done => get.onsuccess = done);
            log(get.result.name, await get.result.isSameEntry(file));
            "#,
        );
        assert_eq!(logs, ["true true false", "DataCloneError", "a true"]);

        for entry in [
            Entry {
                root: Root::Origin,
                names: vec!["a".to_string(), "é".to_string()],
                directory: false,
            },
            Entry {
                root: Root::Picked(folder.0.clone()),
                names: Vec::new(),
                directory: true,
            },
        ] {
            let mut writer = StorageWriter::new();
            entry.write_clone(&mut writer).unwrap();
            let mut reader = StorageReader::new(&writer.bytes);
            assert_eq!(Entry::read_clone(&mut reader).unwrap(), entry);
        }
        let climbing = Entry {
            root: Root::Origin,
            names: vec!["..".to_string()],
            directory: false,
        };
        let mut writer = StorageWriter::new();
        climbing.write_clone(&mut writer).unwrap();
        assert!(Entry::read_clone(&mut StorageReader::new(&writer.bytes)).is_err());
    }

    #[test]
    fn a_picked_file_is_read_at_once_and_written_after_asking() {
        let folder = Folder::new("pick");
        let path = folder.0.join("letter.txt");
        fs::write(&path, "dear").unwrap();
        let body = r#"
            const [file] = await showOpenFilePicker({
                types: [{ description: "Text", accept: { "text/plain": [".txt", ".md"] } }],
                excludeAcceptAllOption: true,
            });
            log(file.name, await text(file), await file.queryPermission({ mode: "readwrite" }));
            await fails(async () => {
                const writer = await file.createWritable();
                await writer.write("bye");
                await writer.close();
            });
            log(await file.queryPermission({ mode: "readwrite" }));
        "#;
        let (mut runtime, picker) = picking(Some(vec![path.clone()]), false);
        assert_eq!(
            run(&mut runtime, body),
            ["letter.txt dear prompt", "NotAllowedError", "denied"]
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "dear");
        assert_eq!(*picker.asked.borrow(), [("letter.txt".to_string(), true)]);
        assert_eq!(
            *picker.requests.borrow(),
            [PathPickerRequest {
                kind: PathPickerKind::Open,
                multiple: false,
                types: vec![PickerFileType {
                    description: "Text".to_string(),
                    extensions: vec!["txt".to_string(), "md".to_string()],
                }],
                any_file: false,
                suggested_name: None,
            }]
        );
        let (mut runtime, _) = picking(Some(vec![path.clone()]), true);
        assert_eq!(
            run(&mut runtime, body),
            ["letter.txt dear prompt", "no error", "granted"]
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "bye");
        let left: Vec<_> = fs::read_dir(&folder.0).unwrap().collect();
        assert_eq!(left.len(), 1, "the swap file is gone");
    }

    #[test]
    fn pickers_need_a_gesture_and_report_a_cancel() {
        let (mut runtime, picker) = picking(None, true);
        assert_eq!(
            run(&mut runtime, "await fails(() => showSaveFilePicker());"),
            ["AbortError"]
        );
        runtime.activated_at = None;
        assert_eq!(
            run(
                &mut runtime,
                r#"await fails(() => showSaveFilePicker());
                await fails(() => showOpenFilePicker({ types: [{ accept: { "text/plain": ["txt"] } }] }));"#
            ),
            ["SecurityError", "TypeError"]
        );
        assert_eq!(picker.requests.borrow().len(), 1);
    }

    #[test]
    fn a_picked_folder_opens_nothing_outside_it() {
        let folder = Folder::new("folder");
        let inside = folder.0.join("inside");
        fs::create_dir(&inside).unwrap();
        fs::write(folder.0.join("secret"), "s").unwrap();
        fs::write(inside.join("plain"), "p").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(folder.0.join("secret"), inside.join("link")).unwrap();
        let (mut runtime, _) = picking(Some(vec![inside.clone()]), true);
        let logs = run(
            &mut runtime,
            r#"
            const root = await showDirectoryPicker();
            log(root.name, await names(root));
            await fails(() => root.getFileHandle("../secret"));
            await fails(() => root.getFileHandle("..\\secret"));
            await fails(() => root.getFileHandle("link"));
            const made = await root.getFileHandle("made", { create: true });
            log(await root.queryPermission({ mode: "readwrite" }), await names(root));
            "#,
        );
        assert_eq!(
            logs,
            [
                "inside plain",
                "TypeError",
                "TypeError",
                "NotFoundError",
                "granted made,plain"
            ]
        );
        assert!(inside.join("made").is_file());
    }

    #[test]
    fn a_worker_reads_and_writes_in_place() {
        let mut runtime = page(None);
        let source = r#"
            onmessage = async ({ data: file }) => {
                const out = [typeof showOpenFilePicker, typeof FileSystemSyncAccessHandle];
                const fails = work => { try { work(); return "none"; } catch (error) { return error.name; } };
                const sync = await file.createSyncAccessHandle();
                await file.createSyncAccessHandle().catch(error => out.push(error.name));
                sync.write(new TextEncoder().encode("hello"));
                sync.write(new Uint8Array([33]), { at: 7 });
                const bytes = new Uint8Array(10);
                out.push(sync.getSize(), sync.read(bytes, { at: 0 }), bytes.join("."));
                sync.truncate(2);
                out.push(sync.getSize(), fails(() => sync.truncate(-1)));
                sync.close();
                sync.close();
                out.push(fails(() => sync.getSize()));
                postMessage(out.join(" "));
            };"#;
        runtime
            .execute(&format!(
                r#"
                const worker = new Worker(URL.createObjectURL(new Blob([{source:?}])));
                worker.onmessage = async ({{ data }}) => {{
                    const root = await navigator.storage.getDirectory();
                    const file = await root.getFileHandle("w");
                    console.log(data + " " + await (await file.getFile()).text());
                }};
                worker.onerror = event => console.log("worker " + event.message);
                navigator.storage.getDirectory()
                    .then(root => root.getFileHandle("w", {{ create: true }}))
                    .then(file => worker.postMessage(file));"#
            ))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while runtime.logs().is_empty() && std::time::Instant::now() < deadline {
            runtime.advance_time(1).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            runtime.logs(),
            [
                "undefined function NoModificationAllowedError 8 8 104.101.108.108.111.0.0.33.0.0 2 TypeError InvalidStateError he"
            ]
        );
    }
}
