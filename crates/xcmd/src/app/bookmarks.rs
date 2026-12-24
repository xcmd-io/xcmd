//! Bookmarks (Ctrl+D): the list in a tab, opening, adding, editing,
//! moving and removing them.

use super::*;

impl XcmdApp {
    /// What a bookmark of the folder `side` shows would hold: its plugin's
    /// id and its path. None inside an archive, or with no plugin.
    pub(super) fn bookmark_target(&self, side: usize) -> Option<(String, String)> {
        let p = self.panel(side);
        self.file_systems.contains(&p.plugin).then(|| (self.plugin_keys[p.plugin].clone(), p.listing.path.clone()))
    }

    /// The bookmark of the folder `side` shows, if it has one.
    pub(super) fn bookmark_of(&self, side: usize) -> Option<usize> {
        let (plugin, path) = self.bookmark_target(side)?;
        self.settings.bookmarks.iter().position(|b| b.plugin == plugin && b.path == path)
    }

    /// The bookmarks as the drive menu and the Settings window show them.
    pub(super) fn bookmark_rows(&self) -> Vec<crate::drives::BookmarkRow> {
        self.settings.bookmarks.iter().map(|b| {
            let plugin = self.plugin_by_key(&b.plugin);
            let unavailable = match plugin {
                None => Some(format!("The “{}” plugin isn't installed", b.plugin)),
                Some(_) if self.plugin_disabled(&b.plugin) => {
                    Some(format!("The {} plugin is disabled in Settings → Plugins", self.plugin_name(&b.plugin)))
                }
                Some(j) if self.hosts[j].is_none() => Some(
                    self.plugin_errors[j].clone().unwrap_or_else(|| format!("The {} plugin isn't running", self.plugin_name(&b.plugin))),
                ),
                Some(_) => None,
            };
            let label = if b.plugin == crate::settings::LOCAL_KEY { b.path.clone() } else { format!("{} · {}", self.plugin_name(&b.plugin), b.path) };
            crate::drives::BookmarkRow {
                name: b.name.clone(),
                plugin: plugin.filter(|_| unavailable.is_none()),
                path: b.path.clone(),
                label,
                unavailable,
            }
        }).collect()
    }

    /// The Bookmarks location's rows: a folder per bookmark, with where it is.
    pub(super) fn bookmark_entries(&self) -> Vec<Entry> {
        bookmark_names(&self.settings.bookmarks)
            .into_iter()
            .zip(self.bookmark_rows())
            .map(|(name, row)| Entry {
                name,
                kind: xcmd_protocol::Kind::Dir,
                hidden: false,
                link: false,
                values: vec![Value::Text(row.label)],
            })
            .collect()
    }

    /// What the Bookmarks location's rows are drawn as, by name (as
    /// [`crate::drives::DriveMenu::place_icons`] gives a plugin's).
    pub(super) fn bookmark_icons(&self) -> Vec<(String, String, crate::drives::PlaceIcon)> {
        bookmark_names(&self.settings.bookmarks)
            .into_iter()
            .zip(self.bookmark_rows())
            .map(|(name, row)| (String::new(), name, self.drives.bookmark_icon(&row)))
            .collect()
    }

    /// The Bookmarks location is shown: the bookmarks' running plugins are
    /// asked for their places, to draw a bookmarked drive as a drive.
    pub(super) fn learn_bookmarked_roots(&mut self) {
        let mut plugins: Vec<usize> = self.settings.bookmarks.iter().filter_map(|b| self.plugin_by_key(&b.plugin)).collect();
        plugins.sort_unstable();
        plugins.dedup();
        for plugin in plugins {
            self.learn_roots(plugin);
        }
    }

    /// The bookmark the row named `name` of the Bookmarks location shows.
    pub(super) fn bookmark_by_row(&self, name: &str) -> Option<usize> {
        bookmark_names(&self.settings.bookmarks).iter().position(|n| n == name)
    }

    /// The bookmarks changed: saved soon, shown in the open drive menu and
    /// in the Bookmarks location wherever a tab shows it.
    pub(super) fn bookmarks_changed(&mut self) {
        self.mark_settings_dirty();
        for side in 0..2 {
            for t in 0..self.sides[side].tabs.len() {
                if self.sides[side].tabs[t].plugin != BOOKMARKS {
                    continue;
                }
                if t == self.sides[side].current {
                    let name = self.sides[side].tabs[t].cursor_name();
                    self.navigate_tab(side, t, String::new(), name);
                } else {
                    self.sides[side].tabs[t].needs_load = true;
                }
            }
        }
        if let Some(side) = self.drives.side() {
            let (rows, of) = (self.bookmark_rows(), self.bookmark_of(side));
            self.drives.set_bookmarks(rows, of);
        }
    }

    /// Moves bookmark `from` to place `to` (Alt+↑ / Alt+↓ in Bookmarks).
    pub(super) fn move_bookmark(&mut self, from: usize, to: usize) {
        let n = self.settings.bookmarks.len();
        if from >= n || to >= n || from == to {
            return;
        }
        let b = self.settings.bookmarks.remove(from);
        let name = b.name.clone();
        self.settings.bookmarks.insert(to, b);
        self.bookmarks_changed();
        self.announce(format!("{name}, {} of {n}", to + 1));
    }

    /// Shows bookmark `i` in the current tab of `side`.
    pub(super) fn open_bookmark(&mut self, side: usize, i: usize) {
        self.open_bookmark_in(side, i, None);
    }

    /// Shows bookmark `i` in the current tab of `side`, or in a new one.
    /// `new_tab`: `None` goes there in this tab; `Some(switch_to)` opens a
    /// new tab, switched to or left in the background.
    pub(super) fn open_bookmark_in(&mut self, side: usize, i: usize, new_tab: Option<bool>) {
        let Some(row) = self.bookmark_rows().into_iter().nth(i) else { return };
        let key = self.settings.bookmarks[i].plugin.clone();
        // Of a file system not installed, which the release has.
        if self.plugin_by_key(&key).is_none() {
            if let Some(package) = self.offered_file_system(&key) {
                let what = format!("The bookmark “{}”", self.settings.bookmarks[i].name);
                let then = super::plugin_packages::Offered::Bookmark { side, key, path: row.path, new_tab };
                return self.offer_plugin(package, what, then);
            }
        }
        match (row.plugin, row.unavailable) {
            (_, Some(why)) => self.toast(why),
            (Some(plugin), None) => {
                self.active = side;
                match new_tab {
                    Some(switch_to) => self.new_tab_for_plugin(side, plugin, row.path, None, switch_to, false),
                    None => self.select_plugin_place(side, plugin, row.path, false),
                }
            }
            (None, None) => {}
        }
    }

    /// The bookmark at the cursor of the Bookmarks location on `side`.
    pub(super) fn bookmark_at_cursor(&self, side: usize) -> Option<usize> {
        self.bookmark_by_row(&self.panel(side).cursor_name()?)
    }

    /// Enter (or a middle-click) in the Bookmarks location: goes to the
    /// bookmark at the cursor, in this tab (or a new one).
    pub(super) fn open_bookmark_row(&mut self, side: usize, new_tab: Option<bool>) {
        if let Some(i) = self.bookmark_at_cursor(side) {
            self.open_bookmark_in(side, i, new_tab);
        }
    }

    /// Alt+↑ / Alt+↓ in the Bookmarks location: moves the bookmark at the
    /// cursor `by` places in the list, the cursor with it. Sorted by a
    /// column, the list goes back to the bookmarks' order so the move is
    /// seen.
    pub(super) fn move_bookmark_row(&mut self, side: usize, by: isize) {
        let Some(from) = self.bookmark_at_cursor(side) else { return };
        let Some(to) = from.checked_add_signed(by).filter(|&to| to < self.settings.bookmarks.len()) else { return };
        if self.panel(side).sort != bookmark_order() {
            self.panel_mut(side).set_sort(bookmark_order());
            self.mark_settings_dirty();
        }
        self.move_bookmark(from, to);
        // Its row's name may have changed ("src (2)" is the second "src").
        let name = bookmark_names(&self.settings.bookmarks).swap_remove(to);
        self.navigate(side, String::new(), Some(name));
    }

    /// F8 / Delete in the Bookmarks location: asks before removing the
    /// selected bookmarks, or the one at the cursor.
    pub(super) fn ask_remove_bookmarks(&mut self, ctx: &egui::Context, side: usize) {
        let names: Vec<String> = self.panel(side).targets().into_iter().map(|(name, _)| name).collect();
        if names.is_empty() {
            return self.toast("Select a bookmark to remove it");
        }
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::RemoveBookmarks { names: n } if *n == names)) {
            return;
        }
        // As the Delete dialog asks: one item in full, several by their
        // first names.
        let (title, question, context, list) = match names.as_slice() {
            [one] => (format!("Remove bookmark {one}"), "Remove this bookmark?".to_owned(), one.clone(), None),
            many => {
                let items: Vec<(String, bool)> = many.iter().map(|n| (n.clone(), true)).collect();
                let n = many.len();
                (format!("Remove {n} bookmarks"), format!("Remove these {n} bookmarks?"), "Bookmarks".to_owned(), Some(Several::new(&items).names))
            }
        };
        // One: what it is a bookmark of; several: Bookmarks.
        let icon = match names.as_slice() {
            [one] => self.bookmark_icons().into_iter().find(|(_, n, _)| n == one).map_or(crate::drives::PlaceIcon::Folder, |(_, _, icon)| icon),
            _ => self.location_icon(BOOKMARKS, ""),
        };
        let prompt = Prompt::new(
            PromptText {
                title,
                context_label: "In",
                context,
                context_is_dir: true,
                label: "",
                action: "Remove",
                busy_action: "Removing…",
            },
            String::new(),
        )
        .context_icon(icon)
        .confirm(question, list, "Only the bookmarks go: their folders stay as they are.".to_owned());
        self.open_prompt_for(ctx, PromptFor::RemoveBookmarks { names }, UNKNOWN, "/".into(), prompt);
    }

    /// Removes the bookmarks of rows `names` of the Bookmarks location.
    /// Only bookmarks: no folder is touched.
    pub(super) fn remove_bookmarks(&mut self, names: &[String]) {
        let mut doomed: Vec<usize> = names.iter().filter_map(|n| self.bookmark_by_row(n)).collect();
        if doomed.is_empty() {
            return;
        }
        doomed.sort_unstable();
        doomed.dedup();
        let removed: Vec<Bookmark> = doomed.iter().rev().map(|&i| self.settings.bookmarks.remove(i)).collect();
        for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()).filter(|p| p.plugin == BOOKMARKS) {
            p.selected.retain(|n| !names.contains(n));
        }
        self.bookmarks_changed();
        match removed.as_slice() {
            [one] => self.toast(format!("Removed bookmark {}", one.name)),
            many => self.toast(format!("Removed {} bookmarks", many.len())),
        }
    }

    /// A command in the Bookmarks location: the ones that mean something
    /// for bookmarks act on them; those for files are refused. False: as
    /// anywhere else (moving, selecting, tabs…).
    pub(super) fn run_in_bookmarks(&mut self, ctx: &egui::Context, side: usize, cmd: CommandId) -> bool {
        match cmd {
            CommandId::Open => self.open_bookmark_row(side, None),
            CommandId::OpenInNewTab => self.open_bookmark_row(side, Some(true)),
            CommandId::Rename => {
                if let Some(i) = self.bookmark_at_cursor(side) {
                    self.ask_edit_bookmark(ctx, i);
                }
            }
            CommandId::Delete | CommandId::DeletePermanently => self.ask_remove_bookmarks(ctx, side),
            // Alt+↑ / Alt+↓.
            CommandId::PrevChangedFile => self.move_bookmark_row(side, -1),
            CommandId::NextChangedFile => self.move_bookmark_row(side, 1),
            CommandId::NewFolder | CommandId::ToggleBookmark => self.ask_new_bookmark(ctx, side),
            CommandId::GoHome => {
                if let Some(home) = self.hosts[LOCAL].as_ref().map(|h| h.info.home.clone()) {
                    self.select_plugin_place(side, LOCAL, home, false);
                }
            }
            CommandId::Copy | CommandId::Move | CommandId::CopyHere | CommandId::MoveHere | CommandId::Pack
            | CommandId::PackMove | CommandId::Extract | CommandId::CalcSizes | CommandId::CopyToClipboard | CommandId::CutToClipboard | CommandId::Paste
            | CommandId::View | CommandId::QuickView | CommandId::CompareFiles | CommandId::CompareFilesInPanels
            | CommandId::Edit | CommandId::EditNew | CommandId::FindFiles | CommandId::RevealItem
            | CommandId::MultiRename | CommandId::OpenContainer | CommandId::Compare | CommandId::Properties
            | CommandId::ChangeAttributes | CommandId::OpenSystemProperties
            | CommandId::CompareOnlyDifferences | CommandId::CompareIgnoreHour | CommandId::SelectDifferences
            | CommandId::CopyDifferencesRight | CommandId::CopyDifferencesLeft => {
                self.toast("In Bookmarks: Enter goes to one, F2 renames, F8 removes, F7 adds");
            }
            _ => return false,
        }
        true
    }

    /// The plugins a bookmark can be in, as the bookmark form offers them:
    /// named and drawn as Settings' Columns lists plugins. Not the ones
    /// turned off in Settings → Plugins, except `keep` (the plugin of the
    /// bookmark edited, so that it stays where it is).
    pub(super) fn plugin_choices(&self, keep: Option<usize>) -> Vec<crate::bookmark_dlg::PluginChoice> {
        self.file_systems
            .iter()
            .copied()
            .filter(|&plugin| Some(plugin) == keep || !self.plugin_disabled(&self.plugin_keys[plugin]))
            .map(|plugin| {
                let key = self.plugin_keys[plugin].clone();
                let label = self.plugin_name(&key);
                let icon = self.plugin_icon(&key);
                crate::bookmark_dlg::PluginChoice { plugin, label, key, icon }
            })
            .collect()
    }

    /// Add bookmark… (Ctrl+Shift+D, F7 in Bookmarks, the drive menu): the
    /// bookmark form, filled in with the folder `side` shows (from the
    /// Bookmarks location, the other panel's) and its plugin.
    pub(super) fn ask_new_bookmark(&mut self, ctx: &egui::Context, side: usize) {
        if let Some(o) = self.bookmark_forms.iter_mut().find(|o| o.form.editing.is_none()) {
            o.form.focus_field();
            return o.win.focus(ctx);
        }
        let from = if self.panel(side).plugin == BOOKMARKS { 1 - side } else { side };
        // Inside an archive, or in a plugin turned off: no folder to offer,
        // in the local plugin.
        let (key, path) = self.bookmark_target(from)
            .filter(|(key, _)| !self.plugin_disabled(key))
            .unwrap_or_else(|| (self.plugin_keys[LOCAL].clone(), String::new()));
        let plugin = self.plugin_by_key(&key).unwrap_or(LOCAL);
        let form = crate::bookmark_dlg::BookmarkForm::add(self.plugin_choices(None), plugin, path);
        let win = self.new_window(ctx, form.title().to_owned());
        self.bookmark_forms.push(OpenBookmarkForm { form, win });
    }

    /// F2 in Bookmarks: bookmark `i` in the bookmark form, to change its
    /// name, plugin or folder.
    pub(super) fn ask_edit_bookmark(&mut self, ctx: &egui::Context, i: usize) {
        if let Some(o) = self.bookmark_forms.iter_mut().find(|o| o.form.editing == Some(i)) {
            o.form.focus_field();
            return o.win.focus(ctx);
        }
        let Some(b) = self.settings.bookmarks.get(i).cloned() else { return };
        let plugin = self.plugin_by_key(&b.plugin).unwrap_or(LOCAL);
        let form = crate::bookmark_dlg::BookmarkForm::edit(self.plugin_choices(Some(plugin)), i, b.name, plugin, b.path);
        let win = self.new_window(ctx, format!("Edit bookmark {}", self.settings.bookmarks[i].name));
        self.bookmark_forms.push(OpenBookmarkForm { form, win });
    }

    /// Draws the open bookmark forms and acts on what was done in them.
    pub(super) fn show_bookmark_forms(&mut self, ctx: &egui::Context, theme: &Theme) {
        let mut done = Vec::new();
        for (k, o) in self.bookmark_forms.iter_mut().enumerate() {
            let bookmarks = &self.settings.bookmarks;
            let editing = o.form.editing;
            let check = |name: &str, plugin: &str, path: &str| -> Result<(), String> {
                if path.is_empty() {
                    return Err("Type the folder".into());
                }
                if name.is_empty() {
                    return Err("Type a name".into());
                }
                let taken = bookmarks.iter().enumerate().any(|(j, b)| Some(j) != editing && b.plugin == plugin && b.path == path);
                if taken { Err("This folder is bookmarked already".into()) } else { Ok(()) }
            };
            let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
            let form = &mut o.form;
            let shown = o.win.show(ctx, &env, |ui, own_window| form.ui(ui, theme, own_window, check));
            let outcome = if shown.close_requested { Some(crate::bookmark_dlg::FormOutcome::Cancel) } else { shown.inner.flatten() };
            if let Some(outcome) = outcome {
                done.push((k, outcome));
            }
        }
        for (k, outcome) in done.into_iter().rev() {
            let o = self.bookmark_forms.remove(k);
            let crate::bookmark_dlg::FormOutcome::Submit(f) = outcome else {
                self.announce("Cancelled");
                continue;
            };
            match o.form.editing {
                Some(i) if i < self.settings.bookmarks.len() => {
                    self.settings.bookmarks[i] = Bookmark { name: f.name.clone(), plugin: f.plugin, path: f.path };
                    self.bookmarks_changed();
                    self.toast(format!("Bookmark {} saved", f.name));
                }
                Some(_) => self.toast("That bookmark was removed meanwhile"),
                None => {
                    self.settings.bookmarks.push(Bookmark { name: f.name.clone(), plugin: f.plugin, path: f.path });
                    self.bookmarks_changed();
                    self.toast(format!("Bookmarked {}", f.name));
                }
            }
        }
    }
}
