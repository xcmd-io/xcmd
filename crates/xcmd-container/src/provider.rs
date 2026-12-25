//! Protocol provider for a snapshot or revision-pinned archive source.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, TryLockError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use xcmd_protocol::{
    code, group, ContainerChange, ContainerOptions, Entry, Kind, PluginInfo, PropDecl, PropItem, PropType, PropValue,
    Request, Response, Value, MAX_READ_BYTES,
};

const BATCH_SIZE: usize = 256;
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);
type Jobs = Arc<Mutex<HashMap<u64, Arc<AtomicBool>>>>;

pub trait Source: Read + Seek + Send {}
impl<T: Read + Seek + Send> Source for T {}

/// A file read in place. Reads fail once its size or modification time
/// changes, so an index built from one version never serves another's bytes.
struct PinnedFile {
    file: File,
    len: u64,
    modified: SystemTime,
}

impl PinnedFile {
    fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        Ok(Self { len: metadata.len(), modified: metadata.modified()?, file })
    }
}

impl Read for PinnedFile {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.file.read(buffer)?;
        let metadata = self.file.metadata()?;
        if metadata.len() != self.len || metadata.modified()? != self.modified {
            return Err(io::Error::other("The archive changed on disk; open it again"));
        }
        Ok(count)
    }
}

impl Seek for PinnedFile {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

pub struct ArchiveEntry<'a> {
    pub path: &'a str,
    pub directory: bool,
    pub size: u64,
    pub link: bool,
    pub readable: bool,
    /// Modification time, Unix seconds, if the format stores one.
    pub mtime: Option<i64>,
    /// Unix permission bits, if stored.
    pub mode: Option<u32>,
    /// The MS-DOS hidden attribute, if the format has it.
    pub hidden: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct OwnedArchiveEntry {
    pub path: String,
    pub directory: bool,
    pub size: u64,
    pub link: bool,
    pub readable: bool,
    pub mtime: Option<i64>,
    pub mode: Option<u32>,
    pub hidden: Option<bool>,
}

impl OwnedArchiveEntry {
    pub fn as_entry(&self) -> ArchiveEntry<'_> {
        ArchiveEntry {
            path: &self.path,
            directory: self.directory,
            size: self.size,
            link: self.link,
            readable: self.readable,
            mtime: self.mtime,
            mode: self.mode,
            hidden: self.hidden,
        }
    }
}

impl From<ArchiveEntry<'_>> for OwnedArchiveEntry {
    fn from(entry: ArchiveEntry<'_>) -> Self {
        Self {
            path: entry.path.to_owned(),
            directory: entry.directory,
            size: entry.size,
            link: entry.link,
            readable: entry.readable,
            mtime: entry.mtime,
            mode: entry.mode,
            hidden: entry.hidden,
        }
    }
}

/// The properties of archive entries (`props`), for a provider's `hello`:
/// Modified, and Permissions and Hidden where the format has them;
/// editable (with `set_meta`) when `edit`.
pub fn props_decls(edit: bool, mode: bool, hidden: bool) -> Vec<PropDecl> {
    let editable = |d: PropDecl| if edit { d.recurse() } else { d };
    let mut d = vec![editable(PropDecl::new("modified", "Modified", PropType::DateTime, group::TIMES))];
    if mode {
        d.push(editable(PropDecl::new("mode", "Permissions", PropType::Mode, group::PERMISSIONS)));
    }
    if hidden {
        d.push(editable(PropDecl::new("hidden", "Hidden", PropType::Flag, group::ATTRIBUTES)));
    }
    d
}

/// Answers `props` from the entries' own values.
fn props<A: ContainerArchive>(archive: &A, id: u64, path: &str, names: &[String], send: &impl Fn(Response)) -> io::Result<()> {
    let dir = normalize(path, None)?;
    let dir = dir.trim_start_matches('/');
    let mut items = Vec::new();
    for name in names {
        let full = if dir.is_empty() { name.clone() } else { format!("{dir}/{name}") };
        let Some(entry) = archive.lookup(&full)? else { continue };
        let mut values = Vec::new();
        if let Some(t) = entry.mtime {
            values.push(("modified".to_owned(), PropValue::Int(t)));
        }
        if let Some(m) = entry.mode {
            values.push(("mode".to_owned(), PropValue::Int(i64::from(m & 0o7777))));
        }
        if let Some(h) = entry.hidden {
            values.push(("hidden".to_owned(), PropValue::Bool(h)));
        }
        items.push(PropItem { name: name.clone(), values });
    }
    if !items.is_empty() {
        send(Response::Props { id, items });
    }
    send(done(id, None, None));
    Ok(())
}

pub trait ContainerArchive: Send + Sync + 'static {
    type Staging: ContainerStaging<Self>;

    fn entries_from<'a>(&'a self, start: &str) -> Box<dyn Iterator<Item = ArchiveEntry<'a>> + 'a>;
    fn entry(&self, path: &str) -> Option<ArchiveEntry<'_>>;
    fn read_file(&self, path: &str, output: &mut dyn Write, limit: u64) -> io::Result<u64>;

    fn lookup(&self, path: &str) -> io::Result<Option<OwnedArchiveEntry>> {
        Ok(self.entry(path).map(Into::into))
    }

    /// Return an on-demand listing, or None to use the indexed entries.
    fn list_directory(&self, _path: &str) -> io::Result<Option<Vec<OwnedArchiveEntry>>> {
        Ok(None)
    }

    /// Fill a file range directly, or return false to use the materialized cache.
    fn read_range(&self, _path: &str, _offset: u64, _buf: &mut [u8]) -> io::Result<bool> {
        Ok(false)
    }
}

pub trait ContainerStaging<A: ContainerArchive + ?Sized>: Send + 'static {
    fn new(changes: Vec<ContainerChange>, inputs: Vec<u64>, options: ContainerOptions) -> io::Result<Self> where Self: Sized;
    fn chunk(&mut self, offset: u64, encoded: &str) -> io::Result<u64>;
    fn rewrite(&self, archive: &A, cancelled: &AtomicBool) -> io::Result<File>;
}

fn send(response: Response) {
    let mut stdout = io::stdout().lock();
    if writeln!(stdout, "{}", response.to_line())
        .and_then(|_| stdout.flush())
        .is_err()
    {
        std::process::exit(0);
    }
}

fn done(id: u64, path: Option<String>, parent: Option<String>) -> Response {
    Response::Done {
        id,
        path,
        parent,
        name: None,
    }
}

fn cancelled(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"))
    } else {
        Ok(())
    }
}

fn error(id: u64, error: io::Error) -> Response {
    let code = match error.kind() {
        io::ErrorKind::Interrupted => Some(code::CANCELLED),
        io::ErrorKind::NotFound => Some(code::NOT_FOUND),
        io::ErrorKind::PermissionDenied => Some(code::ACCESS_DENIED),
        io::ErrorKind::AlreadyExists => Some(code::EXISTS),
        io::ErrorKind::Unsupported => Some(code::UNSUPPORTED),
        io::ErrorKind::InvalidInput => Some(code::INVALID_PATH),
        _ => None,
    };
    Response::Error {
        id,
        message: error.to_string(),
        code: code.map(str::to_owned),
    }
}

fn normalize(path: &str, base: Option<&str>) -> io::Result<String> {
    if path.contains(['\\', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid archive path",
        ));
    }
    let mut parts = Vec::new();
    if !path.starts_with('/') {
        let base = base.unwrap_or("/");
        if !base.starts_with('/') || base.contains(['\\', '\0']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid archive base path",
            ));
        }
        for part in base.split('/').filter(|part| !part.is_empty()) {
            if matches!(part, "." | "..") {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid archive base path",
                ));
            }
            parts.push(part);
        }
    }
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Archive path escapes its root",
                    ));
                }
            }
            _ => parts.push(part),
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

fn parent(path: &str) -> Option<String> {
    if path == "/" {
        None
    } else {
        let index = path.rfind('/').expect("normalized archive path");
        Some(if index == 0 {
            "/".into()
        } else {
            path[..index].into()
        })
    }
}

fn list<A: ContainerArchive>(
    archive: &A,
    id: u64,
    path: &str,
    base: Option<&str>,
    cancel: &AtomicBool,
    send: &impl Fn(Response),
) -> io::Result<()> {
    let path = normalize(path, base)?;
    let parent = parent(&path);
    send(Response::Location {
        id,
        path: path.clone(),
        parent: parent.clone(),
        layout: None,
    });
    let relative = path.trim_start_matches('/');
    if !relative.is_empty()
        && !archive
            .lookup(relative)?
            .is_some_and(|entry| entry.directory)
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Archive folder not found",
        ));
    }
    let prefix = if relative.is_empty() {
        String::new()
    } else {
        format!("{relative}/")
    };
    let mut items = Vec::with_capacity(BATCH_SIZE);
    let listing = archive.list_directory(relative)?;
    let entries: Box<dyn Iterator<Item = ArchiveEntry<'_>> + '_> = match &listing {
        Some(entries) => Box::new(entries.iter().map(OwnedArchiveEntry::as_entry)),
        None => archive.entries_from(&prefix),
    };
    for entry in entries {
        cancelled(cancel)?;
        let Some(name) = entry.path.strip_prefix(&prefix) else {
            break;
        };
        if name.is_empty() || name.contains('/') {
            continue;
        }
        let size = i64::try_from(entry.size).map_err(|_| {
            io::Error::new(io::ErrorKind::Unsupported, "Archive entry is too large to list")
        })?;
        items.push(Entry {
            name: name.into(),
            kind: if entry.directory {
                Kind::Dir
            } else {
                Kind::File
            },
            hidden: name.starts_with('.') || entry.hidden.unwrap_or(false),
            link: entry.link,
            values: vec![if entry.directory {
                Value::Null
            } else {
                Value::Int(size)
            }],
        });
        if items.len() == BATCH_SIZE {
            send(Response::Items {
                id,
                items: std::mem::take(&mut items),
            });
        }
    }
    if !items.is_empty() {
        send(Response::Items { id, items });
    }
    cancelled(cancel)?;
    send(done(id, Some(path), parent));
    Ok(())
}

struct CachedEntry {
    path: String,
    file: File,
}

struct CancelWriter<'a> {
    file: &'a mut File,
    cancel: &'a AtomicBool,
    progress: &'a AtomicU64,
}

impl Write for CancelWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        cancelled(self.cancel)?;
        let written = self.file.write(data)?;
        self.progress.fetch_add(written as u64, Ordering::Relaxed);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        cancelled(self.cancel)?;
        self.file.flush()
    }
}

fn progress(id: u64, path: Option<&str>, bytes: u64, total_bytes: Option<u64>) -> Response {
    Response::Progress {
        id,
        done: 0,
        total: None,
        bytes,
        total_bytes,
        current: path.map(str::to_owned),
        skipped: 0,
        waiting: None,
    }
}

fn with_progress<T>(
    id: u64,
    path: Option<&str>,
    total_bytes: Option<u64>,
    interval: Duration,
    send: &(impl Fn(Response) + Sync),
    work: impl FnOnce(&AtomicU64) -> io::Result<T>,
) -> io::Result<T> {
    let bytes = AtomicU64::new(0);
    thread::scope(|scope| {
        let (stop, receiver) = mpsc::channel::<()>();
        let progress_bytes = &bytes;
        let reporter = thread::Builder::new()
            .name("zip-read-progress".into())
            .spawn_scoped(scope, move || {
                while receiver.recv_timeout(interval) == Err(mpsc::RecvTimeoutError::Timeout) {
                    send(progress(
                        id,
                        path,
                        progress_bytes.load(Ordering::Relaxed),
                        total_bytes,
                    ));
                }
            })?;
        let result = work(&bytes);
        drop(stop);
        reporter
            .join()
            .map_err(|_| io::Error::other("ZIP progress reporter failed"))?;
        result
    })
}

fn changed_while_read() -> io::Error {
    io::Error::other("The file changed while it was being read")
}

#[allow(clippy::too_many_arguments)]
fn read<A: ContainerArchive>(
    archive: &A,
    id: u64,
    path: &str,
    offset: u64,
    length: u64,
    revision: Option<&str>,
    snapshot_revision: &str,
    cache: &Mutex<Option<CachedEntry>>,
    cancel: &AtomicBool,
    send: &(impl Fn(Response) + Sync),
) -> io::Result<()> {
    if length > MAX_READ_BYTES || (length == 0 && (offset != 0 || revision.is_some())) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid archive read request",
        ));
    }
    let path = normalize(path, None)?;
    let entry = archive
        .lookup(path.trim_start_matches('/'))?
        .filter(|entry| !entry.directory)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Archive file not found"))?;
    if !entry.readable {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "Reading this archive entry type is not supported"));
    }
    if entry.size > i64::MAX as u64 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Archive entry is too large to read",
        ));
    }
    // The size and time matter only for an archive that follows its file (see
    // `run_in_place`): in others they never change.
    let file_revision = format!("{snapshot_revision}:{path}:");
    let expected_revision = format!("{file_revision}{}:{:?}", entry.size, entry.mtime);
    if length != 0 && revision != Some(expected_revision.as_str()) {
        if revision.is_some_and(|revision| revision.starts_with(&file_revision)) {
            return Err(changed_while_read());
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Archive file revision does not match",
        ));
    }
    let end = offset
        .checked_add(length)
        .filter(|end| *end <= entry.size)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Archive read range exceeds file size",
            )
        })?;
    cancelled(cancel)?;
    let mut bytes = Vec::new();
    if length != 0 {
        bytes.resize((end - offset) as usize, 0);
        if !archive.read_range(&entry.path, offset, &mut bytes)? {
            let mut last_progress = Instant::now();
            let mut cache = loop {
                cancelled(cancel)?;
                match cache.try_lock() {
                    Ok(cache) => break cache,
                    Err(TryLockError::WouldBlock) => {
                        if last_progress.elapsed() >= PROGRESS_INTERVAL {
                            send(progress(id, Some(&path), 0, Some(entry.size)));
                            last_progress = Instant::now();
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(TryLockError::Poisoned(_)) => {
                        return Err(io::Error::other("Archive read cache failed"))
                    }
                }
            };
            if !cache
                .as_ref()
                .is_some_and(|cached| cached.path == entry.path)
            {
                let mut file = tempfile::tempfile()?;
                with_progress(
                    id,
                    Some(&path),
                    Some(entry.size),
                    PROGRESS_INTERVAL,
                    send,
                    |progress| {
                        archive.read_file(
                            &entry.path,
                            &mut CancelWriter {
                                file: &mut file,
                                cancel,
                                progress,
                            },
                            u64::MAX,
                        )
                    },
                )?;
                *cache = Some(CachedEntry {
                    path: entry.path.to_owned(),
                    file,
                });
            }
            let file = &mut cache.as_mut().expect("cache populated").file;
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut bytes)?;
        } else if !archive
            .lookup(&entry.path)?
            .is_some_and(|now| now.size == entry.size && now.mtime == entry.mtime)
        {
            return Err(changed_while_read());
        }
    }
    cancelled(cancel)?;
    send(Response::Data {
        id,
        size: entry.size,
        revision: expected_revision,
        data: STANDARD.encode(bytes),
    });
    send(done(id, None, None));
    Ok(())
}

/// Whether the provider announced `level` in `container.create`.
fn accepts_level(info: &PluginInfo, level: &str) -> bool {
    info.container
        .as_ref()
        .and_then(|rules| rules.create.as_ref())
        .is_some_and(|create| create.levels.iter().any(|known| known == level))
}

/// Serves a provider from a file read in place, private ranges, or discovery.
pub fn run<A, F>(snapshot: Option<&Path>, info: PluginInfo, open: F) -> io::Result<()>
where
    A: ContainerArchive,
    F: FnOnce(Box<dyn Source>) -> io::Result<A>,
{
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    if let Some(snapshot) = snapshot {
        return serve(lines, Some(|| PinnedFile::open(snapshot).map(|file| Box::new(file) as Box<dyn Source>)), info, open);
    }
    loop {
        let Some(line) = lines.next() else {
            return Ok(());
        };
        let line = line?;
        if !line.trim().is_empty() {
            return if line.starts_with("XCMD-RANGE-") {
                serve(lines, Some(|| xcmd_protocol::container_range::RangeSource::connect(&line).map(|source| Box::new(source) as Box<dyn Source>)), info, open)
            } else {
                serve(std::iter::once(Ok(line)).chain(lines), None::<fn() -> io::Result<Box<dyn Source>>>, info, open)
            };
        }
    }
}

/// Serves an archive that opens its file itself and follows its changes,
/// unlike `run`, which refuses reads once the file changed.
pub fn run_in_place<A: ContainerArchive>(info: PluginInfo, open: impl FnOnce() -> io::Result<A>) -> io::Result<()> {
    let no_source = || Ok(Box::new(io::empty()) as Box<dyn Source>);
    serve(io::stdin().lock().lines(), Some(no_source), info, |_| open())
}

fn serve<A, F, O>(
    mut lines: impl Iterator<Item = io::Result<String>>,
    open_source: Option<F>,
    info: PluginInfo,
    open: O,
) -> io::Result<()>
where
    A: ContainerArchive,
    F: FnOnce() -> io::Result<Box<dyn Source>>,
    O: FnOnce(Box<dyn Source>) -> io::Result<A>,
{
    let hello_id = loop {
        let Some(line) = lines.next() else {
            return Ok(());
        };
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match Request::from_line(&line) {
            Ok(Request::Hello { id, .. }) => break id,
            Ok(request) => {
                send(Response::error(
                    request.id(),
                    code::UNSUPPORTED,
                    "Hello must be the first request",
                ));
                return Ok(());
            }
            Err(error) if open_source.is_none() => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, error));
            }
            Err(error) => eprintln!("container provider: bad request: {error}"),
        }
    };
    let Some(open_source) = open_source else {
        send(Response::Hello { id: hello_id, info: Box::new(info) });
        return Ok(());
    };
    let opened = with_progress(hello_id, None, None, PROGRESS_INTERVAL, &send, |_| {
        open_source().and_then(open)
    });
    let archive = match opened {
        Ok(archive) => Arc::new(archive),
        Err(failure) => {
            send(error(hello_id, failure));
            return Ok(());
        }
    };
    let timestamp = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(time) => time.as_nanos(),
        Err(failure) => {
            send(error(
                hello_id,
                io::Error::other(format!("Cannot create container revision: {failure}")),
            ));
            return Ok(());
        }
    };
    send(Response::Hello {
        id: hello_id,
        info: Box::new(info.clone()),
    });
    let revision = Arc::new(format!("container-{}-{timestamp}", std::process::id()));
    let cache = Arc::new(Mutex::new(None));
    let jobs: Jobs = Arc::default();
    enum Rewrite<S> {
        Staging(S),
        Working(Arc<AtomicBool>),
        Cancelling(Arc<AtomicBool>, bool),
        Ready(File, u64),
    }
    let rewrites = Arc::new(Mutex::new(HashMap::<u64, Rewrite<A::Staging>>::new()));
    for line in lines {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let request = match Request::from_line(&line) {
            Ok(request) => request,
            Err(error) => {
                eprintln!("container provider: bad request: {error}");
                continue;
            }
        };
        match request {
            Request::Hello { id, .. } => send(Response::Hello {
                id,
                info: Box::new(info.clone()),
            }),
            Request::Cancel { target, .. } => {
                if let Some(flag) = jobs.lock().unwrap().get(&target) {
                    flag.store(true, Ordering::Release);
                }
                let mut rewrites = rewrites.lock().unwrap();
                match rewrites.remove(&target) {
                    Some(Rewrite::Working(flag)) => {
                        flag.store(true, Ordering::Release);
                        rewrites.insert(target, Rewrite::Cancelling(flag, true));
                    }
                    Some(Rewrite::Cancelling(flag, _)) => {
                        rewrites.insert(target, Rewrite::Cancelling(flag, true));
                    }
                    Some(_) => send(error(target, io::Error::new(io::ErrorKind::Interrupted, "Container rewrite cancelled"))),
                    None => {}
                }
            }
            Request::Answer { .. } => {}
            Request::ContainerBegin { id, changes, inputs, options } => {
                let mut rewrites = rewrites.lock().unwrap();
                if rewrites.contains_key(&id) || jobs.lock().unwrap().contains_key(&id) {
                    send(Response::error(id, code::INVALID_PATH, "Request ID is already in use"));
                } else if let Some(level) = options.level.as_ref().filter(|level| !accepts_level(&info, level)) {
                    send(Response::error(id, code::UNSUPPORTED, format!("Compression level \"{level}\" is not supported")));
                } else {
                    match A::Staging::new(changes, inputs, options) {
                        Ok(staging) => {
                            rewrites.insert(id, Rewrite::Staging(staging));
                            send(Response::WriteReady { id, offset: 0 });
                        }
                        Err(failure) => send(error(id, failure)),
                    }
                }
            }
            Request::WriteChunk { id, offset, data } => {
                let mut rewrites = rewrites.lock().unwrap();
                let Some(Rewrite::Staging(staging)) = rewrites.get_mut(&id) else {
                    send(Response::error(id, code::INVALID_PATH, "No staged container rewrite"));
                    continue;
                };
                let result = staging.chunk(offset, &data);
                match result {
                    Ok(offset) => send(Response::WriteReady { id, offset }),
                    Err(failure) => { rewrites.remove(&id); send(error(id, failure)); }
                }
            }
            Request::ContainerCommit { id } => {
                let cancel = Arc::new(AtomicBool::new(false));
                let staging = {
                    let mut rewrites = rewrites.lock().unwrap();
                    match rewrites.remove(&id) {
                        Some(Rewrite::Staging(staging)) => {
                            rewrites.insert(id, Rewrite::Working(cancel.clone()));
                            Some(staging)
                        }
                        Some(other) => { rewrites.insert(id, other); None }
                        None => None,
                    }
                };
                if let Some(staging) = staging {
                    let archive = archive.clone();
                    let running = rewrites.clone();
                    if let Err(failure) = thread::Builder::new().name(format!("container-rewrite-{id}")).spawn(move || {
                        let result = staging.rewrite(&archive, &cancel).and_then(|output| {
                            let size = output.metadata()?.len();
                            if size > i64::MAX as u64 { return Err(io::Error::other("Rewritten container is too large")); }
                            Ok((output, size))
                        });
                        drop(staging);
                        let mut rewrites = running.lock().unwrap();
                        match rewrites.get(&id) {
                            Some(Rewrite::Working(flag)) if Arc::ptr_eq(flag, &cancel) => {}
                            Some(Rewrite::Cancelling(flag, cancelled)) if Arc::ptr_eq(flag, &cancel) => {
                                let cancelled = *cancelled;
                                rewrites.remove(&id);
                                drop(result);
                                if cancelled {
                                    send(error(id, io::Error::new(io::ErrorKind::Interrupted, "Container rewrite cancelled")));
                                } else {
                                    send(done(id, None, None));
                                }
                                return;
                            }
                            _ => return,
                        }
                        match result {
                            Ok((output, size)) => {
                                rewrites.insert(id, Rewrite::Ready(output, size));
                                send(Response::WriteReady { id, offset: size });
                            }
                            Err(failure) => { rewrites.remove(&id); send(error(id, failure)); }
                        }
                    }) {
                        rewrites.lock().unwrap().remove(&id);
                        send(error(id, failure));
                    }
                } else {
                    send(Response::error(id, code::INVALID_PATH, "No staged container rewrite"));
                }
            }
            Request::ContainerRead { id, target, offset, length } => {
                if rewrites.lock().unwrap().contains_key(&id) || jobs.lock().unwrap().contains_key(&id) {
                    send(Response::error(id, code::INVALID_PATH, "Request ID is already in use"));
                    continue;
                }
                let result = (|| -> io::Result<(u64, Vec<u8>)> {
                    let rewrites = rewrites.lock().unwrap();
                    let Some(Rewrite::Ready(output, size)) = rewrites.get(&target) else {
                        return Err(io::Error::new(io::ErrorKind::NotFound, "Container rewrite not ready"));
                    };
                    if length == 0 || length > MAX_READ_BYTES || offset.checked_add(length).is_none_or(|end| end > *size) {
                        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid container output range"));
                    }
                    let mut file = output.try_clone()?;
                    file.seek(SeekFrom::Start(offset))?;
                    let mut data = vec![0; length as usize];
                    file.read_exact(&mut data)?;
                    Ok((*size, data))
                })();
                match result {
                    Ok((size, data)) => {
                        send(Response::Data { id, size, revision: target.to_string(), data: STANDARD.encode(data) });
                        send(done(id, None, None));
                    }
                    Err(failure) => send(error(id, failure)),
                }
            }
            Request::ContainerAbort { id } => {
                let mut rewrites = rewrites.lock().unwrap();
                match rewrites.remove(&id) {
                    Some(Rewrite::Working(flag) | Rewrite::Cancelling(flag, _)) => {
                        flag.store(true, Ordering::Release);
                        rewrites.insert(id, Rewrite::Cancelling(flag, false));
                    }
                    Some(_) => send(done(id, None, None)),
                    None => send(Response::error(id, code::INVALID_PATH, "No container rewrite")),
                }
            }
            Request::Props { id, ref path, ref names } => {
                if let Err(failure) = props(archive.as_ref(), id, path, names, &send) {
                    send(error(id, failure));
                }
            }
            Request::List { .. } | Request::Read { .. } => {
                let id = request.id();
                if rewrites.lock().unwrap().contains_key(&id) {
                    send(Response::error(id, code::INVALID_PATH, "Request ID is already in use"));
                    continue;
                }
                let cancel = Arc::new(AtomicBool::new(false));
                {
                    let mut running = jobs.lock().unwrap();
                    if running.contains_key(&id) {
                        send(Response::error(
                            id,
                            code::INVALID_PATH,
                            "Request ID is already in use",
                        ));
                        continue;
                    }
                    running.insert(id, cancel.clone());
                }
                let archive = archive.clone();
                let revision = revision.clone();
                let cache = cache.clone();
                let running = jobs.clone();
                let spawned = thread::Builder::new()
                    .name(format!("container-{id}"))
                    .spawn(move || {
                        let result = match request {
                            Request::List { path, base, .. } => {
                                list(archive.as_ref(), id, &path, base.as_deref(), &cancel, &send)
                            }
                            Request::Read {
                                path,
                                offset,
                                length,
                                revision: requested,
                                ..
                            } => read(
                                archive.as_ref(),
                                id,
                                &path,
                                offset,
                                length,
                                requested.as_deref(),
                                &revision,
                                &cache,
                                &cancel,
                                &send,
                            ),
                            _ => unreachable!(),
                        };
                        if let Err(failure) = result {
                            send(error(id, failure));
                        }
                        running.lock().unwrap().remove(&id);
                    });
                if let Err(failure) = spawned {
                    jobs.lock().unwrap().remove(&id);
                    send(error(id, failure));
                }
            }
            other => send(Response::error(
                other.id(),
                code::UNSUPPORTED,
                "Operation is not supported by this container provider",
            )),
        }
    }
    for flag in jobs.lock().unwrap().values() {
        flag.store(true, Ordering::Release);
    }
    for rewrite in rewrites.lock().unwrap().values() {
        if let Rewrite::Working(flag) | Rewrite::Cancelling(flag, _) = rewrite {
            flag.store(true, Ordering::Release);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_work_reports_progress_before_returning() {
        let responses = Mutex::new(Vec::new());
        let (reported, received) = mpsc::channel();
        with_progress(
            42,
            Some("/large"),
            Some(100),
            Duration::from_millis(10),
            &|response| {
                if matches!(
                    response,
                    Response::Progress {
                        id: 42,
                        bytes: 25,
                        total_bytes: Some(100),
                        ..
                    }
                ) {
                    reported.send(()).unwrap();
                }
                responses.lock().unwrap().push(response);
            },
            |bytes| {
                bytes.store(25, Ordering::Relaxed);
                received.recv_timeout(Duration::from_secs(10)).map_err(|error| {
                    io::Error::other(format!("Progress was not reported: {error}"))
                })?;
                Ok(())
            },
        )
        .unwrap();
        let responses = responses.lock().unwrap();
        assert!(responses.iter().any(|response| matches!(
            response,
            Response::Progress {
                id: 42,
                bytes: 25,
                total_bytes: Some(100),
                ..
            }
        )));
    }
}
