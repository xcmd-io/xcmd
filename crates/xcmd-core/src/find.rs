//! Find files (Alt+F7): which names, sizes and dates to look for
//! ([`Criteria`]), and the search itself ([`Finder`]), which reads the tree
//! below one or more folders with ordinary `list` requests, so every plugin
//! can be searched.
//!
//! Names are read exactly as quick search and the filter read them (see
//! [`Query`]), names to leave out included: folders left out are not
//! searched.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use xcmd_protocol::{code, op, ColumnType, Entry, PluginInfo, Request, Response, Value};

use crate::host::{PluginHost, Waker};
use crate::path;
use crate::search::Query;
use crate::view::encoding::Encoding;
use crate::view::search::{escape, Needle, Pattern, Regex as TextRegex, REGEX_OVERLAP};
use crate::view::source::{ByteSource, LocalFile, PluginFile};

/// Searches stop after this many results (each costs about as much memory
/// as a row of a listing).
pub const MAX_RESULTS: usize = 1_000_000;
/// `list` requests in flight per search, for a plugin of this computer's
/// file system and for the others (network, archives).
const LOCAL_THREADS: usize = 8;
const REMOTE_THREADS: usize = 4;

// ---------------------------------------------------------------------------
// Criteria
// ---------------------------------------------------------------------------

/// Files, folders, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum What {
    #[default]
    Any,
    Files,
    Folders,
}

/// Everything a search looks for.
#[derive(Debug, Clone, Default)]
pub struct Criteria {
    /// The names to find (None: every name), and those to leave out.
    pub names: Option<Query>,
    pub what: What,
    /// How many levels below the folders searched: 0 = only the folders
    /// themselves; None = all.
    pub depth: Option<u32>,
    /// Files of at least / at most this many bytes. Folders have no size,
    /// so with either set only files are found.
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    /// Modified at or after / before this time (seconds since the Unix
    /// epoch). Items without a modification time don't match.
    pub newer_than: Option<i64>,
    pub older_than: Option<i64>,
    /// Hidden items are found, and hidden folders searched.
    pub hidden: bool,
    /// Folders that are symbolic links (or junctions) are searched too.
    /// A folder is never searched twice, so links can't make it go round
    /// in circles.
    pub follow_links: bool,
    /// Archives found are searched too (when the search is given
    /// [`Archives`] to open them with).
    pub archives: bool,
    /// Text the files found contain (or don't). Folders don't match then.
    pub content: Option<Content>,
}

/// Text a file must contain, or with `not`, must not contain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Content {
    pub text: String,
    pub match_case: bool,
    /// Only where it is a whole word (or words).
    pub whole_words: bool,
    /// `text` is a regular expression (Rust's syntax, as in the viewer).
    pub regex: bool,
    pub not: bool,
}

/// How much of a file is read at a time when looking into it.
const CONTENT_CHUNK: usize = 1024 * 1024;

impl Content {
    /// The encodings looked in: UTF-8 and UTF-16 always; with characters
    /// other than ASCII, also the Western and Central European Windows code
    /// pages (in which ASCII is the same as in UTF-8).
    fn encodings(&self) -> Vec<Encoding> {
        let mut all = vec![Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be];
        if !self.text.is_ascii() {
            all.extend([Encoding::Windows1252, Encoding::Windows1250]);
        }
        all
    }

    /// What to look for: once in each encoding. Err: why the text isn't a
    /// valid regular expression.
    pub fn patterns(&self) -> Result<Vec<Pattern>, String> {
        let mut out = Vec::new();
        if self.text.is_empty() {
            return Ok(out);
        }
        let source = if self.regex { self.text.clone() } else { escape(&self.text) };
        let source = if self.whole_words { format!(r"\b(?:{source})\b") } else { source };
        for encoding in self.encodings() {
            if self.regex || self.whole_words {
                out.push(Pattern::Regex(TextRegex::new(&source, Some(encoding), self.match_case)?));
            } else if let Some(needle) = Needle::text(&self.text, encoding, self.match_case) {
                out.push(Pattern::Plain(needle));
            }
        }
        Ok(out)
    }
}

/// Is any of `patterns` in `src`? Read a piece at a time, each piece
/// overlapping the next by the longest a match can be; `stop` breaks off
/// (an `Interrupted` error).
pub fn contains(src: &mut dyn ByteSource, patterns: &[Pattern], stop: &AtomicBool) -> io::Result<bool> {
    let overlap = patterns
        .iter()
        .map(|p| match p {
            Pattern::Plain(n) => n.max_len().saturating_sub(1),
            Pattern::Regex(_) => REGEX_OVERLAP,
        })
        .max()
        .unwrap_or(0);
    let len = src.len();
    let mut buf = vec![0u8; CONTENT_CHUNK + overlap];
    let mut offset = 0u64;
    while offset < len {
        if stop.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Stopped"));
        }
        let want = ((len - offset).min(buf.len() as u64)) as usize;
        let n = src.read_at(offset, &mut buf[..want])?;
        if patterns.iter().any(|p| p.find(&buf[..n], 0, offset).is_some()) {
            return Ok(true);
        }
        if n < want {
            break; // it got shorter
        }
        offset += CONTENT_CHUNK as u64;
    }
    Ok(false)
}

/// Where a plugin's items carry their size and modification time:
/// positions in [`Entry::values`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Slots {
    pub size: Option<usize>,
    pub modified: Option<usize>,
}

impl Slots {
    /// The first inline `size` column and the `modified` column (or else
    /// the first inline `datetime` one) of the plugin.
    pub fn of(info: &PluginInfo) -> Slots {
        let slots = info.value_slots();
        let find = |kind: ColumnType, key: Option<&str>| {
            info.columns
                .iter()
                .zip(&slots)
                .filter(|(c, s)| c.kind == kind && s.is_some() && key.is_none_or(|k| c.key == k))
                .find_map(|(_, s)| *s)
        };
        Slots {
            size: find(ColumnType::Size, None),
            modified: find(ColumnType::DateTime, Some("modified")).or_else(|| find(ColumnType::DateTime, None)),
        }
    }

    pub fn size(&self, e: &Entry) -> Option<u64> {
        let v = e.value(self.size?).as_i64()?;
        u64::try_from(v).ok()
    }

    pub fn modified(&self, e: &Entry) -> Option<i64> {
        e.value(self.modified?).as_i64()
    }
}

impl Criteria {
    /// Does item `e` match everything asked for? (Hidden items and
    /// excluded names are dealt with before, as they also decide which
    /// folders are searched.)
    pub fn accepts(&self, e: &Entry, slots: Slots) -> bool {
        let is_dir = e.is_dir();
        match self.what {
            What::Files if is_dir => return false,
            What::Folders if !is_dir => return false,
            _ => {}
        }
        // Text is in files.
        if self.content.is_some() && is_dir {
            return false;
        }
        if self.names.as_ref().is_some_and(|q| !q.matches(&e.name, is_dir)) {
            return false;
        }
        if self.min_size.is_some() || self.max_size.is_some() {
            if is_dir {
                return false;
            }
            let Some(size) = slots.size(e) else { return false };
            if self.min_size.is_some_and(|min| size < min) || self.max_size.is_some_and(|max| size > max) {
                return false;
            }
        }
        if self.newer_than.is_some() || self.older_than.is_some() {
            let Some(t) = slots.modified(e) else { return false };
            if self.newer_than.is_some_and(|n| t < n) || self.older_than.is_some_and(|o| t >= o) {
                return false;
            }
        }
        true
    }

    /// Is item `e` seen at all: neither hidden (unless asked for) nor left out?
    pub fn sees(&self, e: &Entry) -> bool {
        (self.hidden || !e.hidden) && !self.names.as_ref().is_some_and(|q| q.excluded(&e.name, e.is_dir()))
    }

    /// Is folder `e`, at `depth` below a folder searched (1 = in it), to be
    /// searched too?
    pub fn descends(&self, e: &Entry, depth: u32) -> bool {
        e.is_dir() && (!e.link || self.follow_links) && self.depth.is_none_or(|d| depth <= d)
    }
}

/// A size as typed: `1200`, `10 KB`, `1.5M`, `2 GiB` (units of 1024, as
/// sizes are shown). `Ok(None)` for nothing typed.
pub fn parse_size(text: &str) -> Result<Option<u64>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let split = text.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == ',')).unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let bad = || format!("“{text}” is not a size (for example 10 MB)");
    let number: f64 = number.replace(',', ".").parse().map_err(|_| bad())?;
    let unit = unit.trim().to_ascii_lowercase();
    let power = match unit.trim_end_matches("ib").trim_end_matches('b') {
        "" => 0,
        "k" => 1,
        "m" => 2,
        "g" => 3,
        "t" => 4,
        _ => return Err(bad()),
    };
    let bytes = number * 1024f64.powi(power);
    if !bytes.is_finite() || bytes < 0.0 || bytes > u64::MAX as f64 {
        return Err(bad());
    }
    Ok(Some(bytes.round() as u64))
}

/// A unit of time for "modified within the last …".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeUnit {
    Minutes,
    Hours,
    #[default]
    Days,
    Weeks,
}

impl TimeUnit {
    pub const ALL: [TimeUnit; 4] = [TimeUnit::Minutes, TimeUnit::Hours, TimeUnit::Days, TimeUnit::Weeks];

    pub fn seconds(self) -> i64 {
        match self {
            TimeUnit::Minutes => 60,
            TimeUnit::Hours => 3600,
            TimeUnit::Days => 86_400,
            TimeUnit::Weeks => 7 * 86_400,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TimeUnit::Minutes => "minutes",
            TimeUnit::Hours => "hours",
            TimeUnit::Days => "days",
            TimeUnit::Weeks => "weeks",
        }
    }
}

/// The time `n` (as typed) `unit`s before `now` (Unix seconds).
/// `Ok(None)` for nothing typed.
pub fn time_ago(n: &str, unit: TimeUnit, now: i64) -> Result<Option<i64>, String> {
    let n = n.trim();
    if n.is_empty() {
        return Ok(None);
    }
    let count: i64 = n.parse().ok().filter(|c| *c >= 0).ok_or_else(|| format!("“{n}” is not a number of {}", unit.label()))?;
    Ok(Some(now.saturating_sub(count.saturating_mul(unit.seconds()))))
}

// ---------------------------------------------------------------------------
// The search
// ---------------------------------------------------------------------------

/// An item found.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    /// Which of the folders searched it is below (index into the roots).
    pub root: usize,
    /// The folder it is in, in the plugin's path space.
    pub dir: String,
    /// That folder relative to the folder searched (`""`: in it). For an
    /// item in an archive, through the archive: `src\data.zip\docs`.
    pub rel: String,
    pub entry: Entry,
    /// It is in an archive: the archive file, relative to the folder
    /// searched. (`dir` is then a path in the archive's plugin.)
    pub archive: Option<String>,
}

/// How a search opens the archives it finds: with a plugin of their own
/// (a provider, as when an archive is opened in a tab), so it reads them
/// as it reads folders.
#[derive(Clone)]
pub struct Archives {
    /// Is a file of this name an archive?
    pub is_archive: fn(&str) -> bool,
    /// Is a file of this name an archive only a plugin that isn't installed
    /// opens? Such ones are skipped, and counted ([`Stats::skipped_archives`]).
    pub skipped: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    /// Starts a provider for archive `path` of plugin `source`; the flag is
    /// set when the search stops.
    #[allow(clippy::type_complexity)]
    pub open: Arc<dyn Fn(Arc<PluginHost>, String, Arc<AtomicBool>) -> io::Result<PluginHost> + Send + Sync>,
}

/// Where a search starts: a folder, an archive (searched as a folder), or
/// a file (`file`, its item: found if its contents match).
#[derive(Debug, Clone, PartialEq)]
pub struct Root {
    pub path: String,
    pub archive: bool,
    pub file: Option<Entry>,
}

impl Root {
    pub fn folder(path: impl Into<String>) -> Root {
        Root { path: path.into(), archive: false, file: None }
    }
}

impl Found {
    /// The item's full path.
    pub fn path(&self, sep: &str) -> String {
        path::join(&self.dir, &self.entry.name, sep)
    }
}

/// A folder that couldn't be read. The search goes on without it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreadable {
    pub path: String,
    pub message: String,
}

/// How far a search got.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    /// Folders read so far.
    pub folders: u64,
    /// Items seen in them (files and folders, not counting hidden or left
    /// out ones).
    pub items: u64,
    /// Items found.
    pub found: usize,
    /// The folder being read most recently, relative to the folder searched.
    pub current: String,
    /// Folders (and files looked into) that couldn't be read.
    pub unreadable: usize,
    /// Archives not searched, as only a plugin not installed opens them.
    pub skipped_archives: usize,
    /// Still searching.
    pub running: bool,
    /// Stopped by the user.
    pub stopped: bool,
    /// Stopped at [`MAX_RESULTS`].
    pub limited: bool,
    /// The folders searched, as the plugin normalized them (None until it has).
    pub roots: Vec<Option<String>>,
}

/// A running (or finished) search, on threads of its own. Dropping it stops
/// the search.
pub struct Finder {
    inner: Arc<Inner>,
    pub started: Instant,
}

struct Inner {
    host: Arc<PluginHost>,
    criteria: Criteria,
    slots: Slots,
    /// How many inline values the plugin's items have.
    inline: usize,
    archives: Option<Archives>,
    /// The text to look for in files (in each encoding), if any.
    patterns: Vec<Pattern>,
    sep: String,
    case_sensitive: bool,
    stop: Arc<AtomicBool>,
    state: Mutex<State>,
    work: Condvar,
    waker: Waker,
}

struct State {
    queue: VecDeque<Job>,
    /// Jobs being worked on.
    busy: usize,
    /// Threads still running.
    threads: usize,
    /// Folders read or being read, normalized (lower-cased for plugins
    /// whose names ignore case), so none is read twice.
    visited: HashSet<String>,
    /// Found and not taken yet (see [`Finder::take_found`]).
    found: Vec<Found>,
    unreadable: Vec<Unreadable>,
    stats: Stats,
}

/// A folder to read.
struct Job {
    root: usize,
    path: String,
    /// What a relative `path` is relative to (the folders typed only).
    base: Option<String>,
    rel: String,
    depth: u32,
    /// `path` is an archive, read with a provider of its own.
    archive: bool,
    /// `path` is this file: only its contents are looked at.
    file: Option<Entry>,
}

impl Finder {
    /// Starts searching `roots` (as typed: relative ones are relative to
    /// `base`) of `host` for what `criteria` asks. `waker` is called when the
    /// search ends; while it runs, the caller looks at it as often as it
    /// likes (see [`Finder::take_found`] and [`Finder::stats`]).
    pub fn start(host: Arc<PluginHost>, roots: Vec<String>, base: Option<String>, criteria: Criteria, waker: Waker) -> Finder {
        let roots = roots.into_iter().map(Root::folder).collect();
        Finder::start_with(host, roots, base, criteria, None, waker)
    }

    /// As [`Finder::start`], with roots that may be archives, and
    /// `archives` to open the archives found with (None: they are files
    /// like any other).
    pub fn start_with(
        host: Arc<PluginHost>,
        roots: Vec<Root>,
        base: Option<String>,
        criteria: Criteria,
        archives: Option<Archives>,
        waker: Waker,
    ) -> Finder {
        let threads = if host.info.local { LOCAL_THREADS } else { REMOTE_THREADS };
        let queue: VecDeque<Job> = roots
            .iter()
            .enumerate()
            .map(|(root, r)| Job { root, path: r.path.clone(), base: base.clone(), rel: String::new(), depth: 0, archive: r.archive, file: r.file.clone() })
            .collect();
        let stats = Stats { running: true, roots: vec![None; roots.len()], ..Stats::default() };
        let inner = Arc::new(Inner {
            slots: Slots::of(&host.info),
            inline: host.info.value_slots().iter().flatten().count(),
            archives,
            // (Not valid: the caller is told by `Content::patterns`.)
            patterns: criteria.content.as_ref().map(|c| c.patterns().unwrap_or_default()).unwrap_or_default(),
            sep: host.info.sep.clone(),
            case_sensitive: host.info.names.case_sensitive,
            host,
            criteria,
            stop: Arc::new(AtomicBool::new(false)),
            state: Mutex::new(State {
                queue,
                busy: 0,
                threads,
                visited: HashSet::new(),
                found: Vec::new(),
                unreadable: Vec::new(),
                stats,
            }),
            work: Condvar::new(),
            waker,
        });
        let mut spawned = 0;
        for _ in 0..threads {
            let worker = inner.clone();
            if thread::Builder::new().name("xcmd-find".into()).spawn(move || worker.work()).is_ok() {
                spawned += 1;
            }
        }
        if spawned < threads {
            // Fewer threads than meant (the system is out of them): the
            // others do the work. With none at all, the search ends here.
            let mut state = inner.lock();
            state.threads -= threads - spawned;
            if state.threads == 0 {
                state.stats.running = false;
                state.stats.unreadable += 1;
                let path = roots.first().map(|r| r.path.clone()).unwrap_or_default();
                state.unreadable.push(Unreadable { path, message: "Searching could not be started".to_owned() });
                drop(state);
                (inner.waker)();
            }
        }
        Finder { inner, started: Instant::now() }
    }

    /// The items found since this was last called, in the order found
    /// (folders near the top first).
    pub fn take_found(&self) -> Vec<Found> {
        std::mem::take(&mut self.inner.lock().found)
    }

    /// How far it got.
    pub fn stats(&self) -> Stats {
        self.inner.lock().stats.clone()
    }

    /// The folders that couldn't be read so far.
    pub fn unreadable(&self) -> Vec<Unreadable> {
        self.inner.lock().unreadable.clone()
    }

    pub fn is_running(&self) -> bool {
        self.inner.lock().stats.running
    }

    /// Stops searching (the requests in flight are cancelled). What was
    /// found so far stays.
    pub fn stop(&self) {
        if !self.inner.stop.swap(true, Ordering::AcqRel) {
            let mut state = self.inner.lock();
            if state.stats.running {
                state.stats.stopped = true;
            }
            drop(state);
            self.inner.work.notify_all();
        }
    }
}

impl Drop for Finder {
    fn drop(&mut self) {
        self.stop();
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// One of the search's threads: reads folders until there are none left.
    fn work(&self) {
        loop {
            let job = {
                let mut state = self.lock();
                loop {
                    if self.stopped() || (state.queue.is_empty() && state.busy == 0) {
                        break None;
                    }
                    if let Some(job) = state.queue.pop_front() {
                        state.busy += 1;
                        state.stats.current = job.rel.clone();
                        break Some(job);
                    }
                    state = self.work.wait_timeout(state, Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
                }
            };
            let Some(job) = job else { break };
            let (found, subfolders) = if job.file.is_some() {
                self.read_file(&job)
            } else if job.archive {
                self.read_archive(&job)
            } else {
                self.read(&job)
            };
            let mut state = self.lock();
            state.busy -= 1;
            if !found.is_empty() && !self.stopped() {
                let room = MAX_RESULTS.saturating_sub(state.stats.found);
                let take = found.len().min(room);
                state.stats.found += take;
                state.found.extend(found.into_iter().take(take));
                if state.stats.found >= MAX_RESULTS {
                    state.stats.limited = true;
                    self.stop.store(true, Ordering::Release);
                }
            }
            state.queue.extend(subfolders);
            drop(state);
            self.work.notify_all();
        }
        let mut state = self.lock();
        state.threads -= 1;
        if state.threads == 0 {
            state.stats.running = false;
            state.queue.clear();
            drop(state);
            self.work.notify_all();
            (self.waker)();
        }
    }

    /// Reads `job`'s folder: what is found in it, and its folders to read next.
    fn read(&self, job: &Job) -> (Vec<Found>, Vec<Job>) {
        let mut found = Vec::new();
        let mut subfolders = Vec::new();
        let id = self.host.next_id();
        let request = Request::List { id, path: job.path.clone(), base: job.base.clone() };
        let mut replies = match self.host.request(&request) {
            Ok(replies) => replies,
            Err(error) => {
                self.unreadable(&job.path, error.to_string());
                return (found, subfolders);
            }
        };
        // Until the plugin says where this is (`location`), the path as asked.
        let mut dir = job.path.clone();
        let mut counted = false;
        loop {
            if self.stopped() {
                return (found, subfolders); // dropping `replies` cancels the request
            }
            match replies.recv_timeout(Duration::from_millis(100)) {
                Ok(Response::Location { path, .. }) => {
                    let key = if self.case_sensitive { path.clone() } else { path.to_lowercase() };
                    let mut state = self.lock();
                    if !state.visited.insert(key) {
                        return (found, subfolders); // read already (a link, or a folder typed twice)
                    }
                    if job.depth == 0 {
                        state.stats.roots[job.root] = Some(path.clone());
                    }
                    state.stats.folders += 1;
                    counted = true;
                    drop(state);
                    dir = path;
                }
                Ok(Response::Items { items, .. }) => {
                    if !counted {
                        // A plugin that sends no `location`.
                        let key = if self.case_sensitive { dir.clone() } else { dir.to_lowercase() };
                        let mut state = self.lock();
                        if !state.visited.insert(key) {
                            return (found, subfolders);
                        }
                        state.stats.folders += 1;
                        counted = true;
                    }
                    let c = &self.criteria;
                    let mut seen = 0;
                    let mut skipped = 0;
                    for e in items {
                        if !c.sees(&e) {
                            continue;
                        }
                        seen += 1;
                        if c.descends(&e, job.depth + 1) {
                            subfolders.push(Job {
                                root: job.root,
                                path: path::join(&dir, &e.name, &self.sep),
                                base: None,
                                rel: path::join(&job.rel, &e.name, &self.sep),
                                depth: job.depth + 1,
                                archive: false,
                                file: None,
                            });
                        }
                        // An archive: read as a folder, by a job of its own.
                        let archive = !e.is_dir() && self.archives.as_ref().is_some_and(|a| (a.is_archive)(&e.name));
                        if !archive && !e.is_dir() && self.archives.as_ref().is_some_and(|a| (a.skipped)(&e.name)) {
                            skipped += 1;
                        }
                        if archive && c.depth.is_none_or(|d| job.depth < d) {
                            subfolders.push(Job {
                                root: job.root,
                                path: path::join(&dir, &e.name, &self.sep),
                                base: None,
                                rel: path::join(&job.rel, &e.name, &self.sep),
                                depth: job.depth + 1,
                                archive: true,
                                file: None,
                            });
                        }
                        if c.accepts(&e, self.slots) && self.content_matches(&self.host, &path::join(&dir, &e.name, &self.sep)) {
                            found.push(Found { root: job.root, dir: dir.clone(), rel: job.rel.clone(), entry: e, archive: None });
                        }
                    }
                    let mut state = self.lock();
                    state.stats.items += seen;
                    state.stats.skipped_archives += skipped;
                    drop(state);
                    // Long folders: what was found so far shows already.
                    if found.len() >= 256 {
                        let mut state = self.lock();
                        let room = MAX_RESULTS.saturating_sub(state.stats.found);
                        let take = found.len().min(room);
                        state.stats.found += take;
                        state.found.extend(found.drain(..).take(take));
                        if state.stats.found >= MAX_RESULTS {
                            state.stats.limited = true;
                            self.stop.store(true, Ordering::Release);
                        }
                    }
                }
                Ok(Response::Done { .. }) => break,
                Ok(Response::Error { message, code, .. }) => {
                    if code.as_deref() != Some(code::CANCELLED) {
                        self.unreadable(&dir, message);
                    }
                    break;
                }
                Ok(_) => {} // shell context, progress…
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.unreadable(&dir, "The plugin stopped".to_owned());
                    break;
                }
            }
        }
        (found, subfolders)
    }

    /// Reads archive `job.path` (a file of the plugin searched) with a
    /// provider of its own, all of it, as it reads a folder and those in
    /// it. The archives in it are not opened. One job does all of an
    /// archive, so no more providers run at a time than there are threads.
    fn read_archive(&self, job: &Job) -> (Vec<Found>, Vec<Job>) {
        let mut found = Vec::new();
        let Some(archives) = &self.archives else { return (found, Vec::new()) };
        let host = match (archives.open)(self.host.clone(), job.path.clone(), self.stop.clone()) {
            Ok(host) => Arc::new(host),
            Err(error) => {
                if !self.stopped() {
                    self.unreadable(&job.path, error.to_string());
                }
                return (found, Vec::new());
            }
        };
        let slots = Slots::of(&host.info);
        let c = &self.criteria;
        // (path in the archive, it relative to the folder searched, depth)
        let mut stack = vec![(host.info.home.clone(), job.rel.clone(), job.depth)];
        while let Some((dir, rel, depth)) = stack.pop() {
            if self.stopped() {
                break;
            }
            self.lock().stats.current = rel.clone();
            let items = match self.list_all(&host, &dir) {
                Ok(items) => items,
                Err(_) if self.stopped() => break,
                Err(message) => {
                    self.unreadable(&format!("{} ({dir})", job.path), message);
                    continue;
                }
            };
            let mut seen = 0;
            for e in items {
                if !c.sees(&e) {
                    continue;
                }
                seen += 1;
                if c.descends(&e, depth + 1) {
                    stack.push((path::join(&dir, &e.name, &host.info.sep), path::join(&rel, &e.name, &self.sep), depth + 1));
                }
                if c.accepts(&e, slots) && self.content_matches(&host, &path::join(&dir, &e.name, &host.info.sep)) {
                    let entry = self.translate(e, slots);
                    found.push(Found { root: job.root, dir: dir.clone(), rel: rel.clone(), entry, archive: Some(job.rel.clone()) });
                }
            }
            let mut state = self.lock();
            state.stats.folders += 1;
            state.stats.items += seen;
        }
        (found, Vec::new())
    }

    /// A file to look into (a selected one): found if its contents match.
    fn read_file(&self, job: &Job) -> (Vec<Found>, Vec<Job>) {
        let mut found = Vec::new();
        let Some(entry) = job.file.clone() else { return (found, Vec::new()) };
        self.lock().stats.items += 1;
        if self.content_matches(&self.host, &job.path) {
            let dir = path::parent(&job.path, &self.sep).unwrap_or_default();
            found.push(Found { root: job.root, dir, rel: String::new(), entry, archive: None });
        }
        (found, Vec::new())
    }

    /// Does file `path` of `host` have the text looked for in it (or, with
    /// `not`, not)? True when no text is looked for. A file that can't be
    /// read doesn't match, and is reported (as a folder that can't be).
    fn content_matches(&self, host: &Arc<PluginHost>, path: &str) -> bool {
        let Some(content) = &self.criteria.content else { return true };
        if self.patterns.is_empty() {
            return true;
        }
        let opened: io::Result<Box<dyn ByteSource>> = if host.info.local {
            LocalFile::open(std::path::Path::new(path)).map(|f| Box::new(f) as Box<dyn ByteSource>)
        } else if host.info.supports(op::READ) {
            PluginFile::open(host.clone(), path.to_owned(), self.stop.clone()).map(|f| Box::new(f) as Box<dyn ByteSource>)
        } else {
            return false; // can't be read here
        };
        let result = opened.and_then(|mut src| contains(src.as_mut(), &self.patterns, &self.stop));
        match result {
            Ok(found) => found != content.not,
            Err(error) => {
                if !self.stopped() {
                    self.unreadable(path, error.to_string());
                }
                false
            }
        }
    }

    /// All the items of folder `path` of `host` (an archive's provider).
    fn list_all(&self, host: &Arc<PluginHost>, path: &str) -> Result<Vec<Entry>, String> {
        let id = host.next_id();
        let request = Request::List { id, path: path.to_owned(), base: None };
        let mut replies = host.request(&request).map_err(|e| e.to_string())?;
        let mut items = Vec::new();
        loop {
            if self.stopped() {
                return Err("Stopped".to_owned()); // dropping `replies` cancels it
            }
            match replies.recv_timeout(Duration::from_millis(100)) {
                Ok(Response::Items { items: more, .. }) => items.extend(more),
                Ok(Response::Done { .. }) => return Ok(items),
                Ok(Response::Error { message, .. }) => return Err(message),
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err("The archive's plugin stopped".to_owned()),
            }
        }
    }

    /// Item `e` of an archive's provider (whose columns are `from`), with
    /// its size and modification time where the searched plugin's items
    /// have them, so it fits in a list of those.
    fn translate(&self, mut e: Entry, from: Slots) -> Entry {
        let (size, modified) = (from.size(&e), from.modified(&e));
        let mut values = vec![Value::Null; self.inline];
        if let (Some(i), Some(size)) = (self.slots.size, size) {
            values[i] = Value::Int(size.min(i64::MAX as u64) as i64);
        }
        if let (Some(i), Some(modified)) = (self.slots.modified, modified) {
            values[i] = Value::Int(modified);
        }
        e.values = values;
        e
    }

    fn unreadable(&self, path: &str, message: String) {
        let mut state = self.lock();
        state.stats.unreadable += 1;
        state.unreadable.push(Unreadable { path: path.to_owned(), message });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xcmd_protocol::{Kind, Value};

    fn names(text: &str) -> Option<Query> {
        Query::parse(text).unwrap()
    }

    fn file(name: &str) -> Entry {
        Entry { name: name.into(), kind: Kind::File, hidden: false, link: false, values: Vec::new() }
    }

    #[test]
    fn names_are_read_as_quick_search_reads_them() {
        let c = Criteria { names: names("rep | *.bak"), ..Criteria::default() };
        assert!(c.accepts(&file("Report.pdf"), Slots::default()));
        assert!(!c.accepts(&file("Q3 report.pdf"), Slots::default()), "from the start");
        assert!(!c.accepts(&file("report.bak"), Slots::default()) && !c.sees(&file("x.bak")));
        let mut dir = file("target");
        dir.kind = Kind::Dir;
        let c = Criteria { names: names("*.rs | target/"), ..Criteria::default() };
        assert!(!c.sees(&dir), "a folder left out isn't searched");
        assert!(Criteria::default().accepts(&file("anything"), Slots::default()), "no names: all");
    }

    #[test]
    fn content_is_found_in_any_encoding_and_across_pieces() {
        use crate::view::source::MemSource;
        let stop = AtomicBool::new(false);
        let has = |text: &str, bytes: Vec<u8>, c: Content| {
            let p = Content { text: text.into(), ..c }.patterns().unwrap();
            contains(&mut MemSource(bytes), &p, &stop).unwrap()
        };
        let any = Content::default;
        assert!(has("Žltý kôň", "xx žltý KÔŇ yy".as_bytes().to_vec(), any()), "UTF-8, any case");
        let utf16: Vec<u8> = "xx Žltý kôň yy".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert!(has("Žltý kôň", utf16, any()), "UTF-16 LE");
        assert!(has("Žltý kôň", vec![0x8E, b'l', b't', 0xFD, b' ', b'k', 0xF4, 0xF2], any()), "Windows-1250");
        assert!(!has("missing", b"nothing here".to_vec(), any()));
        // A match across two pieces is found.
        let mut big = vec![b'.'; CONTENT_CHUNK - 3];
        big.extend_from_slice(b"needle");
        big.extend(vec![b'.'; 100]);
        assert!(has("needle", big, any()));
        let words = || Content { whole_words: true, match_case: true, ..Content::default() };
        assert!(!has("cat", b"concatenate Cat".to_vec(), words()), "whole words, case");
        assert!(has("cat", b"a cat!".to_vec(), words()));
        let regex = || Content { regex: true, ..Content::default() };
        assert!(has(r"fn \w+\(", b"pub fn main() {}".to_vec(), regex()));
        assert!(Content { text: "(".into(), regex: true, ..Content::default() }.patterns().is_err());
        assert!(Content::default().patterns().unwrap().is_empty(), "no text: nothing to look for");
        // Stopping breaks off.
        let stopped = AtomicBool::new(true);
        let p = Content { text: "x".into(), ..Content::default() }.patterns().unwrap();
        assert!(contains(&mut MemSource(b"x".to_vec()), &p, &stopped).is_err());
    }

    #[test]
    fn with_content_only_files_match() {
        let mut dir = file("src");
        dir.kind = Kind::Dir;
        let c = Criteria { content: Some(Content { text: "x".into(), ..Content::default() }), ..Criteria::default() };
        assert!(!c.accepts(&dir, Slots::default()) && c.accepts(&file("a.rs"), Slots::default()));
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size(""), Ok(None));
        assert_eq!(parse_size("1200"), Ok(Some(1200)));
        assert_eq!(parse_size("10 KB"), Ok(Some(10 * 1024)));
        assert_eq!(parse_size("1,5M"), Ok(Some(1_572_864)));
        assert_eq!(parse_size("2 GiB"), Ok(Some(2 << 30)));
        assert_eq!(parse_size("3b"), Ok(Some(3)));
        assert!(parse_size("ten").is_err() && parse_size("5 parsecs").is_err());
    }

    #[test]
    fn times() {
        assert_eq!(time_ago("", TimeUnit::Days, 1000), Ok(None));
        assert_eq!(time_ago("2", TimeUnit::Hours, 10_000), Ok(Some(10_000 - 7200)));
        assert!(time_ago("-1", TimeUnit::Days, 0).is_err() && time_ago("x", TimeUnit::Days, 0).is_err());
    }

    #[test]
    fn criteria() {
        let slots = Slots { size: Some(0), modified: Some(1) };
        let mut e = file("big.iso");
        e.values = vec![Value::Int(5000), Value::Int(100)];
        let mut c = Criteria { names: names("*.iso"), ..Criteria::default() };
        assert!(c.accepts(&e, slots));
        c.min_size = Some(4000);
        c.max_size = Some(6000);
        assert!(c.accepts(&e, slots));
        c.max_size = Some(4500);
        assert!(!c.accepts(&e, slots));
        c.max_size = None;
        c.newer_than = Some(100);
        assert!(c.accepts(&e, slots));
        c.older_than = Some(100);
        assert!(!c.accepts(&e, slots), "older_than is exclusive");
        let mut dir = file("iso");
        dir.kind = Kind::Dir;
        let sized = Criteria { min_size: Some(1), ..Criteria::default() };
        assert!(!sized.accepts(&dir, slots), "folders have no size");
        let files = Criteria { what: What::Files, ..Criteria::default() };
        assert!(!files.accepts(&dir, slots) && files.accepts(&e, slots));

        let mut hidden = file(".cache");
        hidden.hidden = true;
        assert!(!Criteria::default().sees(&hidden) && Criteria { hidden: true, ..Criteria::default() }.sees(&hidden));
        dir.link = true;
        assert!(!Criteria::default().descends(&dir, 1));
        dir.link = false;
        assert!(Criteria { depth: Some(1), ..Criteria::default() }.descends(&dir, 1));
        assert!(!Criteria { depth: Some(0), ..Criteria::default() }.descends(&dir, 1));
    }
}
