//! Properties (Alt+Enter) in the app: opening the window for the active
//! tab's selection (or the item under the cursor), asking the plugin for
//! the values (`props`) and for what is in the selected folders (`size`),
//! applying the edits (`set_props`, or `set_mtime` for plugins that can
//! only set modification times), and undoing the last change (Ctrl+Z).

use eframe::egui;
use xcmd_core::path;
use xcmd_core::props::UndoGroups;
use xcmd_protocol::{code, group, op, ColumnType, ContainerChange, Kind, PropChange, PropDecl, PropItem, PropType, PropValue, Request, Response};

use crate::dialog::{DialogWindow, WindowEnv};
use crate::properties::{self, Action, Inside, Line, Properties, Question, Setup, Stage};
use crate::theme::Theme;

use super::{Pending, XcmdApp};

/// A Properties window.
pub(super) struct OpenProperties {
    pub(super) w: Properties,
    pub(super) win: DialogWindow,
    /// Its requests: values, sizes, the change; cancelled when it closes.
    reqs: Vec<u64>,
    /// What the folders inside hold, by folder.
    sizes: Vec<(String, Inside)>,
    /// The change being applied, and how to undo it (None: it can't be).
    applying: Option<Applying>,
}

struct Applying {
    req: Option<u64>,
    /// Items finished.
    changed: u64,
    skipped: u64,
    undo: Option<UndoGroups>,
    /// `set_mtime` one item at a time: the names still to do, each with
    /// its time.
    mtime: Option<Vec<(String, i64)>>,
    errors: Vec<String>,
}

/// The last change, for Ctrl+Z.
pub(super) struct UndoProps {
    plugin: usize,
    dir: String,
    groups: UndoGroups,
    items: usize,
}

/// The modification time column of a plugin without properties, as the
/// one property its window can change (with `set_mtime`).
fn mtime_decl() -> PropDecl {
    PropDecl::new("modified", "Modified", PropType::DateTime, group::TIMES).edit()
}

impl XcmdApp {
    /// Alt+Enter: the Properties window for the selected items of the
    /// active tab, or the item under the cursor. `tabs`: open on the first
    /// of these groups there is (Change attributes…).
    pub(super) fn start_properties(&mut self, ctx: &egui::Context, tabs: Option<&[&str]>) {
        let p = self.panel(self.active);
        if p.is_drives() {
            return self.toast("Drives have no properties here; open a drive first");
        }
        if p.results.is_some() {
            return self.toast("Properties work on the items of one folder: go to the folder first (Shift+Enter)");
        }
        let targets = p.targets();
        if targets.is_empty() {
            return self.toast("Nothing to show the properties of");
        }
        let (plugin, dir) = (p.plugin, p.listing.path.clone());
        let Some(host) = self.hosts[plugin].clone() else {
            return self.toast("The plugin is not available");
        };
        let info = &host.info;
        let can_read = info.supports(op::PROPS);
        let set_props = info.supports(op::SET_PROPS) || self.archive_meta(plugin);
        let mtime_only = !can_read && info.supports(op::MTIME);
        let mut decls = if can_read { info.props.clone() } else { Vec::new() };
        if mtime_only {
            decls.push(mtime_decl());
        }

        // The General tab, from the listing.
        let columns = p.listing.columns().clone();
        let size_col = columns.of_type(ColumnType::Size);
        let mut general = Vec::new();
        let mut file_bytes = 0u64;
        let mut modified = Vec::new();
        let mtime_col = columns
            .defs
            .iter()
            .position(|c| c.key == "modified" && c.kind == ColumnType::DateTime)
            .or_else(|| columns.of_type(ColumnType::DateTime));
        for (name, _) in &targets {
            let Some(row) = p.listing.row_by_name(name) else { continue };
            if !row.entry.is_dir() {
                file_bytes += size_col.and_then(|c| columns.value(row, c)).and_then(|v| v.as_i64()).unwrap_or(0).max(0) as u64;
            }
            if let Some(v) = mtime_col.and_then(|c| columns.value(row, c)).and_then(|v| v.as_i64()) {
                modified.push((name.clone(), v));
            }
        }
        if let [(name, _)] = targets.as_slice() {
            if let Some(row) = p.listing.row_by_name(name) {
                let e = &row.entry;
                let kind = match (e.is_dir(), e.link) {
                    (true, true) => "Link to a folder",
                    (true, false) => "Folder",
                    (false, true) => "Link to a file",
                    (false, false) => "File",
                };
                let mut kind = kind.to_owned();
                if e.hidden {
                    kind.push_str(", hidden");
                }
                general.push(Line { label: "Type".into(), value: kind });
                for (c, def) in columns.defs.iter().enumerate() {
                    if def.kind.is_derived() || (def.kind == ColumnType::Size && e.is_dir()) {
                        continue;
                    }
                    // A lazy column's value is often not read yet; when the
                    // plugin also sends it as a property, that one is shown.
                    if def.lazy && decls.iter().any(|d| d.key == def.key) {
                        continue;
                    }
                    let Some(v) = columns.value(row, c) else { continue };
                    let text = crate::panel::format_value(def.kind, v);
                    if text.is_empty() {
                        continue;
                    }
                    let text = if def.kind == ColumnType::Size {
                        format!("{text} ({} bytes)", v.as_i64().unwrap_or(0))
                    } else {
                        text
                    };
                    general.push(Line { label: def.label.clone(), value: text });
                }
            }
        }
        let sep = info.sep.clone();
        let dirs: Vec<String> = targets.iter().filter(|(_, d)| *d).map(|(n, _)| n.clone()).collect();
        let sizing = !dirs.is_empty() && info.supports(op::SIZE);
        let system = info.local && cfg!(windows);
        let can_principals = info.supports(op::PRINCIPALS);
        let items: Vec<(String, Kind)> = targets.iter().map(|(n, d)| (n.clone(), if *d { Kind::Dir } else { Kind::File })).collect();

        self.next_properties += 1;
        let mut w = Properties::new(Setup {
            id: self.next_properties,
            plugin,
            dir: dir.clone(),
            sep,
            items,
            general,
            file_bytes,
            decls,
            can_read,
            can_set: set_props || mtime_only,
            can_principals,
            system,
            sizing,
        });
        if mtime_only {
            for (name, secs) in modified {
                w.sel.got(PropItem { name, values: vec![("modified".into(), PropValue::Int(secs))] });
            }
        }
        let mut reqs = Vec::new();
        if can_read {
            for chunk in targets.chunks(1000) {
                let id = host.next_id();
                let names = chunk.iter().map(|(n, _)| n.clone()).collect();
                if host.send(&Request::Props { id, path: dir.clone(), names }).is_ok() {
                    self.pending.insert(id, Pending::PropsGet { win: w.id });
                    self.request_plugins.insert(id, plugin);
                    reqs.push(id);
                }
            }
            if reqs.is_empty() {
                w.loading = false;
            }
        }
        if sizing {
            let id = host.next_id();
            if host.send(&Request::Size { id, path: dir.clone(), names: dirs, subfolders: None }).is_ok() {
                self.pending.insert(id, Pending::PropsSize { win: w.id });
                self.request_plugins.insert(id, plugin);
                reqs.push(id);
            } else {
                w.sizing = false;
            }
        }
        if let Some(groups) = tabs {
            // The values decide the tabs: shown once they are in (see `properties_response`).
            if let Some(t) = w.first_tab_of(groups) {
                w.show_tab(&t);
            } else {
                self.pending_tab.insert(w.id, groups.iter().map(|g| g.to_string()).collect());
            }
        }
        let win = self.new_window(ctx, w.title()).resizable(properties::SIZE, properties::MIN_SIZE).growing();
        self.properties.push(OpenProperties { w, win, reqs, sizes: Vec::new(), applying: None });
    }

    /// Draws the Properties windows and acts on what was done in them.
    pub(super) fn show_properties(&mut self, ctx: &egui::Context, theme: &Theme) {
        if self.properties.is_empty() {
            return;
        }
        let mut actions = Vec::new();
        for (k, o) in self.properties.iter_mut().enumerate() {
            let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
            let w = &mut o.w;
            let shown = o.win.show(ctx, &env, |ui, own_window| w.ui(ui, theme, own_window));
            o.win.grow_to(ctx, o.w.wanted_height, properties::MAX_HEIGHT);
            let action = if shown.close_requested {
                Some(if o.w.is_running() { Action::Stop } else { Action::Close })
            } else {
                shown.inner.flatten()
            };
            if let Some(a) = action {
                actions.push((k, a));
            }
        }
        for (k, action) in actions.into_iter().rev() {
            match action {
                Action::Close => self.close_properties(k),
                Action::Apply { close } => {
                    let o = &mut self.properties[k];
                    o.w.close_after = close;
                    if !o.w.sel.has_changes() {
                        if close {
                            self.close_properties(k);
                        }
                    } else if o.w.needs_confirm() {
                        o.w.stage = Stage::Confirm;
                        if o.w.recursive() && o.w.inside.is_none() && !o.w.sizing {
                            self.count_inside(k);
                        }
                    } else {
                        self.apply_properties(k);
                    }
                }
                Action::Confirmed => self.apply_properties(k),
                Action::Stop => {
                    let o = &mut self.properties[k];
                    o.w.stage = Stage::Stopping;
                    let req = o.applying.as_ref().and_then(|a| a.req);
                    if let Some(a) = &mut o.applying {
                        if let Some(rest) = &mut a.mtime {
                            rest.clear();
                        }
                    }
                    match (req, self.hosts[o.w.plugin].as_ref()) {
                        (Some(id), _) if self.archive_cancel.contains_key(&id) => {
                            self.archive_cancel[&id].store(true, std::sync::atomic::Ordering::Release);
                        }
                        (Some(id), Some(host)) => host.cancel(id),
                        _ => self.properties_finished(k, None),
                    }
                }
                Action::Answer { q, choice, all } => {
                    let o = &mut self.properties[k];
                    if let (Some(target), Some(host)) = (o.applying.as_ref().and_then(|a| a.req), self.hosts[o.w.plugin].as_ref()) {
                        let _ = host.send(&Request::Answer { id: host.next_id(), target, q, choice, all });
                    }
                    o.w.stage = Stage::Running;
                }
                Action::Principals { key, prefix } => {
                    let o = &self.properties[k];
                    let (plugin, dir, win) = (o.w.plugin, o.w.dir.clone(), o.w.id);
                    let Some(host) = self.hosts[plugin].clone() else { continue };
                    let id = host.next_id();
                    let kind = if key == "group" { "group" } else { "user" };
                    if host.send(&Request::Principals { id, path: dir, kind: kind.into(), prefix }).is_ok() {
                        self.pending.insert(id, Pending::PropsPrincipals { win, key });
                        self.request_plugins.insert(id, plugin);
                    }
                }
                Action::System => {
                    let o = &self.properties[k];
                    let Some(item) = o.w.sel.items.first() else { continue };
                    let full = path::join(&o.w.dir, &item.name, &o.w.sep);
                    if let Err(e) = crate::os_open::system_properties(self.main_window, &full, None) {
                        self.toast(format!("Can't open the system's Properties window: {e}"));
                    }
                }
            }
        }
    }

    fn close_properties(&mut self, k: usize) {
        let o = self.properties.remove(k);
        if let Some(host) = &self.hosts[o.w.plugin] {
            for id in &o.reqs {
                if self.pending.remove(id).is_some() {
                    host.cancel(*id);
                }
            }
        }
        self.pending_tab.remove(&o.w.id);
    }

    /// For the confirmation: how much is inside the selected folders.
    fn count_inside(&mut self, k: usize) {
        let o = &mut self.properties[k];
        let dirs: Vec<String> = o.w.sel.items.iter().filter(|i| i.kind == Kind::Dir).map(|i| i.name.clone()).collect();
        let Some(host) = self.hosts[o.w.plugin].clone() else { return };
        if dirs.is_empty() || !host.info.supports(op::SIZE) {
            return;
        }
        let id = host.next_id();
        if host.send(&Request::Size { id, path: o.w.dir.clone(), names: dirs, subfolders: None }).is_ok() {
            o.w.sizing = true;
            o.reqs.push(id);
            self.pending.insert(id, Pending::PropsSize { win: o.w.id });
            self.request_plugins.insert(id, o.w.plugin);
        }
    }

    /// Sends the edits of window `k`.
    fn apply_properties(&mut self, k: usize) {
        let o = &mut self.properties[k];
        let changes = o.w.sel.changes();
        if changes.is_empty() {
            o.w.stage = Stage::Edit;
            return;
        }
        let (plugin, dir, win) = (o.w.plugin, o.w.dir.clone(), o.w.id);
        let Some(host) = self.hosts[plugin].clone() else {
            return self.toast("The plugin is not available");
        };
        let recurse = o.w.recursive();
        // What can be undone: changes to the items themselves, of
        // properties that don't ask first.
        let undo = (!recurse && o.w.sel.confirm_texts().is_empty()).then(|| o.w.sel.undo(&changes));
        let names: Vec<String> = o.w.sel.items.iter().map(|i| i.name.clone()).collect();
        let count = names.len();
        o.w.progress = (0, Some(count as u64), None);
        let applying = |req, mtime| Applying { req, changed: 0, skipped: 0, undo, mtime, errors: Vec::new() };
        if self.archive_meta(plugin) {
            // Inside an archive: one rewrite of it, written back.
            let meta = archive_changes(&dir, &names, &changes, recurse);
            match self.start_archive_edit(plugin, crate::container_writeback::Edit::Meta(meta), None, Vec::new(), None) {
                Ok(id) => {
                    let o = &mut self.properties[k];
                    o.w.progress.1 = None;
                    o.w.stage = Stage::Running;
                    o.reqs.push(id);
                    o.applying = Some(applying(Some(id), None));
                    self.pending.insert(id, Pending::PropsSet { win });
                    self.request_plugins.insert(id, plugin);
                }
                Err(e) => {
                    self.properties[k].w.stage = Stage::Edit;
                    self.toast(format!("Can't change the archive: {e}"));
                }
            }
            return;
        }
        let o = &mut self.properties[k];
        if host.info.supports(op::SET_PROPS) {
            o.w.progress.1 = (!recurse).then_some(count as u64);
            o.w.stage = Stage::Running;
            o.applying = Some(applying(None, None));
            self.send_set_props(k, (names, changes));
        } else {
            // Only `set_mtime`: one item after another.
            let secs = match changes.as_slice() {
                [(key, PropChange::Set(v))] if key == "modified" => v.as_i64(),
                _ => None,
            };
            let Some(secs) = secs else {
                o.w.stage = Stage::Edit;
                return self.toast("Only the modification time can be changed here");
            };
            o.w.stage = Stage::Running;
            o.applying = Some(applying(None, Some(names.into_iter().map(|n| (n, secs)).collect())));
            self.next_mtime(k);
        }
    }

    /// Sends `set_props` for window `k`'s items.
    fn send_set_props(&mut self, k: usize, (names, set): (Vec<String>, Vec<(String, PropChange)>)) {
        let o = &mut self.properties[k];
        let (plugin, win) = (o.w.plugin, o.w.id);
        let recurse = o.w.recursive();
        let Some(host) = self.hosts[plugin].clone() else {
            return self.properties_finished(k, Some("the plugin is not available".into()));
        };
        let id = host.next_id();
        match host.send(&Request::SetProps { id, path: o.w.dir.clone(), names, set, recurse }) {
            Ok(()) => {
                o.reqs.push(id);
                if let Some(a) = &mut o.applying {
                    a.req = Some(id);
                }
                self.pending.insert(id, Pending::PropsSet { win });
                self.request_plugins.insert(id, plugin);
            }
            Err(e) => self.properties_finished(k, Some(format!("the plugin is not responding: {e}"))),
        }
    }

    /// `set_mtime` for the next item of window `k`, or the end.
    fn next_mtime(&mut self, k: usize) {
        let o = &mut self.properties[k];
        let Some(a) = &mut o.applying else { return };
        let Some(rest) = &mut a.mtime else { return };
        let Some((name, secs)) = (!rest.is_empty()).then(|| rest.remove(0)) else {
            return self.properties_finished(k, None);
        };
        let full = path::join(&o.w.dir, &name, &o.w.sep);
        let Some(host) = self.hosts[o.w.plugin].clone() else {
            return self.properties_finished(k, Some("the plugin is not available".into()));
        };
        let id = host.next_id();
        if host.send(&Request::SetMtime { id, path: full, mtime: secs }).is_err() {
            return self.properties_finished(k, Some("the plugin is not responding".into()));
        }
        o.w.progress.2 = Some(name.clone());
        a.req = Some(id);
        o.reqs.push(id);
        self.pending.insert(id, Pending::PropsMtime { win: o.w.id, name, secs });
        self.request_plugins.insert(id, o.w.plugin);
    }

    /// Window `k` is done applying (`error`: why it stopped, if it did).
    fn properties_finished(&mut self, k: usize, error: Option<String>) {
        let o = &mut self.properties[k];
        let Some(mut a) = o.applying.take() else { return };
        let (plugin, dir) = (o.w.plugin, o.w.dir.clone());
        let stopped = matches!(o.w.stage, Stage::Stopping);
        if let Some(e) = error {
            a.errors.push(e);
        }
        let clean = a.errors.is_empty() && a.skipped == 0 && !stopped;
        let recursive = o.w.recursive();
        let n = o.w.sel.items.len();
        let changed = a.changed.max(if clean { n as u64 } else { 0 });
        if clean {
            if let Some(groups) = a.undo.take().filter(|g| !g.is_empty()) {
                self.props_undo = Some(UndoProps { plugin, dir: dir.clone(), groups, items: n });
            }
        }
        // An archive was written anew: its values come from the new one.
        if self.archive_meta(plugin) && !self.properties[k].w.close_after {
            self.reread_properties(k);
        }
        let o = &mut self.properties[k];
        o.w.reset_edits();
        if clean {
            o.w.stage = Stage::Edit;
            let items = crate::fmt::plural(n, "item", "items");
            let inside = if recursive { " and everything inside" } else { "" };
            let undo = if self.props_undo.as_ref().is_some_and(|u| u.plugin == plugin && u.dir == dir) && !recursive {
                "  ·  Ctrl+Z undoes it"
            } else {
                ""
            };
            if o.w.close_after {
                self.properties.remove(k);
            }
            self.toast(format!("Changed {items}{inside}{undo}"));
        } else {
            o.w.stage = Stage::Ended { changed, skipped: a.skipped, error: (!a.errors.is_empty()).then(|| a.errors.join("\n")) };
            self.focus_viewport = Some(o.win.viewport);
            self.announce("Changing properties ended: see its window");
        }
        self.reread_folder(plugin, &dir);
    }

    /// The system's own Properties window of the item under the cursor
    /// (or the one selected): Windows, local files only.
    pub(super) fn open_system_properties(&mut self) {
        let p = self.panel(self.active);
        let local = self.hosts[p.plugin].as_ref().is_some_and(|h| h.info.local);
        if !cfg!(windows) || !local {
            return self.toast("The system's Properties window is for local files on Windows");
        }
        let targets = p.targets();
        let [(name, _)] = targets.as_slice() else {
            return self.toast("The system's Properties window shows one item: select one");
        };
        let sep = self.hosts[p.plugin].as_ref().map_or_else(|| "\\".to_owned(), |h| h.info.sep.clone());
        let full = path::join(&p.listing.path, name, &sep);
        if let Err(e) = crate::os_open::system_properties(self.main_window, &full, None) {
            self.toast(format!("Can't open the system's Properties window: {e}"));
        }
    }

    /// Ctrl+Z: puts back the values the last change replaced.
    pub(super) fn undo_properties(&mut self) {
        let Some(u) = self.props_undo.take() else {
            return self.toast("There is no property change to undo");
        };
        let Some(host) = self.hosts[u.plugin].clone() else {
            return self.toast("The plugin is not available to undo that");
        };
        let mut sent = 0;
        if self.archive_meta(u.plugin) {
            let meta: Vec<ContainerChange> =
                u.groups.iter().flat_map(|(names, changes)| archive_changes(&u.dir, names, changes, false)).collect();
            match self.start_archive_edit(u.plugin, crate::container_writeback::Edit::Meta(meta), None, Vec::new(), None) {
                Ok(id) => {
                    self.pending.insert(id, Pending::PropsUndo { dir: u.dir.clone() });
                    self.request_plugins.insert(id, u.plugin);
                    self.props_undo_left += 1;
                    self.toast(format!("Changing {} back…", crate::fmt::plural(u.items, "item", "items")));
                }
                Err(e) => self.toast(format!("Can't change the archive back: {e}")),
            }
            return;
        }
        for (names, changes) in &u.groups {
            if host.info.supports(op::SET_PROPS) {
                let id = host.next_id();
                let req = Request::SetProps { id, path: u.dir.clone(), names: names.clone(), set: changes.clone(), recurse: false };
                if host.send(&req).is_ok() {
                    self.pending.insert(id, Pending::PropsUndo { dir: u.dir.clone() });
                    self.request_plugins.insert(id, u.plugin);
                    sent += 1;
                }
            } else if let Some(secs) = changes.iter().find_map(|(k, c)| match (k.as_str(), c) {
                ("modified", PropChange::Set(v)) => v.as_i64(),
                _ => None,
            }) {
                for name in names {
                    let id = host.next_id();
                    let full = path::join(&u.dir, name, &host.info.sep);
                    if host.send(&Request::SetMtime { id, path: full, mtime: secs }).is_ok() {
                        self.pending.insert(id, Pending::PropsUndo { dir: u.dir.clone() });
                        self.request_plugins.insert(id, u.plugin);
                        sent += 1;
                    }
                }
            }
        }
        self.props_undo_left += sent;
        if sent == 0 {
            self.toast("The plugin is not responding");
        } else {
            self.toast(format!("Changing {} back…", crate::fmt::plural(u.items, "item", "items")));
        }
    }

    /// Answers to the Properties windows' requests. Returns the response
    /// if it is for something else.
    pub(super) fn properties_response(&mut self, plugin: usize, resp: Response) -> Option<Response> {
        let id = resp.id();
        let win = match self.pending.get(&id) {
            Some(
                Pending::PropsGet { win }
                | Pending::PropsSize { win }
                | Pending::PropsSet { win }
                | Pending::PropsPrincipals { win, .. }
                | Pending::PropsMtime { win, .. },
            ) => *win,
            Some(Pending::PropsUndo { .. }) => {
                if matches!(resp, Response::Done { .. } | Response::Error { .. }) {
                    if let Some(Pending::PropsUndo { dir }) = self.pending.remove(&id) {
                        self.props_undo_left = self.props_undo_left.saturating_sub(1);
                        if let Response::Error { message, code: c, .. } = &resp {
                            if c.as_deref() != Some(code::CANCELLED) {
                                self.toast(format!("Couldn't change back everything: {message}"));
                            }
                        } else if self.props_undo_left == 0 {
                            self.toast("Changed back");
                        }
                        self.reread_folder(plugin, &dir);
                    }
                } else if let Response::Ask { q, .. } = resp {
                    // Undo asks nothing: skip what can't be put back.
                    if let Some(host) = &self.hosts[plugin] {
                        let _ = host.send(&Request::Answer { id: host.next_id(), target: id, q, choice: "skip".into(), all: true });
                    }
                }
                return None;
            }
            _ => return Some(resp),
        };
        let ended = matches!(resp, Response::Done { .. } | Response::Error { .. });
        let pending = if ended { self.pending.remove(&id) } else { None };
        let k = self.properties.iter().position(|o| o.w.id == win)?;
        if ended {
            self.properties[k].reqs.retain(|r| *r != id);
        }
        match resp {
            Response::Props { items, .. } => {
                let o = &mut self.properties[k];
                for item in items {
                    o.w.sel.got(item);
                }
                if let Some(groups) = self.pending_tab.get(&win) {
                    let groups: Vec<&str> = groups.iter().map(String::as_str).collect();
                    if let Some(t) = o.w.first_tab_of(&groups) {
                        o.w.show_tab(&t);
                        self.pending_tab.remove(&win);
                    }
                }
            }
            Response::Size { name, bytes, files, folders, complete, .. } => {
                let o = &mut self.properties[k];
                let entry = Inside { files, folders, bytes, complete };
                match o.sizes.iter_mut().find(|(n, _)| *n == name) {
                    Some(s) => s.1 = entry,
                    None => o.sizes.push((name, entry)),
                }
                let mut sum = Inside { complete: false, ..Default::default() };
                for (_, s) in &o.sizes {
                    sum.files += s.files;
                    sum.folders += s.folders;
                    sum.bytes += s.bytes;
                }
                o.w.inside = Some(sum);
            }
            Response::Principals { items, .. } => {
                if let Some(Pending::PropsPrincipals { key, .. }) = self.pending.get(&id) {
                    let key = key.clone();
                    self.properties[k].w.suggest = Some((key, items));
                }
            }
            Response::Progress { done, total, current, skipped, .. } => {
                let o = &mut self.properties[k];
                o.w.progress = (done, total, current);
                if let Some(a) = &mut o.applying {
                    a.skipped = skipped;
                }
            }
            Response::Item { .. } => {
                if let Some(a) = &mut self.properties[k].applying {
                    a.changed += 1;
                }
            }
            Response::Ask { q, message, choices, all, .. } => {
                let o = &mut self.properties[k];
                o.w.stage = Stage::Asking(Question { q, message, choices, all_allowed: all, for_all: false });
                self.focus_viewport = Some(o.win.viewport);
                self.announce("A question needs your answer in the Properties window");
            }
            Response::Done { .. } => match pending {
                Some(Pending::PropsGet { .. }) => {
                    let o = &mut self.properties[k];
                    if !o.reqs.iter().any(|r| matches!(self.pending.get(r), Some(Pending::PropsGet { .. }))) {
                        o.w.loading = false;
                        self.pending_tab.remove(&win);
                    }
                }
                Some(Pending::PropsSize { .. }) => {
                    let o = &mut self.properties[k];
                    o.w.sizing = false;
                    if let Some(i) = &mut o.w.inside {
                        i.complete = true;
                    } else {
                        o.w.inside = Some(Inside { complete: true, ..Default::default() });
                    }
                }
                Some(Pending::PropsSet { .. }) => self.properties_finished(k, None),
                Some(Pending::PropsMtime { name, secs, .. }) => {
                    let o = &mut self.properties[k];
                    o.w.sel.got(PropItem { name, values: vec![("modified".into(), PropValue::Int(secs))] });
                    if let Some(a) = &mut o.applying {
                        a.changed += 1;
                        o.w.progress.0 = a.changed;
                    }
                    self.next_mtime(k);
                }
                _ => {}
            },
            Response::Error { message, code: c, .. } => {
                let cancelled = c.as_deref() == Some(code::CANCELLED);
                match pending {
                    Some(Pending::PropsGet { .. }) => {
                        let o = &mut self.properties[k];
                        o.w.loading = false;
                        if !cancelled {
                            o.w.general.push(Line { label: "Error".into(), value: message });
                        }
                    }
                    Some(Pending::PropsSize { .. }) => self.properties[k].w.sizing = false,
                    Some(Pending::PropsSet { .. }) => {
                        let o = &mut self.properties[k];
                        if cancelled {
                            o.w.stage = Stage::Stopping;
                        }
                        self.properties_finished(k, (!cancelled).then_some(message));
                    }
                    Some(Pending::PropsMtime { name, .. }) => {
                        if let Some(a) = &mut self.properties[k].applying {
                            a.errors.push(format!("{name}: {message}"));
                        }
                        self.next_mtime(k);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        None
    }

    /// Can properties of items of `plugin` be changed by rewriting the
    /// archive it shows (an archive provider that takes `set_meta`, whose
    /// archive can be written back)?
    fn archive_meta(&self, plugin: usize) -> bool {
        self.mount_parents.get(plugin).is_some_and(Option::is_some)
            && self.hosts.get(plugin).and_then(Option::as_ref).is_some_and(|h| h.info.supports(op::CONTAINER_META))
            && self.archive_root(plugin).is_some()
    }

    /// Asks again for the values of window `k`'s items.
    fn reread_properties(&mut self, k: usize) {
        let o = &mut self.properties[k];
        let Some(host) = self.hosts[o.w.plugin].clone() else { return };
        if !host.info.supports(op::PROPS) {
            return;
        }
        let id = host.next_id();
        let names = o.w.sel.items.iter().map(|i| i.name.clone()).collect();
        if host.send(&Request::Props { id, path: o.w.dir.clone(), names }).is_ok() {
            o.reqs.push(id);
            self.pending.insert(id, Pending::PropsGet { win: o.w.id });
            self.request_plugins.insert(id, o.w.plugin);
        }
    }

    /// A Properties window drawn inside the main window has the keyboard.
    pub(super) fn properties_have_keyboard(&self) -> bool {
        self.properties.iter().any(|o| o.win.embedded && o.w.has_focus)
    }
}

/// `set_props` changes as `set_meta` changes of archive entries: the items
/// of folder `dir` (as the archive shows it, `/a/b`), by path in the archive.
fn archive_changes(dir: &str, names: &[String], changes: &[(String, PropChange)], recurse: bool) -> Vec<ContainerChange> {
    let mut mtime = None;
    let mut mode = None;
    let mut hidden = None;
    for (key, change) in changes {
        match (key.as_str(), change) {
            ("modified", PropChange::Set(v)) => mtime = v.as_i64(),
            ("mode", PropChange::Mode(m)) => mode = Some(*m),
            ("mode", PropChange::Set(v)) => {
                mode = v.as_i64().map(|m| xcmd_protocol::ModeChange::same(xcmd_protocol::ModeOp::Set(m as u32 & 0o7777)))
            }
            ("hidden", PropChange::Set(v)) => hidden = v.as_bool(),
            _ => {}
        }
    }
    names
        .iter()
        .map(|name| ContainerChange::SetMeta {
            path: path::join(dir, name, "/").trim_start_matches('/').to_owned(),
            mtime,
            mode,
            hidden,
            recurse,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use xcmd_protocol::{ModeChange, ModeOp};

    #[test]
    fn archive_changes_name_entries_by_their_path() {
        let changes = vec![
            ("modified".to_owned(), PropChange::Set(PropValue::Int(5))),
            ("mode".to_owned(), PropChange::Mode(ModeChange::same(ModeOp::Set(0o600)))),
            ("hidden".to_owned(), PropChange::Set(PropValue::Bool(true))),
        ];
        let c = archive_changes("/docs", &["a.txt".into()], &changes, true);
        assert_eq!(
            c,
            vec![ContainerChange::SetMeta {
                path: "docs/a.txt".into(),
                mtime: Some(5),
                mode: Some(ModeChange::same(ModeOp::Set(0o600))),
                hidden: Some(true),
                recurse: true,
            }]
        );
        assert!(matches!(&archive_changes("/", &["b".into()], &changes, false)[0], ContainerChange::SetMeta { path, .. } if path == "b"));
    }
}
