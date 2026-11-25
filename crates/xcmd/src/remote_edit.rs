//! Editing files (F4), and opening files of plugins whose paths are not
//! files of this computer (Enter).
//!
//! A local file goes straight to the editor. A file of another plugin
//! (SFTP, S3, an entry of a ZIP archive…) is first downloaded to a
//! temporary copy, which the editor (or, for Enter, the file's default app)
//! opens. The copy is then watched: each time it is saved (its size or time
//! changes, then stays put for a moment) it is written back, conditionally:
//!
//! * to a plugin that can `write`: only if the file still has the revision
//!   it had when it was read (or last written back). The result is read back
//!   to check it and to learn the new revision;
//! * into a ZIP archive: as an archive edit, only if the entry still holds
//!   the bytes it was read with (the archive itself is checked as for any
//!   other archive edit).
//!
//! So a file changed meanwhile by someone else is never overwritten: saving
//! fails and says so, and the edits stay in the copy. A save that leaves the
//! copy as it was last read or written sends nothing. A file that can't be
//! written back is a copy to look at; saving it says that it can't be saved.
//!
//! The copies are kept in `xcmd-edit-<process id>` in the system's temporary
//! folder, each in a folder of its own and under the file's own name, so the
//! editor recognizes its type. When xcmd quits, copies with nothing left to
//! write back are deleted. The others are kept, and xcmd says where.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use xcmd_core::host::{PluginHost, Waker};
use xcmd_core::view::source::{ByteSource, LocalFile, MemSource, PluginFile};
use xcmd_protocol::MAX_READ_BYTES;

/// How often the copies are looked at for changes.
const POLL: Duration = Duration::from_millis(500);

/// What opens the copy.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Opening {
    /// The editor chosen in Settings (F4).
    Editor,
    /// The app the system uses for the file (Enter).
    DefaultApp,
}

/// How a changed copy is written back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// With the plugin's conditional `write`.
    Write,
    /// Into its ZIP archive, as an archive edit.
    Archive,
    /// It can't be: the copy is only to look at.
    ReadOnly,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Downloading,
    Watching,
    /// Being written back (or staged for an archive edit, or in one).
    Saving,
}

/// A file of a plugin, copied here to be edited or opened.
struct Session {
    plugin: usize,
    /// Its path in the plugin, and the plugin folder it is in.
    path: String,
    dir: String,
    name: String,
    /// How messages name it (the path as the panel shows it).
    display: String,
    sep: String,
    kind: Kind,
    /// The copy the editor works on.
    local: PathBuf,
    /// What the plugin has, as far as xcmd knows: the bytes last read or
    /// written back.
    base: PathBuf,
    /// The copy as it is being written into an archive.
    pending: PathBuf,
    /// The folder holding `local`.
    folder: PathBuf,
    /// The plugin's revision of the file, as last read or written (`Write`).
    revision: String,
    state: State,
    /// Open the copy this way once it is downloaded.
    opening: Option<Opening>,
    /// The file is created (empty) before it is downloaded (Shift+F4).
    create: bool,
    /// Saved again while being written back: write back again after.
    again: bool,
    /// Has been told that changes to this copy can't be saved.
    told_read_only: bool,
    /// Stops the download or the writing back running now.
    cancelled: Arc<AtomicBool>,
    /// Bytes downloaded so far.
    progress: Arc<AtomicU64>,
    /// When the download or the writing back running now started.
    started: Instant,
}

/// What the app is to do about edited files.
pub enum Outcome {
    /// Open the copy of a file (downloaded, or asked for again).
    Open { local: PathBuf, name: String, opening: Opening },
    /// Something to tell.
    Message(String),
    /// The copy was saved: write it back (with [`Edits::save`], or for an
    /// archive [`Edits::stage`]).
    Save(u64),
    /// Written back to the plugin: the folder may show a new size and time.
    Saved { plugin: usize, dir: String },
    /// Ready to be written into its archive: replace `entry` of the archive
    /// shown by `plugin` with `file`, if it still holds `base`. Then call
    /// [`Edits::archive_finished`].
    ReplaceInArchive { id: u64, plugin: usize, entry: String, file: PathBuf, base: PathBuf },
}

/// A download or writing back, as the tasks list shows it.
pub struct EditTask {
    pub id: u64,
    pub title: String,
    pub path: String,
    pub sep: String,
    pub progress: String,
    pub started: Instant,
}

enum Event {
    /// The file's revision, or why it couldn't be read.
    Downloaded { id: u64, result: io::Result<String> },
    /// The copy was saved.
    Changed(u64),
    /// Written back: the new revision, or None when the copy was as before.
    Saved { id: u64, result: io::Result<Option<String>> },
    /// Copied to `pending` for an archive edit (true), or not, being as before.
    Staged { id: u64, result: io::Result<bool> },
}

/// (size, time modified) of a copy.
type Stamp = (u64, Option<SystemTime>);

struct Watched {
    id: u64,
    path: PathBuf,
    /// As last reported (or when watching started).
    reported: Option<Stamp>,
    /// As last seen: a change is reported once it is seen twice in a row,
    /// so not while the editor is still writing.
    last: Option<Stamp>,
}

/// The files being edited or opened from plugins.
pub struct Edits {
    sessions: BTreeMap<u64, Session>,
    next: u64,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    waker: Waker,
    watched: Arc<Mutex<Vec<Watched>>>,
    /// The watching thread is running.
    watching: bool,
    /// Tells the watching thread to end.
    stop: Arc<AtomicBool>,
    root: PathBuf,
}

impl Edits {
    pub fn new(waker: Waker) -> Self {
        let (tx, rx) = channel();
        Edits {
            sessions: BTreeMap::new(),
            next: 1,
            tx,
            rx,
            waker,
            watched: Arc::new(Mutex::new(Vec::new())),
            watching: false,
            stop: Arc::new(AtomicBool::new(false)),
            root: std::env::temp_dir().join(format!("xcmd-edit-{}", std::process::id())),
        }
    }

    /// The copy of `path` of `plugin`, if there is one.
    pub fn find(&self, plugin: usize, path: &str) -> Option<u64> {
        self.sessions.iter().find(|(_, s)| s.plugin == plugin && s.path == path).map(|(&id, _)| id)
    }

    /// A new empty file, to create a file from in an archive (Shift+F4).
    /// The caller removes it when done.
    pub fn empty_file(&mut self) -> io::Result<PathBuf> {
        std::fs::create_dir_all(&self.root)?;
        let id = self.next;
        self.next += 1;
        let path = self.root.join(format!("{id}.new"));
        File::options().write(true).create_new(true).open(&path)?;
        Ok(path)
    }

    /// The plugins copies came from (an archive stays open while it has
    /// copies to write back into it).
    pub fn plugins(&self) -> impl Iterator<Item = usize> + '_ {
        self.sessions.values().map(|s| s.plugin)
    }

    /// How the copy is written back, and the plugin it came from.
    pub fn kind(&self, id: u64) -> Option<(Kind, usize)> {
        self.sessions.get(&id).map(|s| (s.kind, s.plugin))
    }

    /// The file is wanted again (F4 or Enter once more): its copy, as it
    /// is, edits and all.
    pub fn open_again(&mut self, id: u64, opening: Opening) -> Option<Outcome> {
        let s = self.sessions.get_mut(&id)?;
        if s.state == State::Downloading {
            s.opening = Some(opening);
            return Some(Outcome::Message(format!("Still downloading “{}”", s.name)));
        }
        Some(Outcome::Open { local: s.local.clone(), name: s.name.clone(), opening })
    }

    /// Downloads `path` of `plugin` (through `host`) to a copy, to open it
    /// as `opening` says once it is here. With `create`, an empty file is
    /// created there first, unless there is a file there already.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &mut self,
        host: Arc<PluginHost>,
        plugin: usize,
        dir: String,
        path: String,
        name: String,
        display: String,
        kind: Kind,
        opening: Opening,
        create: bool,
    ) -> io::Result<()> {
        let id = self.next;
        self.next += 1;
        let folder = self.root.join(id.to_string());
        std::fs::create_dir_all(&folder)?;
        let local = folder.join(local_name(&name));
        let base = self.root.join(format!("{id}.base"));
        let pending = self.root.join(format!("{id}.pending"));
        let cancelled = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU64::new(0));
        let sep = host.info.sep.clone();
        let (tx, waker) = (self.tx.clone(), self.waker.clone());
        let job = (path.clone(), local.clone(), base.clone(), cancelled.clone(), progress.clone());
        let spawned = thread::Builder::new().name("xcmd-edit-download".into()).spawn(move || {
            let (path, local, base, cancelled, progress) = job;
            let result = download(host, &path, create, &local, &base, &cancelled, &progress);
            if tx.send(Event::Downloaded { id, result }).is_ok() {
                waker();
            }
        });
        if let Err(error) = spawned {
            let _ = std::fs::remove_dir_all(&folder);
            return Err(error);
        }
        self.sessions.insert(id, Session {
            plugin,
            path,
            dir,
            name,
            display,
            sep,
            kind,
            local,
            base,
            pending,
            folder,
            revision: String::new(),
            state: State::Downloading,
            opening: Some(opening),
            create,
            again: false,
            told_read_only: false,
            cancelled,
            progress,
            started: Instant::now(),
        });
        Ok(())
    }

    /// What happened since last asked.
    pub fn poll(&mut self) -> Vec<Outcome> {
        let mut out = Vec::new();
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Downloaded { id, result } => self.downloaded(id, result, &mut out),
                Event::Changed(id) => self.changed(id, &mut out),
                Event::Saved { id, result } => {
                    let Some(s) = self.sessions.get_mut(&id) else { continue };
                    s.state = State::Watching;
                    match result {
                        Ok(Some(revision)) => {
                            s.revision = revision;
                            out.push(Outcome::Saved { plugin: s.plugin, dir: s.dir.clone() });
                            out.push(Outcome::Message(format!("Saved “{}”", s.display)));
                        }
                        Ok(None) => {}
                        Err(error) => out.push(Outcome::Message(not_saved(s, &error.to_string(), error.kind()))),
                    }
                    self.after_save(id, &mut out);
                }
                Event::Staged { id, result } => {
                    let Some(s) = self.sessions.get_mut(&id) else { continue };
                    match result {
                        Ok(true) => out.push(Outcome::ReplaceInArchive {
                            id,
                            plugin: s.plugin,
                            entry: s.path.trim_start_matches('/').to_owned(),
                            file: s.pending.clone(),
                            base: s.base.clone(),
                        }),
                        Ok(false) => {
                            s.state = State::Watching;
                            self.after_save(id, &mut out);
                        }
                        Err(error) => {
                            s.state = State::Watching;
                            out.push(Outcome::Message(not_saved(s, &error.to_string(), error.kind())));
                            self.after_save(id, &mut out);
                        }
                    }
                }
            }
        }
        out
    }

    fn downloaded(&mut self, id: u64, result: io::Result<String>, out: &mut Vec<Outcome>) {
        let Some(s) = self.sessions.get_mut(&id) else { return };
        match result {
            Ok(revision) => {
                s.revision = revision;
                s.state = State::Watching;
                if std::mem::take(&mut s.create) {
                    // The new file shows in its folder.
                    out.push(Outcome::Saved { plugin: s.plugin, dir: s.dir.clone() });
                }
                let local = s.local.clone();
                if let Some(opening) = s.opening.take() {
                    if s.kind == Kind::ReadOnly && opening == Opening::Editor {
                        out.push(Outcome::Message(format!("“{}” can't be saved back here: editing a copy", s.name)));
                    }
                    out.push(Outcome::Open { local: local.clone(), name: s.name.clone(), opening });
                }
                self.watch(id, local);
            }
            Err(error) => {
                let s = self.sessions.remove(&id).expect("session");
                remove_files(&s);
                out.push(Outcome::Message(if error.kind() == io::ErrorKind::Interrupted {
                    format!("Stopped downloading “{}”", s.name)
                } else if s.create {
                    format!("Error: could not create “{}”: {error}", s.display)
                } else {
                    format!("Error: could not open “{}”: {error}", s.display)
                }));
            }
        }
    }

    fn changed(&mut self, id: u64, out: &mut Vec<Outcome>) {
        let Some(s) = self.sessions.get_mut(&id) else { return };
        match (s.state, s.kind) {
            (State::Downloading, _) => {}
            (State::Saving, _) => s.again = true,
            (State::Watching, Kind::ReadOnly) => {
                if !std::mem::replace(&mut s.told_read_only, true) {
                    out.push(Outcome::Message(format!(
                        "“{}” can't be saved back here; the changes are only in {}",
                        s.name,
                        s.local.display()
                    )));
                }
            }
            (State::Watching, _) => out.push(Outcome::Save(id)),
        }
    }

    /// Saved again while being written back: once more.
    fn after_save(&mut self, id: u64, out: &mut Vec<Outcome>) {
        if let Some(s) = self.sessions.get_mut(&id) {
            if std::mem::take(&mut s.again) {
                out.push(Outcome::Save(id));
            }
        }
    }

    /// Writes the copy back through `host`, if it changed, and only if the
    /// file is still as it was read.
    pub fn save(&mut self, id: u64, host: Arc<PluginHost>) -> Vec<Outcome> {
        let Some(s) = self.sessions.get_mut(&id) else { return Vec::new() };
        if s.state != State::Watching {
            return Vec::new();
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let job = (s.path.clone(), s.revision.clone(), s.local.clone(), s.base.clone(), cancelled.clone());
        let (tx, waker) = (self.tx.clone(), self.waker.clone());
        let spawned = thread::Builder::new().name("xcmd-edit-save".into()).spawn(move || {
            let (path, revision, local, base, cancelled) = job;
            let result = write_back(host, &path, &revision, &local, &base, &cancelled);
            if tx.send(Event::Saved { id, result }).is_ok() {
                waker();
            }
        });
        self.begin_saving(id, spawned, cancelled)
    }

    /// Copies the copy aside for an archive edit, if it changed (then comes
    /// [`Outcome::ReplaceInArchive`]).
    pub fn stage(&mut self, id: u64) -> Vec<Outcome> {
        let Some(s) = self.sessions.get_mut(&id) else { return Vec::new() };
        if s.state != State::Watching {
            return Vec::new();
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let job = (s.local.clone(), s.base.clone(), s.pending.clone(), cancelled.clone());
        let (tx, waker) = (self.tx.clone(), self.waker.clone());
        let spawned = thread::Builder::new().name("xcmd-edit-stage".into()).spawn(move || {
            let (local, base, pending, cancelled) = job;
            let result = stage(&local, &base, &pending, &cancelled);
            if tx.send(Event::Staged { id, result }).is_ok() {
                waker();
            }
        });
        self.begin_saving(id, spawned, cancelled)
    }

    fn begin_saving(&mut self, id: u64, spawned: io::Result<thread::JoinHandle<()>>, cancelled: Arc<AtomicBool>) -> Vec<Outcome> {
        let s = self.sessions.get_mut(&id).expect("session");
        match spawned {
            Ok(_) => {
                s.state = State::Saving;
                s.cancelled = cancelled;
                s.started = Instant::now();
                Vec::new()
            }
            Err(error) => vec![Outcome::Message(not_saved(s, &error.to_string(), error.kind()))],
        }
    }

    /// The archive edit asked for with [`Outcome::ReplaceInArchive`] ended:
    /// `Ok` with anything to add to the news, or why it failed.
    pub fn archive_finished(&mut self, id: u64, result: Result<Option<String>, String>) -> Vec<Outcome> {
        let mut out = Vec::new();
        let Some(s) = self.sessions.get_mut(&id) else { return out };
        s.state = State::Watching;
        match result {
            Ok(note) => {
                // The archive now holds what was staged.
                if let Err(error) = std::fs::rename(&s.pending, &s.base) {
                    out.push(Outcome::Message(format!("Error: saved “{}”, but its copy could not be updated ({error}); open it again before editing more", s.display)));
                } else {
                    out.push(Outcome::Message(match note {
                        Some(note) => format!("Saved “{}” ({note})", s.display),
                        None => format!("Saved “{}”", s.display),
                    }));
                }
            }
            Err(error) => {
                let _ = std::fs::remove_file(&s.pending);
                out.push(Outcome::Message(not_saved(s, &error, io::ErrorKind::Other)));
            }
        }
        self.after_save(id, &mut out);
        out
    }

    /// Writing back can't start: says why.
    pub fn cannot_save(&self, id: u64, why: &str) -> Vec<Outcome> {
        self.sessions.get(&id).map(|s| Outcome::Message(not_saved(s, why, io::ErrorKind::Other))).into_iter().collect()
    }

    /// Stops the download or writing back of `id` (an archive edit is
    /// stopped by its own task).
    pub fn cancel(&mut self, id: u64) {
        if let Some(s) = self.sessions.get(&id) {
            s.cancelled.store(true, Ordering::Release);
        }
    }

    /// The downloads and writings back running.
    pub fn tasks(&self) -> Vec<EditTask> {
        self.sessions
            .iter()
            .filter_map(|(&id, s)| {
                let (title, progress) = match s.state {
                    State::Downloading => (
                        if s.create {
                            "Creating to edit"
                        } else if s.opening == Some(Opening::Editor) {
                            "Downloading to edit"
                        } else {
                            "Downloading to open"
                        },
                        crate::fmt::size(s.progress.load(Ordering::Relaxed)),
                    ),
                    State::Saving => ("Saving", String::new()),
                    State::Watching => return None,
                };
                Some(EditTask { id, title: title.to_owned(), path: s.display.clone(), sep: s.sep.clone(), progress, started: s.started })
            })
            .collect()
    }

    /// Watches the copy for saves (on a thread of its own, started with the
    /// first copy).
    fn watch(&mut self, id: u64, path: PathBuf) {
        let now = stamp(&path);
        lock(&self.watched).push(Watched { id, path, reported: now, last: now });
        if self.watching {
            return;
        }
        let (watched, stop, tx, waker) = (self.watched.clone(), self.stop.clone(), self.tx.clone(), self.waker.clone());
        let spawned = thread::Builder::new().name("xcmd-edit-watch".into()).spawn(move || loop {
            thread::sleep(POLL);
            if stop.load(Ordering::Acquire) {
                return;
            }
            let changed: Vec<u64> = lock(&watched).iter_mut().filter_map(|w| {
                let now = stamp(&w.path);
                let changed = now.is_some() && now != w.reported && now == w.last;
                w.last = now;
                changed.then(|| {
                    w.reported = now;
                    w.id
                })
            }).collect();
            for id in &changed {
                if tx.send(Event::Changed(*id)).is_err() {
                    return;
                }
            }
            if !changed.is_empty() {
                waker();
            }
        });
        self.watching = spawned.is_ok();
    }
}

impl Drop for Edits {
    /// Deletes the copies that have nothing left to write back.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for s in self.sessions.values() {
            s.cancelled.store(true, Ordering::Release);
            let unsaved = match s.state {
                State::Downloading => false,
                State::Saving => true,
                State::Watching => s.kind != Kind::ReadOnly && !same_content(&s.local, &s.base).unwrap_or(false),
            };
            if unsaved {
                eprintln!("xcmd: changes to {} that were not saved back are kept in {}", s.display, s.local.display());
            } else {
                remove_files(s);
            }
        }
        let _ = std::fs::remove_dir(&self.root);
    }
}

fn lock(watched: &Mutex<Vec<Watched>>) -> std::sync::MutexGuard<'_, Vec<Watched>> {
    watched.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    meta.is_file().then(|| (meta.len(), meta.modified().ok()))
}

fn remove_files(s: &Session) {
    let _ = std::fs::remove_dir_all(&s.folder);
    let _ = std::fs::remove_file(&s.base);
    let _ = std::fs::remove_file(&s.pending);
}

fn not_saved(s: &Session, why: &str, kind: io::ErrorKind) -> String {
    if kind == io::ErrorKind::Interrupted {
        format!("Stopped saving “{}”; the changes are in {}", s.name, s.local.display())
    } else {
        format!("Error: could not save “{}”: {why}. The changes are in {}; save again to retry", s.display, s.local.display())
    }
}

/// A name for the copy that this computer's file system takes: the
/// plugin's name, with characters Windows doesn't allow replaced.
fn local_name(name: &str) -> String {
    let mut out: String =
        name.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
    while out.ends_with(['.', ' ']) {
        out.pop();
    }
    if out.is_empty() {
        return "file".to_owned();
    }
    let stem = out.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        out.insert(0, '_');
    }
    out
}

/// Reads the file to `local`, and keeps a second copy in `base`. Returns
/// its revision. With `create`, first creates the file empty, if it isn't
/// there (if it is, that one is read).
#[allow(clippy::too_many_arguments)]
fn download(
    host: Arc<PluginHost>,
    path: &str,
    create: bool,
    local: &Path,
    base: &Path,
    cancelled: &Arc<AtomicBool>,
    progress: &AtomicU64,
) -> io::Result<String> {
    let result = (|| {
        if create {
            match xcmd_core::transfer::write(&host, path, None, &mut MemSource(Vec::new()), cancelled) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        let mut file = PluginFile::open(host, path.to_owned(), cancelled.clone())?;
        let mut out = File::options().write(true).create_new(true).open(local)?;
        let mut buffer = vec![0; MAX_READ_BYTES as usize];
        let mut offset = 0;
        while offset < file.len() {
            let wanted = (file.len() - offset).min(buffer.len() as u64) as usize;
            let count = file.read_at(offset, &mut buffer[..wanted])?;
            if count == 0 || count > wanted {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "The plugin returned less than the whole file"));
            }
            out.write_all(&buffer[..count])?;
            offset += count as u64;
            progress.store(offset, Ordering::Relaxed);
        }
        out.sync_all()?;
        drop(out);
        std::fs::copy(local, base)?;
        Ok(file.revision().to_owned())
    })();
    if cancelled.load(Ordering::Acquire) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Download cancelled"));
    }
    result
}

/// Writes `local` to `path` if it differs from `base`, only if the file
/// still has `revision`; then reads it back. The new revision, or None when
/// there was nothing to write.
fn write_back(
    host: Arc<PluginHost>,
    path: &str,
    revision: &str,
    local: &Path,
    base: &Path,
    cancelled: &Arc<AtomicBool>,
) -> io::Result<Option<String>> {
    // A snapshot, so the editor saving again meanwhile doesn't mix versions.
    let next = xcmd_core::mount::local_snapshot(local, cancelled)?;
    if same_content(next.path(), base)? {
        return Ok(None);
    }
    let mut source = LocalFile::open(next.path())?;
    xcmd_core::transfer::write(&host, path, Some(revision), &mut source, cancelled).map_err(|error| {
        if error.kind() == io::ErrorKind::Interrupted {
            error
        } else {
            io::Error::new(error.kind(), format!("{error} (if the file was changed elsewhere since it was opened, it is left as it is)"))
        }
    })?;
    // Its new revision, and that it holds what was written.
    let changed = || io::Error::other("it was written, but changed again right after");
    let mut actual = PluginFile::open(host, path.to_owned(), Arc::new(AtomicBool::new(false)))?;
    if actual.len() != source.len() {
        return Err(changed());
    }
    let mut expected = vec![0; MAX_READ_BYTES as usize];
    let mut received = vec![0; expected.len()];
    let mut offset = 0;
    while offset < source.len() {
        let length = (source.len() - offset).min(expected.len() as u64) as usize;
        if source.read_at(offset, &mut expected[..length])? != length
            || actual.read_at(offset, &mut received[..length])? != length
            || expected[..length] != received[..length]
        {
            return Err(changed());
        }
        offset += length as u64;
    }
    std::fs::copy(next.path(), base)?;
    Ok(Some(actual.revision().to_owned()))
}

/// Copies `local` to `pending` if it differs from `base`.
fn stage(local: &Path, base: &Path, pending: &Path, cancelled: &AtomicBool) -> io::Result<bool> {
    let next = xcmd_core::mount::local_snapshot(local, cancelled)?;
    if same_content(next.path(), base)? {
        return Ok(false);
    }
    if let Err(error) = next.persist(pending) {
        // Another volume: copied instead.
        std::fs::copy(error.file.path(), pending)?;
    }
    Ok(true)
}

/// The two files hold the same bytes.
fn same_content(a: &Path, b: &Path) -> io::Result<bool> {
    let (mut a, mut b) = (File::open(a)?, File::open(b)?);
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    let (mut x, mut y) = (vec![0; 65536], vec![0; 65536]);
    loop {
        let count = a.read(&mut x)?;
        if count == 0 {
            return Ok(b.read(&mut y[..1])? == 0);
        }
        b.read_exact(&mut y[..count])?;
        if x[..count] != y[..count] {
            return Ok(false);
        }
    }
}

// ------------------------------------------------------------ the editor --

/// Starts the editor on `file`. `command` is the Editor setting: a command
/// line, in which `%f` stands for the file (without it, the file is added at
/// the end); empty, the system's text editor.
pub fn launch_editor(command: &str, file: &Path) -> io::Result<()> {
    let mut words = if command.trim().is_empty() { default_editor() } else { split_command(command) };
    if words.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "no editor is set"));
    }
    let program = words.remove(0);
    let mut cmd = Command::new(&program);
    let mut placed = false;
    for word in words {
        if word.contains("%f") {
            cmd.arg(word.replace("%f", &file.to_string_lossy()));
            placed = true;
        } else {
            cmd.arg(word);
        }
    }
    if !placed {
        cmd.arg(file);
    }
    if let Some(dir) = file.parent() {
        cmd.current_dir(dir);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|error| io::Error::new(error.kind(), format!("could not start “{program}”: {error}")))?;
    // Waited for, so it doesn't linger as a zombie when it ends.
    let _ = thread::Builder::new().name("xcmd-editor".into()).spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// The editor used when none is set: Notepad on Windows, the default text
/// editor on macOS (`open -t`), elsewhere a desktop text editor found on the
/// `PATH`, or else `xdg-open`.
pub fn default_editor() -> Vec<String> {
    if cfg!(windows) {
        return vec!["notepad.exe".into()];
    }
    if cfg!(target_os = "macos") {
        return vec!["open".into(), "-t".into()];
    }
    const EDITORS: &[&str] =
        &["gnome-text-editor", "gedit", "kate", "kwrite", "mousepad", "xed", "pluma", "featherpad", "geany"];
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found = EDITORS.iter().find(|name| std::env::split_paths(&path).any(|dir| dir.join(name).is_file()));
    vec![found.copied().unwrap_or("xdg-open").to_owned()]
}

/// Splits a command line into words at spaces. Double or single quotes at
/// the start of a word keep its spaces, up to the matching quote. There are
/// no escapes, so Windows paths are written as they are.
pub fn split_command(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote = None;
    for c in line.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => word.push(c),
            None if !in_word && (c == '"' || c == '\'') => {
                quote = Some(c);
                in_word = true;
            }
            None if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            None => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_command_lines() {
        assert_eq!(split_command(""), Vec::<String>::new());
        assert_eq!(split_command("  code  --wait "), ["code", "--wait"]);
        assert_eq!(
            split_command(r#""C:\Program Files\Notepad++\notepad++.exe" -multiInst "%f""#),
            [r"C:\Program Files\Notepad++\notepad++.exe", "-multiInst", "%f"]
        );
        assert_eq!(split_command("'/opt/my editor/bin/ed' -n%f"), ["/opt/my editor/bin/ed", "-n%f"]);
        assert_eq!(split_command(r"C:\Users\O'Brien\ed.exe"), [r"C:\Users\O'Brien\ed.exe"]);
        assert_eq!(split_command(r#"ed """#), ["ed", ""]);
    }

    #[test]
    fn local_names_are_valid_everywhere() {
        assert_eq!(local_name("notes.txt"), "notes.txt");
        assert_eq!(local_name("a:b?.txt"), "a_b_.txt");
        assert_eq!(local_name("trail. "), "trail");
        assert_eq!(local_name("..."), "file");
        assert_eq!(local_name("con.txt"), "_con.txt");
        assert_eq!(local_name("COM1"), "_COM1");
        assert_eq!(local_name("COMMON.txt"), "COMMON.txt");
    }

    #[test]
    fn compares_contents() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, b"same").unwrap();
        std::fs::write(&b, b"same").unwrap();
        assert!(same_content(&a, &b).unwrap());
        std::fs::write(&b, b"sane").unwrap();
        assert!(!same_content(&a, &b).unwrap());
        std::fs::write(&b, b"same!").unwrap();
        assert!(!same_content(&a, &b).unwrap());
    }

    #[test]
    fn stages_only_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (local, base, pending) = (dir.path().join("local"), dir.path().join("base"), dir.path().join("pending"));
        std::fs::write(&local, b"text").unwrap();
        std::fs::write(&base, b"text").unwrap();
        let cancelled = AtomicBool::new(false);
        assert!(!stage(&local, &base, &pending, &cancelled).unwrap());
        assert!(!pending.exists());
        std::fs::write(&local, b"edited").unwrap();
        assert!(stage(&local, &base, &pending, &cancelled).unwrap());
        assert_eq!(std::fs::read(&pending).unwrap(), b"edited");
        assert_eq!(std::fs::read(&base).unwrap(), b"text");
    }
}
