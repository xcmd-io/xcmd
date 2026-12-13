//! LRU cache of directory listings.
//!
//! Listings are *moved* in and out rather than copied: a panel takes the
//! entry when it opens a folder and puts it back when it leaves. While a
//! folder is on screen its rows live only in the panel, so a cache hit costs
//! no copy even for folders with 100k+ items.
//!
//! The cache is bounded by number of folders and by an estimate of the memory
//! the rows use; least recently used folders are evicted first.

use std::collections::HashMap;
use std::hash::Hash;
use std::mem::size_of;

use xcmd_protocol::Value;

use crate::listing::Row;

#[derive(Debug, Clone)]
pub struct CachedDir {
    pub rows: Vec<Row>,
    pub parent: Option<String>,
    /// The listing was read to the end (otherwise it is a partial snapshot).
    pub complete: bool,
    /// The layout its `location` named (see [`Listing::layout`]).
    ///
    /// [`Listing::layout`]: crate::listing::Listing::layout
    pub layout: Option<String>,
}

impl CachedDir {
    /// Rough heap footprint of the rows, in bytes.
    pub fn approx_bytes(&self) -> usize {
        let per_row = size_of::<Row>() + 16; // + allocator overhead
        self.rows
            .iter()
            .map(|r| {
                let text = |v: &Value| v.as_str().map_or(0, str::len);
                let values: usize = r.entry.values.iter().map(|v| size_of::<Value>() + text(v)).sum();
                let details = r
                    .details
                    .as_ref()
                    .map_or(0, |d| d.iter().map(|(k, v)| k.len() + text(v) + size_of::<(String, Value)>()).sum());
                per_row + r.entry.name.len() + r.key.len() + values + details
            })
            .sum::<usize>()
            + self.parent.as_ref().map_or(0, String::len)
            + size_of::<Self>()
    }
}

struct Slot {
    dir: CachedDir,
    used: u64,
    bytes: usize,
}

/// Cache keyed by `K` — in xcmd, (plugin, path).
pub struct DirCache<K> {
    map: HashMap<K, Slot>,
    tick: u64,
    max_dirs: usize,
    max_bytes: usize,
    bytes: usize,
}

impl<K: Hash + Eq + Clone> DirCache<K> {
    pub fn new(max_dirs: usize, max_bytes: usize) -> Self {
        DirCache { map: HashMap::new(), tick: 0, max_dirs, max_bytes, bytes: 0 }
    }

    /// Removes and returns the listing for `key`.
    pub fn take(&mut self, key: &K) -> Option<CachedDir> {
        let slot = self.map.remove(key)?;
        self.bytes -= slot.bytes;
        Some(slot.dir)
    }

    /// Drops the listing for `key`, e.g. because the folder no longer exists.
    pub fn remove(&mut self, key: &K) {
        self.take(key);
    }

    pub fn contains(&self, key: &K) -> bool {
        self.map.contains_key(key)
    }

    /// Stores a listing as the most recently used one, then evicts the least
    /// recently used listings while over budget. The listing just stored is
    /// never evicted by its own insertion.
    pub fn put(&mut self, key: K, dir: CachedDir) {
        self.tick += 1;
        let bytes = dir.approx_bytes();
        self.bytes += bytes;
        if let Some(old) = self.map.insert(key, Slot { dir, used: self.tick, bytes }) {
            self.bytes -= old.bytes;
        }
        while self.map.len() > 1 && (self.map.len() > self.max_dirs || self.bytes > self.max_bytes) {
            let oldest = self.map.iter().min_by_key(|(_, s)| s.used).map(|(k, _)| k.clone());
            match oldest.and_then(|k| self.map.remove(&k)) {
                Some(s) => self.bytes -= s.bytes,
                None => break,
            }
        }
    }

    /// Keeps only the listings whose key satisfies `keep`.
    pub fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) {
        let mut freed = 0;
        self.map.retain(|k, s| {
            let k_ = keep(k);
            if !k_ {
                freed += s.bytes;
            }
            k_
        });
        self.bytes -= freed;
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Estimated memory used by cached rows.
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xcmd_protocol::{Entry, Kind};

    fn dir(rows: usize) -> CachedDir {
        let rows = (0..rows)
            .map(|i| {
                let name = format!("file{i}");
                Row {
                    key: name.clone(),
                    entry: Entry { name, kind: Kind::File, hidden: false, link: false, values: vec![xcmd_protocol::Value::Int(1)] },
                    details: None,
                    fresh: true,
                    folder_size: None,
                    listed: i,
                }
            })
            .collect();
        CachedDir { rows, parent: None, complete: true, layout: None }
    }

    #[test]
    fn evicts_least_recently_put() {
        let mut c = DirCache::new(2, usize::MAX);
        c.put("a", dir(0));
        c.put("b", dir(0));
        let a = c.take(&"a").unwrap(); // a is in use…
        c.put("a", a); // …and put back: now newer than b
        c.put("c", dir(0));
        assert!(c.contains(&"a") && c.contains(&"c") && !c.contains(&"b"));
    }

    #[test]
    fn respects_byte_budget() {
        let one = dir(100).approx_bytes();
        let mut c = DirCache::new(100, one * 2 + one / 2);
        c.put("a", dir(100));
        c.put("b", dir(100));
        assert_eq!(c.len(), 2);
        c.put("c", dir(100));
        assert_eq!(c.len(), 2);
        assert!(!c.contains(&"a"));
        assert_eq!(c.bytes(), one * 2);
        // A single listing larger than the budget is still kept.
        c.put("huge", dir(1000));
        assert_eq!(c.len(), 1);
        assert!(c.take(&"huge").is_some());
        assert_eq!(c.bytes(), 0);
    }
}
