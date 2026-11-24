//! The viewer's background thread: opens files and reads the blocks the
//! viewer asks for, so the UI thread never waits for the disk.
//!
//! The newest request wins. Opening another file abandons what was being
//! read for the one before (holding ↓ through a thousand files opens the
//! last one, not a thousand). Between two blocks the thread looks for new
//! requests, so the block on screen is read before anything else.
//!
//! When it has nothing else to do, the thread reads small files (up to
//! [`INDEX_ALL`]) to the end, so their line counts are exact. Larger files
//! are only read where the viewer looks.
//!
//! It also looks at a local file's size and modification time every
//! [`WATCH`]. A file that grew with its old end unchanged keeps what was
//! read of it ([`Change::Grew`]); any other change starts again from the
//! new contents ([`Change::Replaced`]). Files of plugins are not watched.

use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use super::detect::{detect, Detected};
use super::doc::{Doc, BLOCK};
use super::source::{ByteSource, LocalFile, PluginFile};
use crate::host::{PluginHost, Waker};

/// Files up to this size are read to the end in the background.
pub const INDEX_ALL: u64 = 4 * 1024 * 1024;
/// How often a local file is looked at for changes.
pub const WATCH: Duration = Duration::from_secs(1);
/// How much of a file's end is compared to tell growing from rewriting.
const TAIL: u64 = 4096;

/// What happened to the file last.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Change {
    None,
    /// It grew; what was there before is unchanged.
    Grew,
    /// It was rewritten or replaced (or shrank): read again from the start.
    Replaced,
}

/// One file opened in a viewer.
pub struct FileView {
    pub path: PathBuf,
    remote: Option<(Arc<PluginHost>, String)>,
    cancelled: Arc<AtomicBool>,
    state: Mutex<FileState>,
}

#[allow(clippy::large_enum_variant)] // there is one per viewer
pub enum FileState {
    Opening,
    Open {
        doc: Doc,
        detected: Detected,
        modified: Option<SystemTime>,
        /// A block could not be read (shown, the rest goes on).
        error: Option<String>,
        /// Counts the changes seen since it was opened; the last one.
        version: u64,
        change: Change,
    },
    Failed(String),
}

impl FileView {
    pub fn state(&self) -> MutexGuard<'_, FileState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_opening(&self) -> bool {
        matches!(*self.state(), FileState::Opening)
    }

    pub fn is_remote(&self) -> bool {
        self.remote.is_some()
    }

    /// Opens the file again (for a search, which reads on a thread of its own).
    pub fn open_source(&self) -> io::Result<Box<dyn ByteSource>> {
        match &self.remote {
            Some((host, path)) => Ok(Box::new(PluginFile::open(host.clone(), path.clone(), self.cancelled.clone())?)),
            None => Ok(Box::new(LocalFile::open(&self.path)?)),
        }
    }
}

enum Msg {
    Open(Arc<FileView>),
    /// Blocks to read for this file, most wanted first.
    Want(Arc<FileView>, Vec<u64>),
    /// Bytes `from..to` of this file, whole (to copy them).
    Read(Arc<FileView>, u64, u64, Sender<io::Result<Vec<u8>>>),
}

/// The most [`Loader::read`] reads at once.
pub const MAX_READ: u64 = 64 * 1024 * 1024;

pub struct Loader {
    tx: Sender<Msg>,
    current: Mutex<Weak<FileView>>,
}

impl Loader {
    /// Starts the thread; `waker` is called whenever something new can be
    /// shown.
    pub fn new(waker: Waker) -> Self {
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("xcmd-viewer".into())
            .spawn(move || Worker { rx, waker, file: None, queue: VecDeque::new(), watch: None }.run())
            .expect("viewer thread");
        Loader { tx, current: Mutex::new(Weak::new()) }
    }

    /// Starts opening `path`; what was being read for other files is dropped.
    pub fn open(&self, path: PathBuf) -> Arc<FileView> {
        self.open_inner(path, None)
    }

    pub fn open_remote(&self, path: String, host: Arc<PluginHost>) -> Arc<FileView> {
        self.open_inner(PathBuf::from(&path), Some((host, path)))
    }

    fn open_inner(&self, path: PathBuf, remote: Option<(Arc<PluginHost>, String)>) -> Arc<FileView> {
        self.cancel();
        let view = Arc::new(FileView { path, remote, cancelled: Arc::new(AtomicBool::new(false)), state: Mutex::new(FileState::Opening) });
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&view);
        let _ = self.tx.send(Msg::Open(view.clone()));
        view
    }

    pub fn cancel(&self) {
        if let Some(view) = self.current.lock().unwrap_or_else(|e| e.into_inner()).upgrade() {
            view.cancelled.store(true, Ordering::Release);
        }
    }

    /// Reads bytes `from..to` of `view`'s file (at most [`MAX_READ`]): the
    /// answer comes on the returned channel.
    pub fn read(&self, view: &Arc<FileView>, from: u64, to: u64) -> Receiver<io::Result<Vec<u8>>> {
        self.read_bounded(view, from, to, MAX_READ)
    }

    pub fn read_bounded(&self, view: &Arc<FileView>, from: u64, to: u64, limit: u64) -> Receiver<io::Result<Vec<u8>>> {
        let (tx, rx) = mpsc::channel();
        let _ = self.tx.send(Msg::Read(view.clone(), from, to.min(from.saturating_add(limit)), tx));
        rx
    }

    /// Asks for blocks of `view`'s file, most wanted first. Replaces what was
    /// asked for before.
    pub fn want(&self, view: &Arc<FileView>, blocks: Vec<u64>) {
        let _ = self.tx.send(Msg::Want(view.clone(), blocks));
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Worker {
    rx: Receiver<Msg>,
    waker: Waker,
    file: Option<(Arc<FileView>, Box<dyn ByteSource>)>,
    queue: VecDeque<u64>,
    /// The local file open, as it was when last looked at.
    watch: Option<Watch>,
}

struct Watch {
    len: u64,
    modified: Option<SystemTime>,
    /// Its last bytes (up to [`TAIL`]).
    tail: Vec<u8>,
    /// When to look again.
    next: Instant,
    /// It was gone last time.
    gone: bool,
}

impl Watch {
    fn of(src: &mut dyn ByteSource, modified: Option<SystemTime>) -> Watch {
        let len = src.len();
        let tail = read_at(src, len.saturating_sub(TAIL), len).unwrap_or_default();
        Watch { len, modified, tail, next: Instant::now() + WATCH, gone: false }
    }
}

/// Bytes `from..to` of `src` (fewer at its end).
fn read_at(src: &mut dyn ByteSource, from: u64, to: u64) -> io::Result<Vec<u8>> {
    let mut buf = vec![0; to.saturating_sub(from) as usize];
    let n = src.read_at(from, &mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

impl Worker {
    fn run(mut self) {
        loop {
            // Wait for work, unless there is some.
            let idle = self.queue.is_empty() && self.index_next().is_none();
            if self.watch.as_ref().is_some_and(|w| Instant::now() >= w.next) {
                self.check();
                continue;
            }
            let msg = if idle {
                // Waiting, but not past the next look at the file.
                match self.watch.as_ref().map(|w| w.next.saturating_duration_since(Instant::now())) {
                    Some(wait) => match self.rx.recv_timeout(wait) {
                        Ok(m) => Some(m),
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => return,
                    },
                    None => match self.rx.recv() {
                        Ok(m) => Some(m),
                        Err(_) => return,
                    },
                }
            } else {
                match self.rx.try_recv() {
                    Ok(m) => Some(m),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => return,
                }
            };
            if let Some(m) = msg {
                // Take everything waiting: only the newest matters.
                let mut msgs = vec![m];
                loop {
                    match self.rx.recv_timeout(Duration::ZERO) {
                        Ok(m) => msgs.push(m),
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                self.take(msgs);
                continue;
            }
            if let Some(b) = self.queue.pop_front() {
                self.read_block(b);
            } else if let Some(b) = self.index_next() {
                self.read_block(b);
            }
        }
    }

    fn take(&mut self, mut msgs: Vec<Msg>) {
        // Reads are answered, whatever else came.
        for m in &msgs {
            if let Msg::Read(view, from, to, reply) = m {
                let _ = reply.send(self.read_range(view, *from, *to));
                (self.waker)();
            }
        }
        msgs.retain(|m| !matches!(m, Msg::Read(..)));
        let newest_open = msgs.iter().rposition(|m| matches!(m, Msg::Open(_)));
        if let Some(i) = newest_open {
            let Msg::Open(view) = &msgs[i] else { unreachable!() };
            self.open(view.clone());
        }
        let current = self.file.as_ref().map(|(v, _)| v.clone());
        let want = msgs.into_iter().rev().find_map(|m| match m {
            Msg::Want(v, blocks) if current.as_ref().is_some_and(|c| Arc::ptr_eq(c, &v)) => Some(blocks),
            _ => None,
        });
        if let Some(blocks) = want {
            self.queue = blocks.into();
        }
    }

    fn open(&mut self, view: Arc<FileView>) {
        self.file = None;
        self.queue.clear();
        self.watch = None;
        let opened = view.open_source().and_then(|mut f| {
            let len = f.len();
            let mut head = vec![0; (len as usize).min(BLOCK)];
            let n = f.read_at(0, &mut head)?;
            head.truncate(n);
            Ok((f, head))
        });
        match opened {
            Ok((f, head)) => {
                let modified = if view.is_remote() { None } else { std::fs::metadata(&view.path).and_then(|m| m.modified()).ok() };
                let detected = detect(&head);
                let mut doc = Doc::new(f.len(), detected.encoding);
                if !head.is_empty() {
                    doc.insert(0, head.into());
                }
                *view.state() = FileState::Open { doc, detected, modified, error: None, version: 0, change: Change::None };
                let mut f = f;
                if !view.is_remote() {
                    self.watch = Some(Watch::of(f.as_mut(), modified));
                }
                self.file = Some((view, f));
            }
            Err(e) => *view.state() = FileState::Failed(message(&e)),
        }
        (self.waker)();
    }

    /// Reads `from..to` of the file (the one open, or else opened for this).
    fn read_range(&mut self, view: &Arc<FileView>, from: u64, to: u64) -> io::Result<Vec<u8>> {
        let mut own;
        let src: &mut dyn ByteSource = match self.file.as_mut() {
            Some((v, src)) if Arc::ptr_eq(v, view) => src.as_mut(),
            _ => {
                if view.is_remote() {
                    return Err(io::Error::other("The remote file is no longer open"));
                }
                own = view.open_source()?;
                own.as_mut()
            }
        };
        let to = to.min(src.len());
        let mut buf = vec![0; to.saturating_sub(from) as usize];
        let n = src.read_at(from, &mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }

    /// Looks at the local file open: if it changed, the viewer sees the new
    /// contents.
    fn check(&mut self) {
        let (Some(w), Some((view, _))) = (self.watch.as_mut(), self.file.as_ref()) else { return };
        w.next = Instant::now() + WATCH;
        let view = view.clone();
        let meta = match std::fs::metadata(&view.path) {
            Ok(m) => m,
            Err(e) => {
                // Gone (or not readable now): what was read stays shown.
                if !w.gone {
                    w.gone = true;
                    if let FileState::Open { error, .. } = &mut *view.state() {
                        *error = Some(if e.kind() == io::ErrorKind::NotFound { "The file was deleted".into() } else { message(&e) });
                    }
                    (self.waker)();
                }
                return;
            }
        };
        let modified = meta.modified().ok();
        if !w.gone && meta.len() == w.len && modified == w.modified {
            return;
        }
        // Open it again: an editor may have saved it as a new file.
        let Ok(mut src) = view.open_source() else { return };
        let len = src.len();
        let old_len = w.len;
        let grew = len > old_len && read_at(src.as_mut(), old_len.saturating_sub(w.tail.len() as u64), old_len).is_ok_and(|t| t == w.tail);
        let head = if grew { None } else { read_at(src.as_mut(), 0, len.min(BLOCK as u64)).ok() };
        {
            let mut state = view.state();
            let FileState::Open { doc, detected, modified: m, error, version, change } = &mut *state else { return };
            if grew {
                doc.grow(len);
                *change = Change::Grew;
            } else {
                let head = head.unwrap_or_default();
                *detected = detect(&head);
                *doc = Doc::new(len, detected.encoding);
                if !head.is_empty() {
                    doc.insert(0, head.into());
                }
                *change = Change::Replaced;
            }
            *m = modified;
            *error = None;
            *version += 1;
        }
        self.queue.clear();
        self.watch = Some(Watch::of(src.as_mut(), modified));
        self.file = Some((view, src));
        (self.waker)();
    }

    /// The next block to read for the line count of a small file.
    fn index_next(&self) -> Option<u64> {
        let (view, _) = self.file.as_ref()?;
        let FileState::Open { doc, error: None, .. } = &*view.state() else { return None };
        if doc.len() > INDEX_ALL || doc.fully_known() {
            return None;
        }
        (0..doc.n_blocks()).find(|&b| !doc.is_known(b))
    }

    fn read_block(&mut self, b: u64) {
        let Some((view, src)) = self.file.as_mut() else { return };
        {
            let FileState::Open { doc, .. } = &*view.state() else { return };
            if b >= doc.n_blocks() || doc.is_cached(b) {
                return;
            }
        }
        let start = b * BLOCK as u64;
        let len = (src.len() - start).min(BLOCK as u64) as usize;
        let mut buf = vec![0; len];
        let result = src.read_at(start, &mut buf);
        let mut state = view.state();
        if let FileState::Open { doc, error, .. } = &mut *state {
            match result {
                Ok(n) if n == len => doc.insert(b, buf.into()),
                Ok(_) => *error = Some("The file got shorter while it was being read".into()),
                Err(e) => *error = Some(message(&e)),
            }
        }
        drop(state);
        (self.waker)();
    }
}

fn message(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => "The file is gone".into(),
        io::ErrorKind::PermissionDenied => "Access denied".into(),
        _ => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn wait_for(view: &FileView, done: impl Fn(&FileState) -> bool) {
        for _ in 0..500 {
            if done(&view.state()) {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out");
    }

    #[test]
    fn opens_reads_and_indexes() {
        let dir = std::env::temp_dir().join(format!("xcmd-view-loader-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let small = dir.join("small.txt");
        std::fs::write(&small, "hello\n".repeat(50_000)).unwrap(); // 300 KB: read to the end
        let big = dir.join("big.log");
        std::fs::write(&big, "0123456789\n".repeat(600_000)).unwrap(); // 6.6 MB: read where asked
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = wakes.clone();
        let loader = Loader::new(Arc::new(move || {
            w.fetch_add(1, Ordering::Relaxed);
        }));

        let v = loader.open(small.clone());
        wait_for(&v, |s| matches!(s, FileState::Open { doc, .. } if doc.fully_known()));
        if let FileState::Open { doc, detected, .. } = &mut *v.state() {
            assert_eq!(detected.kind, super::super::detect::Kind::Text);
            assert_eq!(doc.line_count(), Some(50_000));
            assert_eq!(doc.total_rows(), 50_000.0);
        }
        assert!(wakes.load(Ordering::Relaxed) > 0);

        let v = loader.open(big);
        wait_for(&v, |s| matches!(s, FileState::Open { .. }));
        loader.want(&v, vec![50, 51]);
        wait_for(&v, |s| matches!(s, FileState::Open { doc, .. } if doc.is_cached(50) && doc.is_cached(51)));
        thread::sleep(Duration::from_millis(30));
        if let FileState::Open { doc, .. } = &mut *v.state() {
            assert!(!doc.fully_known(), "big files are not read greedily");
            assert!((doc.total_rows() - 600_000.0).abs() < 600.0, "{}", doc.total_rows());
        }

        let rx = loader.read(&v, 11 * 100_000 + 3, 11 * 100_000 + 14);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap(), b"3456789\n012");

        let gone = loader.open(dir.join("missing.txt"));
        wait_for(&gone, |s| matches!(s, FileState::Failed(m) if m == "The file is gone"));
        let folder = loader.open(dir.clone());
        wait_for(&folder, |s| matches!(s, FileState::Failed(_)));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_newest_file_wins() {
        let dir = std::env::temp_dir().join(format!("xcmd-view-newest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths: Vec<_> = (0..200)
            .map(|i| {
                let p = dir.join(format!("{i}.txt"));
                std::fs::write(&p, format!("file {i}\n")).unwrap();
                p
            })
            .collect();
        let loader = Loader::new(Arc::new(|| {}));
        let views: Vec<_> = paths.iter().map(|p| loader.open(p.clone())).collect();
        let last = views.last().unwrap();
        wait_for(last, |s| matches!(s, FileState::Open { .. }));
        let opened = views.iter().filter(|v| !v.is_opening()).count();
        assert!(opened < 200, "files passed over are skipped ({opened} opened)");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn watches_the_file() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("xcmd-view-watch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("grows.log");
        std::fs::write(&path, "a\n".repeat(10)).unwrap();
        let loader = Loader::new(Arc::new(|| {}));
        let v = loader.open(path.clone());
        wait_for(&v, |s| matches!(s, FileState::Open { .. }));
        let wait_version = |n: u64| {
            for _ in 0..80 {
                if let FileState::Open { version, .. } = &*v.state() {
                    if *version >= n {
                        return;
                    }
                }
                thread::sleep(Duration::from_millis(50));
            }
            panic!("no change {n} seen");
        };
        // Grows.
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"b\n".repeat(5).as_slice()).unwrap();
        wait_version(1);
        if let FileState::Open { doc, change, error, .. } = &*v.state() {
            assert_eq!((*change, doc.len(), error.clone()), (Change::Grew, 30, None));
        }
        // Rewritten (same length, other bytes).
        std::fs::write(&path, "c\n".repeat(15)).unwrap();
        wait_version(2);
        if let FileState::Open { doc, change, .. } = &mut *v.state() {
            assert_eq!(*change, Change::Replaced);
            assert_eq!(doc.bytes(0, 2).unwrap(), b"c\n", "read again from the start");
        }
        // Shrinks.
        std::fs::write(&path, "d\n").unwrap();
        wait_version(3);
        if let FileState::Open { doc, change, .. } = &*v.state() {
            assert_eq!((*change, doc.len()), (Change::Replaced, 2));
        }
        // Deleted: what was read stays, with a word about it.
        std::fs::remove_file(&path).unwrap();
        wait_for(&v, |s| matches!(s, FileState::Open { error: Some(e), .. } if e == "The file was deleted"));
        // And back.
        std::fs::write(&path, "e\n").unwrap();
        wait_version(4);
        if let FileState::Open { error, change, .. } = &*v.state() {
            assert_eq!((error.clone(), *change), (None, Change::Replaced));
        }
        std::fs::remove_dir_all(&dir).ok();
    }

}
