//! Notices changes in the local folders the panels show, by looking at them
//! every couple of seconds.
//!
//! Not with the system's change notifications: on Windows a folder has to be
//! kept open for those, and then no program can rename a folder above it,
//! nor can its disk be ejected.
//!
//! A look only says *that* something changed. The app then reads the folder
//! again through its plugin.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::host::Waker;

/// How long after a look the next one is.
const EVERY: Duration = Duration::from_secs(2);
/// At least so many times as long as the look took (so a slow disk is busy
/// with it a twentieth of the time at most).
const REST: u32 = 20;
/// Folders of more items are looked at by their own time only.
const MAX_ITEMS: usize = 2000;

/// What a look at a folder saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Look {
    /// Its items' names, kinds, sizes, times and attributes, as one number.
    Items(u64),
    /// Too many items: the folder's own time, which changes when one is
    /// added, removed or renamed.
    Many(Option<SystemTime>),
    /// It can't be read (it isn't there, no permission…).
    Failed(io::ErrorKind),
}

/// Files xcmd is still writing (`.name.xcmd-part`, `.xcmd-…`): they come
/// and go by themselves, and aren't shown as items like others.
pub fn is_working_file(name: &str) -> bool {
    name.starts_with(".xcmd-") || (name.starts_with('.') && (name.ends_with(".xcmd-part") || name.contains(".xcmd-partial-")))
}

/// Looks at folder `path`. `before`: the last look; with too many items
/// then, only the folder's time is read while that stays the same.
fn look(path: &Path, before: Option<Look>, max: usize) -> Look {
    let time = || fs::metadata(path).and_then(|m| m.modified()).ok();
    if let Some(Look::Many(Some(then))) = before {
        if time() == Some(then) {
            return Look::Many(Some(then));
        }
    }
    // (Before the items: what changes while they are read is seen next time.)
    let folder_time = time();
    let items = match fs::read_dir(path) {
        Ok(items) => items,
        Err(e) => return Look::Failed(e.kind()),
    };
    // Added up, so that the order they come in doesn't matter.
    let mut sum = 0u64;
    let mut count = 0;
    for item in items.flatten() {
        let name = item.file_name();
        if name.to_str().is_some_and(is_working_file) {
            continue;
        }
        count += 1;
        if count > max {
            return Look::Many(folder_time);
        }
        let mut h = DefaultHasher::new();
        name.hash(&mut h);
        if let Ok(m) = item.metadata() {
            (m.is_dir(), m.file_type().is_symlink(), m.modified().ok()).hash(&mut h);
            // (A folder's size says nothing.)
            if !m.is_dir() {
                m.len().hash(&mut h);
            }
            #[cfg(windows)]
            std::os::windows::fs::MetadataExt::file_attributes(&m).hash(&mut h);
            #[cfg(unix)]
            std::os::unix::fs::MetadataExt::mode(&m).hash(&mut h);
        }
        sum = sum.wrapping_add(h.finish());
    }
    Look::Items(sum)
}

struct Folder {
    path: String,
    seen: Option<Look>,
    next: Instant,
}

#[derive(Default)]
struct State {
    folders: Vec<Folder>,
    changed: HashSet<String>,
    paused: bool,
    stop: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Looks at a few folders, on a thread of its own (started with the first
/// folder), and wakes the app when one changed.
pub struct FolderWatch {
    shared: Arc<Shared>,
    waker: Waker,
    started: bool,
    every: Duration,
}

impl Drop for FolderWatch {
    fn drop(&mut self) {
        self.shared.lock().stop = true;
        self.shared.wake.notify_all();
    }
}

impl FolderWatch {
    pub fn new(waker: Waker) -> Self {
        FolderWatch::every(waker, EVERY)
    }

    /// Looking every `every` (for tests).
    pub fn every(waker: Waker, every: Duration) -> Self {
        FolderWatch { shared: Arc::new(Shared { state: Mutex::default(), wake: Condvar::new() }), waker, started: false, every }
    }

    /// The folders to look at from now on; those already looked at go on as
    /// they were. `paused`: not now; what changes meanwhile is noticed
    /// after.
    pub fn set(&mut self, folders: &[String], paused: bool) {
        let mut state = self.shared.lock();
        let same = state.folders.len() == folders.len() && state.folders.iter().zip(folders).all(|(a, b)| a.path == *b);
        if same && state.paused == paused {
            return;
        }
        let now = Instant::now();
        let mut old = std::mem::take(&mut state.folders);
        for path in folders {
            if state.folders.iter().any(|f| f.path == *path) {
                continue; // both panels show it
            }
            let kept = old.iter().position(|f| f.path == *path).map(|i| old.swap_remove(i));
            state.folders.push(kept.unwrap_or_else(|| Folder { path: path.clone(), seen: None, next: now }));
        }
        if state.paused && !paused {
            state.folders.iter_mut().for_each(|f| f.next = now);
        }
        state.paused = paused;
        drop(state);
        self.shared.wake.notify_all();
        if !self.started && !folders.is_empty() {
            let (shared, waker, every) = (self.shared.clone(), self.waker.clone(), self.every);
            self.started = thread::Builder::new().name("xcmd-folder-watch".into()).spawn(move || run(&shared, &waker, every)).is_ok();
        }
    }

    /// The folders that changed since this was last asked.
    pub fn take_changed(&self) -> Vec<String> {
        self.shared.lock().changed.drain().collect()
    }

    /// Every folder was looked at once: from now on changes are noticed.
    pub fn looked(&self) -> bool {
        self.shared.lock().folders.iter().all(|f| f.seen.is_some())
    }

    /// Reading folder `path` again took so long: it is left alone in
    /// proportion.
    pub fn read_took(&self, path: &str, took: Duration) {
        let rest = Instant::now() + took * REST;
        let mut state = self.shared.lock();
        if let Some(folder) = state.folders.iter_mut().find(|f| f.path == path) {
            folder.next = folder.next.max(rest);
        }
    }
}

fn run(shared: &Shared, waker: &Waker, every: Duration) {
    let mut state = shared.lock();
    loop {
        if state.stop {
            return;
        }
        let next = if state.paused { None } else { state.folders.iter().map(|f| f.next).min() };
        let Some(next) = next else {
            state = shared.wake.wait(state).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        let now = Instant::now();
        if next > now {
            state = shared.wake.wait_timeout(state, next - now).unwrap_or_else(|e| e.into_inner()).0;
            continue;
        }
        let Some((path, before)) = state.folders.iter().find(|f| f.next <= now).map(|f| (f.path.clone(), f.seen)) else { continue };
        // Without the lock: a look may take long.
        drop(state);
        let started = Instant::now();
        let seen = look(Path::new(&path), before, MAX_ITEMS);
        let took = started.elapsed();
        state = shared.lock();
        // (It may not be wanted any more.)
        let Some(folder) = state.folders.iter_mut().find(|f| f.path == path) else { continue };
        folder.next = folder.next.max(Instant::now() + every.max(took * REST));
        folder.seen = Some(seen);
        if before.is_some_and(|before| before != seen) {
            state.changed.insert(path);
            waker();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn touch(path: &Path, secs: u64) {
        fs::File::options().write(true).open(path).unwrap().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
    }

    #[test]
    fn a_look_tells_every_kind_of_change() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        fs::write(&file, "1").unwrap();
        touch(&file, 1000);
        fs::create_dir(dir.path().join("sub")).unwrap();
        let mut last = look(dir.path(), None, 10);
        assert_eq!(look(dir.path(), Some(last), 10), last, "nothing changed");
        let mut changed = |what: &str| {
            let now = look(dir.path(), Some(last), 10);
            assert_ne!(now, last, "{what}");
            last = now;
        };
        fs::write(&file, "12").unwrap();
        touch(&file, 1000);
        changed("grown, with the same time");
        touch(&file, 2000);
        changed("touched");
        fs::write(dir.path().join("b.txt"), "").unwrap();
        changed("added");
        fs::rename(dir.path().join("b.txt"), dir.path().join("c.txt")).unwrap();
        changed("renamed");
        fs::remove_file(dir.path().join("c.txt")).unwrap();
        changed("removed");
        // What xcmd is writing itself doesn't count.
        for name in [".a.txt.xcmd-part", ".xcmd-stage-1", ".b.zip.xcmd-partial-1-2"] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        assert_eq!(look(dir.path(), Some(last), 10), last);
        assert!(!is_working_file("notes.xcmd-part") && !is_working_file(".xcmdrc"));
    }

    #[test]
    fn a_big_folder_is_looked_at_by_its_time() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            fs::write(dir.path().join(i.to_string()), "").unwrap();
        }
        let few = look(dir.path(), None, 5);
        assert!(matches!(few, Look::Items(_)));
        let many = look(dir.path(), None, 4);
        assert!(matches!(many, Look::Many(Some(_))));
        fs::write(dir.path().join("1"), "grown").unwrap();
        assert_eq!(look(dir.path(), Some(many), 4), many, "a file that grows isn't noticed there");
        // Back to few enough: its items again.
        thread::sleep(Duration::from_millis(20));
        fs::remove_file(dir.path().join("0")).unwrap();
        assert!(matches!(look(dir.path(), Some(many), 4), Look::Items(_)));
    }

    /// Waits for `path` to be reported; false after `within`.
    fn reported(watch: &FolderWatch, path: &str, within: Duration) -> bool {
        let until = Instant::now() + within;
        while Instant::now() < until {
            if watch.take_changed().iter().any(|p| p == path) {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// Waits until each folder was looked at.
    fn looked(watch: &FolderWatch) {
        let until = Instant::now() + Duration::from_secs(20);
        while !watch.looked() {
            assert!(Instant::now() < until, "not looked at");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn reports_folders_that_changed_and_wakes_the_app() {
        const SOON: Duration = Duration::from_secs(20);
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let paths = [&a, &b].map(|d| d.path().to_str().unwrap().to_owned());
        let woken = Arc::new(AtomicUsize::new(0));
        let count = woken.clone();
        let mut watch = FolderWatch::every(Arc::new(move || { count.fetch_add(1, Ordering::Relaxed); }), Duration::from_millis(10));
        watch.set(&[paths[0].clone(), paths[1].clone(), paths[0].clone()], false);
        assert_eq!(watch.shared.lock().folders.len(), 2, "each once");
        looked(&watch);
        assert!(watch.take_changed().is_empty() && woken.load(Ordering::Relaxed) == 0, "the first look reports nothing");
        fs::write(b.path().join("new"), "").unwrap();
        assert!(reported(&watch, &paths[1], SOON));
        assert!(woken.load(Ordering::Relaxed) >= 1);

        // Gone, and back.
        fs::remove_dir_all(a.path()).unwrap();
        assert!(reported(&watch, &paths[0], SOON));
        // (On Windows it can't be made again while a look still has it open.)
        while fs::create_dir(a.path()).is_err() {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(reported(&watch, &paths[0], SOON));

        // Paused: nothing; what changed meanwhile is noticed after.
        watch.set(&paths, true);
        thread::sleep(Duration::from_millis(30));
        fs::write(a.path().join("meanwhile"), "").unwrap();
        assert!(!reported(&watch, &paths[0], Duration::from_millis(60)));
        watch.set(&paths, false);
        assert!(reported(&watch, &paths[0], SOON));

        // No longer wanted: not looked at.
        watch.set(&paths[1..], false);
        fs::write(a.path().join("more"), "").unwrap();
        assert!(!reported(&watch, &paths[0], Duration::from_millis(60)));
    }

    #[test]
    fn a_folder_that_is_slow_to_read_is_left_alone_longer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_owned();
        let mut watch = FolderWatch::every(Arc::new(|| {}), Duration::from_millis(10));
        watch.set(std::slice::from_ref(&path), false);
        looked(&watch);
        watch.read_took(&path, Duration::from_secs(30));
        thread::sleep(Duration::from_millis(40));
        let next = watch.shared.lock().folders[0].next;
        assert!(next > Instant::now() + Duration::from_secs(500), "at least twenty times as long");
    }

    /// How long a look takes: `cargo test -p xcmd-core --release --lib
    /// folder_watch -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn measure() {
        for n in [200, 2000, 20_000] {
            let dir = tempfile::tempdir().unwrap();
            for i in 0..n {
                fs::write(dir.path().join(format!("file number {i}.txt")), "").unwrap();
            }
            let time = |before: Option<Look>, max: usize| {
                let mut times: Vec<Duration> = (0..9).map(|_| { let at = Instant::now(); look(dir.path(), before, max); at.elapsed() }).collect();
                times.sort();
                times[4]
            };
            let all = time(None, usize::MAX);
            let many = look(dir.path(), None, 0);
            println!("{n} items: {all:?}; as looked at: {:?}; its time only: {:?}", time(None, MAX_ITEMS), time(Some(many), 0));
        }
    }
}
