//! The keyboard: keys in the panels (through the `Keymap`) and the
//! fields over them, and typing that starts a quick search.

use super::*;

impl XcmdApp {
    pub(super) fn handle_keys(&mut self, ctx: &egui::Context) {
        if self.settings.show_terminal && self.terminal_enabled()
            && (self.settings.interactive_terminal || self.terminal_expanded)
        {
            let mut captured = false;
            let mut released = false;
            let mut error = None;
            if let Some(terminal) = self.active_terminal() {
                let was_captured = terminal.capture.keyboard;
                terminal.capture.shortcut(ctx);
                captured = terminal.capture.keyboard;
                released = was_captured && !captured;
                if captured {
                    let events = crate::terminal::take_keyboard(ctx);
                    if !events.is_empty() {
                        error = terminal.input(&events).err();
                    }
                }
            }
            if released {
                self.terminal_focus = false;
            }
            if let Some(error) = error {
                self.toast(error);
            }
            if captured {
                self.terminal_focus = true;
                return;
            }
        }
        // Asked every frame, so it knows when the keys go down again. On
        // Linux the paste keys are seen as egui's Paste event: file managers
        // (and xcmd) put the paths as text too.
        let polled = crate::os_drag::paste_pressed();
        let typed = cfg!(all(unix, not(target_os = "macos")))
            && ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Paste(_))));
        let paste_keys = (polled || typed) && ctx.input(|i| i.focused);
        if self.overlay_open() {
            return;
        }
        if crate::tabs::dragging(ctx) {
            if ctx.input(|i| i.key_pressed(Key::Escape)) {
                crate::tabs::cancel_drag(ctx);
            }
            return;
        }
        // Esc while items are dragged: the drag stops and nothing is
        // dropped when the button goes up. (Once a drag has left the window
        // for another program, the system's drag takes Esc itself.)
        if crate::panel::dragged(ctx).is_some() && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            egui::DragAndDrop::clear_payload(ctx);
            self.announce("Drag cancelled");
        }
        // Esc while a column header is moved or resized: back as it was.
        let column_drag = (0..2).any(|side| self.panel(side).column_dragging());
        if column_drag && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            for side in 0..2 {
                if let Some(PanelAction::ResizeColumn { key, width }) = self.panel_mut(side).cancel_column_drag() {
                    self.edit_columns(side, |p, d| p.set_width(d, &key, width));
                }
            }
            self.announce("Cancelled");
        }
        let terminal_shortcuts = ctx.input_mut(|input| {
            let mut shortcuts = Vec::new();
            input.events.retain(|event| {
                let egui::Event::Key { key, pressed: true, repeat, modifiers, .. } = event else { return true };
                match self.keymap.action(*key, *modifiers) {
                    Some(KeyAction::Run(cmd @ (CommandId::ToggleTerminal | CommandId::ExpandTerminal))) => {
                        // Held down, expanding repeats; showing doesn't.
                        if cmd == CommandId::ExpandTerminal || !repeat {
                            shortcuts.push(cmd);
                        }
                        false
                    }
                    _ => true,
                }
            });
            shortcuts
        });
        for cmd in terminal_shortcuts {
            if cmd == CommandId::ExpandTerminal {
                self.run(ctx, CommandId::ExpandTerminal);
            } else if self.terminal_expanded {
                self.terminal_expanded = false;
                self.terminal_focus = false;
                if self.settings.show_terminal {
                    self.run(ctx, CommandId::ToggleTerminal);
                }
            } else if self.settings.show_terminal && !self.terminal_focus && self.terminal_enabled() {
                // Shown but without the keyboard: Ctrl+` gives it the
                // keyboard; pressed again there, it hides the terminal.
                self.terminal_focus = true;
            } else {
                self.run(ctx, CommandId::ToggleTerminal);
            }
        }
        let mut panel_paste = false;
        if self.terminal_focus || (!self.viewer_focus && self.diff.is_none()) {
            let shortcuts = ctx.input(|input| input.events.iter().filter_map(|event| match event {
                egui::Event::Key { key: Key::Enter, pressed: true, modifiers, .. }
                    if modifiers.ctrl && !modifiers.alt && !modifiers.mac_cmd => Some(modifiers.shift),
                _ => None,
            }).collect::<Vec<_>>());
            if !shortcuts.is_empty() {
                let panel = self.panel(self.active);
                let name = match panel.item(panel.cursor) {
                    Some(Item::Row(row)) => Some(row.entry.name.clone()),
                    _ => None,
                };
                let can_insert = self.terminal_enabled() && !panel.listing.missing;
                let archived = name.as_ref().is_some_and(|name| self.found_in_archive(self.active, name));
                let replacements: Vec<_> = shortcuts.iter().map(|full| {
                    name.as_ref().filter(|_| can_insert && !(*full && archived)).map(|name| {
                        if *full { panel.child_path(name) } else { path::file_name(name, &panel.sep) }
                    })
                }).collect();
                if name.is_none() {
                    self.toast("Select a file or folder to insert into the terminal");
                } else if !can_insert {
                    self.toast("Terminal unavailable for this location");
                } else if archived && shortcuts.contains(&true) {
                    self.toast("Items inside archives do not have a shell path");
                }
                if replacements.iter().any(Option::is_some) {
                    if !self.settings.show_terminal {
                        self.run(ctx, CommandId::ToggleTerminal);
                    }
                    self.terminal_focus = true;
                    if self.settings.interactive_terminal || self.terminal_expanded {
                        self.update_terminal(ctx);
                        if self.active_terminal().is_none() {
                            let error = self.terminal_start_error.clone().or_else(|| {
                                self.plugin_terminal_key().and_then(|key| self.plugin_terminal_errors.get(&key).cloned())
                            });
                            self.toast(error.unwrap_or_else(|| "Terminal unavailable for this location".into()));
                        }
                    }
                }
                let mut replacements = replacements.into_iter();
                ctx.input_mut(|input| {
                    input.events = std::mem::take(&mut input.events).into_iter().filter_map(|event| match &event {
                        egui::Event::Key { key: Key::Enter, pressed: true, modifiers, .. }
                            if modifiers.ctrl && !modifiers.alt && !modifiers.mac_cmd => {
                                replacements.next().flatten().map(|text| {
                                    panel_paste = true;
                                    egui::Event::Paste(text)
                                })
                            }
                        _ => Some(event),
                    }).collect();
                });
            }
        }
        // Typing while the terminal is shown goes into the terminal rather
        // than starting a quick search; from the first character typed on,
        // the terminal has the keyboard. (+ - * and Space keep their jobs
        // in the list, and an open search box keeps its typing.)
        let mut typed_from = 0;
        if self.settings.show_terminal && !self.terminal_expanded && !self.terminal_focus && !self.viewer_focus
            && self.panel(self.active).search.is_none() && self.terminal_enabled()
            && (!self.settings.interactive_terminal || self.active_terminal().is_some())
        {
            let after_alt_key = self.after_alt_key;
            if let Some(at) = ctx.input(|i| first_typed(&self.keymap, &i.events, i.modifiers, after_alt_key)) {
                self.terminal_focus = true;
                self.after_alt_key = false;
                typed_from = at;
            }
        }
        if self.terminal_focus && self.terminal_enabled() {
            if !self.settings.interactive_terminal && !self.terminal_expanded {
                if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                    self.terminal_focus = false;
                    ctx.memory_mut(|m| m.surrender_focus(egui::Id::unique("terminal-command-input")));
                }
                return;
            }
            let events = ctx.input_mut(|input| {
                let mut events = Vec::new();
                let mut index = 0;
                input.events.retain(|event| {
                    index += 1;
                    if index > typed_from && matches!(event, egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Copy
                        | egui::Event::Cut | egui::Event::Key { .. })
                    {
                        events.push(event.clone());
                        false
                    } else {
                        true
                    }
                });
                events
            });
            // Esc goes to the shell (it clears the line being typed), and in
            // the terminal below the panels it also gives the keyboard back
            // to the list. A full-screen program (vim, less…) keeps the
            // keyboard: Esc is its own key there. The expanded terminal,
            // with no list to go to, keeps it too.
            let escape = events.iter().any(|e| matches!(e,
                egui::Event::Key { key: Key::Escape, pressed: true, modifiers, .. } if modifiers.is_none()));
            let expanded = self.terminal_expanded;
            if let Some(terminal) = self.active_terminal() {
                let full_screen = terminal.full_screen();
                let result = if panel_paste { terminal.input_from_panel(&events) } else { terminal.input(&events) };
                if let Err(error) = result {
                    self.toast(error);
                }
                if escape && !expanded && !full_screen {
                    self.terminal_focus = false;
                }
            } else if escape && !expanded {
                self.terminal_focus = false;
            }
            return;
        }
        if self.terminal_expanded {
            return;
        }
        // The quick view has the keyboard: its keys are its own, and typing
        // doesn't start a search in the list. Other keys (Ctrl+P…) go on
        // as usual.
        // Files compared in the panels: the keys are the comparison's, and
        // those of commands that need no list; the lists get none.
        if self.diff.is_some() {
            return self.diff_keys(ctx);
        }
        if self.viewer_focus && self.pane.is_none() {
            self.viewer_focus = false;
        }
        if self.viewer_focus {
            let mut actions = Vec::new();
            if let Some(pane) = &mut self.pane {
                // Ctrl+C copies the viewer's selection, not files; text
                // typed goes to its search field, if open. (Handled outside
                // egui's lock on the input: a key may copy, which takes it.)
                let events = ctx.input(|i| i.events.clone());
                let used: Vec<bool> = events
                    .iter()
                    .map(|e| {
                        let used = match &mut pane.grid {
                            Some(grid) => grid.input(ctx, e, false),
                            None => pane.viewer.input(e, false),
                        };
                        match used {
                            Some(a) => {
                                actions.extend(a);
                                true
                            }
                            None => matches!(e, egui::Event::Text(_) | egui::Event::Paste(_)),
                        }
                    })
                    .collect();
                crate::grid::take_events(ctx, &events, &used);
            }
            for a in actions {
                self.mouse_mode = false;
                self.pane_action(ctx, a);
            }
        }
        // Take our keys out of this frame's input, in the order they were
        // pressed, so e.g. "Down, Down, Enter" typed quickly is not reordered.
        // Keys we don't handle (zoom, text…) stay for egui.
        // Each event with what it means to the list and to the search box.
        // Which of the two applies is decided one event at a time, as the
        // box opens and closes along the way.
        let mut inputs = Vec::new();
        let mut boxed = self.panel(self.active).search.is_some();
        // Ctrl+V with files on the clipboard pastes them (a paste of text goes
        // to the search box as before).
        let paste_files = paste_keys && !boxed && crate::os_drag::clipboard_files().is_some();
        if paste_files {
            ctx.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Paste(_))));
        }
        let mut after_alt_key = self.after_alt_key;
        let keymap = &self.keymap;
        ctx.input_mut(|i| {
            let held = i.modifiers;
            i.events.retain(|e| {
                // The text of an Alt shortcut (Windows sends "." after
                // Alt+.) neither opens nor goes into the search box. AltGr
                // (Ctrl+Alt) types characters as usual.
                match e {
                    egui::Event::Text(_) if after_alt_key => {
                        after_alt_key = false;
                        return false;
                    }
                    egui::Event::Key { pressed: true, modifiers: m, .. } => {
                        after_alt_key = m.alt && !m.command && event_action(keymap, e, held).is_some();
                    }
                    _ => {}
                }
                let (action, typed) = (event_action(keymap, e, held), box_input(e));
                // Ours: what acts in a list, any text (it may start a
                // search), and while a box takes typing what it uses. Other
                // keys (zoom…) stay with egui.
                let text = match &typed {
                    Some(BoxInput::Text(t)) => {
                        boxed |= starts_search(t);
                        true
                    }
                    _ => false,
                };
                let for_box = boxed && !matches!(typed, None | Some(BoxInput::Other));
                if action.is_some() || text || for_box {
                    inputs.push((action, typed));
                    false
                } else {
                    true
                }
            })
        });
        self.after_alt_key = after_alt_key;
        if !inputs.is_empty() {
            self.mouse_mode = false;
        }
        for (action, typed) in inputs {
            self.cancel_moved_mounts();
            let a = self.active;
            let p = self.panel_mut(a);
            let boxed = p.search.is_some();
            // Editing the box's text, in either mode.
            let typed = match typed {
                Some(BoxInput::Text(t)) if boxed => {
                    p.type_text(&t);
                    continue;
                }
                Some(BoxInput::Backspace) if boxed => {
                    p.box_backspace();
                    continue;
                }
                Some(BoxInput::Edit(k, select)) if boxed => {
                    p.box_key(k, select);
                    continue;
                }
                Some(BoxInput::SelectAll) if boxed => {
                    p.box_select_all();
                    continue;
                }
                Some(BoxInput::CopyText) if boxed => {
                    if let Some(text) = p.box_copy() {
                        ctx.copy_text(text);
                    }
                    continue;
                }
                Some(BoxInput::CutText) if boxed => {
                    if let Some(text) = p.box_cut() {
                        ctx.copy_text(text);
                    }
                    continue;
                }
                other => other,
            };
            let action = if p.search.is_some() {
                let filtering = p.filtering();
                match typed {
                    // Searching: the next / previous match. Filtering: every
                    // item shown matches, so the cursor just moves.
                    Some(BoxInput::Prev) if filtering => {
                        p.move_cursor(Move::Up);
                        None
                    }
                    Some(BoxInput::Next) if filtering => {
                        p.move_cursor(Move::Down);
                        None
                    }
                    Some(BoxInput::Prev) => {
                        p.search_step(false);
                        None
                    }
                    Some(BoxInput::Next) => {
                        p.search_step(true);
                        None
                    }
                    Some(BoxInput::Toggle) => {
                        // And go on typing; filtering, on to the next item.
                        p.toggle_at_cursor(filtering);
                        None
                    }
                    // Filtering, Esc cancels the filter and Enter keeps it (the
                    // footer shows it; a second Enter opens the item).
                    Some(BoxInput::Escape) if filtering => {
                        p.clear_filter();
                        None
                    }
                    Some(BoxInput::Enter) if filtering => {
                        p.close_search();
                        None
                    }
                    Some(BoxInput::Escape) => {
                        p.close_search();
                        None
                    }
                    // One key per mode: Ctrl+F filters, Ctrl+S searches (the
                    // filter goes, the text stays). Already in that mode,
                    // nothing to do.
                    Some(BoxInput::Filter) => {
                        if !filtering {
                            p.toggle_filter_mode();
                        }
                        None
                    }
                    Some(BoxInput::Search) => {
                        if filtering {
                            p.toggle_filter_mode();
                        }
                        None
                    }
                    // Searching, Enter opens the item; any other key closes
                    // the box (keeping a filter) and acts on the item as usual.
                    Some(BoxInput::Enter | BoxInput::Other) => {
                        p.close_search();
                        action
                    }
                    _ => None,
                }
            } else {
                match typed {
                    Some(BoxInput::Text(t)) if starts_search(&t) => {
                        p.start_search(&t);
                        None
                    }
                    _ => action,
                }
            };
            let Some(action) = action else { continue };
            match action {
                KeyAction::Move(m) => self.panel_mut(a).move_cursor(m),
                KeyAction::ScrollColumns(dir) => self.panel_mut(a).scroll_columns(dir),
                KeyAction::Extend(m) => self.panel_mut(a).extend(m),
                KeyAction::Toggle(advance) => {
                    let p = self.panel_mut(a);
                    let now = p.toggle_at_cursor(advance);
                    // Space on a folder also adds up its size (as in Total
                    // Commander); Insert only selects.
                    let folder = now.filter(|n| !advance && p.is_folder(n));
                    if !advance && self.compared(self.panel(a).uid) {
                        // Compare mode: the pair's contents (also from a blank row).
                        self.compare_contents(false);
                    } else if let Some(name) = folder {
                        self.calculate_sizes(vec![name], true);
                    }
                }
                KeyAction::Escape if self.mounting.contains_key(&self.panel(a).uid) => {
                    self.cancel_mount(self.panel(a).uid);
                }
                // With the quick view open, Esc in the list closes it.
                KeyAction::Escape if self.pane.is_some() => self.close_quick_view(),
                KeyAction::Escape => {
                    let p = self.panel_mut(a);
                    if !p.selected.is_empty() {
                        p.select_all(false);
                    } else if p.filter.is_some() {
                        p.clear_filter();
                    } else if let Some(r) = p.results.as_ref().filter(|r| r.is_running()) {
                        // Showing a search: it stops, then back to the folder.
                        r.stop();
                    } else if p.in_search() {
                        self.leave_search(a);
                    } else if self.compare.is_some() {
                        // Last: nothing else for Esc to do.
                        self.end_compare();
                    }
                }
                // Alt+↑ outside compare mode: up, as in Explorer.
                // (In the Bookmarks location it moves the bookmark: see `run_in_bookmarks`.)
                KeyAction::Run(CommandId::PrevChangedFile) if self.compare.is_none() && !self.orderable_list(self.active) => {
                    self.run(ctx, CommandId::GoUp)
                }
                // Alt+↓ there: the tab's history as a list.
                KeyAction::Run(CommandId::NextChangedFile) if self.compare.is_none() && !self.orderable_list(self.active) => {
                    self.run(ctx, CommandId::FolderHistory)
                }
                KeyAction::Run(c) => self.run(ctx, c),
            }
        }
        if paste_files {
            self.paste(ctx, false);
        }
    }
}

/// What an input event means to the search box.
pub(super) fn box_input(e: &egui::Event) -> Option<BoxInput> {
    use BoxInput::*;
    match e {
        egui::Event::Text(t) if !t.is_empty() && !t.chars().any(char::is_control) => Some(Text(t.clone())),
        egui::Event::Paste(t) => {
            let line: String = t.chars().filter(|c| !c.is_control()).collect();
            Some(if line.is_empty() { Swallow } else { Text(line) })
        }
        // Ctrl+C, Ctrl+X; on Windows also Shift+Delete (see `event_action`).
        egui::Event::Copy => Some(CopyText),
        egui::Event::Cut => Some(CutText),
        egui::Event::Key { key, pressed: true, modifiers: m, .. } => Some(box_key(*key, *m)),
        _ => None,
    }
}

pub(super) fn box_key(key: Key, m: Modifiers) -> BoxInput {
    use BoxInput::*;
    if m.command && m.alt {
        return Swallow; // AltGr: a character such as @ follows
    }
    if m.command {
        return match key {
            Key::F if !m.shift => Filter,
            Key::S if !m.shift => Search,
            Key::A if !m.shift => SelectAll,
            // These arrive as Paste, Copy and Cut events.
            Key::V | Key::C | Key::X | Key::Insert => Swallow,
            Key::ArrowLeft => Edit(EditKey::WordLeft, m.shift),
            Key::ArrowRight => Edit(EditKey::WordRight, m.shift),
            Key::Backspace => Edit(EditKey::DeleteWordLeft, false),
            Key::Delete => Edit(EditKey::DeleteWordRight, false),
            _ => Other,
        };
    }
    if m.alt {
        return Other;
    }
    match key {
        Key::Backspace => Backspace,
        Key::Enter => Enter,
        Key::Escape => Escape,
        Key::ArrowUp if !m.shift => Prev,
        Key::ArrowDown if !m.shift => Next,
        Key::Insert if m.shift => Swallow, // Shift+Insert pastes
        Key::Insert => Toggle,
        // With Shift: selecting.
        Key::ArrowLeft => Edit(EditKey::Left, m.shift),
        Key::ArrowRight => Edit(EditKey::Right, m.shift),
        Key::Home => Edit(EditKey::Home, m.shift),
        Key::End => Edit(EditKey::End, m.shift),
        Key::Delete if !m.shift => Edit(EditKey::Delete, false),
        Key::Delete => CutText, // Shift+Del (elsewhere than Windows, a key)
        Key::Tab
        | Key::ArrowUp
        | Key::ArrowDown
        | Key::PageUp
        | Key::PageDown
        | Key::F1
        | Key::F2
        | Key::F3
        | Key::F4
        | Key::F5
        | Key::F6
        | Key::F7
        | Key::F8
        | Key::F9
        | Key::F10
        | Key::F11
        | Key::F12 => Other,
        _ => Swallow,
    }
}

/// Typed text that opens quick search in a list: not `+`, `-`, `*` (select
/// by pattern, invert) and not Space (select), which keep their meaning
/// as the first key.
/// Where in `events` the first text typed is that would start a quick
/// search (not the text an Alt shortcut sends after its key).
pub(super) fn first_typed(keymap: &Keymap, events: &[egui::Event], held: Modifiers, mut after_alt_key: bool) -> Option<usize> {
    for (i, e) in events.iter().enumerate() {
        match e {
            egui::Event::Text(t) => {
                if !after_alt_key && starts_search(t) {
                    return Some(i);
                }
                after_alt_key = false;
            }
            egui::Event::Key { pressed: true, modifiers: m, .. } => {
                after_alt_key = m.alt && !m.command && event_action(keymap, e, held).is_some();
            }
            _ => {}
        }
    }
    None
}

pub(super) fn starts_search(t: &str) -> bool {
    !t.is_empty() && !t.chars().any(char::is_control) && !matches!(t, "+" | "-" | "*" | " ")
}

/// What an input event does: keys through the [`Keymap`]. On Windows,
/// egui turns Shift+Delete (the old Cut shortcut) into a Cut event instead of
/// a key, so a Cut with Shift held (and not Ctrl, which is Ctrl+X) is
/// Shift+Delete here: there is no text to cut in the panels.
pub(super) fn event_action(keymap: &Keymap, e: &egui::Event, held: Modifiers) -> Option<KeyAction> {
    match e {
        // With Shift, "." can arrive as ">", which has no key of its own:
        // Cmd+Shift+. (macOS) is found by the key's place instead.
        egui::Event::Key { key, physical_key, pressed: true, modifiers, .. } => keymap
            .action(*key, *modifiers)
            .or_else(|| physical_key.filter(|k| *k == Key::Period).and_then(|k| keymap.action(k, *modifiers))),
        egui::Event::Cut if held.shift && !held.command => keymap.action(Key::Delete, held),
        // Ctrl+X, Ctrl+C (and Ctrl+Insert): egui sends these instead of keys.
        egui::Event::Cut if held.command => Some(KeyAction::Run(CommandId::CutToClipboard)),
        egui::Event::Copy => Some(KeyAction::Run(CommandId::CopyToClipboard)),
        // Typed `+`, `-`, `*` (also on the numpad), as in Total Commander.
        egui::Event::Text(t) if !held.command => match t.as_str() {
            "+" => Some(KeyAction::Run(CommandId::SelectPattern)),
            "-" => Some(KeyAction::Run(CommandId::DeselectPattern)),
            "*" => Some(KeyAction::Run(CommandId::InvertSelection)),
            _ => None,
        },
        _ => None,
    }
}

/// Commands that leave files compared in the panels open: they don't need
/// a panel's list. Any other closes the comparison first.
pub(super) fn keeps_diff(cmd: CommandId) -> bool {
    matches!(
        cmd,
        CommandId::ShowPalette
            | CommandId::SwapPanels
            | CommandId::ToggleHidden
            | CommandId::ToggleTerminal
            | CommandId::ExpandTerminal
            | CommandId::RestartTerminal
            | CommandId::ToggleTheme
            | CommandId::SetTheme(_)
            | CommandId::ZoomIn
            | CommandId::ZoomOut
            | CommandId::ZoomReset
            | CommandId::OpenSettings
            | CommandId::ShowShortcuts
            | CommandId::ShowTasks
            | CommandId::CancelAllTasks
            | CommandId::Quit
    )
}

