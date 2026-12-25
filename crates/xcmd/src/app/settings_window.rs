//! The Settings window (Ctrl+,) and what is done in it.

use super::*;

impl XcmdApp {
    /// Opens the Settings window, or brings it to the front; at `section`
    /// if given (else where it was, or General).
    pub(super) fn open_settings(&mut self, ctx: &egui::Context, section: Option<Section>) {
        self.palette.close();
        self.status.close();
        match &mut self.settings_win {
            Some(w) => {
                if let Some(s) = section {
                    w.go_to(ctx, s);
                } else {
                    w.win.focus(ctx);
                }
            }
            None => {
                // The Columns setting starts with the active tab's columns.
                self.settings_columns = None;
                // Its own viewport id: there is only ever one.
                let min = crate::settings_dlg::MIN_SIZE;
                let size = self.settings.settings_size.map_or(crate::settings_dlg::SIZE, |[w, h]| vec2(w, h).max(min));
                let win = DialogWindow::new(ctx, u64::MAX, "Settings".to_owned()).resizable(size, min);
                self.settings_win = Some(SettingsWindow::new(win, section.unwrap_or(Section::General)));
            }
        }
        self.refresh_themes(ctx, true);
        self.read_own_commands();
        self.announce("Settings");
    }

    /// Opens the Settings window at the Columns setting, showing the plugin
    /// and column set of the panel on `side`.
    pub(super) fn open_column_settings(&mut self, ctx: &egui::Context, side: usize) {
        let (plugin, shown, layout) = (self.panel(side).plugin, self.shown_column_set(side), self.layout_at(side));
        self.open_settings(ctx, Some(Section::Panels));
        if plugin != UNKNOWN {
            self.settings_columns = Some((self.plugin_keys[plugin].clone(), shown));
            self.settings_layout = layout;
        }
    }

    /// Draws the Settings window, if open, and applies what was changed in it.
    pub(super) fn show_settings(&mut self, ctx: &egui::Context, theme: &Theme) {
        if self.settings_win.is_none() {
            return;
        }
        self.refresh_themes(ctx, false);
        // The packages the release offers: asked for once if not known.
        self.updater.want_catalog(ctx);
        let (packages, available, packages_note) = self.package_views();
        // The file systems xcmd starts itself (the archive plugins, Settings asks).
        let plugins = self.file_systems.clone().into_iter().map(|index| {
            let key = self.plugin_keys[index].clone();
            let host = self.hosts[index].as_ref();
            let off = index != LOCAL && self.plugin_disabled(&key);
            let status = match (host, &self.plugin_errors[index]) {
                _ if off => crate::settings_dlg::PluginStatus::Disabled,
                (_, Some(error)) => crate::settings_dlg::PluginStatus::Failed(error.clone()),
                (Some(_), None) => crate::settings_dlg::PluginStatus::Ready,
                (None, None) if self.starting_plugins.contains_key(&index) => crate::settings_dlg::PluginStatus::Starting,
                (None, None) => crate::settings_dlg::PluginStatus::NotInstalled("Not started yet".to_owned()),
            };
            PluginView {
                name: self.plugin_name(&key),
                icon: self.plugin_icon(&key),
                version: host.and_then(|h| h.info.version.clone()),
                read_only: host.is_some_and(|h| !h.info.ops.iter().any(|o| crate::containers::changes(o))),
                status,
                switch: (index != LOCAL).then(|| key.clone()),
                restart: Some(key),
            }
        }).collect();
        // The Columns setting: one plugin's columns, in one of its sets.
        let (key, set) = self.settings_columns_target();
        let layout = self.settings_columns_layout();
        let sets = self.settings.columns.get(&key);
        let declared = self.declared_layout_columns(&key, layout.as_deref());
        let columns = ColumnsView {
            plugins: self.column_plugins(),
            layouts: self.declared_layouts(&key),
            columns: declared.map(|declared| {
                let prefs = sets.map(|sets| sets.prefs_at(set.as_deref(), layout.as_deref()).clone()).unwrap_or_default();
                Columns::with_prefs(declared, &prefs)
                    .defs
                    .into_iter()
                    .map(|d| {
                        let label = if d.label.is_empty() { d.key.clone() } else { d.label.clone() };
                        let hideable = can_hide(&d);
                        (d.key, label, d.visible, hideable)
                    })
                    .collect()
            }),
            customized: sets.is_some_and(|sets| !sets.prefs_at(set.as_deref(), layout.as_deref()).is_empty()),
            layout,
            sets: sets.map_or_else(Vec::new, |sets| sets.names().into_iter().map(str::to_owned).collect()),
            plugin: key,
            set,
        };
        let view = SettingsView {
            theme_mode: self.settings.theme,
            more_contrast: self.settings.more_contrast,
            dark_theme: &self.dark_theme,
            light_theme: &self.light_theme,
            custom_themes: &self.custom_themes,
            theme_error: self.theme_error.as_deref(),
            theme_file_errors: &self.themes_dir.errors,
            system_dark: ctx.system_theme().unwrap_or_else(|| ctx.options(|o| o.fallback_theme)) == egui::Theme::Dark,
            font_families: &self.fonts.families,
            monospace_fonts: &self.fonts.monospace,
            file_font: &self.file_font,
            preview_font: self.font_preview.as_ref().map(|(_, f)| egui::FontId::new(self.settings.file_font_size, f.family.clone())),
            file_font_family: &self.settings.file_font_family,
            file_font_size: self.settings.file_font_size,
            font_error: self.font_error.as_deref(),
            show_hidden: self.show_hidden,
            show_terminal: self.settings.show_terminal,
            interactive_terminal: self.settings.interactive_terminal,
            auto_restart_updates: self.settings.auto_restart_updates,
            disabled_plugins: &self.settings.disabled_plugins,
            zoom: ctx.zoom_factor(),
            config_file: crate::settings::config_file(),
            editor: &self.settings.editor,
            plugins,
            packages,
            available,
            packages_note,
            saved_passwords: xcmd_core::secrets::store_dir().map(|dir| crate::settings_dlg::SavedPasswordsView {
                state: xcmd_core::secrets::state(&dir),
                unlocked: self.secrets_unlocked(),
            }),
            columns,
            update: &self.updater,
            keymap: &self.keymap,
            custom_keys: !self.settings.keys.is_empty(),
            own_commands: &self.own_commands.list,
        };
        let Some(w) = &mut self.settings_win else { return };
        let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
        let (actions, close) = w.show(ctx, &env, &view);
        for a in actions {
            match a {
                SettingsAction::Run(cmd) => self.run(ctx, cmd),
                SettingsAction::OwnCommands(action) => self.own_commands_action(ctx, action),
                SettingsAction::SetKeys(cmd, keys) => {
                    crate::keymap::set_keys(&mut self.settings.keys, cmd, &keys);
                    self.free_own_keys(keys);
                    self.keys_changed();
                }
                SettingsAction::ResetAllKeys => {
                    self.settings.keys.clear();
                    self.free_own_keys(Keymap::default().command_keys());
                    self.keys_changed();
                }
                SettingsAction::SelectTheme(choice) => self.select_theme(ctx, choice),
                SettingsAction::SetMoreContrast(on) => self.set_more_contrast(ctx, on),
                SettingsAction::DeleteTheme(path) => self.ask_delete_theme(ctx, path),
                SettingsAction::NewTheme => {
                    // From the theme the app shows now; Based on in the
                    // editor makes it light or dark.
                    let from = if self.theme.dark { self.dark_theme.clone() } else { self.light_theme.clone() };
                    self.copy_theme(ctx, from);
                }
                SettingsAction::EditTheme(choice) => self.open_theme_editor(ctx, &choice, false),
                SettingsAction::ShowThemesFolder => match crate::themes_dir::ensure() {
                    Ok(dir) => self.show_local(ctx, &dir, None),
                    Err(e) => self.toast(format!("Cannot make the themes folder: {e}")),
                },
                SettingsAction::SetPluginEnabled(key, on) => self.set_plugin_enabled(&key, on),
                SettingsAction::InstallPlugin(id) => self.install_plugin(ctx, &id),
                SettingsAction::RemovePlugin(id) => self.remove_plugin(&id),
                SettingsAction::SavedPasswords(action) => {
                    use crate::settings_dlg::SavedPasswordsAction as A;
                    use super::secrets::MasterKind;
                    match action {
                        A::Change => self.open_master_dialog(MasterKind::Change),
                        A::Forget => self.open_master_dialog(MasterKind::Forget),
                        A::TurnOn => self.open_master_dialog(MasterKind::Create),
                        A::Lock => self.lock_secrets(),
                    }
                }
                SettingsAction::RestartPlugin(key) => {
                    if let Some(plugin) = self.plugin_keys.iter().position(|k| *k == key) {
                        self.restart_plugin(plugin);
                    }
                }
                SettingsAction::ShowFile(path) => {
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
                    if let Some(dir) = path.parent() {
                        self.show_local(ctx, dir, name);
                    }
                }
                SettingsAction::AddThemeFiles(paths) => self.add_theme_files(ctx, paths),
                SettingsAction::SetFileFont(family, size) => self.set_file_font(ctx, family, size),
                SettingsAction::PreviewFont(family) => {
                    self.font_preview = family.filter(|f| *f != self.settings.file_font_family).and_then(|f| {
                        let font = self.fonts.preview_font(ctx, &f, self.settings.file_font_size).ok()?;
                        Some((f, font))
                    });
                }
                SettingsAction::SetZoom(zoom) => {
                    ctx.set_zoom_factor(zoom.clamp(crate::settings::MIN_ZOOM, crate::settings::MAX_ZOOM));
                }
                SettingsAction::Columns(action) => self.settings_columns_action(ctx, action),
                SettingsAction::SetEditor(editor) => {
                    self.settings.editor = editor;
                    self.mark_settings_dirty();
                }
                SettingsAction::SetInteractiveTerminal(interactive) => {
                    self.settings.interactive_terminal = interactive;
                    self.settings.save();
                    self.terminal_panel = None;
                    for terminal in self.plugin_terminals.values_mut() { terminal.desired = None; }
                    if let Some(terminal) = self.active_terminal() {
                        terminal.capture.keyboard = false;
                        terminal.capture.mouse = false;
                    }
                }
                SettingsAction::UpdateChannel(channel) => self.updater.select(channel, ctx),
                SettingsAction::UpdateCheck => self.updater.start_check(ctx),
                SettingsAction::CopyVersion => {
                    ctx.copy_text(crate::settings_dlg::version_info(self.updater.channel_label()));
                    self.toast("Version info copied");
                }
                SettingsAction::UpdateCancel => self.cancel_task(TaskId::Update),
                SettingsAction::UpdateReplaceUnknown(replace) => self.updater.replace_unknown = replace,
            }
        }
        if close {
            if let Some(size) = self.settings_win.as_ref().and_then(|w| w.win.inner_size(ctx)) {
                self.settings.settings_size = Some([size.x, size.y]);
                self.mark_settings_dirty();
            }
            self.settings_win = None;
        }
    }

    /// The user's keys changed (in Settings → Keyboard): the keymap
    /// follows, and they are saved.
    pub(super) fn keys_changed(&mut self) {
        self.rebuild_keymap();
        self.settings.save();
    }
}
