//! Multi-rename (Ctrl+M) in the app: opening the window for the active
//! tab's selection (or all its items), sending its requests and routing
//! the answers back, updating the panels as items are renamed, the presets,
//! and undoing a batch from the log (Ctrl+Shift+M, the command palette).
//!
//! The renames go to the plugin as one `renames` request where it has it,
//! as one rewrite inside an archive (all or nothing), and else as a
//! `rename` for each step, one after another (see
//! [`crate::multi_rename::MultiRename::poll`]).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use eframe::egui;
use xcmd_core::path;
use xcmd_core::rename::log::{self, LoggedBatch};
use xcmd_protocol::{code, op, Entry, Request, Response};

use crate::dialog::{DialogWindow, WindowEnv};
use crate::multi_rename::{self, Action, Mode, MultiRename, Poll, Question, Setup, Stage};
use crate::theme::Theme;

use super::{Pending, XcmdApp};

/// A Multi-rename window.
pub(super) struct OpenMultiRename {
    pub(super) mr: MultiRename,
    pub(super) win: DialogWindow,
}

/// Where the log of batches is (next to the settings); none in tests.
fn log_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(crate::settings::config_file()?.parent()?.join(log::FILE_NAME))
}

impl XcmdApp {
    /// Ctrl+M: the Multi-rename window for the selected items of the
    /// active tab, or all it shows. Again for the same folder: that
    /// window to the front.
    pub(super) fn start_multi_rename(&mut self, ctx: &egui::Context) {
        if self.refuse_archive_items(self.active) {
            return;
        }
        if !self.plugin_supports(op::RENAME) {
            return self.toast("Items can't be renamed here");
        }
        let p = self.panel(self.active);
        if p.is_drives() {
            return self.toast("Drives can't be renamed");
        }
        if p.results.is_some() {
            return self.toast("Multi-rename works on the items of one folder: go to the folder first (Shift+Enter)");
        }
        let (plugin, dir) = (p.plugin, p.listing.path.clone());
        if let Some(o) = self.multi_renames.iter_mut().find(|o| o.mr.plugin == plugin && o.mr.dir == dir && o.mr.undo_of.is_none()) {
            o.win.focus(ctx);
            o.mr.focus();
            return;
        }
        let p = self.panel(self.active);
        // The selected items, else all shown, in the panel's order.
        let shown: Vec<&xcmd_core::listing::Row> = (0..p.listing.len()).filter_map(|i| p.listing.get(i)).collect();
        let rows: Vec<&xcmd_core::listing::Row> = if p.selected.is_empty() {
            shown
        } else {
            shown.into_iter().filter(|r| p.selected.contains(&r.entry.name)).collect()
        };
        if rows.is_empty() {
            return self.toast("Nothing to rename here");
        }
        let in_batch: HashSet<&str> = rows.iter().map(|r| r.entry.name.as_str()).collect();
        let others: Vec<String> = p.listing.all_rows().map(|r| &r.entry.name).filter(|n| !in_batch.contains(n.as_str())).cloned().collect();
        let items: Vec<crate::multi_rename::Item> = rows.iter().map(|r| (r.entry.clone(), r.details.clone())).collect();
        let Some(host) = self.hosts[plugin].clone() else {
            return self.toast("The plugin is not available");
        };
        let log_key = self.file_systems.contains(&plugin).then(|| self.plugin_keys[plugin].clone());
        self.next_multi_rename += 1;
        let dir_icon = self.location_icon(plugin, &dir);
        let mut mr = MultiRename::new(Setup {
            id: self.next_multi_rename,
            plugin,
            log_key,
            dir,
            info: &host.info,
            items,
            others,
            opts: self.settings.multi_rename.clone().unwrap_or_default(),
        });
        mr.dir_icon = dir_icon;
        let win = self.new_window(ctx, mr.title()).resizable(multi_rename::SIZE, multi_rename::MIN_SIZE);
        self.multi_renames.push(OpenMultiRename { mr, win });
    }

    /// The batches in the log, newest first (read when first needed).
    pub(super) fn logged_renames(&mut self) -> &[LoggedBatch] {
        if self.multi_rename_log.is_none() {
            let mut batches = log_path().map(|p| log::read(&p)).unwrap_or_default();
            batches.retain(|b| !b.undo_rows().is_empty());
            // Lines of earlier versions name plugins by short ids.
            for b in &mut batches {
                if let Some(key) = crate::settings::legacy_key(&b.plugin) {
                    b.plugin = key;
                }
            }
            batches.reverse();
            self.multi_rename_log = Some(batches);
        }
        self.multi_rename_log.as_deref().unwrap_or_default()
    }

    /// Ctrl+Shift+M, or a batch picked in the command palette (`n`: its
    /// place in [`logged_renames`](Self::logged_renames)): a window to undo
    /// it, once the folder has been read.
    pub(super) fn undo_multi_rename(&mut self, ctx: &egui::Context, n: usize) {
        self.multi_rename_log = None;
        let Some(batch) = self.logged_renames().get(n).cloned() else {
            return self.toast("There is no multi-rename to undo");
        };
        if let Some(o) = self.multi_renames.iter_mut().find(|o| o.mr.undo_of == Some(batch.id)) {
            return o.win.focus(ctx);
        }
        let Some(plugin) = self.plugin_by_key(&batch.plugin) else {
            return self.toast(format!("The “{}” plugin isn't available to undo that", batch.plugin));
        };
        let Some(host) = self.hosts[plugin].clone() else {
            return self.toast(format!("The {} plugin isn't running", self.plugin_name(&batch.plugin)));
        };
        self.next_multi_rename += 1;
        let mut mr = MultiRename::undo(self.next_multi_rename, plugin, &host.info, &batch);
        mr.dir_icon = self.location_icon(plugin, &batch.path);
        let id = host.next_id();
        if let Err(e) = host.send(&Request::List { id, path: batch.path.clone(), base: None }) {
            return self.toast(format!("The plugin is not responding: {e}"));
        }
        self.pending.insert(id, Pending::MrList { mr: mr.id, items: Vec::new() });
        self.request_plugins.insert(id, plugin);
        let win = self.new_window(ctx, mr.title()).resizable(multi_rename::SIZE, multi_rename::MIN_SIZE);
        self.multi_renames.push(OpenMultiRename { mr, win });
    }

    /// Commands for the palette: one to undo each logged batch.
    pub(super) fn undo_commands(&mut self) -> Vec<(usize, String)> {
        self.logged_renames()
            .iter()
            .enumerate()
            .map(|(n, b)| {
                let when = xcmd_core::fmt::time(Some(b.time));
                let what = if b.undo_of.is_some() { "Redo (undo the undo of)" } else { "Undo multi-rename of" };
                let interrupted = if b.interrupted() { ", interrupted" } else { "" };
                (n, format!("{what} {} ({when}{interrupted})", b.summary()))
            })
            .collect()
    }

    /// Draws the Multi-rename windows and acts on what was done in them.
    pub(super) fn show_multi_renames(&mut self, ctx: &egui::Context, theme: &Theme) {
        if self.multi_renames.is_empty() {
            return;
        }
        let presets: Vec<String> = self.settings.multi_rename_presets.iter().map(|(n, _)| n.clone()).collect();
        let saved = self.settings.multi_rename_presets.clone();
        let load = move |name: &str| saved.iter().find(|(n, _)| n == name).map(|(_, o)| o.clone());
        let mut actions = Vec::new();
        for (k, o) in self.multi_renames.iter_mut().enumerate() {
            let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
            let mr = &mut o.mr;
            let shown = o.win.show(ctx, &env, |ui, own_window| mr.ui(ui, theme, own_window, &presets, &load));
            let action = if shown.close_requested {
                Some(if o.mr.is_running() { Action::Stop } else { Action::Close })
            } else {
                shown.inner.flatten()
            };
            if let Some(a) = action {
                actions.push((k, a));
            }
        }
        // Lazy column values the previews wait for.
        for k in 0..self.multi_renames.len() {
            while let Some((names, keys)) = self.multi_renames[k].mr.wanted_details() {
                let (mr_id, plugin, dir) = {
                    let mr = &self.multi_renames[k].mr;
                    (mr.id, mr.plugin, mr.dir.clone())
                };
                let Some(host) = self.hosts[plugin].clone() else { break };
                let id = host.next_id();
                let req = Request::Details { id, path: dir, names: names.clone(), columns: keys.clone() };
                if host.send(&req).is_err() {
                    self.multi_renames[k].mr.details_failed(&names, &keys);
                    break;
                }
                self.pending.insert(id, Pending::MrDetails { mr: mr_id, names, keys });
                self.request_plugins.insert(id, plugin);
            }
        }
        // Back to front, so indices stay valid while removing.
        for (k, action) in actions.into_iter().rev() {
            match action {
                Action::Close => {
                    self.multi_renames.remove(k);
                }
                Action::Start => self.multi_rename_start(k),
                Action::Stop => self.multi_rename_stop(k),
                Action::Answer { q, choice, all } => {
                    let o = &mut self.multi_renames[k];
                    match q {
                        Some(q) => {
                            let req = o.mr.run.as_ref().and_then(|r| r.req);
                            if let (Some(target), Some(host)) = (req, self.hosts[o.mr.plugin].as_ref()) {
                                let _ = host.send(&Request::Answer { id: host.next_id(), target, q, choice, all });
                            }
                            o.mr.stage = Stage::Running;
                        }
                        None => o.mr.answered(&choice, all),
                    }
                }
                Action::SavePreset(name) => {
                    let opts = self.multi_renames[k].mr.opts.clone();
                    let presets = &mut self.settings.multi_rename_presets;
                    match presets.iter_mut().find(|(n, _)| *n == name) {
                        Some(p) => p.1 = opts,
                        None => presets.push((name.clone(), opts)),
                    }
                    presets.sort_by_key(|(n, _)| n.to_lowercase());
                    self.mark_settings_dirty();
                    self.toast(format!("Preset “{name}” saved"));
                }
                Action::DeletePreset(name) => {
                    self.settings.multi_rename_presets.retain(|(n, _)| *n != name);
                    self.mark_settings_dirty();
                    self.toast(format!("Preset “{name}” deleted"));
                }
            }
        }
        self.drive_multi_renames();
    }

    /// Rename (or Undo) in window `k`: the plan, the log, and the request.
    fn multi_rename_start(&mut self, k: usize) {
        let steps = match self.multi_renames[k].mr.plan() {
            Ok(s) => s,
            Err(e) => return self.toast(e),
        };
        let o = &self.multi_renames[k].mr;
        let (plugin, dir, undo_of, opts, log_key) = (o.plugin, o.dir.clone(), o.undo_of, o.opts.clone(), o.log_key.clone());
        if undo_of.is_none() {
            self.settings.multi_rename = Some(opts);
            self.mark_settings_dirty();
        }
        let writer = match (&log_key, log_path()) {
            (Some(key), Some(path)) => match log::begin(&path, key, &dir, &steps, undo_of) {
                Ok(w) => Some(w),
                Err(e) => {
                    self.toast(format!("Can't write the rename log ({e}): this rename can't be undone"));
                    None
                }
            },
            _ => None,
        };
        self.multi_rename_log = None;
        let in_archive = self.mount_parents.get(plugin).is_some_and(Option::is_some);
        let batch = self.hosts[plugin].as_ref().is_some_and(|h| h.info.supports(op::RENAMES));
        if in_archive {
            // One rewrite of the archive: all renamed, or nothing.
            let rel = |n: &str| path::join(&dir, n, "/").trim_start_matches('/').to_owned();
            let items = steps.iter().map(|s| (rel(&s.from), rel(&s.to))).collect();
            let reported = steps.iter().map(|s| (s.from.clone(), Some(s.to.clone()))).collect();
            let edit = crate::container_writeback::Edit::Copy { items, moving: true, folder: None };
            match self.start_archive_edit(plugin, edit, None, reported, None) {
                Ok(id) => {
                    let mr = &mut self.multi_renames[k].mr;
                    self.pending.insert(id, Pending::MrBatch { mr: mr.id });
                    self.request_plugins.insert(id, plugin);
                    mr.start(steps, Mode::Batch, writer);
                    mr.sent(id, None);
                }
                Err(e) => self.toast(format!("Can't rename in the archive: {e}")),
            }
        } else if batch {
            let Some(host) = self.hosts[plugin].clone() else { return };
            let id = host.next_id();
            let pairs = steps.iter().map(|s| (s.from.clone(), s.to.clone())).collect();
            match host.send(&Request::Renames { id, path: dir, steps: pairs }) {
                Ok(()) => {
                    let mr = &mut self.multi_renames[k].mr;
                    self.pending.insert(id, Pending::MrBatch { mr: mr.id });
                    self.request_plugins.insert(id, plugin);
                    mr.start(steps, Mode::Batch, writer);
                    mr.sent(id, None);
                }
                Err(e) => self.toast(format!("The plugin is not responding: {e}")),
            }
        } else {
            // One rename after another (see `drive_multi_renames`).
            self.multi_renames[k].mr.start(steps, Mode::Steps, writer);
        }
        self.drive_multi_renames();
    }

    fn multi_rename_stop(&mut self, k: usize) {
        let o = &mut self.multi_renames[k];
        o.mr.stop();
        let batch_req = o.mr.run.as_ref().filter(|r| r.mode == Mode::Batch).and_then(|r| r.req);
        if let Some(req) = batch_req {
            if let Some(flag) = self.archive_cancel.get(&req) {
                flag.store(true, Ordering::Release);
            } else if let Some(host) = &self.hosts[o.mr.plugin] {
                host.cancel(req);
            }
        }
        self.drive_multi_renames();
    }

    /// Sends the next rename of windows renaming one item at a time, and
    /// ends those that are done.
    fn drive_multi_renames(&mut self) {
        let mut k = 0;
        while k < self.multi_renames.len() {
            match self.multi_renames[k].mr.poll() {
                Poll::Idle => k += 1,
                Poll::Send(i, step) => {
                    let mr = &mut self.multi_renames[k].mr;
                    let Some(host) = self.hosts[mr.plugin].clone() else {
                        mr.step_failed(i, "the plugin is not available");
                        continue;
                    };
                    let id = host.next_id();
                    match host.send(&Request::Rename { id, path: mr.dir.clone(), name: step.from, to: step.to }) {
                        Ok(()) => {
                            self.pending.insert(id, Pending::MrStep { mr: mr.id, step: i, items: Vec::new() });
                            self.request_plugins.insert(id, mr.plugin);
                            mr.sent(id, Some(i));
                            k += 1;
                        }
                        Err(e) => mr.step_failed(i, &format!("the plugin is not responding ({e})")),
                    }
                }
                Poll::Finished => {
                    self.multi_rename_finished(k);
                    k += 1;
                }
            }
        }
    }

    /// Window `k` ended: the panels read the folder again; all well, the
    /// window closes with a word in the status bar, else it says what
    /// happened.
    fn multi_rename_finished(&mut self, k: usize) {
        self.multi_rename_log = None;
        let o = &self.multi_renames[k];
        let (plugin, dir, undo) = (o.mr.plugin, o.mr.dir.clone(), o.mr.undo_of.is_some());
        let logged = o.mr.log_key.is_some();
        let Stage::Done(s) = &o.mr.stage else { return };
        let (clean, renamed) = (s.clean(), s.renamed);
        let in_archive = self.mount_parents.get(plugin).is_some_and(Option::is_some);
        if !in_archive {
            self.reread_folder(plugin, &dir);
        }
        if clean {
            self.multi_renames.remove(k);
            let items = if renamed == 1 { "1 item".to_owned() } else { format!("{renamed} items") };
            let msg = match (undo, logged) {
                (true, _) => format!("Renamed {items} back"),
                (false, true) => format!("Renamed {items}  ·  Ctrl+Shift+M undoes it"),
                (false, false) => format!("Renamed {items}"),
            };
            self.toast(msg);
        } else {
            self.focus_viewport = Some(self.multi_renames[k].win.viewport);
            self.announce("Multi-rename ended: see its window");
        }
    }

    /// An item was renamed: every tab showing its folder shows it under its
    /// new name (`items`: as the plugin sent it, if it did), the selection
    /// follows it, and what was cached below a renamed folder goes.
    fn multi_rename_applied(&mut self, plugin: usize, dir: &str, from: &str, to: &str, mut items: Vec<Entry>) {
        if items.is_empty() {
            let found = self
                .sides
                .iter()
                .flat_map(|s| s.tabs.iter())
                .filter(|t| t.plugin == plugin && t.listing.path == dir)
                .find_map(|t| t.listing.row_by_name(from).map(|r| r.entry.clone()));
            if let Some(mut e) = found {
                e.name = to.to_owned();
                items.push(e);
            }
        }
        self.sizes_changed(plugin, dir, &[from]);
        self.update_folder(plugin, dir, &[from], items);
        for t in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
            if t.plugin == plugin && t.listing.path == dir && t.selected.remove(from) {
                t.selected.insert(to.to_owned());
                t.refresh();
            }
        }
        let sep = self.hosts[plugin].as_ref().map(|h| h.info.sep.clone()).unwrap_or_default();
        let old_path = path::join(dir, from, &sep);
        let below = path::join(&old_path, "", &sep);
        self.cache.retain(|(pl, k)| *pl != plugin || (k != &old_path && !k.starts_with(&below)));
        self.folder_moved(plugin, &sep, &old_path, &path::join(dir, to, &sep));
    }

    /// Answers to Multi-rename's requests. Returns the response if it is
    /// for something else.
    pub(super) fn multi_rename_response(&mut self, plugin: usize, resp: Response) -> Option<Response> {
        let id = resp.id();
        let mr_id = match self.pending.get(&id) {
            Some(Pending::MrStep { mr, .. } | Pending::MrBatch { mr } | Pending::MrDetails { mr, .. } | Pending::MrList { mr, .. }) => *mr,
            _ => return Some(resp),
        };
        let ended = matches!(resp, Response::Done { .. } | Response::Error { .. });
        let pending = if ended { self.pending.remove(&id) } else { None };
        let k = self.multi_renames.iter().position(|o| o.mr.id == mr_id)?;
        match resp {
            Response::Items { items, .. } => {
                if let Some(Pending::MrStep { items: got, .. } | Pending::MrList { items: got, .. }) = self.pending.get_mut(&id) {
                    got.extend(items);
                }
            }
            Response::Details { items, .. } => self.multi_renames[k].mr.got_details(items),
            Response::Item { name, to, .. } => {
                let to = to.unwrap_or_else(|| name.clone());
                let mr = &mut self.multi_renames[k].mr;
                if mr.item_done(&name, &to).is_some() {
                    let dir = mr.dir.clone();
                    self.multi_rename_applied(plugin, &dir, &name, &to, Vec::new());
                }
            }
            Response::Ask { q, message, choices, all, .. } => {
                let o = &mut self.multi_renames[k];
                o.mr.ask(Question { q: Some(q), message, choices, all_allowed: all, for_all: false });
                self.focus_viewport = Some(o.win.viewport);
                self.announce("A question needs your answer in the Multi-rename window");
            }
            Response::Done { .. } => match pending {
                Some(Pending::MrStep { step, items, .. }) => {
                    let mr = &mut self.multi_renames[k].mr;
                    let names = mr.run.as_ref().and_then(|r| r.steps.get(step)).map(|s| (s.from.clone(), s.to.clone()));
                    mr.step_done(step);
                    if let Some((from, to)) = names {
                        let dir = mr.dir.clone();
                        self.multi_rename_applied(plugin, &dir, &from, &to, items);
                    }
                }
                Some(Pending::MrBatch { .. }) => self.multi_renames[k].mr.batch_ended(None),
                Some(Pending::MrDetails { names, keys, .. }) => self.multi_renames[k].mr.details_failed(&names, &keys),
                Some(Pending::MrList { items, .. }) => self.multi_renames[k].mr.listed(items),
                _ => {}
            },
            Response::Error { message, code: c, .. } => {
                let cancelled = c.as_deref() == Some(code::CANCELLED);
                match pending {
                    Some(Pending::MrStep { step, .. }) => self.multi_renames[k].mr.step_failed(step, &message),
                    Some(Pending::MrBatch { .. }) => self.multi_renames[k].mr.batch_ended((!cancelled).then_some(message)),
                    Some(Pending::MrDetails { names, keys, .. }) => self.multi_renames[k].mr.details_failed(&names, &keys),
                    Some(Pending::MrList { .. }) => self.multi_renames[k].mr.list_failed(message),
                    _ => {}
                }
            }
            _ => {}
        }
        self.drive_multi_renames();
        None
    }

    /// A Multi-rename window drawn inside the main window has the keyboard.
    pub(super) fn multi_rename_has_keyboard(&self) -> bool {
        self.multi_renames.iter().any(|o| o.win.embedded && o.mr.has_focus)
    }
}


