//! Panels that update by themselves: the local folders shown are watched
//! (see [`xcmd_core::folder_watch`]), and one that changed is read again
//! beside the panel, whose rows are exchanged once all is read. So nothing
//! dims, and nothing moves under the cursor.

use std::collections::HashSet;
use std::time::Instant;

use eframe::egui;
use xcmd_core::listing::LoadState;
use xcmd_protocol::{Entry, Request, Response};

use super::{Pending, XcmdApp, LOCAL};
use crate::drives::PlaceIcon;

/// Watching the folders shown.
pub(super) struct Live {
    watch: xcmd_core::folder_watch::FolderWatch,
    /// Folders that changed and are still to be read again.
    changed: HashSet<String>,
    /// The tab each panel showed last, with its folder.
    shown: [Option<(u64, String)>; 2],
}

impl Live {
    pub(super) fn new(waker: xcmd_core::host::Waker) -> Self {
        use xcmd_core::folder_watch::FolderWatch;
        // (Tests don't wait for seconds.)
        let watch = if cfg!(test) { FolderWatch::every(waker, std::time::Duration::from_millis(50)) } else { FolderWatch::new(waker) };
        Live { watch, changed: HashSet::new(), shown: [None, None] }
    }
}

#[cfg(test)]
impl Live {
    pub(super) fn looked(&self) -> bool {
        self.watch.looked()
    }

    pub(super) fn waiting(&self) -> bool {
        !self.changed.is_empty()
    }
}

/// A folder being read again beside the panels that show it.
pub(super) struct Reread {
    dir: String,
    items: Vec<Entry>,
    started: Instant,
}

impl XcmdApp {
    /// The folder the panel on `side` shows, if it is one to keep up to
    /// date: a local one, not on a network drive (which may take long to
    /// answer, or never do).
    fn live_folder(&self, side: usize) -> Option<String> {
        let p = self.panel(side);
        let path = &p.listing.path;
        let local = p.plugin == LOCAL && !p.in_search() && !path.is_empty();
        (local && self.location_icon(LOCAL, path) != PlaceIcon::RemoteFolder && !path.starts_with(r"\\")).then(|| path.clone())
    }

    /// Once a frame: watches the folders shown, and reads those that
    /// changed again, unless that would be in the way just now.
    pub(super) fn follow_folders(&mut self, ctx: &egui::Context) {
        let (minimized, pressed) = ctx.input(|i| (i.viewport().minimized == Some(true), i.pointer.any_down()));
        let in_the_way = pressed || self.popup_open || self.history_menu.is_some() || self.drives.is_open();
        self.follow(minimized, in_the_way);
    }

    pub(super) fn follow(&mut self, minimized: bool, in_the_way: bool) {
        let folders = [0, 1].map(|side| self.live_folder(side));
        let watched: Vec<String> = folders.iter().flatten().cloned().collect();
        self.live.watch.set(&watched, minimized);
        self.live.changed.extend(self.live.watch.take_changed());
        for (side, folder) in folders.iter().enumerate() {
            let now = folder.clone().map(|dir| (self.panel(side).uid, dir));
            // Another tab, read some time ago: nobody watched it meanwhile.
            if now != self.live.shown[side] {
                if let Some((_, dir)) = &now {
                    if self.panel(side).listing.state == LoadState::Complete {
                        self.live.changed.insert(dir.clone());
                    }
                }
                self.live.shown[side] = now;
            }
        }
        self.live.changed.retain(|dir| watched.contains(dir));
        if in_the_way || minimized {
            return;
        }
        for dir in self.live.changed.clone() {
            // (Being read already: again after that.)
            if !self.showing(&dir).iter().any(|&(s, t)| self.sides[s].tabs[t].list_req.is_some()) && !self.rereading(&dir) {
                self.live.changed.remove(&dir);
                self.reread_quietly(&dir);
            }
        }
    }

    /// The tabs in view that show local folder `dir`.
    fn showing(&self, dir: &str) -> Vec<(usize, usize)> {
        (0..2)
            .map(|side| (side, self.sides[side].current))
            .filter(|&(side, tab)| {
                let p = &self.sides[side].tabs[tab];
                p.plugin == LOCAL && !p.in_search() && p.listing.path == dir
            })
            .collect()
    }

    pub(super) fn rereading(&self, dir: &str) -> bool {
        self.pending.values().any(|p| matches!(p, Pending::Reread(r) if r.dir == dir))
    }

    /// Reads local folder `dir` again without touching the panels that show
    /// it until all is read.
    pub(super) fn reread_quietly(&mut self, dir: &str) {
        let showing = self.showing(dir);
        // It couldn't be read before: as any other reading, which says why.
        if showing.iter().any(|&(s, t)| self.sides[s].tabs[t].listing.state != LoadState::Complete) {
            return self.read_openly(dir);
        }
        let Some(host) = self.hosts[LOCAL].clone().filter(|_| !showing.is_empty()) else { return };
        let id = host.next_id();
        if host.send(&Request::List { id, path: dir.to_owned(), base: None }).is_ok() {
            self.pending.insert(id, Pending::Reread(Reread { dir: dir.to_owned(), items: Vec::new(), started: Instant::now() }));
            self.request_plugins.insert(id, LOCAL);
        }
    }

    /// A program xcmd ran has ended, and may have changed local folder
    /// `dir`: read again where it is shown.
    pub(super) fn folder_changed(&mut self, dir: &str) {
        if (0..2).any(|side| self.live_folder(side).as_deref() == Some(dir)) {
            // With the others, once it isn't in the way.
            self.live.changed.insert(dir.to_owned());
        } else if !self.rereading(dir) {
            self.reread_quietly(dir);
        }
    }

    fn read_openly(&mut self, dir: &str) {
        for (side, tab) in self.showing(dir) {
            let cursor = self.sides[side].tabs[tab].cursor_name();
            self.cache.remove(&(LOCAL, dir.to_owned()));
            self.navigate_tab(side, tab, dir.to_owned(), cursor);
        }
    }

    /// Something else changed what panels show of `dir`, or reads it: what
    /// is being read of it beside them may be older than that. It is read
    /// again after, if anything was.
    pub(super) fn drop_rereads(&mut self, dir: &str) {
        let ids: Vec<u64> = self.pending.iter().filter(|(_, p)| matches!(p, Pending::Reread(r) if r.dir == dir)).map(|(&id, _)| id).collect();
        for id in ids {
            self.pending.remove(&id);
            if let Some(host) = &self.hosts[LOCAL] {
                host.cancel(id);
            }
            self.live.changed.insert(dir.to_owned());
        }
    }

    /// The answers to [`reread_quietly`](Self::reread_quietly); the others
    /// are given back.
    pub(super) fn reread_response(&mut self, resp: Response) -> Option<Response> {
        let id = resp.id();
        let Some(Pending::Reread(reread)) = self.pending.get_mut(&id) else { return Some(resp) };
        match resp {
            Response::Items { items, .. } => reread.items.extend(items),
            Response::Done { .. } => {
                if let Some(Pending::Reread(Reread { dir, items, started })) = self.pending.remove(&id) {
                    self.request_plugins.remove(&id);
                    self.live.watch.read_took(&dir, started.elapsed());
                    self.take_reread(&dir, items);
                }
            }
            Response::Error { .. } => {
                if let Some(Pending::Reread(Reread { dir, .. })) = self.pending.remove(&id) {
                    self.request_plugins.remove(&id);
                    // It went, or can't be read any more: shown as usual.
                    self.read_openly(&dir);
                }
            }
            _ => {}
        }
        None
    }

    fn take_reread(&mut self, dir: &str, items: Vec<Entry>) {
        let mut changed = false;
        for (side, tab) in self.showing(dir) {
            let p = &mut self.sides[side].tabs[tab];
            if p.list_req.is_some() || p.listing.state != LoadState::Complete || !p.replace_items(items.clone()) {
                continue;
            }
            changed = true;
            let uid = p.uid;
            self.listed_for_sizes(uid);
        }
        if changed {
            self.cache.remove(&(LOCAL, dir.to_owned()));
            if let Some(c) = &mut self.compare {
                c.keep_in_place();
            }
            self.sync_compare();
        }
    }
}
