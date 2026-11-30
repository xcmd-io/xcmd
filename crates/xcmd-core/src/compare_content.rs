//! Compare mode's comparison by content (Space, Alt+Shift+Enter): are two
//! files the same bytes, and are two folders the same all the way down?
//!
//! Files of different sizes differ without being read. Others are read
//! side by side in 1 MiB blocks, to the first difference. Folders are read
//! with ordinary `list` requests (so any plugin can be compared with any
//! other), their items paired by name as compare mode pairs rows, and the
//! walk goes on after a difference, to say how many items differ.
//!
//! A [`Comparer`] works through a list of [`Job`]s on threads of its own;
//! the app takes what it found as it goes (see [`Comparer::take_results`]).

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use xcmd_protocol::Entry;

use crate::compare::name_key;
use crate::view::source::ByteSource;

mod plugin;
pub use plugin::PluginReader;

/// How many bytes are compared at a time.
const BLOCK: usize = 1024 * 1024;
/// Comparisons running at the same time.
const THREADS: usize = 2;
/// How often the app is woken to show folder sizes growing.
const WAKE_EVERY: Duration = Duration::from_millis(100);

/// Reads one side: its folders' items, and its files' bytes.
pub trait Reader: Send + Sync {
    /// The items of folder `path`.
    fn list(&self, path: &str, stop: &Arc<AtomicBool>) -> io::Result<Vec<Entry>>;
    /// The bytes of file `path`.
    fn open(&self, path: &str, stop: &Arc<AtomicBool>) -> io::Result<Box<dyn ByteSource>>;
    /// An item's size, if its listing says.
    fn size(&self, entry: &Entry) -> Option<u64>;
    /// `name` in folder `dir`.
    fn join(&self, dir: &str, name: &str) -> String;
}

/// One side of a comparison: an item, and how to read it.
#[derive(Clone)]
pub struct Side {
    pub reader: Arc<dyn Reader>,
    pub path: String,
}

/// Two items to compare: files, or folders.
#[derive(Clone)]
pub struct Job {
    pub left: Side,
    pub right: Side,
    pub is_dir: bool,
    /// Names are told apart by case (both sides are case-sensitive).
    pub case_sensitive: bool,
}

/// What a comparison found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Same,
    /// `items`: how many items differ (1 for two files; for folders, every
    /// file whose contents differ and every item on one side only).
    Differ { items: u64 },
    /// Not compared, and why: a side could not be read, or it was stopped.
    Failed(String),
}

/// What is in a folder, all the way down.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub bytes: u64,
    pub files: u64,
    pub folders: u64,
}

/// A job's result. Folders compared to the end also say what is in them
/// on each side (so their sizes can be shown).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub verdict: Verdict,
    pub totals: Option<[Totals; 2]>,
}

/// Are the bytes of `a` and `b` the same? Reads both to the first
/// difference; `progress` is told how many bytes of each were compared.
pub fn same_bytes(a: &mut dyn ByteSource, b: &mut dyn ByteSource, stop: &AtomicBool, progress: &mut dyn FnMut(u64)) -> io::Result<bool> {
    if a.len() != b.len() {
        return Ok(false);
    }
    let len = a.len();
    let (mut x, mut y) = (vec![0u8; BLOCK], vec![0u8; BLOCK]);
    let mut at = 0u64;
    while at < len {
        if stop.load(Ordering::Acquire) {
            return Err(stopped());
        }
        let want = BLOCK.min((len - at) as usize);
        let n = a.read_at(at, &mut x[..want])?;
        let m = b.read_at(at, &mut y[..want])?;
        if n != m || x[..n] != y[..n] {
            return Ok(false);
        }
        if n < want {
            return Ok(true); // both ended early alike (shortened meanwhile)
        }
        at += n as u64;
        progress(n as u64);
    }
    Ok(true)
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "Stopped")
}

/// Compares two files.
pub fn compare_files(left: &Side, right: &Side, stop: &Arc<AtomicBool>, progress: &mut dyn FnMut(u64)) -> Verdict {
    let opened = left.reader.open(&left.path, stop).and_then(|a| Ok((a, right.reader.open(&right.path, stop)?)));
    let (mut a, mut b) = match opened {
        Ok(both) => both,
        Err(e) => return failed(e),
    };
    match same_bytes(a.as_mut(), b.as_mut(), stop, progress) {
        Ok(true) => Verdict::Same,
        Ok(false) => Verdict::Differ { items: 1 },
        Err(e) => failed(e),
    }
}

fn failed(e: io::Error) -> Verdict {
    Verdict::Failed(if e.kind() == io::ErrorKind::Interrupted { "Stopped".to_owned() } else { e.to_string() })
}

/// How far a folder comparison is: what is in the folders so far, how many
/// items were found to differ so far, and whether both trees have been read
/// (`totals` is then the whole, and only file contents remain to compare).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Partial {
    pub totals: [Totals; 2],
    pub differ: u64,
    pub listed: bool,
}

/// Compares two folders, all the way down: the same if every item is on
/// both sides, of the same kind, and every file has the same bytes. Links
/// are compared as items, not followed.
///
/// In two passes: both trees are read first (quick: the sizes are known,
/// and items on one side only or of different sizes already differ), then
/// the files of the same size are read, the smallest first. `partial` is
/// told how far it is after each folder read and each file found to differ.
pub fn compare_folders(
    left: &Side,
    right: &Side,
    case_sensitive: bool,
    stop: &Arc<AtomicBool>,
    progress: &mut dyn FnMut(u64),
    partial: &mut dyn FnMut(&Partial),
) -> Outcome {
    let mut now = Partial::default();
    // Files on both sides of the same (or an unknown) size: read in pass 2.
    let mut files: Vec<(u64, Side, Side)> = Vec::new();
    let mut folders = vec![(left.path.clone(), right.path.clone())];
    while let Some((lp, rp)) = folders.pop() {
        if stop.load(Ordering::Acquire) {
            return Outcome { verdict: failed(stopped()), totals: None };
        }
        let listed = left.reader.list(&lp, stop).and_then(|l| Ok((l, right.reader.list(&rp, stop)?)));
        let (l, r) = match listed {
            Ok(both) => both,
            Err(e) => return Outcome { verdict: failed(e), totals: None },
        };
        for (side, items) in [(0, &l), (1, &r)] {
            let reader = if side == 0 { &left.reader } else { &right.reader };
            for e in items.iter() {
                if e.is_dir() {
                    now.totals[side].folders += 1;
                } else {
                    now.totals[side].files += 1;
                    now.totals[side].bytes += reader.size(e).unwrap_or(0);
                }
            }
        }
        // Paired by name (and kind), as compare mode pairs rows.
        let mut right_items: HashMap<(bool, String), &Entry> = HashMap::new();
        for e in &r {
            if right_items.insert((e.is_dir(), name_key(&e.name, case_sensitive)), e).is_some() {
                now.differ += 1; // two names for one, once case is ignored
            }
        }
        for e in &l {
            let Some(other) = right_items.remove(&(e.is_dir(), name_key(&e.name, case_sensitive))) else {
                now.differ += 1;
                continue;
            };
            let (ls, rs) = (Side { reader: left.reader.clone(), path: left.reader.join(&lp, &e.name) }, Side { reader: right.reader.clone(), path: right.reader.join(&rp, &other.name) });
            if e.is_dir() {
                if !(e.link || other.link) {
                    folders.push((ls.path, rs.path)); // links: not followed (no loops, nothing outside)
                }
                continue;
            }
            match (left.reader.size(e), right.reader.size(other)) {
                (Some(a), Some(b)) if a != b => now.differ += 1,
                (size, _) => files.push((size.unwrap_or(u64::MAX), ls, rs)),
            }
        }
        now.differ += right_items.len() as u64;
        partial(&now);
    }
    now.listed = true;
    partial(&now);
    let totals = Some(now.totals);

    // Pass 2: the contents, small files first (most differences show soon).
    files.sort_by_key(|(size, ..)| *size);
    for (_, ls, rs) in files {
        match compare_files(&ls, &rs, stop, progress) {
            Verdict::Same => {}
            Verdict::Differ { items } => {
                now.differ += items;
                partial(&now);
            }
            // (The sizes are known even so.)
            Verdict::Failed(why) => return Outcome { verdict: Verdict::Failed(why), totals },
        }
    }
    let verdict = if now.differ == 0 { Verdict::Same } else { Verdict::Differ { items: now.differ } };
    Outcome { verdict, totals }
}

/// Runs a job.
pub fn run(job: &Job, stop: &Arc<AtomicBool>, progress: &mut dyn FnMut(u64), partial: &mut dyn FnMut(&Partial)) -> Outcome {
    if job.is_dir {
        compare_folders(&job.left, &job.right, job.case_sensitive, stop, progress, partial)
    } else {
        Outcome { verdict: compare_files(&job.left, &job.right, stop, progress), totals: None }
    }
}

/// Comparisons running on threads of their own. Dropping it stops them.
pub struct Comparer {
    inner: Arc<Inner>,
    pub started: Instant,
}

struct Inner {
    queue: Mutex<VecDeque<(usize, Job)>>,
    results: Mutex<Vec<(usize, Outcome)>>,
    /// How far the folders being compared are, by job.
    partial: Mutex<HashMap<usize, Partial>>,
    /// When the waker was last called for `partial`.
    woken: Mutex<Instant>,
    stop: Arc<AtomicBool>,
    /// Threads still working.
    running: AtomicU64,
    /// Bytes compared so far (of each side), and jobs done.
    bytes: AtomicU64,
    done: AtomicU64,
    total: usize,
    waker: crate::host::Waker,
}

impl Comparer {
    /// Starts comparing `jobs`; `waker` is called whenever there is a
    /// result to take, and when all are done.
    pub fn start(jobs: Vec<Job>, waker: crate::host::Waker) -> Comparer {
        let total = jobs.len();
        let threads = THREADS.min(total.max(1));
        let inner = Arc::new(Inner {
            queue: Mutex::new(jobs.into_iter().enumerate().collect()),
            results: Mutex::new(Vec::new()),
            partial: Mutex::new(HashMap::new()),
            woken: Mutex::new(Instant::now()),
            stop: Arc::new(AtomicBool::new(false)),
            running: AtomicU64::new(threads as u64),
            bytes: AtomicU64::new(0),
            done: AtomicU64::new(0),
            total,
            waker,
        });
        for _ in 0..threads {
            let worker = inner.clone();
            if thread::Builder::new().name("xcmd-compare".into()).spawn(move || worker.work()).is_err() {
                // Out of threads: one fewer works (with none, nothing is done).
                inner.thread_ended();
            }
        }
        Comparer { inner, started: Instant::now() }
    }

    /// The results since this was last called: each job's index (in the
    /// list given to `start`) and what it found.
    pub fn take_results(&self) -> Vec<(usize, Outcome)> {
        std::mem::take(&mut *lock(&self.inner.results))
    }

    /// How far the folders still being compared are (by job index), as
    /// it changed since this was last called.
    pub fn take_partial(&self) -> Vec<(usize, Partial)> {
        lock(&self.inner.partial).drain().collect()
    }

    pub fn is_running(&self) -> bool {
        self.inner.running.load(Ordering::Acquire) > 0
    }

    /// Jobs done, of how many, and bytes compared so far.
    pub fn progress(&self) -> (usize, usize, u64) {
        (self.inner.done.load(Ordering::Relaxed) as usize, self.inner.total, self.inner.bytes.load(Ordering::Relaxed))
    }

    /// Stops: jobs not started yet are not done (they get no result).
    pub fn stop(&self) {
        self.inner.stop.store(true, Ordering::Release);
        lock(&self.inner.queue).clear();
    }
}

impl Drop for Comparer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Inner {
    fn work(&self) {
        loop {
            let Some((i, job)) = lock(&self.queue).pop_front() else { break };
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            let outcome = run(
                &job,
                &self.stop,
                &mut |n| {
                    self.bytes.fetch_add(n, Ordering::Relaxed);
                },
                &mut |now| {
                    lock(&self.partial).insert(i, *now);
                    // A few times a second at most (and when the trees have
                    // been read: the sizes are whole).
                    let mut woken = lock(&self.woken);
                    if woken.elapsed() >= WAKE_EVERY || now.listed {
                        *woken = Instant::now();
                        drop(woken);
                        (self.waker)();
                    }
                },
            );
            self.done.fetch_add(1, Ordering::Relaxed);
            lock(&self.partial).remove(&i);
            lock(&self.results).push((i, outcome));
            (self.waker)();
        }
        self.thread_ended();
    }

    fn thread_ended(&self) {
        if self.running.fetch_sub(1, Ordering::AcqRel) == 1 {
            (self.waker)();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::source::MemSource;
    use std::sync::mpsc;
    use xcmd_protocol::{Kind, Value};

    /// A tree in memory: paths ("/a/b") to file contents, or None for folders.
    struct Tree(HashMap<String, Option<Vec<u8>>>);

    fn tree(items: &[(&str, Option<&str>)]) -> Arc<dyn Reader> {
        let mut map = HashMap::new();
        map.insert(String::new(), None);
        for (path, content) in items {
            map.insert((*path).to_owned(), content.map(|c| c.as_bytes().to_vec()));
        }
        Arc::new(Tree(map))
    }

    impl Reader for Tree {
        fn list(&self, path: &str, _stop: &Arc<AtomicBool>) -> io::Result<Vec<Entry>> {
            match self.0.get(path) {
                Some(None) => {}
                _ => return Err(io::Error::new(io::ErrorKind::NotFound, format!("No folder {path}"))),
            }
            let mut items: Vec<Entry> = self
                .0
                .iter()
                .filter(|(p, _)| p.rsplit_once('/').is_some_and(|(dir, _)| dir == path))
                .map(|(p, c)| Entry {
                    name: p.rsplit_once('/').unwrap().1.to_owned(),
                    kind: if c.is_some() { Kind::File } else { Kind::Dir },
                    hidden: false,
                    link: false,
                    values: vec![c.as_ref().map_or(Value::Null, |c| Value::Int(c.len() as i64))],
                })
                .collect();
            items.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(items)
        }

        fn open(&self, path: &str, _stop: &Arc<AtomicBool>) -> io::Result<Box<dyn ByteSource>> {
            match self.0.get(path) {
                Some(Some(bytes)) => Ok(Box::new(MemSource(bytes.clone()))),
                _ => Err(io::Error::new(io::ErrorKind::NotFound, format!("No file {path}"))),
            }
        }

        fn size(&self, entry: &Entry) -> Option<u64> {
            entry.value(0).as_i64().map(|v| v as u64)
        }

        fn join(&self, dir: &str, name: &str) -> String {
            format!("{dir}/{name}")
        }
    }

    fn side(reader: &Arc<dyn Reader>, path: &str) -> Side {
        Side { reader: reader.clone(), path: path.to_owned() }
    }

    fn stop() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    #[test]
    fn bytes_are_compared_to_the_first_difference() {
        let big = vec![7u8; BLOCK * 2 + 10];
        let mut other = big.clone();
        other[BLOCK + 5] = 8;
        let mut read = 0;
        let same = same_bytes(&mut MemSource(big.clone()), &mut MemSource(other), &AtomicBool::new(false), &mut |n| read += n).unwrap();
        assert!(!same);
        assert_eq!(read, BLOCK as u64, "stopped in the second block");
        assert!(same_bytes(&mut MemSource(big.clone()), &mut MemSource(big), &AtomicBool::new(false), &mut |_| {}).unwrap());
        assert!(!same_bytes(&mut MemSource(vec![1]), &mut MemSource(vec![1, 2]), &AtomicBool::new(false), &mut |_| {}).unwrap());
        assert!(same_bytes(&mut MemSource(Vec::new()), &mut MemSource(Vec::new()), &AtomicBool::new(false), &mut |_| {}).unwrap());
        let stopped = same_bytes(&mut MemSource(vec![1]), &mut MemSource(vec![1]), &AtomicBool::new(true), &mut |_| {});
        assert!(stopped.is_err());
    }

    #[test]
    fn files() {
        let t = tree(&[("/a", Some("hello")), ("/b", Some("hello")), ("/c", Some("hellO"))]);
        assert_eq!(compare_files(&side(&t, "/a"), &side(&t, "/b"), &stop(), &mut |_| {}), Verdict::Same);
        assert_eq!(compare_files(&side(&t, "/a"), &side(&t, "/c"), &stop(), &mut |_| {}), Verdict::Differ { items: 1 });
        assert!(matches!(compare_files(&side(&t, "/a"), &side(&t, "/gone"), &stop(), &mut |_| {}), Verdict::Failed(m) if m.contains("No file")));
    }

    #[test]
    fn folders_all_the_way_down() {
        let before = tree(&[
            ("/p", None),
            ("/p/same.txt", Some("x")),
            ("/p/edited.txt", Some("abc")),
            ("/p/gone.txt", Some("1")),
            ("/p/sub", None),
            ("/p/sub/deep.txt", Some("deep")),
            ("/p/Case.txt", Some("c")),
        ]);
        let after = tree(&[
            ("/q", None),
            ("/q/same.txt", Some("x")),
            ("/q/edited.txt", Some("abd")),
            ("/q/new.txt", Some("2")),
            ("/q/sub", None),
            ("/q/sub/deep.txt", Some("DEEP")),
            ("/q/case.txt", Some("c")),
        ]);
        let mut seen = Vec::new();
        let out = compare_folders(&side(&before, "/p"), &side(&after, "/q"), false, &stop(), &mut |_| {}, &mut |p| seen.push(*p));
        let files: Vec<(u64, u64, bool)> = seen.iter().map(|p| (p.totals[0].files, p.differ, p.listed)).collect();
        // Each folder read; then both trees read (gone and new already
        // differ); then each file found to differ, smallest first.
        assert_eq!(files, [(4, 2, false), (5, 2, false), (5, 2, true), (5, 3, true), (5, 4, true)]);
        // edited, gone, new, deep (Case.txt pairs with case.txt).
        assert_eq!(out.verdict, Verdict::Differ { items: 4 });
        let totals = out.totals.unwrap();
        assert_eq!(totals[0], Totals { bytes: 1 + 3 + 1 + 4 + 1, files: 5, folders: 1 });
        assert_eq!(totals[1].files, 5);
        // Case-sensitive: Case.txt and case.txt are two more.
        let out = compare_folders(&side(&before, "/p"), &side(&after, "/q"), true, &stop(), &mut |_| {}, &mut |_| {});
        assert_eq!(out.verdict, Verdict::Differ { items: 6 });
        // A folder and its copy.
        let copy = tree(&[("/p", None), ("/p/same.txt", Some("x")), ("/p/edited.txt", Some("abc")), ("/p/gone.txt", Some("1")), ("/p/sub", None), ("/p/sub/deep.txt", Some("deep")), ("/p/Case.txt", Some("c"))]);
        let out = compare_folders(&side(&before, "/p"), &side(&copy, "/p"), true, &stop(), &mut |_| {}, &mut |_| {});
        assert_eq!(out.verdict, Verdict::Same);
        // A folder that can't be read: no verdict, no totals.
        let out = compare_folders(&side(&before, "/p"), &side(&copy, "/nope"), true, &stop(), &mut |_| {}, &mut |_| {});
        assert!(matches!(out.verdict, Verdict::Failed(_)) && out.totals.is_none());
        // Stopped.
        let out = compare_folders(&side(&before, "/p"), &side(&copy, "/p"), true, &Arc::new(AtomicBool::new(true)), &mut |_| {}, &mut |_| {});
        assert_eq!(out.verdict, Verdict::Failed("Stopped".into()));
    }

    #[test]
    fn a_comparer_runs_jobs_on_threads_and_hands_out_results() {
        let t = tree(&[("/a", Some("1")), ("/b", Some("1")), ("/c", Some("2")), ("/d", None), ("/e", None)]);
        let job = |l: &str, r: &str, is_dir| Job { left: side(&t, l), right: side(&t, r), is_dir, case_sensitive: true };
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let c = Comparer::start(vec![job("/a", "/b", false), job("/a", "/c", false), job("/d", "/e", true)], Arc::new(move || {
            let _ = lock(&tx).send(());
        }));
        let mut results = Vec::new();
        while c.is_running() || results.len() < 3 {
            let _ = rx.recv_timeout(Duration::from_millis(50));
            results.extend(c.take_results());
            if c.started.elapsed() > Duration::from_secs(10) {
                panic!("comparer did not finish");
            }
        }
        results.sort_by_key(|(i, _)| *i);
        let verdicts: Vec<Verdict> = results.into_iter().map(|(_, o)| o.verdict).collect();
        assert_eq!(verdicts, [Verdict::Same, Verdict::Differ { items: 1 }, Verdict::Same]);
        assert_eq!(c.progress().0, 3);
    }
}
