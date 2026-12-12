//! Themes in the app: choosing, previewing, copying, deleting and editing
//! them, and the file list's font.

use super::*;

impl XcmdApp {
    pub(super) fn set_theme(&mut self, ctx: &egui::Context, mode: ThemeMode) {
        self.theme_preview = None;
        self.settings.theme = mode;
        self.apply_theme(ctx);
        self.settings.save();
        self.toast(mode.label());
    }

    pub(super) fn apply_theme(&mut self, ctx: &egui::Context) {
        let (mode, dark, light) = match &self.theme_preview {
            Some(choice) if choice.palette.dark => (ThemeMode::Dark, &choice.palette, &self.light_theme.palette),
            Some(choice) => (ThemeMode::Light, &self.dark_theme.palette, &choice.palette),
            None => (self.settings.theme, &self.dark_theme.palette, &self.light_theme.palette),
        };
        let more = crate::theme::more_contrast(self.settings.more_contrast);
        let (dark, light) = (dark.contrasted(more), light.contrasted(more));
        Theme::install(ctx, mode, &dark, &light);
        crate::fonts::apply_file_list(ctx, &self.file_font);
        // (The contrast theme's, while one is on.)
        self.theme = Theme::current(ctx, &dark, &light);
        self.shown = (dark, light);
        ctx.request_repaint();
    }

    pub(super) fn set_more_contrast(&mut self, ctx: &egui::Context, on: bool) {
        self.settings.more_contrast = on;
        self.apply_theme(ctx);
        self.settings.save();
        self.toast(if on { "More contrast on" } else { "More contrast off" });
    }

    pub(super) fn preview_theme(&mut self, ctx: &egui::Context, choice: ThemeChoice) {
        self.theme_preview = Some(choice);
        self.apply_theme(ctx);
    }

    pub(super) fn set_file_font(&mut self, ctx: &egui::Context, family: String, size: f32) {
        match self.fonts.file_list_font(ctx, &family, size) {
            Ok(font) => {
                self.file_font = font;
                self.settings.file_font_family = family;
                self.settings.file_font_size = size;
                self.font_error = None;
                crate::fonts::apply_file_list(ctx, &self.file_font);
                self.settings.save();
            }
            Err(error) => {
                eprintln!("xcmd: {error}");
                self.font_error = Some(error.clone());
                self.toast(error);
            }
        }
    }

    pub(super) fn confirm_theme(&mut self, ctx: &egui::Context) {
        if let Some(choice) = self.theme_preview.take() {
            // The theme of its kind; the mode stays (Settings' previews show
            // the theme while the other kind is in use).
            let message = format!("{} saved as your {} theme", choice.name, choice.kind().to_ascii_lowercase());
            let (id, file, saved) = if choice.palette.dark {
                (&mut self.settings.dark_theme, &mut self.settings.dark_theme_file, &mut self.dark_theme)
            } else {
                (&mut self.settings.light_theme, &mut self.settings.light_theme_file, &mut self.light_theme)
            };
            match &choice.source {
                ThemeSource::BuiltIn(builtin) => { *id = *builtin; *file = None; }
                ThemeSource::File(path) => *file = path.file_name().map(std::path::PathBuf::from),
            };
            *saved = choice;
            self.theme_error = None;
            self.settings.save();
            self.apply_theme(ctx);
            self.toast(message);
        }
    }

    pub(super) fn cancel_theme_preview(&mut self, ctx: &egui::Context) {
        if self.theme_preview.take().is_some() {
            self.apply_theme(ctx);
        }
    }

    /// Makes `choice` the theme of its kind (the mode stays).
    pub(super) fn select_theme(&mut self, ctx: &egui::Context, choice: ThemeChoice) {
        // The theme editor's preview, if open, is taken over and shown again.
        let editing = self.theme_preview.take();
        self.preview_theme(ctx, choice);
        self.confirm_theme(ctx);
        if let (Some(preview), Some(_)) = (editing, &self.theme_editor) {
            self.preview_theme(ctx, preview);
        }
    }

    /// Reads the themes folder again if it changed (at most once a second
    /// unless `now`), and updates the themes chosen from it.
    pub(super) fn refresh_themes(&mut self, ctx: &egui::Context, now: bool) {
        if self.themes_dir.refresh(now) {
            self.sync_custom_themes(ctx);
        }
    }

    /// The custom themes: the folder's. A chosen one follows its file; if
    /// the file is gone, the built-in theme is used instead, and if it is
    /// now of the other kind, it is chosen for that kind.
    pub(super) fn sync_custom_themes(&mut self, ctx: &egui::Context) {
        let customs = self.themes_dir.themes.clone();
        let mut repaint = false;
        // A chosen theme made the other kind (in the editor): chosen for
        // that kind instead, the built-in one taking its old place.
        let mut switched = None;
        for dark in [true, false] {
            let chosen = if dark { self.dark_theme.clone() } else { self.light_theme.clone() };
            if !matches!(chosen.source, ThemeSource::File(_)) {
                continue;
            }
            let fresh = self.themes_dir.themes.iter().find(|c| c.source == chosen.source && c.palette.dark == dark).cloned();
            let next = match fresh {
                Some(fresh) if fresh.palette == chosen.palette && fresh.name == chosen.name => continue,
                Some(fresh) => fresh,
                None => {
                    // Still a theme, of the other kind now (edited so)?
                    let other_kind = self.themes_dir.themes.iter().find(|c| c.source == chosen.source).cloned();
                    let (id, file) = if dark {
                        (self.settings.dark_theme, &mut self.settings.dark_theme_file)
                    } else {
                        (self.settings.light_theme, &mut self.settings.light_theme_file)
                    };
                    *file = None;
                    self.settings.save();
                    if let Some(moved) = other_kind {
                        let (was, now) = if dark { ("dark", "light") } else { ("light", "dark") };
                        self.toast(format!("{} is now your {now} theme; {} is your {was} theme again", moved.name, id.label()));
                        switched = Some(moved);
                    } else {
                        self.toast(format!("{} is no longer a theme; using {} instead", chosen.name, id.label()));
                    }
                    ThemeChoice::builtin(id)
                }
            };
            if dark {
                self.dark_theme = next;
            } else {
                self.light_theme = next;
            }
            repaint = true;
        }
        if let Some(moved) = switched {
            let name = match &moved.source {
                ThemeSource::File(path) => path.file_name().map(std::path::PathBuf::from),
                ThemeSource::BuiltIn(_) => None,
            };
            if moved.palette.dark {
                self.settings.dark_theme_file = name;
                self.dark_theme = moved;
            } else {
                self.settings.light_theme_file = name;
                self.light_theme = moved;
            }
            self.settings.save();
        }
        self.custom_themes = customs;
        if repaint {
            self.apply_theme(ctx);
        }
    }

    /// Shows the local folder `dir` in the active panel (with the cursor on
    /// `select`), and brings the main window to the front.
    pub(super) fn show_local(&mut self, ctx: &egui::Context, dir: &std::path::Path, select: Option<String>) {
        let (idx, tab) = (self.active, self.sides[self.active].current);
        self.navigate_plugin(idx, tab, LOCAL, dir.to_string_lossy().into_owned(), None, select);
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Focus);
    }

    /// A new theme, a copy of `from` under a free name, in the theme editor.
    /// Its file is made, and it is chosen, when it is saved.
    pub(super) fn copy_theme(&mut self, ctx: &egui::Context, from: ThemeChoice) {
        let dir = match crate::themes_dir::ensure() {
            Ok(dir) => dir,
            Err(e) => return self.toast(format!("Cannot make the themes folder: {e}")),
        };
        let taken: Vec<String> = ThemeId::ALL.iter().map(|id| id.label().to_owned())
            .chain(self.custom_themes.iter().map(|c| c.name.clone())).collect();
        let name = crate::themes_dir::copy_name(&from.name, taken.iter().map(String::as_str));
        // Where it will go: its file is made when it is first saved (see
        // `Editor::save`), so closing the editor unsaved leaves nothing.
        let path = crate::themes_dir::free_path(&dir, &name);
        let base = from.base();
        let copy = ThemeChoice { source: ThemeSource::File(path), name, palette: from.palette, base: Some(base) };
        self.open_theme_editor(ctx, &copy, true);
    }

    /// Asks before deleting the theme file `path`, as Delete asks about a
    /// file: to the trash, or for good only if its volume has none.
    pub(super) fn ask_delete_theme(&mut self, ctx: &egui::Context, path: std::path::PathBuf) {
        if let Some(d) = &self.theme_deletion {
            if d.path == path {
                return d.win.focus(ctx);
            }
        }
        let trash = xcmd_plugin_local::trash::available(&path);
        let win = self.new_window(ctx, "Delete theme".to_owned());
        self.theme_deletion = Some(ThemeDeletion { path, trash, win, focus: true, has_focus: false });
    }

    /// Draws the question before deleting a theme, if asked, and deletes it
    /// on yes.
    pub(super) fn show_theme_deletion(&mut self, ctx: &egui::Context, theme: &Theme) {
        let Some(d) = &mut self.theme_deletion else { return };
        let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
        let ThemeDeletion { path, trash, win, focus, has_focus } = d;
        let shown = win.show(ctx, &env, |ui, own_window| {
            // Escape cancels (inside the main window: while it has the keyboard).
            if (own_window || *has_focus) && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                return Some(false);
            }
            ui.spacing_mut().item_spacing = vec2(8.0, 0.0);
            let trash_name = crate::op_dlg::TRASH;
            let title = if *trash {
                format!("Move this theme to the {trash_name}?")
            } else {
                "Delete this theme permanently?".to_owned()
            };
            crate::dialog::heading(ui, theme, &title);
            crate::dialog::context_box(ui, theme, &path.display().to_string(), false);
            ui.add_space(10.0);
            let (note, color) = if *trash {
                (format!("You can restore it from the {trash_name}."), theme.muted)
            } else {
                ("It can't be restored.".to_owned(), theme.error)
            };
            ui.label(egui::RichText::new(note).size(12.5).color(color));
            ui.add_space(16.0);
            let go = if *trash {
                crate::dialog::Button::primary(crate::op_dlg::TO_TRASH)
            } else {
                crate::dialog::Button::danger("Delete")
            };
            let b = crate::dialog::footer(ui, theme, own_window, &[crate::dialog::Button::plain("Cancel"), go]);
            if std::mem::take(focus) {
                b[1].request_focus();
            }
            *has_focus = b.iter().any(|r| r.has_focus());
            if b[0].clicked() {
                Some(false)
            } else if b[1].clicked() {
                Some(true)
            } else {
                None
            }
        });
        let outcome = if shown.close_requested { Some(false) } else { shown.inner.flatten() };
        if let Some(yes) = outcome {
            let Some(d) = self.theme_deletion.take() else { return };
            if yes {
                self.delete_theme(ctx, &d.path, !d.trash);
            } else {
                self.announce("Cancelled");
            }
        }
    }

    /// Deletes the theme file `path` (asked already): to the trash, unless
    /// `permanent` or its volume has none. Its editor closes; if it was a
    /// chosen theme, the built-in one takes over (see `sync_custom_themes`).
    pub(super) fn delete_theme(&mut self, ctx: &egui::Context, path: &std::path::Path, permanent: bool) {
        let name = self.theme_name(path);
        let trash = !permanent && xcmd_plugin_local::trash::available(path);
        let result = if trash { xcmd_plugin_local::trash::move_to_trash(path) } else { std::fs::remove_file(path) };
        match result {
            Ok(()) => {
                if self.theme_editor.as_ref().is_some_and(|e| e.e.path == path) {
                    self.theme_editor = None;
                    self.cancel_theme_preview(ctx);
                }
                self.refresh_themes(ctx, true);
                self.toast(if trash {
                    format!("Moved theme {name} to the {}", xcmd_plugin_local::trash::NAME)
                } else {
                    format!("Deleted theme {name}")
                });
            }
            Err(e) => self.toast(format!("Cannot delete theme {name}: {e}")),
        }
    }

    /// The theme file `old` was renamed to the editor's file: where it is a
    /// chosen theme, the setting follows it.
    pub(super) fn theme_renamed(&mut self, old: &std::path::Path) {
        let Some(new) = self.theme_editor.as_ref().map(|e| e.e.path.clone()) else { return };
        let old_source = ThemeSource::File(old.to_owned());
        for dark in [true, false] {
            let (chosen, file) = if dark {
                (&mut self.dark_theme, &mut self.settings.dark_theme_file)
            } else {
                (&mut self.light_theme, &mut self.settings.light_theme_file)
            };
            if chosen.source == old_source {
                chosen.source = ThemeSource::File(new.clone());
                *file = new.file_name().map(std::path::PathBuf::from);
                self.settings.save();
            }
        }
        if let Some(preview) = &mut self.theme_preview {
            if preview.source == old_source {
                preview.source = ThemeSource::File(new);
            }
        }
    }

    /// A theme file's theme name, else its file name.
    pub(super) fn theme_name(&self, path: &std::path::Path) -> String {
        let source = ThemeSource::File(path.to_owned());
        self.custom_themes.iter().find(|c| c.source == source).map_or_else(
            || path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            |c| c.name.clone(),
        )
    }

    /// Copies theme files (dropped on Settings) into the themes folder,
    /// never over a file that is there: under a free name instead.
    pub(super) fn add_theme_files(&mut self, ctx: &egui::Context, paths: Vec<std::path::PathBuf>) {
        let dir = match crate::themes_dir::ensure() {
            Ok(dir) => dir,
            Err(e) => return self.toast(format!("Cannot make the themes folder: {e}")),
        };
        let mut added = 0;
        for path in paths {
            if path.parent() == Some(dir.as_path()) {
                continue;
            }
            let choice = match ThemeChoice::load(&path) {
                Ok(choice) => choice,
                Err(e) => {
                    self.toast(format!("Cannot add theme: {e}"));
                    continue;
                }
            };
            // Named after its theme, as the folder's files are.
            let target = crate::themes_dir::free_path(&dir, &choice.name);
            match std::fs::copy(&path, &target) {
                Ok(_) => added += 1,
                Err(e) => self.toast(format!("Cannot copy {}: {e}", path.display())),
            }
        }
        if added > 0 {
            self.refresh_themes(ctx, true);
            self.toast(format!("Added {}", crate::fmt::plural(added, "theme", "themes")));
        }
    }

    /// Opens the theme editor on `choice` (a theme file), or brings it to
    /// the front if it is already editing that file.
    /// `new`: it was just made (the window says "New theme").
    pub(super) fn open_theme_editor(&mut self, ctx: &egui::Context, choice: &ThemeChoice, new: bool) {
        let ThemeSource::File(path) = &choice.source else { return };
        if let Some(editor) = &self.theme_editor {
            if &editor.e.path == path {
                return editor.win.focus(ctx);
            }
        }
        // Not its kind: Based on in the editor can change that.
        let title = if new { "New theme" } else { "Edit theme" }.to_owned();
        let win = DialogWindow::new(ctx, u64::MAX - 1, title).resizable(crate::theme_editor::SIZE, crate::theme_editor::MIN_SIZE);
        self.theme_editor = ThemeEditor::new(win, choice, new);
    }

    /// Does what the theme editor asks.
    pub(super) fn editor_action(&mut self, ctx: &egui::Context, action: EditorAction) {
        match action {
            EditorAction::Preview(choice) => self.preview_theme(ctx, choice),
            // The folder's change shows the saved theme (and updates it
            // where it is chosen).
            EditorAction::Saved { renamed, first } => {
                // A chosen theme renamed with its file stays chosen.
                if let Some(old) = renamed {
                    self.theme_renamed(&old);
                }
                self.refresh_themes(ctx, true);
                // A new theme, saved: now it is a theme, and chosen.
                if first {
                    let path = self.theme_editor.as_ref().map(|e| ThemeSource::File(e.e.path.clone()));
                    if let Some(saved) = self.custom_themes.iter().find(|c| Some(&c.source) == path.as_ref()).cloned() {
                        self.select_theme(ctx, saved);
                    }
                }
            }
        }
    }

    /// Draws the theme editor, if open, and does what it asks.
    pub(super) fn show_theme_editor(&mut self, ctx: &egui::Context, theme: &Theme) {
        let Some(editor) = &mut self.theme_editor else { return };
        let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
        let (actions, close) = editor.show(ctx, &env);
        for action in actions {
            self.editor_action(ctx, action);
        }
        if close {
            self.theme_editor = None;
            self.cancel_theme_preview(ctx);
        } else if self.settings_win.is_none() {
            self.refresh_themes(ctx, false);
        }
    }
}
