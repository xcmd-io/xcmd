//! Find files (Alt+F7) in the app: its windows, results in a tab, and items
//! found inside archives.

use super::*;

impl XcmdApp {
    /// Alt+F7: opens the Find files dialog for the active tab, filled in
    /// with the names searched for last; in a tab showing a search, with
    /// that search, to change it. Again with it open: back to the front.
    pub(super) fn start_find(&mut self, ctx: &egui::Context) {
        self.palette.close();
        let uid = self.panel(self.active).uid;
        if let Some(o) = self.finds.iter_mut().find(|o| o.form.uid == uid) {
            o.win.focus(ctx);
            o.form.focus();
            return;
        }
        let p = self.panel(self.active);
        if p.is_drives() {
            return self.toast("Open a drive to search it");
        }
        let history = self.settings.find_names.clone();
        let mut form = match &p.results {
            Some(r) => FindDialog::again(&r.spec.form, uid, history),
            None => {
                let archives_ok = self.hosts[p.plugin].as_ref().is_some_and(|h| h.info.local || h.info.supports(op::READ));
                let names = history.first().cloned().unwrap_or_default();
                FindDialog::new(uid, p.listing.path.clone(), names, history, archives_ok)
            }
        };
        form.root_icon = self.location_icon(p.plugin, &form.root);
        let name = path::file_name(&form.root, &p.sep);
        let title = format!("Find files in {}", if name.is_empty() { form.root.as_str() } else { name.as_str() });
        let plugin = p.plugin;
        let win = self.new_window(ctx, title).with_width(crate::find_dlg::WIDTH);
        self.finds.push(OpenFind { plugin, form, win });
    }

    /// Draws the Find files dialogs (each in its own window) and acts on
    /// what was done in them.
    pub(super) fn show_finds(&mut self, ctx: &egui::Context, theme: &Theme) {
        if self.finds.is_empty() {
            return;
        }
        let mut done = Vec::new();
        for (k, o) in self.finds.iter_mut().enumerate() {
            let uid = o.form.uid;
            // Its tab closed: so does the dialog.
            let Some(tab) = self.sides.iter().flat_map(|s| s.tabs.iter()).find(|t| t.uid == uid) else {
                done.push((k, DialogAction::Cancel));
                continue;
            };
            // In selection: the items selected in the folder searched.
            let selected = if tab.listing.path == o.form.root { tab.selected.len() } else { 0 };
            let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
            let form = &mut o.form;
            let shown = o.win.show(ctx, &env, |ui, own_window| form.ui(ui, theme, own_window, selected));
            // The window's own close button cancels.
            let action = if shown.close_requested { Some(DialogAction::Cancel) } else { shown.inner.flatten() };
            if let Some(action) = action {
                done.push((k, action));
            }
        }
        // Back to front, so indices stay valid while removing.
        for (k, action) in done.into_iter().rev() {
            match action {
                DialogAction::Cancel => {
                    self.finds.remove(k);
                }
                DialogAction::Forget(name) => {
                    self.settings.find_names.retain(|h| *h != name);
                    self.mark_settings_dirty();
                    let history = self.settings.find_names.clone();
                    for o in &mut self.finds {
                        o.form.set_history(history.clone());
                    }
                }
                DialogAction::Find { criteria, names, description, selected, form } => {
                    let o = self.finds.remove(k);
                    self.find_in_tab(o.plugin, *criteria, names, description, selected, *form);
                }
            }
        }
    }

    /// Find in the Find files dialog for a tab of plugin `plugin`: the
    /// search starts in the tab, and goes into its history.
    pub(super) fn find_in_tab(&mut self, plugin: usize, mut criteria: Criteria, names: String, description: String, selected: bool, form: FindDialog) {
        let Some((side, tab)) = self.tab_index(form.uid) else { return };
        if self.sides[side].tabs[tab].plugin != plugin {
            return self.toast("The tab is somewhere else now: open Find files there again");
        }
        // Hidden items: found if the panels show them.
        criteria.hidden = self.show_hidden;
        if !names.is_empty() {
            let history = &mut self.settings.find_names;
            history.retain(|h| *h != names);
            history.insert(0, names.clone());
            history.truncate(crate::find_dlg::HISTORY);
            self.mark_settings_dirty();
            let history = self.settings.find_names.clone();
            for o in &mut self.finds {
                o.form.set_history(history.clone());
            }
        }
        // In selection: the items selected now (in the list's order).
        let p = &self.sides[side].tabs[tab];
        let selection = (selected && p.listing.path == form.root).then(|| {
            (0..p.listing.len())
                .filter_map(|i| p.listing.get(i))
                .filter(|r| p.selected.contains(&r.entry.name))
                .map(|r| r.entry.clone())
                .collect::<Vec<Entry>>()
        });
        self.next_search += 1;
        let spec = SearchSpec { id: self.next_search, plugin, root: form.root.clone(), criteria, description, selection, form };
        if self.sides[side].current == tab {
            self.active = side;
        }
        self.search_in_tab(side, tab, Arc::new(spec), true);
    }

    /// Runs search `spec` in tab `tab` of side `side`: its list shows the
    /// items found. `record`: a new search, so where the tab was goes into
    /// its history (not when a search runs again).
    pub(super) fn search_in_tab(&mut self, side: usize, tab: usize, spec: Arc<SearchSpec>, record: bool) {
        let plugin = self.sides[side].tabs[tab].plugin;
        let Some(host) = self.hosts[plugin].clone() else {
            return self.toast(format!("{} plugin is not available", self.plugin_keys[plugin]));
        };
        let (waker, show_hidden, archives) = (self.waker.clone(), self.show_hidden, self.find_archives());
        let p = &mut self.sides[side].tabs[tab];
        // The folder's own reading stops.
        if let Some(req) = p.list_req.take() {
            host.cancel(req);
            self.pending.remove(&req);
        }
        if record {
            let here = p.visit();
            p.back.push(here);
            if p.back.len() > HISTORY {
                p.back.remove(0);
            }
            p.forward.clear();
        }
        let old_results = p.results.take(); // stops a search still running
        let root = spec.root.clone();
        let (columns, sort) = (p.listing.columns().clone(), p.sort.clone());
        let placeholder = Listing::new(root.clone(), None, sort.clone(), show_hidden, columns.clone());
        let old = std::mem::replace(&mut p.listing, placeholder);
        p.selected.clear();
        p.reset(Listing::new(root.clone(), None, sort, show_hidden, columns), None);
        p.results = Some(FindResults::start(host, spec.clone(), Some(archives), waker));
        // What it showed is kept, to be there again: a folder's items, or
        // another search's (for its place in the history).
        match old_results {
            Some(r) if r.spec.id != spec.id && !r.expired => {
                let old_spec = r.spec.clone();
                let (kept, items) = r.put_away();
                let mut old = old;
                old.apply_items(items);
                keep_search(&mut self.cache, &mut self.kept_searches, &old_spec, old, kept);
            }
            Some(_) => {}
            None if old.row_count() > 0 || old.state == LoadState::Complete => self.cache.put((plugin, old.path.clone()), old.into_cached()),
            None => {}
        }
        self.announce(format!("Searching {root}"));
    }

    /// How Find files opens the archives it finds: with their provider, as
    /// Enter on one does; a local one straight from its file (searching
    /// only reads it), another plugin's by reading parts of it.
    pub(super) fn find_archives(&self) -> xcmd_core::find::Archives {
        let waker = self.waker.clone();
        // Those it skips, which a plugin the release has opens (by their
        // names): counted.
        let offered = self.offered_archive_rules();
        xcmd_core::find::Archives {
            is_archive: is_searchable_archive,
            skipped: Arc::new(move |name: &str| !crate::containers::opens_name(name) && offered.iter().any(|r| r.matches_name(name))),
            open: Arc::new(move |source: Arc<PluginHost>, file: String, cancelled: Arc<AtomicBool>| {
                // The provider: chosen by the name and the first bytes, as
                // Enter chooses it.
                let name = path::file_name(&file, &source.info.sep);
                let mut bytes: Box<dyn ByteSource> = if source.info.local {
                    Box::new(LocalFile::open(std::path::Path::new(&file))?)
                } else {
                    Box::new(PluginFile::open(source.clone(), file.clone(), cancelled.clone())?)
                };
                let mut prefix = vec![0; bytes.len().min(xcmd_protocol::MAX_CONTAINER_PROBE_BYTES as u64) as usize];
                let count = bytes.read_at(0, &mut prefix)?;
                prefix.truncate(count);
                drop(bytes);
                let (_, mut command) = crate::containers::find(&name, &prefix, &cancelled)?;
                if source.info.local {
                    // (Searching only reads it: no snapshot.)
                    command.arg(&file);
                    PluginHost::spawn_cancellable(command, waker.clone(), &cancelled)
                } else {
                    let file = PluginFile::open(source, file, cancelled.clone())?;
                    PluginHost::spawn_with_ranges(command, file, cancelled, waker.clone())
                }
            }),
        }
    }

    /// Item `name` of side `side`'s tab was found inside an archive.
    pub(super) fn found_in_archive(&self, side: usize, name: &str) -> bool {
        self.panel(side).results.as_ref().is_some_and(|r| r.archive_of(name).is_some())
    }

    /// What the command would act on in side `side`'s tab (the selection,
    /// or the item under the cursor) has items found inside archives, which
    /// can't be changed from search results: said, and true.
    pub(super) fn refuse_archive_items(&mut self, side: usize) -> bool {
        let p = self.panel(side);
        let Some(r) = &p.results else { return false };
        if !p.targets().iter().any(|(n, _)| r.archive_of(n).is_some()) {
            return false;
        }
        self.toast("Items found inside archives can't be changed from search results; press Enter on one to open its archive");
        true
    }

    /// Enter on item `name`, found inside an archive: the tab opens the
    /// archive (as Enter on it does), at the item, with the cursor on it.
    pub(super) fn open_in_archive(&mut self, idx: usize, name: &str) {
        let p = self.panel(idx);
        let Some(archive) = p.results.as_ref().and_then(|r| r.archive_of(name)).map(str::to_owned) else { return };
        let (root, sep) = (p.search_root().unwrap_or_default(), p.sep.clone());
        let file = path::join(&root, &archive, &sep);
        let Some(dir) = path::parent(&file, &sep) else { return };
        let archive_name = path::file_name(&file, &sep);
        // The item in the archive: the folders to it, and its name.
        let inner = name.strip_prefix(archive.as_str()).unwrap_or(name).trim_start_matches(sep.as_str());
        let mut folders: Vec<String> = inner.split(sep.as_str()).map(str::to_owned).collect();
        let item = folders.pop().unwrap_or_default();
        let uid = self.panel(idx).uid;
        self.navigate(idx, dir.clone(), Some(archive_name.clone()));
        self.open_container(idx, dir, archive_name.clone(), Some(archive_name));
        if self.mounting.contains_key(&uid) {
            self.mount_targets.insert(uid, (folders, item));
        }
    }

    /// Leaves search mode in side `side`'s tab: back to the folder searched,
    /// with the cursor on the folder (or file) the item under it is in.
    pub(super) fn leave_search(&mut self, side: usize) {
        let p = self.panel(side);
        let Some(root) = p.search_root() else { return };
        let sep = p.sep.clone();
        let select = p.cursor_name().filter(|n| n != crate::panel::UP_NAME).and_then(|n| n.split(sep.as_str()).next().map(str::to_owned));
        self.navigate(side, root, select);
    }

    /// Enter in search results: the folder of the item under the cursor,
    /// with the cursor on it; an item inside an archive: the archive, at it.
    pub(super) fn go_to_found(&mut self, idx: usize) {
        let p = self.panel(idx);
        let Some(Item::Row(r)) = p.item(p.cursor) else { return };
        if self.found_in_archive(idx, &r.entry.name) {
            let name = r.entry.name.clone();
            return self.open_in_archive(idx, &name);
        }
        let full = path::join(&p.listing.path, &r.entry.name, &p.sep);
        let name = path::file_name(&full, &p.sep);
        let Some(dir) = path::parent(&full, &p.sep) else { return };
        self.navigate(idx, dir, Some(name));
    }

    /// Shift+Enter: the file under the cursor, with the system's app (Enter
    /// opens an archive as a folder, and in search results goes to the
    /// item). A folder: entered. An item inside an archive found by a
    /// search: the archive, at it (it is opened from there).
    pub(super) fn reveal_item(&mut self, idx: usize) {
        let p = self.panel(idx);
        let row = match p.item(p.cursor) {
            Some(Item::Row(r)) if p.plugin != BOOKMARKS => r,
            _ => return self.open_at_cursor(idx),
        };
        let name = row.entry.name.clone();
        if p.results.is_none() && row.entry.is_dir() {
            return self.open_at_cursor(idx);
        }
        if self.found_in_archive(idx, &name) {
            return self.open_in_archive(idx, &name);
        }
        if row.entry.is_dir() {
            let folder = p.child_path(&name);
            return self.navigate(idx, folder, None);
        }
        let full = path::join(&p.listing.path, &name, &p.sep);
        let file_name = path::file_name(&full, &p.sep);
        let Some(dir) = path::parent(&full, &p.sep) else { return };
        self.open_file(full, dir, file_name);
    }
}
