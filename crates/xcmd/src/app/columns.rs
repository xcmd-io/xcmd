//! Column sets in the app: choosing, naming, editing and deleting them, for
//! the tabs and in Settings.

use super::*;

impl XcmdApp {
    /// The column sets of `plugin`, if any were set up.
    pub(super) fn column_sets(&self, plugin: usize) -> Option<&ColumnSets> {
        self.settings.columns.get(self.plugin_keys.get(plugin)?)
    }

    /// The name of the column set the panel on `side` shows (None: its
    /// plugin's default set).
    pub(super) fn shown_column_set(&self, side: usize) -> Option<String> {
        let p = self.panel(side);
        self.column_sets(p.plugin)?.resolve(p.column_set.as_deref()).map(str::to_owned)
    }

    /// Changes the column sets of plugin `key` (by id: it needn't be
    /// running in a tab), which every plugin with its id shares (all open
    /// ZIP archives, say), and shows the result in every tab. `edit` gets
    /// the sets and the plugin's folder columns, and says whether it
    /// changed anything.
    pub(super) fn edit_plugin_column_sets(&mut self, key: &str, edit: impl FnOnce(&mut ColumnSets, &[ColumnDef]) -> bool) -> bool {
        self.edit_plugin_column_sets_at(key, None, edit)
    }

    /// The same; `layout`: with the columns of its top level or of that
    /// layout, if it declares them (whose settings are in
    /// `ColumnSets::layouts`).
    pub(super) fn edit_plugin_column_sets_at(&mut self, key: &str, layout: Option<&str>, edit: impl FnOnce(&mut ColumnSets, &[ColumnDef]) -> bool) -> bool {
        let declared = self.declared_layout_columns(key, layout);
        let Some(declared) = declared else { return false };
        let mut sets = self.settings.columns.get(key).cloned().unwrap_or_default();
        if !edit(&mut sets, &declared) {
            return false;
        }
        if sets.is_empty() {
            self.settings.columns.remove(key);
        } else {
            self.settings.columns.insert(key.to_owned(), sets);
        }
        self.refresh_columns(key);
        self.mark_settings_dirty();
        true
    }

    /// The columns plugin `key` declares for its folders (see
    /// [`Self::plugin_info_by_key`]).
    pub(super) fn declared_columns(&self, key: &str) -> Option<Vec<ColumnDef>> {
        Some(self.plugin_info_by_key(key)?.columns.clone())
    }

    /// The columns it declares for layout `layout` (None: for its
    /// folders), if it declares it.
    pub(super) fn declared_layout_columns(&self, key: &str, layout: Option<&str>) -> Option<Vec<ColumnDef>> {
        Some(self.plugin_info_by_key(key)?.columns_in(layout)?.to_vec())
    }

    /// Its other sets of columns, by key and label: its top level's, if it
    /// has its own, then its layouts.
    pub(super) fn declared_layouts(&self, key: &str) -> Vec<(String, String)> {
        let Some(info) = self.plugin_info_by_key(key) else { return Vec::new() };
        let top = (!info.root_columns.is_empty()).then(|| xcmd_protocol::TOP_LAYOUT.to_owned());
        top.into_iter().chain(info.layouts.iter().map(|l| l.key.clone())).map(|k| { let label = info.layout_label(&k); (k, label) }).collect()
    }

    /// What is said when column sets are asked for where the columns of
    /// layout `layout` of plugin `key` are shown (which have none).
    pub(super) fn no_column_sets(&self, key: &str, layout: &str) -> String {
        match self.plugin_info_by_key(key) {
            Some(info) if layout != xcmd_protocol::TOP_LAYOUT => format!("The {} columns have no column sets", info.layout_label(layout)),
            _ => "The top level has no column sets".to_owned(),
        }
    }

    /// The plugin (id) and column set (None: the default set) the Columns
    /// setting shows: as picked there, else the active tab's.
    pub(super) fn settings_columns_target(&self) -> (String, Option<String>) {
        match &self.settings_columns {
            Some((key, set)) => {
                let set = set.clone().filter(|n| self.settings.columns.get(key).is_some_and(|s| s.resolve(Some(n.as_str())).is_some()));
                (key.clone(), set)
            }
            None => {
                let p = self.panel(self.active);
                let key = if p.plugin == UNKNOWN { crate::settings::LOCAL_KEY.to_owned() } else { self.plugin_keys[p.plugin].clone() };
                (key, self.shown_column_set(self.active))
            }
        }
    }

    /// The layout whose columns the Columns setting shows (its plugin's
    /// top level's or another; None: the set's).
    pub(super) fn settings_columns_layout(&self) -> Option<String> {
        match &self.settings_columns {
            Some((key, _)) => self.settings_layout.clone().filter(|l| self.declared_layout_columns(key, Some(l)).is_some()),
            None => self.layout_at(self.active),
        }
    }

    /// Every plugin the Columns setting offers: the file systems and the
    /// archive plugins, then others with column settings saved; each with
    /// its name and why
    /// its columns aren't known, if they aren't. A plugin that isn't
    /// installed is left out, unless it has column settings saved or the
    /// setting shows it; one turned off in Settings → Plugins, unless the
    /// setting shows it.
    pub(super) fn column_plugins(&self) -> Vec<(String, String, Option<String>, crate::tabs::RootIcon)> {
        let shown = self.settings_columns_target().0;
        let mut keys: Vec<String> = self.file_systems.iter().map(|&j| self.plugin_keys[j].clone()).collect();
        keys.extend(crate::containers::keys_and_names().into_iter().map(|(k, _)| k));
        for key in self.plugin_keys.iter().chain(self.settings.columns.keys()) {
            if !key.is_empty() && key != UNKNOWN_KEY && !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        keys.into_iter()
            .map(|key| {
                let off = self.plugin_disabled(&key);
                // An archive plugin's columns are known when asked (it is
                // started then, without an archive): not to list it.
                let known = crate::containers::is_container_key(&key) || self.declared_columns(&key).is_some();
                let why = (off || !known).then(|| {
                    if off {
                        return "is disabled in Settings → Plugins".to_owned();
                    }
                    let index = (0..self.plugin_keys.len()).find(|&j| self.plugin_keys[j] == key);
                    if index.is_some_and(|j| self.starting_plugins.contains_key(&j)) {
                        return "is starting".to_owned();
                    }
                    match index.and_then(|j| self.plugin_errors.get(j).cloned().flatten()) {
                        Some(_) => "didn't start".to_owned(),
                        None => "isn't installed".to_owned(),
                    }
                });
                (key.clone(), self.plugin_name(&key), why, self.plugin_icon(&key))
            })
            .filter(|(key, _, why, _)| {
                *key == shown || match why.as_deref() {
                    Some("isn't installed") => self.settings.columns.contains_key(key),
                    Some(w) => !w.starts_with("is disabled"),
                    None => true,
                }
            })
            .collect()
    }

    /// Applies a change made in the Columns setting.
    pub(super) fn settings_columns_action(&mut self, ctx: &egui::Context, action: ColumnsAction) {
        let (key, set) = self.settings_columns_target();
        let layout = self.settings_columns_layout();
        let top = layout.as_deref();
        match action {
            ColumnsAction::Plugin(key) => {
                self.settings_columns = Some((key, None));
                self.settings_layout = None;
            }
            ColumnsAction::Set(set) => {
                self.settings_columns = Some((key, set));
                self.settings_layout = None;
            }
            ColumnsAction::Layout(layout) => {
                self.settings_columns = Some((key, set));
                self.settings_layout = Some(layout);
            }
            ColumnsAction::RenameSet | ColumnsAction::DeleteSet if top.is_some() => {
                let message = self.no_column_sets(&key, top.unwrap_or_default());
                self.toast(message);
            }
            ColumnsAction::Toggle(col) => {
                let mut done = None;
                self.edit_plugin_column_sets_at(&key, top, |sets, declared| {
                    let prefs = sets.prefs_at_mut(set.as_deref(), top);
                    let Some(now) = prefs.resolve(declared).into_iter().find(|e| e.key == col) else { return false };
                    let label = declared.iter().find(|d| d.key == col).map_or(col.clone(), |d| d.label.clone());
                    let changed = prefs.set_visible(declared, &col, !now.visible);
                    if changed {
                        done = Some((label, !now.visible));
                    }
                    changed
                });
                if let Some((label, shown)) = done {
                    self.toast(format!("{label} column {}", if shown { "shown" } else { "hidden" }));
                }
            }
            ColumnsAction::Move(col, delta) => {
                let mut at = None;
                self.edit_plugin_column_sets_at(&key, top, |sets, declared| {
                    let prefs = sets.prefs_at_mut(set.as_deref(), top);
                    let changed = prefs.move_by(declared, &col, delta);
                    let order = prefs.resolve(declared);
                    let label = declared.iter().find(|d| d.key == col).map_or(col.clone(), |d| d.label.clone());
                    at = order.iter().position(|e| e.key == col).map(|i| (label, i + 1, order.len()));
                    changed
                });
                // Which column moved, and where it is now (also when it
                // can't go further).
                if let Some((label, i, n)) = at {
                    self.announce(format!("{label} column, {i} of {n}"));
                }
            }
            ColumnsAction::Reset => {
                let changed = self.edit_plugin_column_sets_at(&key, top, |sets, _| {
                    let prefs = sets.prefs_at_mut(set.as_deref(), top);
                    let had = !prefs.is_empty();
                    *prefs = ColumnPrefs::default();
                    had
                });
                self.toast(if changed { "Columns reset" } else { "The columns are already the plugin's own" });
            }
            ColumnsAction::NewSet => self.ask_settings_column_set_name(ctx, false),
            ColumnsAction::RenameSet => self.ask_settings_column_set_name(ctx, true),
            ColumnsAction::DeleteSet => match set {
                Some(name) => self.ask_delete_column_set(ctx, key, name),
                None => self.toast("The default column set can't be deleted"),
            },
        }
    }

    /// Shows the column settings as they are now in every tab of a plugin
    /// with id `key`, each with its own column set.
    pub(super) fn refresh_columns(&mut self, key: &str) {
        // As the plugin declares them (the Bookmarks location: as the app does).
        let Some(info) = self.plugin_info_by_key(key).map(std::borrow::Cow::into_owned) else { return };
        for j in 0..self.hosts.len() {
            if self.plugin_keys[j] != key {
                continue;
            }
            if self.hosts[j].is_some() || j == BOOKMARKS {
                self.columns[j] = Arc::new(plugin_columns(&self.settings, key, info.columns.clone(), None));
            }
        }
        for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
            if self.plugin_keys.get(p.plugin).map(String::as_str) != Some(key) {
                continue;
            }
            if matches!(self.hosts.get(p.plugin), Some(Some(_))) || p.plugin == BOOKMARKS {
                // A folder's columns, or its layout's (the top level's).
                let columns = columns_at(&self.settings, key, &info, &p.listing.path, p.listing.layout.as_deref(), p.column_set.as_deref());
                p.listing.set_columns(Arc::new(columns));
            }
        }
    }

    /// Changes the columns of the set the panel on `side` shows (at the
    /// top level or in a layout's folder, the layout's); every tab showing it
    /// shows the change.
    pub(super) fn edit_columns(&mut self, side: usize, edit: impl FnOnce(&mut ColumnPrefs, &[ColumnDef]) -> bool) -> bool {
        let layout = self.layout_at(side);
        let p = self.panel(side);
        let (key, set) = (self.plugin_keys[p.plugin].clone(), p.column_set.clone());
        self.edit_plugin_column_sets_at(&key, layout.as_deref(), |sets, declared| edit(sets.prefs_at_mut(set.as_deref(), layout.as_deref()), declared))
    }

    /// Shows column set `name` (None: the plugin's default set) in the panel
    /// on `side`.
    pub(super) fn use_column_set(&mut self, side: usize, name: Option<String>) {
        let plugin = self.panel(side).plugin;
        let name = name.filter(|n| self.column_sets(plugin).is_some_and(|sets| sets.resolve(Some(n.as_str())).is_some()));
        let label = name.clone().unwrap_or_else(|| "Default".into());
        self.panel_mut(side).column_set = name;
        let key = self.plugin_keys[plugin].clone();
        self.refresh_columns(&key);
        self.toast(format!("Column set: {label}"));
    }

    /// Asks for the name of a new column set for the panel on `side`, or a
    /// new name for the set it shows (`rename`).
    pub(super) fn ask_column_set_name(&mut self, ctx: &egui::Context, side: usize, rename: bool) {
        if let Some(layout) = self.layout_at(side) {
            let message = self.no_column_sets(&self.panel(side).plugin_key, &layout);
            return self.toast(message);
        }
        let old = self.shown_column_set(side);
        if rename && old.is_none() {
            return self.toast("The default column set can't be renamed");
        }
        let uid = self.panel(side).uid;
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::ColumnSet { tab: Some(u), .. } if *u == uid)) {
            return;
        }
        let p = self.panel(side);
        let (title, label, action, busy, text) = match &old {
            Some(old) if rename => ("Rename column set", "New name", "Rename", "Renaming…", old.clone()),
            _ => ("New column set", "Name", "Create", "Creating…", String::new()),
        };
        let prompt = Prompt::new(
            PromptText {
                title: format!("{title} in {}", p.tab_label()),
                context_label: "For the tab showing",
                context: p.display_path(),
                context_is_dir: true,
                label,
                action,
                busy_action: busy,
            },
            text,
        )
        .context_icon(self.location_icon(p.plugin, &p.listing.path));
        let key = self.plugin_keys[p.plugin].clone();
        let from = p.column_set.clone();
        let rename = if rename { old } else { None };
        self.open_prompt(ctx, PromptFor::ColumnSet { tab: Some(uid), key, rename, from }, prompt);
    }

    /// Asks for the name of a new column set of the plugin the Columns
    /// setting shows (a copy of the set it shows), or a new name for that
    /// set (`rename`).
    pub(super) fn ask_settings_column_set_name(&mut self, ctx: &egui::Context, rename: bool) {
        let (key, set) = self.settings_columns_target();
        if rename && set.is_none() {
            return self.toast("The default column set can't be renamed");
        }
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::ColumnSet { tab: None, .. })) {
            return;
        }
        let name = self.plugin_name(&key);
        let (title, label, action, busy, text) = match &set {
            Some(old) if rename => ("Rename column set", "New name", "Rename", "Renaming…", old.clone()),
            _ => ("New column set", "Name", "Create", "Creating…", String::new()),
        };
        let prompt = Prompt::new(
            PromptText {
                title: format!("{title} of {name}"),
                context_label: "Column sets of",
                context: name,
                context_is_dir: false,
                label,
                action,
                busy_action: busy,
            },
            text,
        )
        // A plugin: its icon, as in the Plugin menu.
        .plugin_context(self.plugin_icon(&key));
        let plugin = (0..self.hosts.len().min(self.plugin_keys.len())).find(|&j| self.plugin_keys[j] == key).unwrap_or(UNKNOWN);
        // A new set: a copy of the one shown; with a layout's columns shown
        // (the top level's, which aren't a set), of the default set.
        let from = if self.settings_columns_layout().is_some() { None } else { set.clone() };
        let what = PromptFor::ColumnSet { tab: None, key, rename: if rename { set } else { None }, from };
        self.open_prompt_for(ctx, what, plugin, "/".into(), prompt);
    }

    /// Creates column set `name` for tab `uid` (a copy of the set it shows,
    /// which it then shows), or renames set `rename` to `name`; as the name
    /// prompt does (tests use it for short).
    #[cfg(test)]
    pub(super) fn name_column_set(&mut self, uid: u64, rename: Option<String>, name: String) {
        let Some((side, tab)) = self.tab_index(uid) else { return };
        let p = &self.sides[side].tabs[tab];
        let key = self.plugin_keys[p.plugin].clone();
        let from = p.column_set.clone();
        self.name_plugin_column_set(Some(uid), &key, rename, from, name);
    }

    /// Creates column set `name` of plugin `key`, a copy of its set `from`,
    /// or renames its set `rename` to `name`. A new set is shown by tab
    /// `tab`; with no tab, by the Columns setting.
    pub(super) fn name_plugin_column_set(&mut self, tab: Option<u64>, key: &str, rename: Option<String>, from: Option<String>, name: String) {
        let mut result = Err(String::new());
        self.edit_plugin_column_sets(key, |sets, _| {
            result = match &rename {
                None => sets.create(&name, from.as_deref()),
                Some(old) => sets.rename(old, &name),
            };
            result.is_ok()
        });
        let name = match result {
            Ok(name) => name,
            Err(e) => return self.toast(e),
        };
        match &rename {
            None => match tab {
                Some(uid) => {
                    if let Some((side, t)) = self.tab_index(uid) {
                        self.sides[side].tabs[t].column_set = Some(name.clone());
                    }
                }
                None => {
                    self.settings_columns = Some((key.to_owned(), Some(name.clone())));
                    self.settings_layout = None;
                }
            },
            // Every tab showing it keeps showing it.
            Some(old) => {
                self.rename_tabs_column_set(key, old, Some(name.as_str()));
                if let Some((k, Some(set))) = &mut self.settings_columns {
                    if k.as_str() == key && set.as_str() == old.as_str() {
                        *set = name.clone();
                    }
                }
            }
        }
        self.refresh_columns(key);
        self.toast(match rename {
            None => format!("Column set “{name}” created"),
            Some(_) => format!("Column set renamed to “{name}”"),
        });
    }

    /// Tabs of plugins with id `key` showing column set `old` show `new`
    /// instead (None: the default set); closed tabs too.
    pub(super) fn rename_tabs_column_set(&mut self, key: &str, old: &str, new: Option<&str>) {
        for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
            if self.plugin_keys.get(p.plugin).map(String::as_str) == Some(key) && p.column_set.as_deref() == Some(old) {
                p.column_set = new.map(str::to_owned);
            }
        }
        for (_, tab, plugin) in &mut self.closed_tabs {
            if self.plugin_keys.get(*plugin).map(String::as_str) == Some(key) && tab.column_set.as_deref() == Some(old) {
                tab.column_set = new.map(str::to_owned);
            }
        }
    }

    /// Asks before deleting the column set the panel on `side` shows; tabs
    /// showing it then show the default set.
    pub(super) fn delete_column_set(&mut self, ctx: &egui::Context, side: usize) {
        if let Some(layout) = self.layout_at(side) {
            let message = self.no_column_sets(&self.panel(side).plugin_key, &layout);
            return self.toast(message);
        }
        let Some(name) = self.shown_column_set(side) else {
            return self.toast("The default column set can't be deleted");
        };
        let key = self.plugin_keys[self.panel(side).plugin].clone();
        self.ask_delete_column_set(ctx, key, name);
    }

    /// Asks, as the Delete dialog does, before deleting column set `name`
    /// of plugin `key` (see `delete_plugin_column_set`).
    pub(super) fn ask_delete_column_set(&mut self, ctx: &egui::Context, key: String, name: String) {
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::DeleteColumnSet { key: k, name: n } if *k == key && *n == name)) {
            return;
        }
        let plugin_name = self.plugin_name(&key);
        let prompt = Prompt::new(
            PromptText {
                title: format!("Delete column set {name}"),
                context_label: "Column set of",
                // The plugin first, by its icon; then its set.
                context: format!("{plugin_name} — {name}"),
                context_is_dir: false,
                label: "",
                action: "Delete",
                busy_action: "Deleting…",
            },
            String::new(),
        )
        .plugin_context(self.plugin_icon(&key))
        .confirm(
            "Delete this column set?".to_owned(),
            None,
            "Tabs showing it will show the default set. This can't be undone.".to_owned(),
        );
        self.open_prompt_for(ctx, PromptFor::DeleteColumnSet { key, name }, UNKNOWN, "/".into(), prompt);
    }

    /// Deletes column set `name` of plugin `key`; tabs showing it show the
    /// default set.
    pub(super) fn delete_plugin_column_set(&mut self, key: &str, name: &str) {
        if self.edit_plugin_column_sets(key, |sets, _| sets.delete(name)) {
            self.rename_tabs_column_set(key, name, None);
            if let Some((k, set)) = &mut self.settings_columns {
                if k.as_str() == key && set.as_deref() == Some(name) {
                    *set = None;
                }
            }
            self.refresh_columns(key);
            self.toast(format!("Column set “{name}” deleted"));
        }
    }

    /// What the column header's menu offers about column sets.
    pub(super) fn update_column_set_menus(&mut self) {
        for side in 0..2 {
            // A layout's columns (the top level's) have no sets: none
            // offered there.
            if self.layout_at(side).is_some() {
                self.panel_mut(side).column_sets = ColumnSetMenu::default();
                continue;
            }
            let plugin = self.panel(side).plugin;
            let names = self.column_sets(plugin).map_or_else(Vec::new, |sets| sets.names().into_iter().map(str::to_owned).collect());
            let shown = self.shown_column_set(side);
            self.panel_mut(side).column_sets = ColumnSetMenu { names, shown };
        }
    }

    /// Shows column `key` of the panel's plugin if hidden, hides it if shown.
    pub(super) fn toggle_column(&mut self, side: usize, key: &str) {
        let Some(def) = self.panel(side).listing.columns().defs.iter().find(|d| d.key == key).cloned() else { return };
        if !can_hide(&def) {
            self.toast(format!("The {} column is always shown", def.label));
            return;
        }
        let show = !def.visible;
        if self.edit_columns(side, |p, d| p.set_visible(d, key, show)) {
            self.toast(format!("{} column {}", def.label, if show { "shown" } else { "hidden" }));
        }
    }

    /// The plugin's own columns again, in the set the panel shows.
    pub(super) fn reset_columns(&mut self, side: usize) {
        let changed = self.edit_columns(side, |p, _| {
            let had = !p.is_empty();
            *p = ColumnPrefs::default();
            had
        });
        self.toast(if changed { "Columns reset" } else { "The columns are already the plugin's own" });
    }
}
