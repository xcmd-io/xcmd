//! The status bar and the background tasks it lists (and cancelling them).

use super::*;

impl XcmdApp {
    pub(super) fn status_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = &ui.ctx().clone();
        let theme = self.theme.clone();
        let tasks = self.tasks();
        let plugin_error = &self.plugin_errors[self.panel(self.active).plugin];
        let opening = self.mounting.get(&self.panel(self.active).uid)
            .map(|mount| format!("Opening {} — Esc to cancel", mount.name));
        let message = if let Some(err) = plugin_error {
            Some((err.as_str(), theme.error))
        } else if let Some(message) = &opening {
            Some((message.as_str(), theme.text))
        } else if let Some((message, _)) = &self.toast {
            Some((message.as_str(), theme.text))
        } else {
            None
        };
        let view = StatusView {
            tasks: &tasks,
            message,
            update: self.update_badge(),
        };
        let actions = self.status.show(ui, &theme, &view);
        for a in actions {
            match a {
                StatusAction::Run(cmd) => self.run(ctx, cmd),
                StatusAction::Update(click) => {
                    use crate::status::UpdateClick;
                    match click {
                        UpdateClick::Download => self.run(ctx, CommandId::DownloadUpdate),
                        UpdateClick::Cancel => self.cancel_task(TaskId::Update),
                        UpdateClick::Restart => self.run(ctx, CommandId::InstallUpdate),
                        // As far as it got: install again if downloaded, else download again.
                        UpdateClick::TryAgain if self.updater.downloaded() => self.run(ctx, CommandId::InstallUpdate),
                        UpdateClick::TryAgain => self.run(ctx, CommandId::DownloadUpdate),
                        UpdateClick::Details => self.open_settings(ctx, Some(Section::About)),
                    }
                    ctx.request_repaint();
                }
                StatusAction::Cancel(id) => { self.cancel_task(id); ctx.request_repaint(); }
                StatusAction::CancelAll => { self.cancel_all_tasks(); ctx.request_repaint(); }
                StatusAction::Announce(msg) => self.announce(msg),
            }
        }
        let text = self.plugin_errors[self.panel(self.active).plugin].clone().unwrap_or_else(|| self.announcement.clone());
        if !text.is_empty() {
            ctx.accesskit_node_builder(egui::Id::unique("xcmd-announce"), |b| {
                b.set_role(egui::accesskit::Role::Status);
                b.set_live(egui::accesskit::Live::Polite);
                b.set_label(text);
            });
        }
    }

    /// Everything running in the background: folder reads and lazy column
    /// reads, per tab.
    pub(super) fn tasks(&mut self) -> Vec<TaskInfo> {
        let pending = &self.pending;
        self.started.retain(|id, _| pending.contains_key(id));
        let mut out = Vec::new();
        for (si, side) in self.sides.iter().enumerate() {
            let side_name = if si == 0 { "Left panel" } else { "Right panel" };
            for (ti, p) in side.tabs.iter().enumerate() {
                let columns = p.listing.columns();
                let lazy: Vec<&str> = columns.defs.iter().filter(|c| c.lazy).map(|c| c.label.as_str()).collect();
                let details_title = if lazy.is_empty() {
                    "Reading file details".to_owned()
                } else {
                    format!("Reading {}", lazy.join(", ").to_lowercase())
                };
                let place =
                    if side.tabs.len() > 1 { format!("{side_name}, tab {}", ti + 1) } else { side_name.to_owned() };
                if let Some(mount) = self.mounting.get(&p.uid) {
                    out.push(TaskInfo {
                        id: TaskId::Mount(p.uid),
                        title: "Opening archive".to_owned(),
                        path: path::join(&p.display_path(), &mount.name, &p.sep),
                        place: place.clone(),
                        progress: "Preparing".to_owned(),
                        started: mount.started,
                    });
                }
                if let Some(req) = p.list_req {
                    if let Some(&started) = self.started.get(&req) {
                        let s = p.listing.stats();
                        out.push(TaskInfo {
                            id: TaskId::List(req),
                            title: "Reading folder".to_owned(),
                            path: p.display_path(),
                            place: place.clone(),
                            progress: fmt::plural(s.dirs + s.files, "item", "items"),
                            started,
                        });
                    }
                }
                let mut files = 0;
                let mut first: Option<Instant> = None;
                for (id, req) in &self.pending {
                    if let Pending::Details(uid, _, names) = req {
                        if *uid == p.uid {
                            files += names.len();
                            if let Some(&t) = self.started.get(id) {
                                first = Some(first.map_or(t, |f| f.min(t)));
                            }
                        }
                    }
                }
                for (id, req) in &self.pending {
                    let Pending::Size { uid, names, .. } = req else { continue };
                    let Some(&started) = self.started.get(id) else { continue };
                    if *uid != p.uid {
                        continue;
                    }
                    // So far, from what the rows show.
                    let (mut bytes, mut files) = (0u64, 0u64);
                    for r in names.iter().filter_map(|n| p.listing.row_by_name(n)) {
                        if let Some(f) = &r.folder_size {
                            bytes += f.bytes.as_i64().unwrap_or(0).max(0) as u64;
                            files += f.files;
                        }
                    }
                    let folders = if let [one] = names.as_slice() { one.clone() } else { fmt::plural(names.len(), "folder", "folders") };
                    out.push(TaskInfo {
                        id: TaskId::Size(*id),
                        title: format!("Calculating size of {folders}"),
                        path: p.display_path(),
                        place: place.clone(),
                        progress: format!("{}, {}", fmt::size(bytes), fmt::plural(files as usize, "file", "files")),
                        started,
                    });
                }
                if let Some(started) = first {
                    out.push(TaskInfo {
                        id: TaskId::Details(p.uid),
                        title: details_title.clone(),
                        path: p.display_path(),
                        place,
                        progress: fmt::plural(files, "file", "files"),
                        started,
                    });
                }
            }
        }
        for o in &self.ops {
            if let Some(req) = o.req {
                out.push(TaskInfo {
                    id: TaskId::Job(req),
                    title: o.dlg.running_title(),
                    path: o.dlg.path.clone(),
                    place: format!("{} window", o.dlg.op.verb()),
                    progress: o.dlg.progress_text(),
                    started: o.started,
                });
            }
        }
        for (si, side) in self.sides.iter().enumerate() {
            for (ti, p) in side.tabs.iter().enumerate() {
                let Some(r) = p.results.as_ref().filter(|r| r.is_running()) else { continue };
                let side_name = if si == 0 { "Left panel" } else { "Right panel" };
                let place = if side.tabs.len() > 1 { format!("{side_name}, tab {}", ti + 1) } else { side_name.to_owned() };
                out.push(TaskInfo {
                    id: TaskId::Find(p.uid),
                    title: "Finding files".to_owned(),
                    path: r.spec.root.clone(),
                    place,
                    progress: r.progress_text(),
                    started: r.started(),
                });
            }
        }
        for task in self.edits.tasks() {
            out.push(TaskInfo {
                id: TaskId::Edit(task.id),
                title: task.title,
                path: task.path,
                place: "Copy for editing".to_owned(),
                progress: task.progress,
                started: task.started,
            });
        }
        out.extend(self.compare_tasks());
        if let Some(d) = self.updater.download_task() {
            let progress = match (d.verifying, d.total) {
                (true, _) => "Verifying".to_owned(),
                (false, Some(total)) => format!("{} of {}", fmt::size(d.received), fmt::size(total)),
                (false, None) => fmt::size(d.received),
            };
            out.push(TaskInfo {
                id: TaskId::Update,
                title: "Downloading update".to_owned(),
                path: d.name,
                place: "Updates".to_owned(),
                progress,
                started: d.started,
            });
        }
        out.sort_by_key(|t| t.started);
        out
    }

    pub(super) fn cancel_task(&mut self, task: TaskId) {
        match task {
            TaskId::Mount(uid) => { self.cancel_mount(uid); }
            TaskId::Edit(id) => {
                // Written back into an archive: that edit is stopped.
                for (req, _) in self.edit_saves.iter().filter(|(_, copy)| **copy == id) {
                    if let Some(flag) = self.archive_cancel.get(req) { flag.store(true, Ordering::Release); }
                }
                self.edits.cancel(id);
            }
            TaskId::List(req) => {
                let Some(Pending::List(uid)) = self.pending.remove(&req) else { return };
                if let Some(host) = self.request_plugins.get(&req).and_then(|&p| self.hosts[p].as_ref()) { host.cancel(req); }
                let Some(p) = self.tab_by_uid(uid) else { return };
                p.list_req = None;
                p.listing.cancel();
                p.refresh();
                let msg = format!("Stopped reading {}", p.display_path());
                self.toast(msg);
            }
            TaskId::Size(req) => {
                let Some(Pending::Size { uid, dir, names }) = self.pending.remove(&req) else { return };
                if let Some(host) = self.request_plugins.get(&req).and_then(|&p| self.hosts[p].as_ref()) { host.cancel(req); }
                self.sizes_stopped(uid, &dir, &names);
            }
            TaskId::Job(req) => {
                if let Some(k) = self.ops.iter().position(|o| o.req == Some(req)) {
                    self.op_action(k, OpAction::Stop);
                }
            }
            TaskId::Compare(id) => self.stop_compare_run(id),
            TaskId::Update => {
                if self.updater.cancel_download() {
                    self.toast("Update download cancelled");
                }
            }
            TaskId::Find(uid) => {
                if let Some(r) = self.tab_by_uid(uid).and_then(|p| p.results.as_ref()) {
                    r.stop();
                }
            }
            TaskId::Details(uid) => {
                let ids: Vec<u64> = self
                    .pending
                    .iter()
                    .filter(|(_, p)| matches!(p, Pending::Details(u, ..) if *u == uid))
                    .map(|(id, _)| *id)
                    .collect();
                let mut names = Vec::new();
                for id in ids {
                    if let Some(Pending::Details(_, _, n)) = self.pending.remove(&id) {
                        if let Some(host) = self.request_plugins.get(&id).and_then(|&p| self.hosts[p].as_ref()) { host.cancel(id); }
                        names.extend(n);
                    }
                }
                if let Some(p) = self.tab_by_uid(uid) {
                    // Rows on screen are asked for again (they are cheap and
                    // wanted); the rest of a lazy sort column is not.
                    p.details_paused = true;
                    for n in &names {
                        p.details_requested.remove(n);
                    }
                }
                self.toast("Stopped reading file details");
            }
        }
    }

    pub(super) fn cancel_all_tasks(&mut self) {
        let tasks = self.tasks();
        if tasks.is_empty() {
            self.toast("No background tasks are running");
            return;
        }
        for t in &tasks {
            self.cancel_task(t.id);
        }
        self.toast(format!("Cancelled {}", fmt::plural(tasks.len(), "task", "tasks")));
    }
}
