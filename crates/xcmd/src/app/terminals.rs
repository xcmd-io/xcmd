//! The terminal under the panels and in windows: which one a tab has, its
//! command line, and running commands in it.

use super::*;

impl XcmdApp {
    pub(super) fn local_terminal_enabled(&self) -> bool {
        self.panel(self.active).plugin == LOCAL && self.plugin_is_local() && !self.panel(self.active).listing.path.is_empty()
    }

    pub(super) fn plugin_terminal_key(&self) -> Option<(usize, String)> {
        let p = self.panel(self.active);
        if !self.hosts[p.plugin].as_ref()?.info.supports(op::SHELL) { return None; }
        let (path, key) = self.terminal_contexts.get(&p.uid)?;
        (path == &p.listing.path).then(|| key.clone()).flatten().map(|key| (p.plugin, key))
    }

    pub(super) fn terminal_enabled(&self) -> bool {
        self.local_terminal_enabled() || self.plugin_terminal_key().is_some()
    }

    pub(super) fn active_terminal(&mut self) -> Option<&mut crate::terminal::LocalTerminal> {
        if self.local_terminal_enabled() { self.terminal.as_mut() }
        else { let key = self.plugin_terminal_key()?; self.plugin_terminals.get_mut(&key) }
    }

    pub(super) fn update_terminal(&mut self, ctx: &egui::Context) {
        self.update_local_terminal(ctx);
        let key = self.plugin_terminal_key();
        if let Some(key) = &key {
            let path = self.panel(self.active).listing.path.clone();
            if !self.plugin_terminals.contains_key(key) && !self.plugin_terminal_errors.contains_key(key)
                && ((self.settings.interactive_terminal && self.settings.show_terminal) || self.terminal_expanded)
            {
                let host = self.hosts[key.0].as_ref().expect("selected plugin shell host").clone();
                match crate::terminal::LocalTerminal::spawn_plugin(host, &path, ctx.clone()) {
                    Ok(terminal) => { self.plugin_terminals.insert(key.clone(), terminal); }
                    Err(error) => {
                        self.plugin_terminal_errors.insert(key.clone(), error.clone());
                        self.toast(error);
                    }
                }
            }
            if self.settings.interactive_terminal {
                if let Some(terminal) = self.plugin_terminals.get_mut(key) {
                    if terminal.desired.as_deref() != Some(&path) && !terminal.has_buffered_command() {
                        terminal.desired = Some(path.clone());
                        terminal.pending = Some(path);
                    }
                }
            }
        }
        let mut changed = None;
        let mut errors = Vec::new();
        let mut completed = Vec::new();
        for (terminal_key, terminal) in &mut self.plugin_terminals {
            let path = terminal.poll();
            if Some(terminal_key) == key.as_ref() {
                if self.settings.interactive_terminal || self.terminal_expanded {
                    changed = path.filter(|_| terminal.pending.is_none() && !terminal.buffered_command_active());
                }
            }
            if Some(terminal_key) == key.as_ref() || terminal.has_buffered_command() {
                if let Err(error) = terminal.sync() {
                    terminal.pending = None;
                    let suffix = if terminal.cancel_buffered_command() { "; command was not run" } else { "" };
                    errors.push(format!("{error}{suffix}"));
                }
            }
            if let Err(error) = terminal.run_buffered_command() { errors.push(error); }
            if let Err(error) = terminal.flush_panel_input() { errors.push(error); }
            if let Some(done) = terminal.take_buffered_completion() { completed.push((terminal_key.0, done)); }
            if let Some(error) = terminal.error.take() { errors.push(error); }
        }
        if let Some(path) = changed {
            if self.panel(self.active).listing.path != path { self.navigate(self.active, path, None); }
        }
        for (plugin, done) in completed { self.buffered_command_completed(plugin, done); }
        for error in errors { self.toast(error); }
    }

    pub(super) fn buffered_command_completed(&mut self, plugin: usize, (tab, original, path): (u64, String, String)) {
        for side in 0..2 {
            let panel = self.panel(side);
            if panel.uid == tab && panel.plugin == plugin && panel.listing.path == original && path != original {
                self.navigate(side, path, None);
                break;
            }
        }
    }

    pub(super) fn update_local_terminal(&mut self, ctx: &egui::Context) {
        let enabled = self.local_terminal_enabled();
        if !enabled {
            if !self.terminal_enabled() { self.terminal_focus = false; }
            self.terminal_panel = None;
        }
        if enabled && self.terminal.is_none() && self.terminal_start_error.is_none()
            && ((self.settings.interactive_terminal && self.settings.show_terminal) || self.terminal_expanded)
        {
            let path = self.panel(self.active).listing.path.clone();
            match crate::terminal::LocalTerminal::spawn(&path, ctx.clone()) {
                Ok(terminal) => self.terminal = Some(terminal),
                Err(error) => {
                    self.terminal_start_error = Some(error.clone());
                    self.toast(error);
                }
            }
        }
        let current = enabled.then(|| (self.panel(self.active).uid, self.panel(self.active).listing.path.clone()));
        // A folder that isn't there (compare mode shows where it would be):
        // the shell can't go there, and stays where it is.
        let missing = self.panel(self.active).listing.missing;
        if current != self.terminal_panel && !missing {
            self.terminal_panel = current.clone();
            if let (true, Some((_, path)), Some(terminal)) = (self.settings.interactive_terminal, &current, &mut self.terminal) {
                if !terminal.has_buffered_command() { terminal.pending = Some(path.clone()); }
            }
        }
        let Some(terminal) = &mut self.terminal else { return };
        let changed = terminal.poll();
        let path = changed.filter(|_| enabled && terminal.pending.is_none() && !terminal.buffered_command_active()
            && (self.settings.interactive_terminal || self.terminal_expanded));
        if enabled || terminal.has_buffered_command() {
            if let Err(error) = terminal.sync() {
                terminal.pending = None;
                let suffix = if terminal.cancel_buffered_command() { "; command was not run" } else { "" };
                terminal.error = Some(format!("{error}{suffix}"));
            }
        }
        if let Err(error) = terminal.run_buffered_command() { terminal.error = Some(error); }
        if let Err(error) = terminal.flush_panel_input() {
            match &mut terminal.error {
                Some(existing) => existing.push_str(&format!("; {error}")),
                None => terminal.error = Some(error),
            }
        }
        let completed = terminal.take_buffered_completion();
        let error = terminal.error.take();
        if let Some(path) = path {
            if self.panel(self.active).listing.path != path && !missing {
                self.terminal_panel = Some((self.panel(self.active).uid, path.clone()));
                self.navigate(self.active, path, None);
            }
        }
        if let Some(done) = completed { self.buffered_command_completed(LOCAL, done); }
        if let Some(error) = error {
            self.toast(error);
        }
    }

    pub(super) fn submit_terminal_command(&mut self, ctx: &egui::Context) {
        if self.terminal_command.trim().is_empty() { return; }
        if self.panel(self.active).listing.missing {
            self.toast("Cannot run a command in a missing folder");
            return;
        }
        let panel = self.panel(self.active);
        let path = panel.listing.path.clone();
        let tab = panel.uid;
        let result = if self.local_terminal_enabled() {
            if self.terminal.is_none() {
                match crate::terminal::LocalTerminal::spawn(&path, ctx.clone()) {
                    Ok(terminal) => {
                        self.terminal = Some(terminal);
                        self.terminal_start_error = None;
                    }
                    Err(error) => {
                        self.toast(error);
                        return;
                    }
                }
            }
            self.terminal.as_mut().expect("started local terminal").queue_command(path, tab, self.terminal_command.clone())
        } else if let Some(key) = self.plugin_terminal_key() {
            if !self.plugin_terminals.contains_key(&key) {
                let host = self.hosts[key.0].as_ref().expect("selected plugin shell host").clone();
                match crate::terminal::LocalTerminal::spawn_plugin(host, &path, ctx.clone()) {
                    Ok(terminal) => {
                        self.plugin_terminals.insert(key.clone(), terminal);
                        self.plugin_terminal_errors.remove(&key);
                    }
                    Err(error) => {
                        self.toast(error);
                        return;
                    }
                }
            }
            self.plugin_terminals.get_mut(&key).expect("started plugin terminal")
                .queue_command(path, tab, self.terminal_command.clone())
        } else {
            Err("Terminal unavailable for this location".into())
        };
        match result {
            Ok(()) => {
                self.terminal_command.clear();
                ctx.request_repaint();
            }
            Err(error) => self.toast(error),
        }
    }

    pub(super) fn show_terminal_command_line(&mut self, ui: &mut egui::Ui, theme: &Theme) -> Option<TerminalAction> {
        let height = crate::terminal::line_height(ui);
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        let painter = ui.painter();
        crate::panel::outline(painter, rect, None, theme.panel,
            Stroke::new(1.0, if self.terminal_focus { theme.border_active } else { theme.border }));
        let path = self.panel(self.active).display_path();
        let font = egui::FontId::monospace(14.0);
        let width = ui.fonts_mut(|f| f.layout_no_wrap(path.clone(), font.clone(), theme.muted).size().x);
        let path_width = (width + 20.0).min((rect.width() * 0.45).max(1.0));
        let path_rect = Rect::from_min_max(rect.min + vec2(1.0, 1.0), pos2(rect.left() + path_width, rect.bottom() - 1.0));
        let round = crate::panel::PANEL_ROUND - 1.0;
        painter.rect_filled(path_rect, egui::epaint::CornerRadiusF32 { nw: round, ne: 0.0, sw: round, se: 0.0 }, theme.bg);
        let galley = crate::panel::elide_start(ui, &path, font.clone(), theme.muted, (path_width - 16.0).max(0.0));
        let cut = galley.elided || galley.text() != path;
        painter.galley(pos2(path_rect.left() + 8.0, rect.center().y - galley.size().y / 2.0), galley, theme.muted);
        let path_response = ui.interact(path_rect, ui.make_persistent_id("terminal-command-path"), Sense::hover());
        if cut {
            path_response.on_hover_text(path);
        }
        let right = (rect.right() - TERMINAL_BUTTON - 12.0).max(path_rect.right());
        let input_rect = Rect::from_min_max(pos2(path_rect.right() + 4.0, rect.top() + 3.0), pos2(right.max(path_rect.right() + 4.0), rect.bottom() - 3.0));
        let id = egui::Id::unique("terminal-command-input");
        let enabled = self.terminal_enabled() && !self.panel(self.active).listing.missing;
        if self.terminal_focus && enabled { ui.memory_mut(|m| m.request_focus(id)); }
        let response = ui.put(input_rect, egui::TextEdit::singleline(&mut self.terminal_command)
            .id(id).font(font).text_color(theme.text).align(egui::Align2::LEFT_CENTER).frame(egui::Frame::NONE).interactive(enabled)
            .hint_text(if enabled { "" } else { "Terminal unavailable for this location" }));
        if response.clicked() { self.terminal_focus = true; }
        if !self.terminal_focus && response.has_focus() { ui.memory_mut(|m| m.surrender_focus(id)); }
        if response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            self.terminal_focus = enabled;
            self.submit_terminal_command(ui.ctx());
            if enabled { response.request_focus(); }
        }
        terminal_buttons(ui, rect, &[TerminalAction::Close], (false, false), theme)
    }

    /// Draws the terminal `lines` rows high (None: filling the space), with
    /// its buttons. Returns what a button asks for.
    /// `grow`: show at least this many rows, for a command that doesn't fit
    /// (the shell's size stays as `lines` makes it).
    pub(super) fn show_terminal(&mut self, ui: &mut egui::Ui, lines: Option<u16>, grow: u16, theme: &Theme, attached: Option<(f32, f32)>) -> Option<TerminalAction> {
        if !self.settings.interactive_terminal && lines.is_some() && !self.terminal_expanded {
            return self.show_terminal_command_line(ui, theme);
        }
        let enabled = self.terminal_enabled();
        let focused = self.terminal_focus || self.active_terminal().is_some_and(|t| t.capture.keyboard);
        let mut frame = None;
        if enabled {
            if let Some(terminal) = self.active_terminal() {
                let response = terminal.show_lines(ui, lines, grow, focused, theme, TERMINAL_BUTTONS_W, attached);
                frame = Some(response.rect);
                if response.clicked() || response.drag_started_by(egui::PointerButton::Primary) {
                    self.terminal_focus = true;
                }
                if self.terminal_focus {
                    response.request_focus();
                    ui.ctx().memory_mut(|m| m.set_focus_lock_filter(
                        response.id,
                        egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true },
                    ));
                }
            }
        }
        let frame = match frame {
            Some(rect) => rect,
            None => {
                let start_error = if self.local_terminal_enabled() { self.terminal_start_error.as_ref() }
                    else { self.plugin_terminal_key().and_then(|key| self.plugin_terminal_errors.get(&key)) };
                let text = if !enabled {
                    "Terminal unavailable for this location"
                } else {
                    start_error.map(String::as_str).unwrap_or("Starting terminal…")
                };
                crate::terminal::show_message_lines(ui, lines, text, theme, attached)
            }
        };
        // Pop out only a shell (not a message).
        let buttons: &[TerminalAction] =
            if enabled && self.active_terminal().is_some() {
                &[TerminalAction::Close, TerminalAction::PopOut, TerminalAction::CaptureKeyboard, TerminalAction::CaptureMouse]
            } else { &[TerminalAction::Close] };
        let capture = self.active_terminal().map_or((false, false), |t| (t.capture.mouse, t.capture.keyboard));
        terminal_buttons(ui, frame, buttons, capture, theme)
    }

    /// Pops the terminal out into a window of its own, or closes it (hides
    /// it; the shell goes on).
    pub(super) fn terminal_action(&mut self, ctx: &egui::Context, action: TerminalAction) {
        match action {
            TerminalAction::CaptureMouse => {
                if let Some(terminal) = self.active_terminal() {
                    terminal.capture.mouse = !terminal.capture.mouse;
                }
            }
            TerminalAction::CaptureKeyboard => {
                if let Some(terminal) = self.active_terminal() {
                    terminal.capture.keyboard = !terminal.capture.keyboard;
                    self.terminal_focus = terminal.capture.keyboard;
                }
            }
            TerminalAction::PopOut => {
                // Its shell goes with it, and stops following the panels.
                let taken = if self.local_terminal_enabled() {
                    self.terminal_panel = None;
                    self.terminal.take().map(|t| (t, None))
                } else {
                    self.plugin_terminal_key()
                        .and_then(|key| self.plugin_terminals.remove(&key).map(|t| (t, Some(key.0))))
                };
                let Some((shell, plugin)) = taken else { return };
                let title = match shell.cwd.as_deref() {
                    Some(dir) => format!("Terminal — {dir}"),
                    None => "Terminal".to_owned(),
                };
                self.next_terminal_window += 1;
                let win = DialogWindow::new(ctx, u64::MAX - 1000 - self.next_terminal_window, title)
                    .resizable(vec2(900.0, 520.0), vec2(360.0, 160.0))
                    .standalone();
                self.terminal_windows.push(TerminalWindow { win, shell, plugin });
                // Below the panels it is gone; Ctrl+` brings a new one.
                self.terminal_expanded = false;
                self.terminal_focus = false;
                if self.settings.show_terminal {
                    self.settings.show_terminal = false;
                    self.settings.save();
                }
            }
            TerminalAction::Close => {
                self.terminal_expanded = false;
                self.terminal_focus = false;
                if self.settings.show_terminal {
                    self.settings.show_terminal = false;
                    self.settings.save();
                }
            }
        }
    }

    /// The popped-out terminals' windows. Each has its own shell: it gets
    /// the window's keys while that is the focused window, and closing the
    /// window ends it.
    pub(super) fn show_terminal_windows(&mut self, ctx: &egui::Context, theme: &Theme) {
        if self.terminal_windows.is_empty() {
            return;
        }
        let icon = self.icon.clone();
        let env = WindowEnv { theme, icon: &icon, main_window: self.main_window };
        let mut errors = Vec::new();
        let mut windows = std::mem::take(&mut self.terminal_windows);
        windows.retain_mut(|w| {
            let _ = w.shell.poll(); // its output; it no longer follows a folder
            errors.extend(w.shell.error.take());
            let shell = &mut w.shell;
            let shown = w.win.show(ctx, &env, |ui, _| {
                egui::Frame::NONE.fill(theme.bg).inner_margin(Margin::same(4)).show(ui, |ui| {
                    let focused = ui.ctx().input(|i| i.viewport().focused).unwrap_or(false);
                    shell.capture.shortcut(ui.ctx());
                    if focused {
                        let events = crate::terminal::take_keyboard(ui.ctx());
                        if !events.is_empty() {
                            if let Err(error) = shell.input(&events) {
                                errors.push(error);
                            }
                        }
                    }
                    let response = shell.show_lines(ui, None, 1, focused, theme, 2.0 * TERMINAL_BUTTON + 12.0, None);
                    match terminal_buttons(ui, response.rect,
                        &[TerminalAction::CaptureKeyboard, TerminalAction::CaptureMouse],
                        (shell.capture.mouse, shell.capture.keyboard), theme)
                    {
                        Some(TerminalAction::CaptureMouse) => shell.capture.mouse = !shell.capture.mouse,
                        Some(TerminalAction::CaptureKeyboard) => shell.capture.keyboard = !shell.capture.keyboard,
                        _ => {}
                    }
                });
            });
            !shown.close_requested
        });
        windows.append(&mut self.terminal_windows);
        self.terminal_windows = windows;
        for error in errors {
            self.toast(error);
        }
    }
}
