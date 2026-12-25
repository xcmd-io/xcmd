//! Small dialogs: new folder, rename, select by pattern, and what their
//! requests answer.

use super::*;

impl XcmdApp {
    /// F7: asks for the name of a new folder in the active panel's folder,
    /// in a dialog window of its own.
    pub(super) fn start_new_folder(&mut self, ctx: &egui::Context) {
        // A plugin's list (SFTP's saved connections): F7 adds to it as the
        // drive menu's action does (New connection…), with its own form.
        let (a, plugin) = (self.active, self.panel(self.active).plugin);
        if self.panel(a).is_plugin_list() {
            if let Some(action) = self.root_actions.get(&plugin).and_then(|v| v.first()).map(|x| x.id.clone()) {
                return self.run_root_action(a, plugin, action, false, false, false);
            }
        }
        if !self.plugin_supports(op::MKDIR) {
            return self.toast("Folders can't be created here");
        }
        let (uid, dir) = (self.panel(self.active).uid, self.panel(self.active).listing.path.clone());
        if self.panel(self.active).is_drives() {
            return self.toast("Open a drive to create a folder on it");
        }
        // One dialog per folder: F7 again brings it back to the front.
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::NewFolder { uid: u, dir: d } if *u == uid && *d == dir)) {
            return;
        }
        let p = self.panel(self.active);
        // Like Total Commander: start from the name of the item under the
        // cursor (a file's without its extension), all selected, so typing
        // replaces it.
        let text = match p.item(p.cursor) {
            Some(Item::Row(r)) => split_ext(&r.entry.name, r.entry.is_dir()).0.to_owned(),
            _ => String::new(),
        };
        let prompt = Prompt::new(
            PromptText {
                title: format!("New folder in {}", p.tab_label()),
                context_label: "Create in",
                context: dir.clone(),
                context_is_dir: true,
                label: "Folder name",
                action: "Create",
                busy_action: "Creating…",
            },
            text,
        )
        .context_icon(self.location_icon(plugin, &dir));
        self.open_prompt(ctx, PromptFor::NewFolder { uid, dir }, prompt);
    }

    /// Opens a dialog window, centered over the upper part of the main window.
    pub(super) fn open_prompt(&mut self, ctx: &egui::Context, what: PromptFor, prompt: Prompt) {
        let Some((side, tab)) = what.uid().and_then(|uid| self.tab_index(uid)) else { return };
        let panel = &self.sides[side].tabs[tab];
        let (plugin, sep) = (panel.plugin, panel.sep.clone());
        self.open_prompt_for(ctx, what, plugin, sep, prompt);
    }

    /// Opens a dialog for plugin `plugin`, whose paths use `sep`.
    pub(super) fn open_prompt_for(&mut self, ctx: &egui::Context, what: PromptFor, plugin: usize, sep: String, prompt: Prompt) {
        let win = self.new_window(ctx, prompt.title.clone());
        self.prompts.push(OpenPrompt { what, plugin, sep, prompt, req: None, win });
    }

    pub(super) fn new_window(&mut self, ctx: &egui::Context, title: String) -> DialogWindow {
        self.next_prompt += 1;
        self.palette.close();
        self.status.close();
        DialogWindow::new(ctx, self.next_prompt, title)
    }

    /// Brings the dialog `is_it` finds to the front; false if there is none.
    pub(super) fn focus_prompt(&mut self, ctx: &egui::Context, is_it: impl Fn(&PromptFor) -> bool) -> bool {
        match self.prompts.iter_mut().find(|o| is_it(&o.what)) {
            Some(o) => {
                o.win.focus(ctx);
                o.prompt.focus_field();
                true
            }
            None => false,
        }
    }

    /// Draws the open dialogs (each in its own window) and acts on what
    /// was done in them.
    pub(super) fn show_prompts(&mut self, ctx: &egui::Context, theme: &Theme) {
        if self.prompts.is_empty() {
            return;
        }
        let mut done = Vec::new();
        for (k, o) in self.prompts.iter_mut().enumerate() {
            let uid = o.what.uid();
            let tab = self.sides.iter().flat_map(|s| s.tabs.iter()).find(|t| Some(t.uid) == uid);
            let sep = &o.sep;
            let rules = self.hosts[o.plugin].as_ref().map_or_else(|| NameRules::basic(sep), |h| h.info.names.clone());
            let what = &o.what;
            // For a column set's name: the plugin's sets, and the one copied.
            let (sets, copied) = match what {
                PromptFor::ColumnSet { key, from, .. } => {
                    let sets = self.settings.columns.get(key).cloned().unwrap_or_default();
                    let copied = sets.resolve(from.as_deref()).unwrap_or("Default").to_owned();
                    (sets, copied)
                }
                _ => (ColumnSets::default(), String::new()),
            };
            let check = |t: &str| match what {
                PromptFor::ColumnSet { rename: None, tab, .. } => sets.check_name(t, None).map(|_| {
                    let whose = if tab.is_some() { ", for this tab" } else { "" };
                    Some(format!("A copy of the “{copied}” column set{whose}"))
                }),
                PromptFor::ColumnSet { rename: Some(old), .. } => sets
                    .check_name(t, Some(old.as_str()))
                    .map(|_| Some("Every tab showing it keeps showing it".to_owned())),
                PromptFor::RemoveBookmarks { .. } | PromptFor::DeleteColumnSet { .. } | PromptFor::RestartToUpdate | PromptFor::InstallPlugin { .. } => Ok(None),
                PromptFor::NewFolder { .. } => rules.components(t, sep).map(|parts| folder_preview(&parts)),
                PromptFor::Link { dir, .. } => Self::check_link_name(&rules, tab, dir, t),
                PromptFor::NewFile { dir, .. } => {
                    rules.check(t)?;
                    // As the tab shows the folder (the plugin checks too).
                    let shown = tab.filter(|t| t.listing.path == *dir).and_then(|tab| tab.listing.row_by_name(t));
                    match shown {
                        Some(row) if row.entry.is_dir() => Err(format!("“{t}” is a folder")),
                        Some(_) => Ok(Some(format!("“{t}” exists: it opens for editing"))),
                        None => Ok(Some("A new, empty file".to_owned())),
                    }
                }
                PromptFor::Rename { dir, old, .. } => {
                    rules.check(t)?;
                    if t == old {
                        return Ok(None); // Enter just closes the dialog
                    }
                    // Taken in the folder as the tab shows it (the plugin checks too).
                    let shown = tab.filter(|t| t.listing.path == *dir);
                    if shown.is_some_and(|tab| tab.listing.row_by_name(t).is_some()) {
                        return Err(format!("“{t}” already exists"));
                    }
                    Ok(rules.same_name(t, old).then(|| "Only the letter case changes".to_owned()))
                }
                PromptFor::Select { dir, .. } => {
                    let pattern = Pattern::parse(t).ok_or_else(|| "Type a pattern, such as *.txt".to_owned())?;
                    let (dirs, files) = tab.filter(|t| t.listing.path == *dir).map_or((0, 0), |t| t.matching_counts(&pattern));
                    Ok(Some(match (dirs, files) {
                        (0, 0) => "Matches nothing".to_owned(),
                        (d, 0) => format!("Matches {}", fmt::plural(d, "folder", "folders")),
                        (0, f) => format!("Matches {}", fmt::plural(f, "file", "files")),
                        (d, f) => format!(
                            "Matches {} and {} (end with / for folders only)",
                            fmt::plural(d, "folder", "folders"),
                            fmt::plural(f, "file", "files")
                        ),
                    }))
                }
            };
            let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
            let prompt = &mut o.prompt;
            let shown = o.win.show(ctx, &env, |ui, own_window| prompt.ui(ui, theme, own_window, check));
            // The window's own close button cancels.
            let outcome = if shown.close_requested { Some(PromptOutcome::Cancel) } else { shown.inner.flatten() };
            if let Some(outcome) = outcome {
                done.push((k, outcome));
            }
        }
        // Back to front, so indices stay valid while removing.
        for (k, outcome) in done.into_iter().rev() {
            match outcome {
                // A request already sent still finishes; its result shows in the panels.
                PromptOutcome::Cancel => {
                    self.prompts.remove(k);
                    self.announce("Cancelled");
                }
                PromptOutcome::Submit(_) if matches!(self.prompts[k].what, PromptFor::RestartToUpdate) => {
                    self.prompts.remove(k);
                    self.updater.restart_and_close(ctx);
                }
                PromptOutcome::Submit(_) if matches!(self.prompts[k].what, PromptFor::InstallPlugin { .. }) => {
                    if let PromptFor::InstallPlugin { package, then } = self.prompts.remove(k).what {
                        self.accept_offer(ctx, package, then);
                    }
                }
                PromptOutcome::Submit(text) => self.submit_prompt(k, text),
            }
        }
    }

    pub(super) fn submit_prompt(&mut self, k: usize, text: String) {
        if let Some(OpenPrompt { what: PromptFor::DeleteColumnSet { key, name }, .. }) = self.prompts.get(k) {
            let (key, name) = (key.clone(), name.clone());
            self.prompts.remove(k);
            return self.delete_plugin_column_set(&key, &name);
        }
        if let Some(OpenPrompt { what: PromptFor::RemoveBookmarks { names }, .. }) = self.prompts.get(k) {
            let names = names.clone();
            self.prompts.remove(k);
            return self.remove_bookmarks(&names);
        }
        if let Some(OpenPrompt { what: PromptFor::ColumnSet { tab, key, rename, from }, .. }) = self.prompts.get(k) {
            let (tab, key, rename, from) = (*tab, key.clone(), rename.clone(), from.clone());
            self.prompts.remove(k);
            return self.name_plugin_column_set(tab, &key, rename, from, text);
        }
        if let Some(OpenPrompt { what: PromptFor::NewFile { uid, dir }, .. }) = self.prompts.get(k) {
            let (uid, dir) = (*uid, dir.clone());
            self.prompts.remove(k);
            return self.edit_new_file(uid, dir, text);
        }
        if let Some(OpenPrompt { what: PromptFor::Select { uid, dir, select }, .. }) = self.prompts.get(k) {
            let (uid, dir, select) = (*uid, dir.clone(), *select);
            self.prompts.remove(k);
            return self.select_pattern(uid, &dir, &text, select);
        }
        // Renaming to the current name: nothing to do.
        if matches!(self.prompts.get(k), Some(OpenPrompt { what: PromptFor::Rename { old, .. }, .. }) if *old == text) {
            self.prompts.remove(k);
            return;
        }
        let archive = self.prompts.get(k).and_then(|open| {
            self.mount_parents.get(open.plugin)?.as_ref()?;
            let relative = |dir: &str, name: &str| path::join(dir, name, "/").trim_start_matches('/').to_owned();
            match &open.what {
                PromptFor::NewFolder { uid, dir } => Some((
                    open.plugin,
                    crate::container_writeback::Edit::Mkdir(relative(dir, &text)),
                    text.split('/').next().unwrap_or(&text).to_owned(),
                    Pending::Mkdir { uid: *uid, dir: dir.clone(), typed: text.clone() },
                )),
                PromptFor::Rename { uid, dir, old } => Some((
                    open.plugin,
                    crate::container_writeback::Edit::Rename { from: relative(dir, old), to: relative(dir, &text) },
                    text.clone(),
                    Pending::Rename { uid: *uid, dir: dir.clone(), old: old.clone() },
                )),
                // Archives have no links (their plugins don't offer them).
                PromptFor::Link { .. } | PromptFor::Select { .. } | PromptFor::NewFile { .. } | PromptFor::ColumnSet { .. }
                | PromptFor::RemoveBookmarks { .. } | PromptFor::DeleteColumnSet { .. } | PromptFor::RestartToUpdate | PromptFor::InstallPlugin { .. } => None,
            }
        });
        if let Some((plugin, edit, name, pending)) = archive {
            match self.start_archive_edit(plugin, edit, Some(name), Vec::new(), None) {
                Ok(id) => {
                    let open = &mut self.prompts[k];
                    open.prompt.busy = true;
                    open.req = Some(id);
                    self.pending.insert(id, pending);
                    self.request_plugins.insert(id, plugin);
                }
                Err(error) => self.prompts[k].prompt.refused(error.to_string()),
            }
            return;
        }
        let Some(open) = self.prompts.get_mut(k) else { return };
        let Some(host) = &self.hosts[open.plugin] else {
            open.prompt.refused("The plugin is not available".into());
            return;
        };
        match &open.what {
            // Handled above (without the plugin).
            PromptFor::Select { .. } | PromptFor::NewFile { .. } | PromptFor::ColumnSet { .. }
            | PromptFor::RemoveBookmarks { .. } | PromptFor::DeleteColumnSet { .. } | PromptFor::RestartToUpdate | PromptFor::InstallPlugin { .. } => {}
            PromptFor::Rename { uid, dir, old, .. } => {
                let id = host.next_id();
                match host.send(&Request::Rename { id, path: dir.clone(), name: old.clone(), to: text }) {
                    Ok(()) => {
                        open.prompt.busy = true;
                        open.req = Some(id);
                        self.pending.insert(id, Pending::Rename { uid: *uid, dir: dir.clone(), old: old.clone() });
                        self.request_plugins.insert(id, open.plugin);
                    }
                    Err(e) => open.prompt.refused(format!("The plugin is not responding: {e}")),
                }
            }
            PromptFor::Link { uid, dir, target, hard } => {
                let id = host.next_id();
                let req = Request::Link { id, path: dir.clone(), name: text, target: target.clone(), hard: *hard };
                match host.send(&req) {
                    Ok(()) => {
                        open.prompt.busy = true;
                        open.req = Some(id);
                        self.pending.insert(id, Pending::Link { uid: *uid, dir: dir.clone(), hard: *hard });
                        self.request_plugins.insert(id, open.plugin);
                    }
                    Err(e) => open.prompt.refused(format!("The plugin is not responding: {e}")),
                }
            }
            PromptFor::NewFolder { uid, dir } => {
                let id = host.next_id();
                match host.send(&Request::Mkdir { id, path: dir.clone(), name: text.clone() }) {
                    Ok(()) => {
                        open.prompt.busy = true;
                        open.req = Some(id);
                        self.pending.insert(id, Pending::Mkdir { uid: *uid, dir: dir.clone(), typed: text });
                        self.request_plugins.insert(id, open.plugin);
                    }
                    Err(e) => open.prompt.refused(format!("The plugin is not responding: {e}")),
                }
            }
        }
    }

    /// The dialog that sent request `req`, if it is still open.
    pub(super) fn prompt_of(&self, req: u64) -> Option<usize> {
        self.prompts.iter().position(|o| o.req == Some(req))
    }

    /// F2: asks for a new name for the item under the cursor, in
    /// a dialog window of its own.
    pub(super) fn start_rename(&mut self, ctx: &egui::Context) {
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
        let (old, is_dir) = match p.item(p.cursor) {
            Some(Item::Row(r)) => (r.entry.name.clone(), r.entry.is_dir()),
            Some(Item::Up) => return self.toast("The parent folder can't be renamed from here"),
            None => return self.toast("Select an item to rename it"),
        };
        let (uid, mut dir, full) = (p.uid, p.listing.path.clone(), path::join(&p.listing.path, &old, &p.sep));
        // An item found by Find files is renamed in its own folder.
        let mut old = old;
        if p.results.is_some() {
            if let Some(i) = old.rfind(p.sep.as_str()) {
                dir = path::join(&dir, &old[..i], &p.sep);
                old = old[i + p.sep.len()..].to_owned();
            }
        }
        // One dialog per item: F2 again brings it back to the front.
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::Rename { uid: u, dir: d, old: o } if *u == uid && *d == dir && *o == old)) {
            return;
        }
        let prompt = Prompt::new(
            PromptText {
                title: format!("Rename {old}"),
                context_label: if is_dir { "Rename folder" } else { "Rename file" },
                context: full,
                context_is_dir: is_dir,
                label: "New name",
                action: "Rename",
                busy_action: "Renaming…",
            },
            old.clone(),
        )
        .context_icon(self.item_icon_at(self.panel(self.active).plugin, &dir, &old, is_dir))
        .for_item_name(is_dir);
        self.open_prompt(ctx, PromptFor::Rename { uid, dir, old }, prompt);
    }

    /// Applies an operation's result to every tab showing folder `dir` (of
    /// `plugin`): rows `remove` go, `items` are added or
    /// updated. A cached copy of the folder is dropped.
    pub(super) fn update_folder(&mut self, plugin: usize, dir: &str, remove: &[&str], items: Vec<Entry>) {
        for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
            if p.plugin != plugin {
                continue;
            }
            // Search results show the items of the folders below theirs,
            // named with their folder.
            if let Some(sub) = p.results.as_ref().map(|r| r.rel(dir)) {
                let Some(sub) = sub else { continue };
                let sep = p.sep.clone();
                let remove: Vec<String> = remove.iter().map(|n| path::join(&sub, n, &sep)).collect();
                p.listing.remove_rows(&remove.iter().map(String::as_str).collect::<Vec<_>>());
                let items = items.iter().cloned().map(|mut e| {
                    e.name = path::join(&sub, &e.name, &sep);
                    e
                });
                p.listing.apply_items(items.collect());
                p.refresh();
                continue;
            }
            if p.listing.path == dir {
                p.listing.remove_rows(remove);
                p.listing.apply_items(items.clone());
                // Keeps the cursor on its item, or in place if that one went.
                p.refresh();
            }
        }
        self.cache.remove(&(plugin, dir.to_owned()));
        if plugin == super::LOCAL {
            self.drop_rereads(dir);
        }
    }

    /// Puts the cursor of tab `uid` on `name` after an operation in `dir`.
    /// If the folder is still being read (the read could predate the
    /// change), or the item is not there, it is read again.
    pub(super) fn select_after_op(&mut self, uid: u64, dir: &str, name: &str) {
        let Some((side, tab)) = self.tab_index(uid) else { return };
        let p = &mut self.sides[side].tabs[tab];
        // Search results: on the item, if it is among them (never read again).
        if let Some(sub) = p.results.as_ref().map(|r| r.rel(dir)) {
            if let Some(sub) = sub {
                let name = path::join(&sub, name, &p.sep);
                if p.listing.row_by_name(&name).is_some() {
                    p.pending_select = Some(name);
                    p.refresh();
                }
            }
            return;
        }
        if p.listing.path != dir {
            return; // the user went elsewhere meanwhile
        }
        if p.listing.is_loading() || p.listing.row_by_name(name).is_none() {
            self.navigate_tab(side, tab, dir.to_owned(), Some(name.to_owned()));
        } else {
            p.pending_select = Some(name.to_owned());
            p.refresh();
        }
    }

    pub(super) fn mkdir_done(&mut self, req: u64, uid: u64, dir: &str, name: Option<String>) {
        if self.compare_folder_created(req, None) || self.group_folder_made(req, None) {
            return;
        }
        if let Some(k) = self.prompt_of(req) {
            self.prompts.remove(k);
        }
        match name {
            Some(name) => {
                self.select_after_op(uid, dir, &name);
                self.toast(format!("Created folder “{name}” in {dir}"));
            }
            None => self.toast("Folder created"),
        }
    }

    pub(super) fn mkdir_failed(&mut self, req: u64, uid: u64, dir: &str, typed: &str, code: Option<String>, message: String) {
        if self.compare_folder_created(req, Some((code.clone(), message.clone())))
            || self.group_folder_made(req, Some((code.clone(), message.clone())))
        {
            return;
        }
        // The folder is already there: go to it, as if it had been created.
        if code.as_deref() == Some(code::EXISTS) {
            let sep = self.prompt_of(req).map(|k| self.prompts[k].sep.clone())
                .or_else(|| self.tab_index(uid).map(|(s, t)| self.sides[s].tabs[t].sep.clone()))
                .unwrap_or_default();
            let rules = self.request_plugins.get(&req).and_then(|&p| self.hosts[p].as_ref())
                .map_or_else(|| NameRules::basic(&sep), |h| h.info.names.clone());
            let parts = rules.components(typed, &sep).unwrap_or_default();
            let existing_dir = self.tab_index(uid).is_some_and(|(s, t)| {
                parts.len() == 1 && self.sides[s].tabs[t].listing.row_by_name(parts[0]).is_some_and(|r| r.entry.is_dir())
            });
            if existing_dir {
                let name = parts[0].to_owned();
                if let Some(k) = self.prompt_of(req) {
                    self.prompts.remove(k);
                }
                self.select_after_op(uid, dir, &name);
                return self.toast(message);
            }
        }
        match self.prompt_of(req) {
            // Shown in the dialog, which stays open to correct the name.
            Some(k) => {
                let o = &mut self.prompts[k];
                o.req = None;
                o.prompt.refused(message);
                self.focus_viewport = Some(o.win.viewport);
            }
            None => self.toast(message),
        }
    }

    pub(super) fn rename_done(&mut self, req: u64, uid: u64, dir: &str, old: &str, name: Option<String>) {
        let Some(&plugin) = self.request_plugins.get(&req) else { return };
        let sep = self.hosts[plugin].as_ref().map(|h| h.info.sep.clone()).unwrap_or_default();
        if let Some(k) = self.prompt_of(req) {
            self.prompts.remove(k);
        }
        let new = name.unwrap_or_default();
        if !new.is_empty() && new != old {
            self.update_folder(plugin, dir, &[old], Vec::new()); // in case no item was sent
        }
        // A renamed folder's contents (and its subfolders') are cached under
        // the old path.
        let old_path = path::join(dir, old, &sep);
        let below = path::join(&old_path, "", &sep);
        self.cache.retain(|(pl, k)| *pl != plugin || (k != &old_path && !k.starts_with(&below)));
        if new.is_empty() {
            return self.toast("Renamed");
        }
        self.folder_moved(plugin, &sep, &old_path, &path::join(dir, &new, &sep));
        self.select_after_op(uid, dir, &new);
        self.toast(format!("Renamed “{old}” to “{new}”"));
    }

    pub(super) fn rename_failed(&mut self, req: u64, uid: u64, dir: &str, code: Option<String>, message: String) {
        let gone = code.as_deref() == Some(code::NOT_FOUND);
        match self.prompt_of(req) {
            // The item is gone: nothing left to rename.
            Some(k) if gone => {
                self.prompts.remove(k);
                self.toast(message);
            }
            // Shown in the dialog, which stays open to correct the name.
            Some(k) => {
                let o = &mut self.prompts[k];
                o.req = None;
                o.prompt.refused(message);
                self.focus_viewport = Some(o.win.viewport);
            }
            None => self.toast(message),
        }
        if gone {
            if let Some((side, tab)) = self.tab_index(uid) {
                if self.sides[side].tabs[tab].listing.path == dir {
                    self.navigate_tab(side, tab, dir.to_owned(), None);
                }
            }
        }
    }

    /// `+` / `-`: asks for a pattern, then selects (or deselects) the items
    /// of the active panel that match.
    pub(super) fn start_select(&mut self, ctx: &egui::Context, select: bool) {
        let p = self.panel(self.active);
        let (uid, dir, label, place) = (p.uid, p.listing.path.clone(), p.tab_label(), p.display_path());
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::Select { uid: u, .. } if *u == uid)) {
            return;
        }
        let verb = if select { "Select" } else { "Deselect" };
        let prompt = Prompt::new(
            PromptText {
                title: format!("{verb} in {label}"),
                context_label: if select { "Select in" } else { "Deselect in" },
                context: place,
                context_is_dir: true,
                label: "Pattern (several: separate with ;)",
                action: verb,
                busy_action: verb,
            },
            self.last_pattern.clone(),
        )
        .context_icon(self.location_icon(self.panel(self.active).plugin, &dir));
        self.open_prompt(ctx, PromptFor::Select { uid, dir, select }, prompt);
    }

    pub(super) fn select_pattern(&mut self, uid: u64, dir: &str, text: &str, select: bool) {
        let Some(pattern) = Pattern::parse(text) else { return };
        self.last_pattern = text.trim().to_owned();
        let Some((s, t)) = self.tab_index(uid) else { return };
        let p = &mut self.sides[s].tabs[t];
        if p.listing.path != dir {
            return self.toast("That panel shows another folder now");
        }
        let names = p.matching(&pattern);
        let n = names.len();
        for name in names {
            if select {
                p.selected.insert(name);
            } else {
                p.selected.remove(&name);
            }
        }
        let total = p.selected.len();
        let verb = if select { "Selected" } else { "Deselected" };
        let msg = match (select, total) {
            (true, t) if t == n => format!("{verb} {}", fmt::plural(n, "item", "items")),
            (_, 0) => format!("{verb} {}; nothing is selected", fmt::plural(n, "item", "items")),
            _ => format!("{verb} {}; {total} selected in all", fmt::plural(n, "item", "items")),
        };
        self.toast(msg);
    }
}
