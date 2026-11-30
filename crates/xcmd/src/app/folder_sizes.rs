//! The folder size cache in the app: what fills it (`size` answers, their
//! `subsize` subfolders, compare mode's walks), what empties it (xcmd's own
//! changes, a fresh listing that no longer adds up, Ctrl+R), and the
//! cached sizes shown in the panels.

use std::time::SystemTime;

use xcmd_core::compare_content::FolderTotal;
use xcmd_core::path;
use xcmd_core::size_cache::{CachedSize, Place};

use super::{XcmdApp, UNKNOWN};

/// Where a plugin's paths are, for the cache: a key that stays the same
/// while xcmd runs (a mounted archive's includes where the archive is).
pub(super) struct SizePlace {
    key: String,
    pub(super) sep: String,
    case_sensitive: bool,
}

impl SizePlace {
    pub(super) fn place(&self) -> Place<'_> {
        Place { plugin: &self.key, sep: &self.sep, case_sensitive: self.case_sensitive }
    }
}

impl XcmdApp {
    /// Where the paths of `plugin` are, or None for a plugin that isn't
    /// running (or isn't known).
    pub(super) fn size_place(&self, plugin: usize) -> Option<SizePlace> {
        if plugin == UNKNOWN {
            return None;
        }
        let host = self.hosts.get(plugin)?.as_ref()?;
        let mut key = self.plugin_keys.get(plugin)?.clone();
        // Inside a mounted archive: the same paths in another archive are
        // other folders.
        if let Some(m) = self.mount_parents.get(plugin).and_then(Option::as_ref) {
            let parent = self.size_place(m.plugin)?;
            let file = path::join(&m.dir, &m.name, &parent.sep);
            let file = if parent.case_sensitive { file } else { file.to_lowercase() };
            key = format!("{key}\u{1}{}\u{1}{file}", parent.key);
        }
        Some(SizePlace { key, sep: host.info.sep.clone(), case_sensitive: host.info.names.case_sensitive })
    }

    /// A folder's whole size, found now.
    pub(super) fn cache_size(&mut self, plugin: usize, path: &str, bytes: u64, files: u64, folders: u64) {
        let Some(place) = self.size_place(plugin) else { return };
        self.size_cache.put(&place.place(), path, CachedSize { bytes, files, folders, at: SystemTime::now() });
    }

    /// Folder sizes compare mode added up, those of side `side` (whose
    /// folders are `plugin`'s).
    pub(super) fn cache_compared_sizes(&mut self, plugin: usize, side: usize, folders: &[FolderTotal]) {
        let Some(place) = self.size_place(plugin) else { return };
        let at = SystemTime::now();
        for f in folders.iter().filter(|f| f.side == side) {
            let size = CachedSize { bytes: f.totals.bytes, files: f.totals.files, folders: f.totals.folders, at };
            self.size_cache.put(&place.place(), &f.path, size);
        }
    }

    /// xcmd changed what is in folder `dir` of `plugin`; `removed`: items of
    /// it that went, or were replaced (what was below them went too).
    pub(super) fn sizes_changed(&mut self, plugin: usize, dir: &str, removed: &[&str]) {
        let Some(place) = self.size_place(plugin) else { return };
        let place = place.place();
        for name in removed {
            self.size_cache.removed(&place, &path::join(dir, name, place.sep));
        }
        self.size_cache.changed(&place, dir);
        self.drop_forgotten_sizes(plugin);
    }

    /// Item `item` (a full path) of `plugin` went, with all below it.
    pub(super) fn size_removed(&mut self, plugin: usize, item: &str) {
        let Some(place) = self.size_place(plugin) else { return };
        self.size_cache.removed(&place.place(), item);
        self.drop_forgotten_sizes(plugin);
    }

    /// Cached sizes no longer in the cache are no longer shown.
    fn drop_forgotten_sizes(&mut self, plugin: usize) {
        let Some(place) = self.size_place(plugin) else { return };
        let place = place.place();
        let cache = &self.size_cache;
        for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
            if p.plugin != plugin {
                continue;
            }
            let dir = p.listing.path.clone();
            if p.listing.retain_cached_sizes(|name| cache.peek(&place, &path::join(&dir, name, place.sep)).is_some()) {
                p.refresh();
            }
        }
    }

    /// Folder `dir` of `plugin`: its subfolders without a size show their
    /// cached ones, in every tab showing it.
    pub(super) fn show_cached_sizes(&mut self, plugin: usize, dir: &str) {
        let Some(place) = self.size_place(plugin) else { return };
        let place = place.place();
        let cache = &mut self.size_cache;
        for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
            if p.plugin != plugin || p.listing.path != dir || p.in_search() || p.is_drives() {
                continue;
            }
            // (Sizes kept with the rows that were forgotten since go.)
            let gone = p.listing.retain_cached_sizes(|name| cache.peek(&place, &path::join(dir, name, place.sep)).is_some());
            let shown = p.listing.apply_cached_sizes(|name| cache.get(&place, &path::join(dir, name, place.sep)));
            if gone || shown {
                p.refresh();
            }
        }
    }

    /// Tab `uid` finished reading its folder: its cached total is checked
    /// against what it holds now, and its folders show their cached sizes.
    pub(super) fn listed_for_sizes(&mut self, uid: u64) {
        let Some(p) = self.tab_by_uid(uid) else { return };
        if p.in_search() || p.is_drives() {
            return;
        }
        let (plugin, dir) = (p.plugin, p.listing.path.clone());
        let (direct, subfolders) = p.listing.direct();
        let subfolders: Vec<String> = subfolders.into_iter().map(str::to_owned).collect();
        let Some(place) = self.size_place(plugin) else { return };
        let names: Vec<&str> = subfolders.iter().map(String::as_str).collect();
        if self.size_cache.check(&place.place(), &dir, direct, &names) {
            self.drop_forgotten_sizes(plugin);
        }
        self.show_cached_sizes(plugin, &dir);
    }

    /// Ctrl+R in side `side`'s panel: the cached sizes of its folders are
    /// forgotten (Space or Alt+Shift+Enter calculates them again).
    pub(super) fn forget_sizes_here(&mut self, side: usize) {
        let p = self.panel_mut(side);
        if p.in_search() || p.is_drives() {
            return;
        }
        if !p.listing.forget_cached_sizes().is_empty() {
            p.refresh();
        }
        let (plugin, dir) = (p.plugin, p.listing.path.clone());
        let (_, subfolders) = p.listing.direct();
        let subfolders: Vec<String> = subfolders.into_iter().map(str::to_owned).collect();
        let Some(place) = self.size_place(plugin) else { return };
        let names: Vec<&str> = subfolders.iter().map(String::as_str).collect();
        self.size_cache.forget_in(&place.place(), &dir, &names);
    }
}
