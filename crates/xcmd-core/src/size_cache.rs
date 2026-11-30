//! The folder size cache: the totals of folders found by adding up their
//! sizes (a `size` request, its `subsize` answers, compare mode's walks),
//! so that a folder listed later shows its size at once, as *cached*.
//!
//! What is in a folder can change without its own listing or time showing
//! it, so a cached size is only ever shown as cached, with its age. What
//! xcmd changes itself drops the sizes it makes wrong ([`SizeCache::changed`],
//! [`SizeCache::removed`]), and a fresh listing of a folder is checked
//! against its cached total ([`SizeCache::check`]).
//!
//! Kept in memory only, for at most [`SizeCache::CAPACITY`] folders, the
//! least recently used going first.

use std::collections::{BTreeMap, HashMap};
use std::time::SystemTime;

use crate::path;

/// What is in a folder, all the way down, and when that was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachedSize {
    pub bytes: u64,
    pub files: u64,
    pub folders: u64,
    pub at: SystemTime,
}

/// What a folder's own listing shows: its files (links count as files of
/// no bytes, as when sizes are added up) and folders.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Direct {
    pub bytes: u64,
    pub files: u64,
    pub folders: u64,
}

/// Where paths come from: the plugin (its persistent key), its separator,
/// and whether its names tell case apart.
#[derive(Clone, Copy, Debug)]
pub struct Place<'a> {
    pub plugin: &'a str,
    pub sep: &'a str,
    pub case_sensitive: bool,
}

impl Place<'_> {
    fn key(&self, path: &str) -> (String, String) {
        let path = if self.case_sensitive { path.to_owned() } else { path.to_lowercase() };
        (self.plugin.to_owned(), path)
    }
}

pub struct SizeCache {
    entries: HashMap<(String, String), (CachedSize, u64)>,
    /// Entries by when they were last used, oldest first.
    order: BTreeMap<u64, (String, String)>,
    tick: u64,
    capacity: usize,
}

impl Default for SizeCache {
    fn default() -> Self {
        SizeCache::new(SizeCache::CAPACITY)
    }
}

impl SizeCache {
    pub const CAPACITY: usize = 100_000;

    pub fn new(capacity: usize) -> Self {
        SizeCache { entries: HashMap::new(), order: BTreeMap::new(), tick: 0, capacity: capacity.max(1) }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The cached size of folder `path`, if any (it is then the most
    /// recently used).
    pub fn get(&mut self, place: &Place, path: &str) -> Option<CachedSize> {
        let key = place.key(path);
        let (size, tick) = self.entries.get_mut(&key)?;
        self.order.remove(tick);
        self.tick += 1;
        *tick = self.tick;
        self.order.insert(self.tick, key);
        Some(*size)
    }

    /// The same, without using it.
    pub fn peek(&self, place: &Place, path: &str) -> Option<CachedSize> {
        self.entries.get(&place.key(path)).map(|(size, _)| *size)
    }

    /// Keeps `size` as folder `path`'s.
    pub fn put(&mut self, place: &Place, path: &str, size: CachedSize) {
        let key = place.key(path);
        self.tick += 1;
        if let Some((_, old)) = self.entries.insert(key.clone(), (size, self.tick)) {
            self.order.remove(&old);
        }
        self.order.insert(self.tick, key);
        while self.entries.len() > self.capacity {
            let Some((_, oldest)) = self.order.pop_first() else { break };
            self.entries.remove(&oldest);
        }
    }

    /// Forgets folder `path` alone.
    pub fn forget(&mut self, place: &Place, path: &str) {
        if let Some((_, tick)) = self.entries.remove(&place.key(path)) {
            self.order.remove(&tick);
        }
    }

    /// Something in folder `path` changed: forgets it and every folder
    /// above it (their totals include it).
    pub fn changed(&mut self, place: &Place, path: &str) {
        let mut at = Some(path.to_owned());
        while let Some(p) = at {
            self.forget(place, &p);
            at = path::parent(&p, place.sep).filter(|q| *q != p);
        }
    }

    /// Folder (or file) `path` is gone or replaced: forgets it, everything
    /// below it, and every folder above it.
    pub fn removed(&mut self, place: &Place, path: &str) {
        let (plugin, key) = place.key(path);
        let prefix = if key.ends_with(place.sep) { key.clone() } else { format!("{key}{}", place.sep) };
        let below: Vec<(String, String)> = self.entries.keys().filter(|(p, k)| *p == plugin && k.starts_with(&prefix)).cloned().collect();
        for k in below {
            if let Some((_, tick)) = self.entries.remove(&k) {
                self.order.remove(&tick);
            }
        }
        self.changed(place, path);
    }

    /// Folder `dir` was read again: its own files and folders are `direct`,
    /// its folders called `subfolders`. If its cached total no longer adds
    /// up (what is directly in it changed), it is forgotten with every
    /// folder above it; its subfolders are kept (each is checked when it is
    /// read). Not checked if a subfolder has no cached total. True if
    /// forgotten.
    pub fn check(&mut self, place: &Place, dir: &str, direct: Direct, subfolders: &[&str]) -> bool {
        let Some(cached) = self.peek(place, dir) else { return false };
        let mut expect = direct;
        for name in subfolders {
            let Some(sub) = self.peek(place, &path::join(dir, name, place.sep)) else { return false };
            expect.bytes += sub.bytes;
            expect.files += sub.files;
            expect.folders += sub.folders;
        }
        if (expect.bytes, expect.files, expect.folders) == (cached.bytes, cached.files, cached.folders) {
            return false;
        }
        self.changed(place, dir);
        true
    }

    /// Forgets the cached sizes of the folders `names` of folder `dir`
    /// (Ctrl+R: forget the sizes here).
    pub fn forget_in(&mut self, place: &Place, dir: &str, names: &[&str]) {
        for name in names {
            self.forget(place, &path::join(dir, name, place.sep));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNIX: Place = Place { plugin: "local", sep: "/", case_sensitive: true };
    const WINDOWS: Place = Place { plugin: "local", sep: "\\", case_sensitive: false };

    fn size(bytes: u64, files: u64, folders: u64) -> CachedSize {
        CachedSize { bytes, files, folders, at: SystemTime::UNIX_EPOCH }
    }

    #[test]
    fn keeps_the_most_recently_used() {
        let mut c = SizeCache::new(2);
        c.put(&UNIX, "/a", size(1, 1, 0));
        c.put(&UNIX, "/b", size(2, 1, 0));
        assert!(c.get(&UNIX, "/a").is_some()); // /a used: /b is now the oldest
        c.put(&UNIX, "/c", size(3, 1, 0));
        assert_eq!(c.len(), 2);
        assert!(c.peek(&UNIX, "/b").is_none());
        assert_eq!(c.peek(&UNIX, "/a"), Some(size(1, 1, 0)));
        // Replacing keeps one entry.
        c.put(&UNIX, "/a", size(9, 1, 0));
        assert_eq!((c.len(), c.peek(&UNIX, "/a")), (2, Some(size(9, 1, 0))));
        // Other plugins are other places.
        assert!(c.peek(&Place { plugin: "sftp", ..UNIX }, "/a").is_none());
    }

    #[test]
    fn case_is_ignored_where_names_ignore_it() {
        let mut c = SizeCache::default();
        c.put(&WINDOWS, "C:\\Users\\Me", size(1, 1, 0));
        assert!(c.peek(&WINDOWS, "c:\\users\\me").is_some());
        c.put(&UNIX, "/Home", size(1, 1, 0));
        assert!(c.peek(&UNIX, "/home").is_none());
    }

    #[test]
    fn a_change_drops_the_folder_and_those_above_it() {
        let mut c = SizeCache::default();
        for p in ["/", "/a", "/a/b", "/a/b/c", "/a/bc", "/x"] {
            c.put(&UNIX, p, size(1, 1, 0));
        }
        c.changed(&UNIX, "/a/b");
        let left = |c: &SizeCache| ["/", "/a", "/a/b", "/a/b/c", "/a/bc", "/x"].into_iter().filter(|p| c.peek(&UNIX, p).is_some()).collect::<Vec<_>>();
        assert_eq!(left(&c), ["/a/b/c", "/a/bc", "/x"]);
        c.put(&UNIX, "/a", size(1, 1, 0));
        c.put(&UNIX, "/a/b", size(1, 1, 0));
        c.removed(&UNIX, "/a/b");
        assert_eq!(left(&c), ["/a/bc", "/x"], "below it too, but not /a/bc");
        // Windows paths, from a drive's root.
        c.put(&WINDOWS, "C:\\", size(1, 1, 0));
        c.put(&WINDOWS, "C:\\A", size(1, 1, 0));
        c.put(&WINDOWS, "C:\\A\\B", size(1, 1, 0));
        c.removed(&WINDOWS, "c:\\a");
        assert!(c.peek(&WINDOWS, "C:\\").is_none() && c.peek(&WINDOWS, "C:\\A\\B").is_none());
    }

    #[test]
    fn a_fresh_listing_is_checked_against_the_cached_total() {
        let mut c = SizeCache::default();
        c.put(&UNIX, "/", size(1110, 5, 2));
        c.put(&UNIX, "/p", size(1110, 5, 2));
        c.put(&UNIX, "/p/a", size(100, 2, 0));
        c.put(&UNIX, "/p/b", size(1000, 1, 0));
        let direct = Direct { bytes: 10, files: 2, folders: 2 };
        assert!(!c.check(&UNIX, "/p", direct, &["a", "b"]), "adds up");
        assert!(c.peek(&UNIX, "/p").is_some());
        // A file directly in /p grew: /p and / go, a and b stay.
        assert!(c.check(&UNIX, "/p", Direct { bytes: 11, ..direct }, &["a", "b"]));
        assert!(c.peek(&UNIX, "/p").is_none() && c.peek(&UNIX, "/").is_none());
        assert!(c.peek(&UNIX, "/p/a").is_some() && c.peek(&UNIX, "/p/b").is_some());
        // A subfolder without a cached total: nothing to check against.
        c.put(&UNIX, "/p", size(1, 1, 1));
        assert!(!c.check(&UNIX, "/p", direct, &["a", "new"]));
        // No cached total: nothing to check.
        assert!(!c.check(&UNIX, "/q", direct, &[]));
    }

    #[test]
    fn forgets_the_folders_of_a_folder() {
        let mut c = SizeCache::default();
        c.put(&UNIX, "/p", size(1, 1, 0));
        c.put(&UNIX, "/p/a", size(1, 1, 0));
        c.put(&UNIX, "/p/b", size(1, 1, 0));
        c.forget_in(&UNIX, "/p", &["a"]);
        assert!(c.peek(&UNIX, "/p/a").is_none() && c.peek(&UNIX, "/p/b").is_some() && c.peek(&UNIX, "/p").is_some());
    }
}
