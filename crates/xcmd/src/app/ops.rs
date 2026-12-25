//! Delete, Copy and Move in the app: their windows (op_dlg.rs), the requests
//! they send, and what happens when they end.

use super::*;

impl XcmdApp {
    /// F8 / Delete (to the trash, if the plugin has one), Shift+F8 /
    /// Shift+Delete (permanently): asks in a dialog window, which then
    /// shows the progress.
    pub(super) fn start_delete(&mut self, ctx: &egui::Context, permanently: bool) {
        if self.refuse_archive_items(self.active) {
            return;
        }
        if !self.plugin_supports(op::DELETE) {
            return self.toast("Items can't be deleted here");
        }
        let trash = !permanently && self.plugin_supports(op::TRASH);
        let p = self.panel(self.active);
        if p.is_drives() {
            return self.toast("Drives can't be deleted");
        }
        // The selection, or else the item under the cursor.
        let targets = p.targets();
        if targets.is_empty() {
            return self.toast("Select an item to delete it");
        }
        let (uid, dir, plugin, sep) = (p.uid, p.listing.path.clone(), p.plugin, p.sep.clone());
        let names: Vec<String> = targets.iter().map(|(n, _)| n.clone()).collect();
        // One dialog per set of items: again brings it back to the front.
        if let Some(o) = self.ops.iter().find(|o| o.plugin == plugin && o.dir == dir && o.names == names && !o.dlg.op.is_transfer()) {
            return o.win.focus(ctx);
        }
        // A plugin's top level (SFTP's saved connections): what goes are
        // entries of its list, named after it ("SFTP"), not folders.
        let entries = p.is_plugin_list().then(|| p.display_path());
        let (title, dlg) = if let [(name, is_dir)] = &targets[..] {
            let title = match &entries {
                Some(_) => format!("Remove {name}"),
                None if trash => format!("Move {name} to the {TRASH}"),
                None => format!("Delete {name}"),
            };
            let shown = if entries.is_some() { name.clone() } else { path::join(&dir, name, &p.sep) };
            (title, OpDialog::new(Op::Delete { trash }, shown, *is_dir, None))
        } else {
            let n = targets.len();
            let title = match &entries {
                Some(_) => format!("Remove {n} items"),
                None if trash => format!("Move {n} items to the {TRASH}"),
                None => format!("Delete {n} items"),
            };
            let shown = entries.clone().unwrap_or_else(|| dir.clone());
            (title, OpDialog::new(Op::Delete { trash }, shown, true, Some(Several::new(&targets))))
        };
        let dlg = match entries {
            Some(of) => dlg.removing_entries(of),
            None => dlg,
        };
        let win = self.new_window(ctx, title);
        let folders: Vec<String> = targets.iter().filter(|(_, d)| *d).map(|(n, _)| n.clone()).collect();
        let groups = op_groups(&dir, &names, &folders, &sep);
        self.ops.push(OpenOp { uid, plugin, destination_plugin: plugin, cross_cancel: None, answers: None, cross_move_source: None, cross_move_complete: None, cross_move_copied: false, sep, dir, names, folders, dlg, win, req: None, started: Instant::now(), arrived: Vec::new(), groups, group: 0, whole: None, group_folder: None });
    }

    /// F5 (Copy), F6 (Move): the selection, or else the item under the
    /// cursor, to the other panel's folder; with Shift (`here`) to its own
    /// folder. A dialog asks first: the destination can be changed, and a
    /// single item renamed on the way.
    pub(super) fn start_transfer(&mut self, ctx: &egui::Context, which: Op, here: bool) {
        if self.refuse_archive_items(self.active) {
            return;
        }
        let (verb, past) = (which.verb(), which.past());
        let name_op = if which == Op::Move { op::MOVE } else { op::COPY };
        let p = self.panel(self.active);
        if p.is_drives() {
            return self.toast(format!("Drives can't be {past}; open one to {} what is on it", verb.to_lowercase()));
        }
        let targets = p.targets();
        if targets.is_empty() {
            return self.toast(format!("Select an item to {} it", verb.to_lowercase()));
        }
        let (uid, dir, sep) = (p.uid, p.listing.path.clone(), p.sep.clone());
        // To the other panel's folder (if it shows one of the same plugin).
        let other = self.panel(1 - self.active);
        let destination_plugin = if here { p.plugin } else { other.plugin };
        if destination_plugin != p.plugin {
            let archive_source = self.archive_root(p.plugin).is_some();
            let conditional_source = self.hosts[p.plugin].as_ref()
                .is_some_and(|host| host.info.local || host.info.supports(op::REMOVE_IF_REVISION));
            if which != Op::Copy && !archive_source && !conditional_source {
                return self.toast("Moving between plugins is not supported");
            }
            let source = self.hosts[p.plugin].as_ref();
            let destination = self.hosts[destination_plugin].as_ref();
            if !source.is_some_and(|h| h.info.local || h.info.supports(op::READ))
                || !(destination.is_some_and(|h| h.info.local || h.info.supports(op::WRITE))
                    || self.archive_root(destination_plugin).is_some()) {
                return self.toast("These plugins cannot transfer files");
            }
            if targets.iter().any(|(_, directory)| *directory)
                && !(destination.is_some_and(|h| h.info.local || h.info.supports(op::MKDIR))
                    || self.archive_root(destination_plugin).is_some()) {
                return self.toast("The destination cannot create folders");
            }
        } else if !self.plugin_supports(name_op) {
            return self.toast(format!("Items can't be {past} here"));
        }
        let to = if here {
            dir.clone()
        } else if !other.listing.path.is_empty() {
            other.listing.path.clone()
        } else {
            String::new()
        };
        self.open_transfer(ctx, which, uid, dir, &sep, targets, to, destination_plugin);
    }

    /// Opens the Copy or Move dialog for `targets` of folder `dir` (in tab
    /// `uid`), with `to` as the destination; or brings back the one already
    /// open for them.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_transfer(
        &mut self,
        ctx: &egui::Context,
        which: Op,
        uid: u64,
        dir: String,
        sep: &str,
        targets: Vec<(String, bool)>,
        to: String,
        destination_plugin: usize,
    ) {
        let verb = which.verb();
        let Some((side, tab)) = self.tab_index(uid) else { return };
        let plugin = self.sides[side].tabs[tab].plugin;
        // Search results: a file in a selected folder goes with the folder.
        let found = self.sides[side].tabs[tab].results.is_some();
        let targets = if found { pack::outermost(targets, sep) } else { targets };
        let names: Vec<String> = targets.iter().map(|(n, _)| n.clone()).collect();
        if let Some(o) = self.ops.iter_mut().find(|o| o.plugin == plugin && o.destination_plugin == destination_plugin && o.dir == dir && o.names == names && o.dlg.op == which) {
            // Not started yet: to the new destination.
            if let (Stage::Confirm, Some(d)) = (&o.dlg.stage, &mut o.dlg.dest) {
                d.dir = to;
                d.error = None;
            }
            return o.win.focus(ctx);
        }
        let (title, dlg) = if let [(name, is_dir)] = &targets[..] {
            // An item found by Find files keeps its own name, not its path.
            let dlg = OpDialog::new(which, path::join(&dir, name, sep), *is_dir, None)
                .with_destination(Destination::new(to, Some(path::file_name(name, sep)), *is_dir));
            (format!("{verb} {name}"), dlg)
        } else {
            let dlg = OpDialog::new(which, dir.clone(), true, Some(Several::new(&targets)))
                .with_destination(Destination::new(to, None, true));
            (format!("{verb} {} items", targets.len()), dlg)
        };
        // Their folders are offered only if some are in folders below the
        // searched one (otherwise every item goes to the same place either way).
        let dlg = if found && pack::below_searched(&targets, sep) { dlg.found(self.transfer_keep_folders, pack::clashes(&targets, sep)) } else { dlg };
        let win = self.new_window(ctx, title).with_width(TRANSFER_WIDTH);
        let folders: Vec<String> = targets.iter().filter(|(_, d)| *d).map(|(n, _)| n.clone()).collect();
        let groups = op_groups(&dir, &names, &folders, sep);
        self.ops.push(OpenOp { uid, plugin, destination_plugin, cross_cancel: None, answers: None, cross_move_source: None, cross_move_complete: None, cross_move_copied: false, sep: sep.to_owned(), dir, names, folders, dlg, win, req: None, started: Instant::now(), arrived: Vec::new(), groups, group: 0, whole: None, group_folder: None });
    }

    /// Draws the Delete dialogs and acts on what was done in them.
    pub(super) fn show_ops(&mut self, ctx: &egui::Context, theme: &Theme) {
        self.receive_pack_formats();
        if self.ops.is_empty() {
            return;
        }
        let mut actions = Vec::new();
        let editable_archives: Vec<bool> = (0..self.mount_parents.len())
            .map(|plugin| self.mount_parents[plugin].is_some() && self.archive_root(plugin).is_some())
            .collect();
        let icons: Vec<_> = self.ops.iter().map(|o| self.op_icons(o)).collect();
        for ((k, o), (from_icon, to_icon)) in self.ops.iter_mut().enumerate().zip(icons) {
            let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
            o.dlg.icon = from_icon;
            if let Some(dest) = &mut o.dlg.dest {
                dest.icon = to_icon;
            }
            let sep = &o.sep;
            let destination = self.hosts[o.destination_plugin].as_ref();
            let rules = destination.map_or_else(|| NameRules::basic(sep), |h| h.info.names.clone());
            let empty_root = destination.is_some_and(|h| !h.info.local && h.info.home.is_empty());
            let (op, dir, names, folders) = (o.dlg.op, &o.dir, &o.names, &o.folders);
            let cross = o.destination_plugin != o.plugin;
            let archive = editable_archives[o.plugin];
            let (pack_extensions, pack_one_file, pack_clash) = o.dlg.pack.as_ref().map_or((None, false, None), |p| {
                ((!p.loading()).then(|| p.extensions()), p.single_file(), p.clash())
            });
            let transfer_clash = o.dlg.clash();
            // Pack: is the archive named there already (then it's added to)?
            let pack_there = (op == Op::Pack).then(|| {
                let (to, name) = o.dlg.dest.as_ref().map_or((String::new(), String::new()), |d| {
                    (d.dir.trim().to_owned(), d.name.as_deref().unwrap_or_default().trim().to_owned())
                });
                let local = destination.is_some_and(|h| h.info.local);
                let panels = self.sides.iter().flat_map(|side| side.tabs.iter());
                pack::archive_there(local, panels, o.destination_plugin, &to, &name) == Some(true)
            }) == Some(true);
            // Each into its own archive: their names, which are there already.
            let pack_each = o.dlg.pack.as_ref().and_then(|p| p.each_names().map(|names| (names, p.format().is_some_and(|f| f.one_file))));
            let pack_each = pack_each.map(|(names, one_file)| {
                let to = o.dlg.dest.as_ref().map(|d| d.dir.trim().to_owned()).unwrap_or_default();
                let local = destination.is_some_and(|h| h.info.local);
                let there: Vec<String> = names
                    .iter()
                    .filter(|name| {
                        let panels = self.sides.iter().flat_map(|side| side.tabs.iter());
                        pack::archive_there(local, panels, o.destination_plugin, &to, name) == Some(true)
                    })
                    .cloned()
                    .collect();
                (names, there, one_file)
            });
            let extract_preview = o.dlg.extract.as_ref().map(|e| e.preview());
            let check = |to: &str, name: Option<&str>| {
                if op == Op::Extract {
                    if to.trim().is_empty() && !empty_root {
                        return Err("Type the folder to extract to".to_owned());
                    }
                    return Ok(extract_preview.clone());
                }
                if let (Op::Pack, Some((names, there, one_file))) = (op, &pack_each) {
                    return pack::check_each(&rules, empty_root, to, names, there, *one_file);
                }
                if op == Op::Pack {
                    let preview = pack::check(&rules, empty_root, to, name, pack_extensions.as_deref(), pack_one_file, pack_there)?;
                    return pack_clash.clone().map_or(Ok(preview), Err);
                }
                if let Some(clash) = &transfer_clash {
                    return Err(clash.clone());
                }
                if cross {
                    if to.trim().is_empty() && !empty_root {
                        return Err("Type the destination folder".to_owned());
                    }
                    if let Some(name) = name {
                        rules.check(name)?;
                    } else {
                        // (Search results are named by their paths.)
                        for name in names {
                            rules.check(&path::file_name(name, sep))?;
                        }
                    }
                    Ok(None)
                } else if archive && op.is_transfer() {
                    if to.trim().is_empty() {
                        return Err("Type the destination folder".to_owned());
                    }
                    let dest = crate::container_writeback::normalize(to.trim(), dir).map_err(|error| error.to_string())?;
                    if let Some(name) = name { rules.check(name)?; }
                    if dest == *dir && name.is_none_or(|name| names.len() != 1 || name == names[0]) {
                        return Err("Choose a different destination or name".to_owned());
                    }
                    Ok(None)
                } else {
                    transfer_check(op, &rules, sep, dir, names, folders, to, name, empty_root)
                }
            };
            if let Some(pack) = &mut o.dlg.pack {
                pack.adding = pack_there && !pack.format().is_some_and(|f| f.one_file);
            }
            let dlg = &mut o.dlg;
            let shown = o.win.show(ctx, &env, |ui, own_window| dlg.ui(ui, theme, own_window, check));
            let action = if shown.close_requested {
                // The window's close button: cancel, or stop what runs.
                Some(match o.dlg.stage {
                    Stage::Confirm | Stage::Failed(_) => OpAction::Close,
                    _ => OpAction::Stop,
                })
            } else {
                shown.inner.flatten()
            };
            if let Some(a) = action {
                actions.push((k, a));
            }
        }
        for (k, action) in actions.into_iter().rev() {
            self.op_action(k, action);
        }
    }

    pub(super) fn op_action(&mut self, k: usize, action: OpAction) {
        // Pack works on all its items at once, in a worker of its own.
        if self.ops[k].dlg.op == Op::Pack && matches!(action, OpAction::Start) {
            return self.start_pack_op(k);
        }
        // So does Extract.
        if self.ops[k].dlg.op == Op::Extract && matches!(action, OpAction::Start) {
            return self.start_extract_op(k);
        }
        // And Copy differences.
        if self.ops[k].dlg.op == Op::Differences && matches!(action, OpAction::Start) {
            return self.start_differences_op(k);
        }
        // A question of a worker of our own (a plugin's: below).
        let action = match (action, &self.ops[k].answers) {
            (OpAction::Answer { q, choice, all }, Some(answers)) => {
                // (A worker that is gone has sent why it ended.)
                let _ = answers.send((q, choice, all));
                self.ops[k].dlg.stage = Stage::Running;
                return;
            }
            (action, _) => action,
        };
        // Into a folder compare mode showed as missing: created first.
        if matches!(action, OpAction::Start) && self.compare_create_first(k) {
            return;
        }
        // Stopped while a group's folder is made: ends there (its answer
        // is let go).
        if let (OpAction::Stop, Some((_, Some(req)))) = (&action, self.ops[k].group_folder) {
            self.pending.remove(&req);
            let o = &mut self.ops[k];
            o.group_folder = None;
            o.req = Some(req);
            let (uid, dir) = (o.uid, o.dir.clone());
            return self.op_finished(req, uid, &dir, None, Some((Some(code::CANCELLED.to_owned()), "Stopped".to_owned())));
        }
        let start = matches!(action, OpAction::Start);
        if start && self.ops[k].group == 0 && self.ops[k].group_folder.is_none() {
            if let Some(clash) = self.ops[k].dlg.clash() {
                return self.ops[k].dlg.refused(clash);
            }
            if let Some(keep) = self.ops[k].dlg.keep_folders {
                self.transfer_keep_folders = keep;
            }
        }
        // Search results keeping their folders: the group's folder at the
        // destination first.
        if start && self.make_group_folder(k) {
            return;
        }
        // Starting: the request is for the current group's items.
        if start {
            let o = &self.ops[k];
            let into = o.keeps_folders().then(|| match &self.hosts[o.destination_plugin] {
                Some(host) if self.mount_parents[o.destination_plugin].is_none() => host.info.sep.clone(),
                _ => "/".to_owned(),
            });
            self.ops[k].enter_group(into.as_deref());
        }
        let n = self.ops.len();
        self.op_action_inner(k, action);
        if start && self.ops.len() == n {
            self.ops[k].leave_group();
        }
    }

    /// Search results keeping their folders, the current group's not made
    /// yet at a plugin's destination: asks for it (with the levels above),
    /// and true; the group starts once it is there (see
    /// `group_folder_made`). In an archive it is made by the edit itself.
    pub(super) fn make_group_folder(&mut self, k: usize) -> bool {
        let o = &self.ops[k];
        if !o.keeps_folders() || self.mount_parents[o.destination_plugin].is_some() || o.group_folder == Some((o.group, None)) {
            return false;
        }
        let (Some(dest), Some(host)) = (&o.dlg.dest, self.hosts[o.destination_plugin].clone()) else { return false };
        let name = o.sub().split(o.sep.as_str()).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(host.info.sep.as_str());
        let (base, uid, plugin) = (dest.dir.trim().to_owned(), o.uid, o.destination_plugin);
        let id = host.next_id();
        if let Err(error) = host.send(&Request::Mkdir { id, path: base.clone(), name: name.clone() }) {
            self.ops[k].dlg.stage = Stage::Failed(format!("The plugin is not responding: {error}"));
            return true;
        }
        self.pending.insert(id, Pending::Mkdir { uid, dir: base, typed: name.clone() });
        self.request_plugins.insert(id, plugin);
        let o = &mut self.ops[k];
        o.group_folder = Some((o.group, Some(id)));
        o.dlg.stage = Stage::Running;
        o.dlg.current = Some(format!("Creating {name}"));
        true
    }

    /// The folder `make_group_folder` asked for was made (`error` None, or
    /// it was there already), or not. True if the request was that one: the
    /// group starts, or the operation ends with why.
    pub(super) fn group_folder_made(&mut self, req: u64, error: Option<(Option<String>, String)>) -> bool {
        let Some(k) = self.ops.iter().position(|o| o.group_folder.is_some_and(|(_, asked)| asked == Some(req))) else { return false };
        let o = &mut self.ops[k];
        o.dlg.current = None;
        if let Some((code_, message)) = error.filter(|(code_, _)| code_.as_deref() != Some(code::EXISTS)) {
            o.group_folder = None;
            // Ends as a failed request would (earlier groups may be done).
            o.req = Some(req);
            let (uid, dir) = (o.uid, o.dir.clone());
            self.op_finished(req, uid, &dir, None, Some((code_, format!("The folder could not be created: {message}"))));
            return true;
        }
        o.group_folder = Some((o.group, None));
        self.op_action(k, OpAction::Start);
        true
    }

    pub(super) fn op_action_inner(&mut self, k: usize, action: OpAction) {
        if matches!(action, OpAction::Close) {
            self.ops.remove(k);
            return;
        }
        if matches!(action, OpAction::Stop) {
            if let Some(flag) = self.ops[k].req.and_then(|id| self.archive_cancel.get(&id)) {
                flag.store(true, Ordering::Release);
                self.ops[k].dlg.stage = Stage::Stopping;
                return;
            }
        }
        if matches!(action, OpAction::Start)
            && self.ops[k].plugin != self.ops[k].destination_plugin
            && self.mount_parents[self.ops[k].destination_plugin].is_some()
        {
            let o = &self.ops[k];
            let source_plugin = o.plugin;
            let destination_plugin = o.destination_plugin;
            let moving = o.dlg.op == Op::Move;
            let move_source = self.hosts[source_plugin].clone();
            let uid = o.uid;
            let dir = o.dir.clone();
            let keep_folders = o.keeps_folders();
            let prepared = (|| {
                let source = self.hosts[source_plugin].clone().ok_or_else(|| std::io::Error::other("Source plugin is unavailable"))?;
                let destination = o.dlg.dest.as_ref().ok_or_else(|| std::io::Error::other("Missing archive destination"))?;
                if !destination.dir.trim().starts_with('/') {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "Destination folder must be an absolute archive path"));
                }
                let dst = crate::container_writeback::normalize(destination.dir.trim(), "/")?;
                let mut files = Vec::new();
                let mut items = Vec::new();
                for name in &o.names {
                    let target = destination.name.as_ref().unwrap_or(name);
                    files.push((path::join(&dir, name, &source.info.sep), path::join(&dst, target, "/").trim_start_matches('/').to_owned(), o.folders.contains(name)));
                    items.push((name.clone(), Some(target.clone())));
                }
                Ok((crate::container_writeback::Edit::Import {
                    source,
                    items: files,
                    moving: moving && self.mount_parents[source_plugin].is_none(),
                    folder: keep_folders.then(|| dst.trim_matches('/').to_owned()),
                }, items, dst))
            })();
            let result = prepared.and_then(|(edit, items, dst)| self.start_archive_edit(destination_plugin, edit, None, items, Some(dst)));
            match result {
                Ok(id) => {
                    let o = &mut self.ops[k];
                    o.cross_move_source = if moving && self.mount_parents[source_plugin].is_some() { move_source } else { None };
                    o.cross_move_complete = None;
                    o.cross_move_copied = false;
                    o.req = Some(id);
                    o.started = Instant::now();
                    o.arrived.clear();
                    o.dlg.stage = Stage::Running;
                    self.pending.insert(id, Pending::Op { uid, dir });
                    self.request_plugins.insert(id, source_plugin);
                }
                Err(error) => self.ops[k].dlg.refused(error.to_string()),
            }
            return;
        }
        if matches!(action, OpAction::Start) && self.mount_parents[self.ops[k].plugin].is_some()
            && self.ops[k].destination_plugin == self.ops[k].plugin {
            let o = &self.ops[k];
            let plugin = o.plugin;
            let dir = o.dir.clone();
            let names = o.names.clone();
            let uid = o.uid;
            let keep_folders = o.keeps_folders();
            let relative = |dir: &str, name: &str| path::join(dir, name, "/").trim_start_matches('/').to_owned();
            let prepared = match (o.dlg.op, &o.dlg.dest) {
                (Op::Delete { .. }, _) => Ok((
                    crate::container_writeback::Edit::Delete(names.iter().map(|name| relative(&dir, name)).collect()),
                    names.iter().map(|name| (name.clone(), None)).collect(),
                    None,
                )),
                (op, Some(dest)) => crate::container_writeback::normalize(dest.dir.trim(), &dir).map(|dst| {
                    let items: Vec<_> = names.iter().map(|name| {
                        let target = dest.name.as_ref().unwrap_or(name);
                        (relative(&dir, name), relative(&dst, target))
                    }).collect();
                    let arrived = names.iter().map(|name| (name.clone(), Some(dest.name.clone().unwrap_or_else(|| name.clone())))).collect();
                    let folder = keep_folders.then(|| dst.trim_matches('/').to_owned());
                    (crate::container_writeback::Edit::Copy { items, moving: op == Op::Move, folder }, arrived, Some(dst))
                }),
                (_, None) => Err(std::io::Error::other("Missing archive destination")),
            };
            let result = prepared.and_then(|(edit, items, destination)| self.start_archive_edit(plugin, edit, None, items, destination));
            match result {
                Ok(id) => {
                    let o = &mut self.ops[k];
                    o.req = Some(id);
                    o.started = Instant::now();
                    o.arrived.clear();
                    o.dlg.stage = Stage::Running;
                    self.pending.insert(id, Pending::Op { uid, dir });
                    self.request_plugins.insert(id, plugin);
                }
                Err(error) => self.ops[k].dlg.refused(error.to_string()),
            }
            return;
        }
        let o = &mut self.ops[k];
        if matches!(action, OpAction::Stop) {
            if let Some(cancelled) = &o.cross_cancel {
                cancelled.store(true, Ordering::Release);
                o.dlg.stage = Stage::Stopping;
                return;
            }
        }
        let Some(host) = &self.hosts[o.plugin] else {
            o.dlg.stage = Stage::Failed("The plugin is not available".into());
            return;
        };
        match action {
            OpAction::Close => unreachable!(),
            OpAction::Start => {
                let id = host.next_id();
                let (path, names) = (o.dir.clone(), o.names.clone());
                if o.destination_plugin != o.plugin {
                    let Some(destination) = self.hosts[o.destination_plugin].clone() else {
                        o.dlg.stage = Stage::Failed("The destination plugin is not available".into());
                        return;
                    };
                    let Some(dest) = &o.dlg.dest else { return };
                    let dst = dest.dir.trim().to_owned();
                    let rename_to = dest.name.clone();
                    let folders = o.folders.clone();
                    let moving = o.dlg.op == Op::Move;
                    let source = host.clone();
                    o.cross_move_copied = false;
                    if moving && self.mount_parents[o.plugin].is_some() {
                        o.cross_move_source = Some(source.clone());
                    } else {
                        o.cross_move_source = None;
                    }
                    let deferred_move = o.cross_move_source.is_some();
                    let cancelled = Arc::new(AtomicBool::new(false));
                    let worker_cancelled = cancelled.clone();
                    let (answers_tx, answers) = std::sync::mpsc::channel();
                    let complete = Arc::new(Mutex::new(Vec::new()));
                    o.cross_move_complete = deferred_move.then(|| complete.clone());
                    let tx = self.transfer_tx.clone();
                    let waker = self.waker.clone();
                    let spawn = thread::Builder::new().name("xcmd-cross-transfer".into()).spawn(move || {
                        crate::cross_transfer::copy(crate::cross_transfer::Copy {
                            id, source, destination, dir: &path, dst: &dst, names: &names, folders: &folders,
                            rename_to: rename_to.as_deref(), moving: moving && !deferred_move, answers: &answers, cancelled: worker_cancelled,
                        }, |response| {
                            // Archive moves report items only after committing source removal.
                            if let (true, Response::Item { name, .. }) = (deferred_move, &response) {
                                if let Ok(mut complete) = complete.lock() { complete.push(name.clone()); }
                                return;
                            }
                            if tx.send(response).is_ok() { waker(); }
                        });
                    });
                    if let Err(error) = spawn {
                        o.dlg.stage = Stage::Failed(format!("Cannot start transfer: {error}"));
                        return;
                    }
                    o.cross_cancel = Some(cancelled);
                    o.answers = Some(answers_tx);
                    o.req = Some(id);
                    o.started = Instant::now();
                    o.arrived.clear();
                    o.dlg.stage = Stage::Running;
                    self.pending.insert(id, Pending::Op { uid: o.uid, dir: o.dir.clone() });
                    self.request_plugins.insert(id, o.plugin);
                    return;
                }
                let req = match (o.dlg.op, &o.dlg.dest) {
                    (Op::Delete { trash }, _) => Request::Delete { id, path, names, trash },
                    (op, Some(d)) => {
                        let rename_to = d.name.clone().filter(|n| names.first() != Some(n));
                        Request::Copy { id, path, names, dst: d.dir.trim().to_owned(), rename_to, move_items: op == Op::Move }
                    }
                    (_, None) => unreachable!("Copy and Move have a destination"),
                };
                match host.send(&req) {
                    Ok(()) => {
                        o.req = Some(id);
                        o.started = Instant::now();
                        o.arrived.clear();
                        o.dlg.stage = Stage::Running;
                        self.pending.insert(id, Pending::Op { uid: o.uid, dir: o.dir.clone() });
                        self.request_plugins.insert(id, o.plugin);
                    }
                    Err(e) => o.dlg.stage = Stage::Failed(format!("The plugin is not responding: {e}")),
                }
            }
            OpAction::Stop => match o.req {
                Some(req) => {
                    host.cancel(req);
                    o.dlg.stage = Stage::Stopping;
                }
                None => {
                    self.ops.remove(k);
                }
            },
            OpAction::Answer { q, choice, all } => {
                if let Some(target) = o.req {
                    match host.send(&Request::Answer { id: host.next_id(), target, q, choice, all }) {
                        Ok(()) => o.dlg.stage = Stage::Running,
                        Err(e) => o.dlg.stage = Stage::Failed(format!("The plugin is not responding: {e}")),
                    }
                }
            }
        }
    }

    /// A `delete`, `copy` or `move` ended: done (`error` None), stopped, or
    /// failed. `to`: where a copy or move went (from the plugin).
    /// (`_dir`: the folder of the request's items; the operation's own is
    /// used, which differs for items found by Find files.)
    pub(super) fn op_finished(
        &mut self,
        req: u64,
        uid: u64,
        _dir: &str,
        to: Option<String>,
        error: Option<(Option<String>, String)>,
    ) {
        let Some(k) = self.ops.iter().position(|o| o.req == Some(req)) else { return };
        self.ops[k].req = None;
        if self.ops[k].dlg.op == Op::Pack {
            return self.pack_finished(k, to, error);
        }
        if self.ops[k].dlg.op == Op::Extract {
            return self.extract_finished(k, to, error);
        }
        if self.ops[k].dlg.op == Op::Differences {
            return self.differences_finished(k, error);
        }
        // Items in several folders: on to the next one.
        if error.is_none() && self.ops[k].group + 1 < self.ops[k].groups.len() {
            self.ops[k].group += 1;
            return self.op_action(k, OpAction::Start);
        }
        // What the whole operation was on (for one folder: as requested).
        let whole_dir = self.ops[k].dir.clone();
        let dir = whole_dir.as_str();
        if self.ops[k].dlg.op.is_transfer() {
            return self.transfer_finished(k, uid, dir, to, error);
        }
        let o = &self.ops[k];
        let names = o.names.clone();
        let (trash, done, skipped, is_dir) = (o.dlg.trash(), o.dlg.done, o.dlg.skipped, o.dlg.is_dir);
        // Whatever happened, the items' contents may have changed.
        let (plugin, sep) = (o.plugin, o.sep.clone());
        for name in &names {
            self.forget_below(plugin, &sep, dir, name);
        }
        match error {
            None => {
                self.ops.remove(k);
                // Rows still there are items (partly) skipped.
                let left = self.tab_index(uid).map_or(0, |(s, t)| {
                    let l = &self.sides[s].tabs[t].listing;
                    if l.path != dir {
                        0
                    } else {
                        names.iter().filter(|n| l.row_by_name(n).is_some()).count()
                    }
                });
                let gone = names.len() - left;
                let moved = if trash { format!("Moved to the {TRASH}") } else { "Deleted".to_owned() };
                self.toast(match (&names[..], left) {
                    ([name], 0) if trash => format!("Moved “{name}” to the {TRASH}"),
                    ([name], 0) => format!("Deleted “{name}”"),
                    ([name], _) if is_dir => format!(
                        "“{name}” was not deleted completely: {} skipped",
                        fmt::plural(skipped as usize, "item", "items")
                    ),
                    ([name], _) => format!("“{name}” was skipped"),
                    (_, 0) => format!("{moved}: {}", fmt::plural(gone, "item", "items")),
                    (_, _) => format!(
                        "{moved}: {gone} of {}; {} skipped",
                        fmt::plural(names.len(), "item", "items"),
                        fmt::plural(skipped as usize, "item", "items")
                    ),
                });
            }
            Some((code, _)) if code.as_deref() == Some(code::CANCELLED) => {
                self.ops.remove(k);
                let what = if trash { "moved" } else { "deleted" };
                self.toast(format!("Stopped. {} {what} before that.", fmt::plural(done as usize, "item was", "items were")));
            }
            Some((_, message)) => {
                let o = &mut self.ops[k];
                o.dlg.stage = Stage::Failed(message);
                self.focus_viewport = Some(o.win.viewport);
            }
        }
    }

    /// A `copy` or `move` (dialog `k`) ended.
    pub(super) fn transfer_finished(
        &mut self,
        k: usize,
        _uid: u64,
        dir: &str,
        to: Option<String>,
        error: Option<(Option<String>, String)>,
    ) {
        let o = &self.ops[k];
        let op = o.dlg.op;
        let (names, arrived, done, skipped, is_dir) =
            (o.names.clone(), o.arrived.clone(), o.dlg.done, o.dlg.skipped, o.dlg.is_dir);
        let refresh_source = op == Op::Move && o.plugin != o.destination_plugin
            && self.hosts[o.plugin].as_ref().is_some_and(|host| host.info.local
                || (error.is_some() && host.info.supports(op::REMOVE_IF_REVISION)));
        let (source_plugin, source_sep) = (o.plugin, o.sep.clone());
        let dst = to.or_else(|| o.dlg.dest.as_ref().map(|d| d.dir.trim().to_owned())).unwrap_or_default();
        let past = op.past();
        let same_dir = dst == dir;
        // A move between plugins leaves an item whole at the source if
        // anything in it was skipped.
        let between_plugins = o.plugin != o.destination_plugin;
        let stay = if op == Op::Move && between_plugins {
            match &names.iter().filter(|name| !arrived.contains(name)).collect::<Vec<_>>()[..] {
                [] => String::new(),
                [one] => format!("; “{one}” stays"),
                more => format!("; {} stay", fmt::plural(more.len(), "item", "items")),
            }
        } else {
            String::new()
        };
        // Show what arrived: re-read the destination wherever it is shown,
        // with the cursor on the item if it was one.
        if !dst.is_empty() || self.hosts[o.destination_plugin].as_ref().is_some_and(|h| !h.info.local && h.info.home.is_empty()) {
            let plugin = o.destination_plugin;
            self.cache.remove(&(plugin, dst.clone()));
            // What arrived may have been merged into folders there.
            let replaced: Vec<&str> = arrived.iter().chain(&names).map(String::as_str).collect();
            self.sizes_changed(plugin, &dst, &replaced);
            let showing: Vec<(usize, usize, Option<String>)> = self
                .sides
                .iter()
                .enumerate()
                .flat_map(|(si, s)| s.tabs.iter().enumerate().map(move |(ti, t)| (si, ti, t)))
                .filter(|(_, _, t)| t.plugin == plugin && t.listing.path == dst && !t.in_search())
                .map(|(si, ti, t)| (si, ti, t.cursor_name()))
                .collect();
            for (si, ti, cursor) in showing {
                let select = match &arrived[..] {
                    [one] => Some(one.clone()),
                    _ => cursor,
                };
                self.navigate_tab(si, ti, dst.clone(), select);
            }
        }
        if refresh_source {
            for name in &names {
                self.forget_below(source_plugin, &source_sep, dir, name);
            }
            self.reread_folder(source_plugin, dir);
        }
        match error {
            None => {
                self.ops.remove(k);
                let n = names.len();
                self.toast(match (&names[..], &arrived[..]) {
                    ([name], [new]) if new != name && op == Op::Move && same_dir => format!("Renamed “{name}” to “{new}”"),
                    ([name], [new]) if new != name => format!("{} “{name}” as “{new}”", op.verb_past()),
                    ([name], [_]) => format!("{} “{name}”", op.verb_past()),
                    ([name], _) if is_dir && !stay.is_empty() => format!(
                        "“{name}” stays: {} in it skipped, the rest copied",
                        fmt::plural(skipped as usize, "item", "items")
                    ),
                    ([name], _) if is_dir => format!(
                        "“{name}” was not {past} completely: {} skipped",
                        fmt::plural(skipped as usize, "item", "items")
                    ),
                    ([name], _) => format!("“{name}” was skipped"),
                    (_, a) if a.len() == n => format!("{}: {}", op.verb_past(), fmt::plural(n, "item", "items")),
                    (_, a) => format!(
                        "{}: {} of {}; {} skipped{stay}",
                        op.verb_past(),
                        a.len(),
                        fmt::plural(n, "item", "items"),
                        fmt::plural(skipped as usize, "item", "items")
                    ),
                });
            }
            Some((code, _)) if code.as_deref() == Some(code::CANCELLED) => {
                let first_group = self.ops[k].group == 0;
                self.ops.remove(k);
                let count = fmt::plural(done as usize, "item was", "items were");
                self.toast(if op != Op::Move || !between_plugins {
                    format!("Stopped. {count} {past} before that.")
                } else if first_group {
                    // The originals go last.
                    format!("Stopped. {count} copied before that; the originals stay.")
                } else {
                    "Stopped.".to_owned()
                });
            }
            Some((_, message)) => {
                // Refused before starting (no such folder…): back to the form.
                let o = &mut self.ops[k];
                o.dlg.refused(message);
                self.focus_viewport = Some(o.win.viewport);
            }
        }
    }

    /// Folder `old` of `plugin` is `new` now: tabs showing it, or a folder in
    /// it, go on there, with their rows, cursor and selection, and so do
    /// the places in tabs' histories.
    pub(super) fn folder_moved(&mut self, plugin: usize, sep: &str, old: &str, new: &str) {
        let below = path::join(old, "", sep);
        let moved = |path: &str| match path.strip_prefix(&below) {
            Some(rest) => Some(path::join(new, rest, sep)),
            None => (path == old).then(|| new.to_owned()),
        };
        let mut read = Vec::new();
        let mut compared = false;
        for (si, side) in self.sides.iter_mut().enumerate() {
            let current = side.current;
            for (ti, p) in side.tabs.iter_mut().enumerate() {
                for visit in p.back.iter_mut().chain(&mut p.forward).filter(|v| v.plugin == plugin && v.search.is_none()) {
                    if let Some(path) = moved(&visit.path) {
                        visit.path = path;
                    }
                }
                if p.plugin != plugin || p.in_search() {
                    continue;
                }
                let Some(path) = moved(&p.listing.path) else { continue };
                p.listing.path = path;
                if let Some(parent) = p.listing.parent.as_deref().and_then(moved) {
                    p.listing.parent = Some(parent);
                }
                compared |= p.compare.is_some();
                // Its rows are still what it holds, unless they were being
                // read, or it was found gone already.
                if ti == current && (p.list_req.is_some() || p.listing.state != LoadState::Complete) {
                    read.push((si, ti));
                }
            }
        }
        if compared {
            self.end_compare(); // the compared folders are others now
        }
        for (si, ti) in read {
            let p = &self.sides[si].tabs[ti];
            let (path, cursor) = (p.listing.path.clone(), p.cursor_name());
            self.navigate_tab(si, ti, path, cursor);
        }
        self.mark_settings_dirty();
    }

    /// Item `name` of folder `dir` was deleted, or partly: drops what is
    /// cached under it, and re-reads tabs showing a folder inside it.
    pub(super) fn forget_below(&mut self, plugin: usize, sep: &str, dir: &str, name: &str) {
        let item = path::join(dir, name, sep);
        let below = path::join(&item, "", sep);
        self.cache.retain(|(pl, k)| *pl != plugin || (k != &item && !k.starts_with(&below)));
        self.size_removed(plugin, &item);
        let inside: Vec<(usize, usize, String)> = self
            .sides
            .iter()
            .enumerate()
            .flat_map(|(si, s)| s.tabs.iter().enumerate().map(move |(ti, t)| (si, ti, t)))
            .filter(|(_, _, t)| t.plugin == plugin && (t.listing.path == item || t.listing.path.starts_with(&below)))
            .map(|(si, ti, t)| (si, ti, t.listing.path.clone()))
            .collect();
        for (si, ti, path) in inside {
            self.navigate_tab(si, ti, path, None);
        }
    }
}

/// Judges the destination typed in a Copy or Move dialog: `Ok` with a note
/// on what will happen, or `Err` with what's wrong. The plugin checks again.
#[allow(clippy::too_many_arguments)]
pub(super) fn transfer_check(
    op: Op,
    rules: &NameRules,
    sep: &str,
    dir: &str,
    names: &[String],
    folders: &[String],
    to: &str,
    name: Option<&str>,
    empty_root: bool,
) -> crate::prompt::Check {
    if !op.is_transfer() {
        return Ok(None);
    }
    let to = to.trim();
    let verb = op.verb().to_lowercase();
    if to.is_empty() && !empty_root {
        return Err(format!("Type the folder to {verb} to"));
    }
    if let Some(n) = name {
        rules.check(n)?;
    }
    // Compare paths the way the file system does.
    let norm = |p: &str| {
        let p = p.trim_end_matches(['/', '\\']);
        if rules.case_sensitive { p.to_owned() } else { p.to_lowercase() }
    };
    let (to_n, dir_n) = (norm(to), norm(dir));
    for f in folders {
        let item = if dir.is_empty() && empty_root { format!("{sep}{f}") } else { path::join(dir, f, sep) };
        let item = norm(&item);
        if to_n == item || to_n.starts_with(&format!("{item}{sep}")) {
            return Err(format!("“{f}” can't be {} into itself", op.past()));
        }
    }
    if to_n != dir_n {
        return Ok(match (name, names) {
            (Some(n), [old]) if n != old => Some(format!("It will be named “{n}” there")),
            _ => None,
        });
    }
    // The same folder.
    match (op, name, names) {
        (Op::Move, Some(n), [old]) if n == old => Err(format!("“{old}” is in this folder already")),
        (Op::Move, Some(_), _) => Ok(Some("It will be renamed".to_owned())),
        (Op::Move, None, _) => Err("The items are in this folder already".to_owned()),
        (_, Some(n), [old]) if rules.same_name(n, old) => {
            Ok(Some("A copy is made next to it, with a number added to its name".to_owned()))
        }
        (_, Some(_), _) => Ok(None),
        _ => Ok(Some("Copies are made next to them, with a number added to their names".to_owned())),
    }
}
