//! Compare mode's *Copy differences*: brings one folder up to date with
//! the other. What to copy is worked out first ([`plan`]), all the way
//! down, by the rules of compare mode; then the groups the user chose are
//! copied ([`run`]).
//!
//! Nothing is ever deleted, and nothing is copied over that isn't as the
//! plan saw it: a copy's question about an existing file is answered here,
//! `overwrite` only if the file there is still the one compared.
//!
//! The copying itself is the usual one: the plugin's own `copy` within a
//! plugin, and the writes of copies between plugins ([`Clashes`]) else.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use xcmd_protocol::{ask, code, op, Entry, ItemInfo, Request, Response};

use crate::clash::{Answer, Clashes, Placed, Step};
use crate::compare::{self, name_key, Options, Side};
use crate::compare_content::{PluginReader, Reader};
use crate::cross_transfer::{check_component, ensure_directory, preparing, set_folder_time};
use crate::find::Slots;
use crate::host::PluginHost;
use crate::path;
use crate::view::source::{ByteSource, LocalFile, PluginFile};

/// How long a stopped copy may take to answer before it is left alone.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// A size (bytes) and time (Unix seconds), as far as they are known.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    pub size: Option<i64>,
    pub modified: Option<i64>,
}

/// Why a file is copied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    /// Only at the source.
    New,
    /// Changed, and later at the source.
    Newer,
    /// Changed, and later at the target.
    Older,
    /// Changed, but the times don't tell which is newer.
    Unclear,
}

impl Group {
    pub const ALL: [Group; 4] = [Group::New, Group::Newer, Group::Older, Group::Unclear];
}

/// Why an item is never copied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// A folder that can't be read, here or there.
    Unreadable,
    Link,
    /// A file on one side, a folder of the same name on the other.
    OtherKind,
    /// Its name stands for more than one item.
    Ambiguous,
    /// The target can't have an item of that name.
    Name,
}

/// What to compare, and where to copy to.
pub struct Job {
    pub source: Arc<PluginHost>,
    pub source_dir: String,
    pub target: Arc<PluginHost>,
    pub target_dir: String,
    /// The target folder isn't there: the folders to make first, down to
    /// it. Empty: it is there.
    pub missing: Vec<String>,
    /// Only these items of the folders (by [`name_key`]); None: all.
    pub only: Option<HashSet<String>>,
    /// Compare mode's rules, the source being the left side.
    pub options: Options,
    /// What comparing contents found (the same bytes or not), by the two
    /// paths, for items that are still as they were then (a folder's size
    /// is None).
    pub contents: HashMap<(String, String), ([Seen; 2], bool)>,
}

/// A folder in the plan. The first is the compared one.
#[derive(Debug)]
pub struct Folder {
    pub source: String,
    pub target: String,
    /// Relative to the compared folder (`""`: it).
    pub shown: String,
    /// It isn't at the target.
    pub new: bool,
    modified: Option<i64>,
    parent: Option<usize>,
    /// Nothing in it is left out: a new one can be copied as it is.
    whole: bool,
}

#[derive(Debug)]
pub struct File {
    /// The folder it is in (its number in [`Plan::folders`]).
    pub folder: usize,
    pub name: String,
    /// Its name at the target (which may differ in case).
    pub target_name: String,
    /// Relative to the compared folder.
    pub shown: String,
    pub group: Group,
    source: Seen,
    /// What is at the target.
    target: Option<Seen>,
}

impl File {
    pub fn size(&self) -> u64 {
        self.source.size.and_then(|size| u64::try_from(size).ok()).unwrap_or(0)
    }
}

/// How much is in a group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Total {
    pub files: usize,
    pub folders: usize,
    pub bytes: u64,
}

/// What differs, all the way down.
pub struct Plan {
    source: Arc<PluginHost>,
    target: Arc<PluginHost>,
    missing: Vec<String>,
    /// Those on both sides and the new ones, each before what is in it.
    pub folders: Vec<Folder>,
    pub files: Vec<File>,
    /// What isn't copied, and why (paths as [`File::shown`]).
    pub left_out: Vec<(Why, String)>,
}

impl Plan {
    pub fn total(&self, group: Group) -> Total {
        let mut total = Total::default();
        for file in self.files.iter().filter(|file| file.group == group) {
            total.files += 1;
            total.bytes = total.bytes.saturating_add(file.size());
        }
        if group == Group::New {
            total.folders = self.folders.iter().filter(|folder| folder.new).count();
        }
        total
    }

    /// Leaves out folder `at` as a whole copy (something in it isn't
    /// copied), and those it is in.
    fn not_whole(&mut self, at: Option<usize>) {
        let mut at = at;
        while let Some(i) = at {
            self.folders[i].whole = false;
            at = self.folders[i].parent;
        }
    }
}

/// A folder still to be read.
struct Todo {
    folder: Folder,
    /// Its contents were compared and are the same.
    same: bool,
}

struct End {
    reader: PluginReader,
    slots: Slots,
}

impl End {
    fn new(host: &Arc<PluginHost>) -> Self {
        End { reader: PluginReader::new(host.clone()), slots: Slots::of(&host.info) }
    }

    fn seen(&self, e: &Entry) -> Seen {
        let size = if e.is_dir() { None } else { self.slots.size(e).and_then(|size| i64::try_from(size).ok()) };
        Seen { size, modified: self.slots.modified(e) }
    }
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "Stopped")
}

fn below(dir: &str, name: &str, sep: &str) -> String {
    if dir.is_empty() { name.to_owned() } else { format!("{dir}{sep}{name}") }
}

/// Reads both sides all the way down and works out what differs. `read` is
/// told the number of folders read so far.
pub fn plan(job: &Job, stop: &Arc<AtomicBool>, read: &dyn Fn(usize)) -> io::Result<Plan> {
    let (source, target) = (End::new(&job.source), End::new(&job.target));
    let sep = &job.source.info.sep;
    let mut plan = Plan {
        source: job.source.clone(),
        target: job.target.clone(),
        missing: job.missing.clone(),
        folders: Vec::new(),
        files: Vec::new(),
        left_out: Vec::new(),
    };
    let mut todo = vec![Todo {
        folder: Folder {
            source: job.source_dir.clone(),
            target: job.target_dir.clone(),
            shown: String::new(),
            new: !job.missing.is_empty(),
            modified: None,
            parent: None,
            whole: false,
        },
        same: false,
    }];
    let mut done = 0;
    while let Some(Todo { folder, same }) = todo.pop() {
        if stop.load(Ordering::Acquire) {
            return Err(stopped());
        }
        let root = folder.parent.is_none();
        let listed = source.reader.list(&folder.source, stop).and_then(|items| {
            let there = if folder.new { Vec::new() } else { target.reader.list(&folder.target, stop)? };
            Ok((items, there))
        });
        done += 1;
        read(done);
        let (mut items, there) = match listed {
            Ok(listed) => listed,
            Err(error) if root || error.kind() == io::ErrorKind::Interrupted => return Err(error),
            // Nothing in it can be told from what is missing.
            Err(_) => {
                plan.not_whole(folder.parent);
                plan.left_out.push((Why::Unreadable, folder.shown));
                continue;
            }
        };
        items.sort_by_cached_key(|e| (e.name.to_lowercase(), e.name.clone()));
        let at = plan.folders.len();
        let (dir, target_dir, shown_dir, new) = (folder.source.clone(), folder.target.clone(), folder.shown.clone(), folder.new);
        plan.folders.push(folder);

        // Paired by name and kind, as compare mode pairs rows.
        let key = |e: &Entry| (e.is_dir(), name_key(&e.name, job.options.case_sensitive));
        let mut names: HashMap<(bool, String), usize> = HashMap::new();
        for e in &items {
            *names.entry(key(e)).or_default() += 1;
        }
        let mut others: HashMap<(bool, String), Vec<&Entry>> = HashMap::new();
        for e in &there {
            others.entry(key(e)).or_default().push(e);
        }
        let mut below_here = Vec::new();
        for e in &items {
            let key = key(e);
            if root && job.only.as_ref().is_some_and(|only| !only.contains(&key.1)) {
                continue;
            }
            let shown = below(&shown_dir, &e.name, sep);
            let other = others.get(&key).map(Vec::as_slice).unwrap_or_default();
            let other_kind = others.contains_key(&(!key.0, key.1.clone())) || names.contains_key(&(!key.0, key.1.clone()));
            let info = &job.target.info;
            let why = if e.link || other.iter().any(|o| o.link) {
                Some(Why::Link)
            } else if names[&key] > 1 || other.len() > 1 {
                Some(Why::Ambiguous)
            } else if other_kind {
                Some(Why::OtherKind)
            } else if other.is_empty() && check_component(&e.name, &info.sep, &info.names).is_err() {
                Some(Why::Name)
            } else {
                None
            };
            if let Some(why) = why {
                plan.not_whole(Some(at));
                plan.left_out.push((why, shown));
                continue;
            }
            let other = other.first().copied();
            let target_name = other.map_or(&e.name, |o| &o.name).clone();
            let (here, there) = (source.seen(e), other.map(|o| target.seen(o)));
            let paths = (source.reader.join(&dir, &e.name), target.reader.join(&target_dir, &target_name));
            // What comparing contents found, if both are still as then.
            let compared = there.and_then(|there| job.contents.get(&paths).filter(|(seen, _)| *seen == [here, there]).map(|(_, same)| *same));
            if e.is_dir() {
                below_here.push(Todo {
                    folder: Folder {
                        source: paths.0,
                        target: paths.1,
                        shown,
                        new: new || other.is_none(),
                        modified: here.modified,
                        parent: Some(at),
                        whole: other.is_none(),
                    },
                    same: same || compared == Some(true),
                });
                continue;
            }
            let group = match there {
                None => Group::New,
                Some(there) => {
                    let sizes = [here.size, there.size];
                    let resized = matches!(sizes, [Some(a), Some(b)] if a != b);
                    let newer = compare::newer(sizes, [here.modified, there.modified], &job.options);
                    let same = !resized && compared.or(same.then_some(true)).unwrap_or(newer.is_none());
                    match newer {
                        _ if same => continue,
                        Some(Side::Left) => Group::Newer,
                        Some(Side::Right) => Group::Older,
                        None => Group::Unclear,
                    }
                }
            };
            plan.files.push(File { folder: at, name: e.name.clone(), target_name, shown, group, source: here, target: there });
        }
        todo.extend(below_here.into_iter().rev());
    }
    Ok(plan)
}

/// What was copied.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub files: usize,
    pub folders: usize,
    /// Left as they are: not what was compared any more.
    pub changed: usize,
    /// Left out by the user, after an error.
    pub skipped: usize,
}

/// Is the file there `now` still the one the plan saw?
fn as_seen(seen: Option<Seen>, now: Option<ItemInfo>) -> bool {
    let (Some(seen), Some(now)) = (seen, now) else { return false };
    let same = |a: Option<i64>, b: Option<i64>| a.is_none() || b.is_none() || a == b;
    !now.is_dir && same(seen.size, now.size.and_then(|size| i64::try_from(size).ok())) && same(seen.modified, now.modified)
}

fn answer_for(as_planned: bool) -> &'static str {
    if as_planned { "overwrite" } else { "skip" }
}

/// Progress: what is done, of everything chosen.
struct Progress<'a> {
    id: u64,
    send: &'a dyn Fn(Response),
    total: u64,
    total_bytes: u64,
    done: Cell<u64>,
    bytes: Cell<u64>,
    sent: Cell<Option<Instant>>,
}

impl Progress<'_> {
    /// `done` and `bytes` more than what is finished, ten times a second
    /// at most.
    fn tell(&self, done: u64, bytes: u64, current: &str, skipped: usize) {
        if self.sent.get().is_some_and(|at| at.elapsed() < Duration::from_millis(100)) {
            return;
        }
        self.sent.set(Some(Instant::now()));
        (self.send)(Response::Progress {
            id: self.id,
            done: (self.done.get() + done).min(self.total),
            total: Some(self.total),
            bytes: self.bytes.get().saturating_add(bytes).min(self.total_bytes),
            total_bytes: Some(self.total_bytes),
            current: Some(current.to_owned()),
            skipped: skipped as u64,
            waiting: None,
        });
    }

    fn finished(&self, items: usize, bytes: u64) {
        self.done.set(self.done.get() + items as u64);
        self.bytes.set(self.bytes.get().saturating_add(bytes));
    }
}

/// A copy the plugin makes itself, and the user's part in it.
struct Own<'a> {
    id: u64,
    host: &'a Arc<PluginHost>,
    answers: &'a Receiver<Answer>,
    cancelled: &'a AtomicBool,
    send: &'a dyn Fn(Response),
    /// The number of the last question passed on.
    q: Cell<u64>,
    /// Answers given for the rest, by the kind of question.
    always: RefCell<HashMap<String, String>>,
}

/// Told how far a plugin's own copy is: items and bytes done, the item it
/// is on, and how many were skipped.
type Tell<'a> = &'a dyn Fn(u64, u64, Option<&str>, usize);

/// How a plugin's own copy went.
#[derive(Default)]
struct Copied {
    /// The items finished.
    items: HashSet<String>,
    skipped: usize,
    /// Of those, files that weren't as planned.
    changed: usize,
}

impl Own<'_> {
    /// Copies `names` from folder `from` to `to`. `expected`: what each
    /// file that is there already looks like. `copied` is filled as it
    /// goes, also when it fails.
    #[allow(clippy::too_many_arguments)]
    fn copy(
        &self,
        from: &str,
        to: &str,
        names: Vec<String>,
        rename_to: Option<String>,
        expected: &HashMap<&str, Option<Seen>>,
        copied: &mut Copied,
        tell: Tell<'_>,
    ) -> io::Result<()> {
        let id = self.host.next_id();
        let sep = &self.host.info.sep;
        let mut replies = self.host.request(&Request::Copy { id, path: from.to_owned(), names, dst: to.to_owned(), rename_to, move_items: false })?;
        let answer = |q: u64, choice: &str| self.host.send(&Request::Answer { id: self.host.next_id(), target: id, q, choice: choice.to_owned(), all: false });
        // The user's answer awaited: our number, the plugin's, the kind.
        let mut asked: Option<(u64, u64, String)> = None;
        let mut stopping: Option<Instant> = None;
        loop {
            if self.cancelled.load(Ordering::Acquire) && stopping.is_none() {
                self.host.cancel(id);
                stopping = Some(Instant::now());
            }
            if stopping.is_some_and(|since| since.elapsed() > STOP_TIMEOUT) {
                return Err(stopped());
            }
            if let Some((q, theirs, kind)) = &asked {
                if let Some((_, choice, all)) = self.answers.try_iter().find(|(answered, ..)| answered == q) {
                    if all {
                        self.always.borrow_mut().insert(kind.clone(), choice.clone());
                    }
                    answer(*theirs, &choice)?;
                    asked = None;
                }
            }
            match replies.recv_timeout(Duration::from_millis(50)) {
                Ok(Response::Done { .. }) => return Ok(()),
                Ok(Response::Error { .. }) if stopping.is_some() => return Err(stopped()),
                Ok(Response::Error { code, message, .. }) => {
                    let kind = match code.as_deref() {
                        Some(code::CANCELLED) => io::ErrorKind::Interrupted,
                        Some(code::NOT_FOUND) => io::ErrorKind::NotFound,
                        Some(code::ACCESS_DENIED) => io::ErrorKind::PermissionDenied,
                        _ => io::ErrorKind::Other,
                    };
                    return Err(io::Error::new(kind, message));
                }
                Ok(Response::Item { name, .. }) => {
                    copied.items.insert(name);
                }
                Ok(Response::Progress { done, total, bytes, current, skipped, .. }) => {
                    copied.skipped = skipped as usize;
                    // (While it counts, nothing is done yet.)
                    let (done, bytes) = if total.is_some() { (done, bytes) } else { (0, 0) };
                    tell(done, bytes, current.as_deref(), copied.skipped);
                }
                Ok(Response::Ask { q, kind, name, message, choices, all, src, dst, .. }) => {
                    if kind == ask::EXISTS {
                        // (Its name may come with a path.)
                        let seen = expected.get(path::file_name(&name, sep).as_str()).copied().flatten();
                        let same = as_seen(seen, dst);
                        copied.changed += usize::from(!same);
                        answer(q, answer_for(same))?;
                        continue;
                    }
                    let known = self.always.borrow().get(&kind).filter(|choice| choices.iter().any(|c| c.key == **choice)).cloned();
                    if let Some(choice) = known {
                        answer(q, &choice)?;
                        continue;
                    }
                    self.q.set(self.q.get() + 1);
                    asked = Some((self.q.get(), q, kind.clone()));
                    (self.send)(Response::Ask { id: self.id, q: self.q.get(), kind, name, message, choices, all, src, dst });
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(io::Error::other("The plugin stopped while copying")),
            }
        }
    }
}

/// Copies what `plan` found, of the groups `chosen` (in the order of
/// [`Group::ALL`]). Answers to other questions than those about existing
/// files come through `answers`; `outcome` says what was done, as it is
/// done.
#[allow(clippy::too_many_arguments)]
pub fn run(
    plan: &Plan,
    chosen: [bool; 4],
    id: u64,
    answers: &Receiver<Answer>,
    cancelled: &Arc<AtomicBool>,
    outcome: &Mutex<Outcome>,
    send: &dyn Fn(Response),
) -> io::Result<()> {
    let is_chosen = |group: Group| Group::ALL.iter().position(|g| *g == group).is_some_and(|i| chosen[i]);
    let note = |change: &dyn Fn(&mut Outcome)| change(&mut outcome.lock().unwrap_or_else(|e| e.into_inner()));
    let mut files: Vec<Vec<&File>> = plan.folders.iter().map(|_| Vec::new()).collect();
    for file in plan.files.iter().filter(|file| is_chosen(file.group)) {
        files[file.folder].push(file);
    }
    let new = is_chosen(Group::New);
    let count: usize = files.iter().map(Vec::len).sum();
    let folders = if new { plan.folders.iter().filter(|folder| folder.new).count() } else { 0 };
    let progress = Progress {
        id,
        send,
        total: (count + folders) as u64,
        total_bytes: files.iter().flatten().fold(0, |sum, file| sum.saturating_add(file.size())),
        done: Cell::new(0),
        bytes: Cell::new(0),
        sent: Cell::new(None),
    };
    let (source, target) = (&plan.source, &plan.target);
    let sep = &source.info.sep;
    let own = (Arc::ptr_eq(source, target) && source.info.supports(op::COPY)).then(|| Own {
        id,
        host: source,
        answers,
        cancelled,
        send,
        q: Cell::new(0),
        always: RefCell::default(),
    });

    // Copies between plugins ask through here, and are answered at once:
    // `there` is what the plan saw of the file being written.
    let there = Cell::new(None::<Seen>);
    let (answer, answered) = std::sync::mpsc::channel();
    let intercept = |response: Response| {
        if let Response::Ask { q, dst, .. } = response {
            let _ = answer.send((q, answer_for(as_seen(there.get(), dst)).to_owned(), false));
        }
    };
    let mut clashes = Clashes::new(id, &answered, cancelled, &intercept);

    if new {
        for folder in &plan.missing {
            ensure_directory(target, folder, cancelled)?;
        }
    }
    // Folder times are set once everything in them is written.
    let mut times = Vec::new();
    // Folders copied with all they hold.
    let mut covered = vec![false; plan.folders.len()];
    for (i, folder) in plan.folders.iter().enumerate() {
        if cancelled.load(Ordering::Acquire) {
            return Err(stopped());
        }
        if folder.parent.is_some_and(|parent| covered[parent]) {
            covered[i] = true;
            continue;
        }
        if folder.new && !new {
            continue;
        }
        if let (Some(own), true, Some(parent)) = (&own, folder.new && folder.whole, folder.parent) {
            covered[i] = true;
            // (Those in it come right after it.)
            let held = 1 + plan.folders[i + 1..].iter().take_while(|inside| inside.parent.is_some_and(|parent| parent >= i)).count();
            let (mut n, mut bytes) = (0, 0u64);
            for file in files[i..i + held].iter().flatten() {
                n += 1;
                bytes = bytes.saturating_add(file.size());
            }
            let parent = &plan.folders[parent];
            let name = path::file_name(&folder.source, sep);
            let mut copied = Copied::default();
            let tell = |done: u64, bytes: u64, current: Option<&str>, skipped: usize| {
                progress.tell(done, bytes, &below(&parent.shown, current.unwrap_or(&name), sep), skipped);
            };
            let result = own.copy(&parent.source, &parent.target, vec![name.clone()], None, &HashMap::new(), &mut copied, &tell);
            let whole = copied.items.contains(&name);
            note(&|o| {
                o.changed += copied.changed;
                o.skipped += copied.skipped.saturating_sub(copied.changed);
                // (Of one that wasn't finished, how much isn't known.)
                if result.is_ok() {
                    o.files += if whole { n } else { n - copied.skipped.min(n) };
                    o.folders += held;
                }
            });
            result?;
            progress.finished(n + held, bytes);
            continue;
        }
        if folder.new && folder.parent.is_some() {
            ensure_directory(target, &folder.target, cancelled)?;
        }
        if folder.new {
            progress.finished(1, 0);
            note(&|o| o.folders += 1);
            if let Some(modified) = folder.modified {
                times.push((&folder.target, modified));
            }
        }
        let Some(own) = &own else {
            for file in &files[i] {
                if cancelled.load(Ordering::Acquire) {
                    return Err(stopped());
                }
                there.set(file.target);
                let from = path::join(&folder.source, &file.name, sep);
                let to = path::join(&folder.target, &file.target_name, &target.info.sep);
                let size = file.size();
                let src = ItemInfo { is_dir: false, size: file.source.size.is_some().then_some(size), modified: file.source.modified };
                let mut open = || -> io::Result<Box<dyn ByteSource>> {
                    if source.info.local {
                        let taken = crate::mount::local_snapshot(Path::new(&from), cancelled)?;
                        return Ok(Box::new(LocalFile::open(taken.path())?));
                    }
                    Ok(Box::new(PluginFile::open(source.clone(), from.clone(), cancelled.clone())?))
                };
                let written = Cell::new(0);
                let tell = |step: Step| match step {
                    Step::Preparing(read) => progress.tell(0, written.get(), &preparing(&file.shown, read, Some(size)), 0),
                    Step::Written(part) => {
                        written.set(part);
                        progress.tell(0, part, &file.shown, 0);
                    }
                    Step::Asking => {}
                };
                tell(Step::Written(0));
                match clashes.place(target, &to, src, &mut open, &tell) {
                    Ok(Placed::New(_) | Placed::Replaced(_)) => note(&|o| o.files += 1),
                    Ok(Placed::Skipped) => note(&|o| o.changed += 1),
                    Err(error) if cancelled.load(Ordering::Acquire) => return Err(io::Error::new(io::ErrorKind::Interrupted, error)),
                    Err(error) => return Err(io::Error::new(error.kind(), format!("{}: {error}", file.shown))),
                }
                progress.finished(1, size);
            }
            continue;
        };
        // Files that keep their names go together, the others one by one.
        let (together, renamed): (Vec<&File>, Vec<&File>) = files[i].iter().copied().partition(|file| file.name == file.target_name);
        let batches = std::iter::once((together, None))
            .filter(|(files, _)| !files.is_empty())
            .chain(renamed.into_iter().map(|file| (vec![file], Some(file.target_name.clone()))));
        for (files, rename_to) in batches {
            // (Asked about by the name here or there.)
            let expected = files.iter().flat_map(|file| [(file.name.as_str(), file.target), (file.target_name.as_str(), file.target)]).collect();
            let names: Vec<String> = files.iter().map(|file| file.name.clone()).collect();
            let mut copied = Copied::default();
            let tell = |done: u64, bytes: u64, current: Option<&str>, skipped: usize| {
                progress.tell(done, bytes, &below(&folder.shown, current.unwrap_or_default(), sep), skipped);
            };
            let result = own.copy(&folder.source, &folder.target, names, rename_to, &expected, &mut copied, &tell);
            note(&|o| {
                o.files += copied.items.len();
                o.changed += copied.changed;
                if result.is_ok() {
                    o.skipped += files.len().saturating_sub(copied.items.len() + copied.changed);
                }
            });
            result?;
            progress.finished(files.len(), files.iter().fold(0, |sum: u64, file| sum.saturating_add(file.size())));
        }
    }
    for (folder, modified) in times.into_iter().rev() {
        set_folder_time(target, folder, modified, cancelled)?;
    }
    Ok(())
}
