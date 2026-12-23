//! Opening and editing files: with their default app, in the editor (F4,
//! Shift+F4), and from copies for plugins whose paths aren't local.

use super::*;

impl XcmdApp {
    /// Opens a file with its default app. A file of a plugin whose paths
    /// aren't local is opened from a copy (see `remote_edit`).
    pub(super) fn open_file(&mut self, file: String, dir: String, name: String) {
        if !self.plugin_is_local() {
            return self.open_copy_of(self.active, file, dir, name, Opening::DefaultApp);
        }
        self.opener.open(self.main_window, file, dir, name.clone());
        self.announce(format!("Opening {name}"));
    }

    /// F4: the file under the cursor in the editor chosen in Settings. A
    /// file of a plugin whose paths aren't local is edited in a copy, which
    /// is written back each time it is saved (see `remote_edit`).
    pub(super) fn edit_command(&mut self) {
        if self.refuse_archive_items(self.active) {
            return;
        }
        let a = self.active;
        let p = self.panel(a);
        let (name, dir) = match p.item(p.cursor) {
            Some(Item::Row(r)) if !r.entry.is_dir() => (r.entry.name.clone(), p.listing.path.clone()),
            Some(Item::Row(_)) => return self.toast("Folders can't be edited; put the cursor on a file (F4)"),
            _ => return self.toast("Put the cursor on a file to edit it (F4)"),
        };
        let file = path::join(&dir, &name, &p.sep);
        if self.plugin_is_local() {
            return self.launch_editor(std::path::Path::new(&file), &name);
        }
        self.open_copy_of(a, file, dir, name, Opening::Editor);
    }

    pub(super) fn launch_editor(&mut self, file: &std::path::Path, name: &str) {
        match crate::remote_edit::launch_editor(&self.settings.editor, file) {
            Ok(()) => self.announce(format!("Editing {name}")),
            Err(error) => self.toast(format!("Error: could not edit “{name}”: {error}. Choose the editor in Settings (Ctrl+,)")),
        }
    }

    /// Opens `file` of side `side`'s plugin (whose paths aren't local) from
    /// a copy: downloaded first, or the copy there is already, edits and all.
    pub(super) fn open_copy_of(&mut self, side: usize, file: String, dir: String, name: String, opening: Opening) {
        let p = self.panel(side);
        let (plugin, display) = (p.plugin, path::join(&p.display_path(), &name, &p.sep));
        self.open_plugin_copy(plugin, file, dir, name, display, opening, false);
    }

    /// Kinds of plugin files that can be written back: with the plugin's
    /// conditional write, into the archive, or not at all.
    pub(super) fn edit_kind(&self, plugin: usize) -> EditKind {
        if self.mount_parents.get(plugin).is_some_and(Option::is_some) {
            if self.archive_root(plugin).is_some() { EditKind::Archive } else { EditKind::ReadOnly }
        } else if self.hosts[plugin].as_ref().is_some_and(|host| host.info.supports(op::WRITE)) {
            EditKind::Write
        } else {
            EditKind::ReadOnly
        }
    }

    /// Opens `file` of `plugin` from a copy, as `open_copy_of`. With
    /// `create`, the plugin creates it empty first if it isn't there.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_plugin_copy(&mut self, plugin: usize, file: String, dir: String, name: String, display: String, opening: Opening, create: bool) {
        if let Some(id) = self.edits.find(plugin, &file) {
            let again = self.edits.open_again(id, opening);
            return self.apply_edit_outcomes(again.into_iter().collect());
        }
        let Some(host) = self.hosts[plugin].clone() else {
            return self.toast("The plugin of this panel is not running");
        };
        if !host.info.supports(op::READ) {
            return self.toast(format!("Files from here can't be opened ({name})"));
        }
        let kind = self.edit_kind(plugin);
        match self.edits.start(host, plugin, dir, file, name.clone(), display, kind, opening, create) {
            Ok(()) => self.announce(format!("Downloading {name}")),
            Err(error) => self.toast(format!("Error: could not open “{name}”: {error}")),
        }
    }

    /// Shift+F4: asks for the name of a file to edit in the active panel's
    /// folder, which is created empty if there is none, as in Total
    /// Commander.
    pub(super) fn start_edit_new(&mut self, ctx: &egui::Context) {
        let p = self.panel(self.active);
        let (uid, plugin, dir) = (p.uid, p.plugin, p.listing.path.clone());
        if p.is_drives() {
            return self.toast("Open a drive to create a file on it");
        }
        let local = self.plugin_is_local();
        let can_read = self.hosts[plugin].as_ref().is_some_and(|host| host.info.supports(op::READ));
        if !local && (!can_read || self.edit_kind(plugin) == EditKind::ReadOnly) {
            return self.toast("Files can't be created here");
        }
        // One dialog per folder: Shift+F4 again brings it back to the front.
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::NewFile { uid: u, dir: d } if *u == uid && *d == dir)) {
            return;
        }
        let p = self.panel(self.active);
        // The name of the file under the cursor, all selected, so typing
        // replaces it (Enter edits that file).
        let text = match p.item(p.cursor) {
            Some(Item::Row(r)) if !r.entry.is_dir() => r.entry.name.clone(),
            _ => String::new(),
        };
        let prompt = Prompt::new(
            PromptText {
                title: format!("Edit file in {}", p.tab_label()),
                context_label: "In",
                context: dir.clone(),
                context_is_dir: true,
                label: "File name",
                action: "Edit",
                busy_action: "Creating…",
            },
            text,
        )
        .context_icon(self.location_icon(plugin, &dir));
        self.open_prompt(ctx, PromptFor::NewFile { uid, dir }, prompt);
    }

    /// Edits file `name` of folder `dir` of tab `uid`, creating it empty
    /// first if there is none.
    pub(super) fn edit_new_file(&mut self, uid: u64, dir: String, name: String) {
        let Some((side, tab)) = self.tab_index(uid) else { return };
        let p = &self.sides[side].tabs[tab];
        let (plugin, sep) = (p.plugin, p.sep.clone());
        // `display_path` is of the folder the tab shows now.
        let display = if p.listing.path == dir { p.display_path() } else { dir.clone() };
        let display = path::join(&display, &name, &sep);
        let file = path::join(&dir, &name, &sep);
        let Some(host) = self.hosts[plugin].clone() else {
            return self.toast("The plugin of this panel is not running");
        };
        if host.info.local {
            let created = std::fs::File::options().write(true).create_new(true).open(&file);
            match created {
                Ok(_) => self.reread_folder(plugin, &dir),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return self.toast(format!("Error: could not create “{name}”: {error}")),
            }
            return self.launch_editor(std::path::Path::new(&file), &name);
        }
        if self.edit_kind(plugin) != EditKind::Archive || self.edits.find(plugin, &file).is_some() {
            // The plugin creates it, if it isn't there, before it is read.
            return self.open_plugin_copy(plugin, file, dir, name, display, Opening::Editor, true);
        }
        // In an archive: an archive edit adds it, then it opens as any file
        // of the archive (in `finish_archive_edits`).
        let empty = match self.edits.empty_file() {
            Ok(empty) => empty,
            Err(error) => return self.toast(format!("Error: could not create “{name}”: {error}")),
        };
        let edit = crate::container_writeback::Edit::Create { path: file.trim_start_matches('/').to_owned(), file: empty.clone() };
        match self.start_archive_edit(plugin, edit, None, Vec::new(), None) {
            Ok(req) => {
                self.new_files.insert(req, NewFile { plugin, file, dir, name: name.clone(), display, empty });
                self.announce(format!("Creating {name}"));
            }
            Err(error) => {
                let _ = std::fs::remove_file(&empty);
                self.toast(format!("Error: could not create “{name}”: {error}"));
            }
        }
    }

    /// The archive edit adding a file for Shift+F4 ended: the file opens for
    /// editing if it is there (also when it was there already).
    pub(super) fn new_file_created(&mut self, new: NewFile, error: Option<String>) {
        let _ = std::fs::remove_file(&new.empty);
        match error {
            None => self.open_plugin_copy(new.plugin, new.file, new.dir, new.name, new.display, Opening::Editor, false),
            Some(error) => self.toast(format!("Error: could not create “{}”: {error}", new.display)),
        }
    }

    /// Opens a downloaded copy.
    pub(super) fn open_copy(&mut self, local: std::path::PathBuf, name: String, opening: Opening) {
        match opening {
            Opening::Editor => self.launch_editor(&local, &name),
            Opening::DefaultApp => {
                let dir = local.parent().map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_default();
                self.opener.open(self.main_window, local.to_string_lossy().into_owned(), dir, name.clone());
                self.announce(format!("Opening {name}"));
            }
        }
    }

    pub(super) fn poll_edits(&mut self) {
        let outcomes = self.edits.poll();
        self.apply_edit_outcomes(outcomes);
    }

    pub(super) fn apply_edit_outcomes(&mut self, outcomes: Vec<EditOutcome>) {
        for outcome in outcomes {
            match outcome {
                EditOutcome::Open { local, name, opening } => self.open_copy(local, name, opening),
                EditOutcome::Message(message) => self.toast(message),
                EditOutcome::Save(id) => self.save_edit(id),
                EditOutcome::Saved { plugin, dir } => self.reread_folder(plugin, &dir),
                EditOutcome::ReplaceInArchive { id, plugin, entry, file, base } => {
                    let edit = crate::container_writeback::Edit::Replace { path: entry, file, base };
                    match self.start_archive_edit(plugin, edit, None, Vec::new(), None) {
                        Ok(req) => {
                            self.edit_saves.insert(req, id);
                        }
                        Err(error) => {
                            let more = self.edits.archive_finished(id, Err(error.to_string()));
                            self.apply_edit_outcomes(more);
                        }
                    }
                }
            }
        }
    }

    /// A copy was saved: writes it back.
    pub(super) fn save_edit(&mut self, id: u64) {
        let Some((kind, plugin)) = self.edits.kind(id) else { return };
        let more = match kind {
            EditKind::Write => match self.hosts.get(plugin).and_then(Option::as_ref) {
                Some(host) if host.info.supports(op::WRITE) => {
                    let host = host.clone();
                    self.edits.save(id, host)
                }
                _ => self.edits.cannot_save(id, "its plugin is not running"),
            },
            EditKind::Archive => self.edits.stage(id),
            EditKind::ReadOnly => Vec::new(),
        };
        self.apply_edit_outcomes(more);
    }
}
