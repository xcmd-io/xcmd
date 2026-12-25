//! Viewing and comparing files: the viewer window (F3), quick view
//! (Shift+F3) and files compared in a window or in the panels (Ctrl+F3).

use super::*;

impl XcmdApp {
    /// What the viewer would show for the item under side `side`'s cursor.
    pub(super) fn cursor_target(&self, side: usize) -> viewer::Target {
        let p = self.panel(side);
        if let Some(Item::Row(r)) = p.item(p.cursor).filter(|i| matches!(i, Item::Row(r) if self.found_in_archive(side, &r.entry.name))) {
            return viewer::Target::Note {
                title: r.entry.name.clone(),
                text: "Items found inside archives can't be viewed from search results; press Enter to open the archive".to_owned(),
            };
        }
        match p.item(p.cursor) {
            Some(Item::Row(r)) if r.entry.is_dir() => {
                let size = r.folder_size.as_ref().filter(|s| s.complete).and_then(|s| Some((s.bytes.as_i64()?, s.files)));
                let text = match size {
                    Some((bytes, files)) => {
                        format!("Folder · {} in {}", fmt::size(bytes.max(0) as u64), fmt::plural(files as usize, "file", "files"))
                    }
                    None => "Folder".to_owned(),
                };
                viewer::Target::Note { title: r.entry.name.clone(), text }
            }
            Some(Item::Row(r)) if !self.hosts[p.plugin].as_ref().is_some_and(|h| h.info.local) => {
                match &self.hosts[p.plugin] {
                    Some(host) if host.info.ops.iter().any(|op| op == xcmd_protocol::op::READ) => viewer::Target::RemoteFile {
                        path: path::join(&p.listing.path, &r.entry.name, &p.sep),
                        name: r.entry.name.clone(),
                        host: viewer::RemoteHost(host.clone()),
                    },
                    _ => viewer::Target::Note {
                        title: r.entry.name.clone(),
                        text: "Files from here can't be viewed yet".to_owned(),
                    },
                }
            }
            Some(Item::Row(r)) => viewer::Target::File {
                path: path::join(&p.listing.path, &r.entry.name, &p.sep),
                name: r.entry.name.clone(),
                place: None,
            },
            Some(Item::Up) | None => viewer::Target::Nothing,
        }
    }

    /// Ctrl+F3 (in a window) and Ctrl+Shift+F3 (`in_panels`): two files
    /// compared, the left one before and the right one after: two selected
    /// in the active panel (in the list's order), or else the file under the
    /// cursor in each panel; in compare mode, the pair under the cursor.
    pub(super) fn compare_files_command(&mut self, ctx: &egui::Context, in_panels: bool) {
        let a = self.active;
        if self.pane.is_none() && self.compared(self.panel(a).uid) {
            if self.panel(a).pair_at(self.panel(a).cursor).is_some_and(|p| !p.is_dir) {
                let targets = [self.cursor_target(0), self.cursor_target(1)];
                return self.open_comparison(ctx, targets, in_panels, [true, true]);
            }
            return self.toast("Put the cursor on a file to compare it with the other side");
        }
        // Which files, the first way that fits:
        // 1. two files selected in the active panel (the higher one before);
        // 2. a file selected in each panel;
        // 3. a file selected in the active panel and the file of that name
        //    in the other;
        // 4. the file under the cursor in the active panel and the file of
        //    that name in the other;
        // 5. the file under the cursor in each panel.
        // From both panels, the left one's is before.
        let o = 1 - a;
        let picked: Result<([viewer::Target; 2], [bool; 2]), String> = {
            let me: &XcmdApp = &*self;
            let rows = move |s: usize| {
                let p = me.panel(s);
                (0..p.listing.len()).filter_map(move |i| p.listing.get(i))
            };
            let selected = move |s: usize| rows(s).filter(|r| me.panel(s).selected.contains(&r.entry.name)).collect::<Vec<&Row>>();
            let (mine, theirs) = (selected(a), selected(o));
            let both = |mine: viewer::Target, theirs: viewer::Target| {
                let mut targets = [mine, theirs];
                if a == 1 {
                    targets.swap(0, 1);
                }
                (targets, [true, true])
            };
            if mine.iter().any(|r| r.entry.is_dir()) {
                Err("Folders can't be compared as files (Shift+F2 compares folders)".to_owned())
            } else {
                match mine.as_slice() {
                    // Both from the active panel: only its tab goes with them.
                    [x, y] => Ok(([self.row_target(a, x), self.row_target(a, y)], [a == 0, a == 1])),
                    [x] => {
                        let other = match theirs.as_slice() {
                            [y] if !y.entry.is_dir() => Some(*y),
                            _ => same_name(theirs.iter().copied(), &x.entry.name).or_else(|| same_name(rows(o), &x.entry.name)),
                        };
                        Ok(both(self.row_target(a, x), other.map_or_else(|| self.cursor_target(o), |y| self.row_target(o, y))))
                    }
                    [] => {
                        let p = self.panel(a);
                        let other = match p.item(p.cursor) {
                            Some(Item::Row(x)) if !x.entry.is_dir() => same_name(rows(o), &x.entry.name),
                            _ => None,
                        };
                        Ok(both(self.cursor_target(a), other.map_or_else(|| self.cursor_target(o), |y| self.row_target(o, y))))
                    }
                    many => Err(format!("{} files are selected: select two to compare them", many.len())),
                }
            }
        };
        let (targets, tabs) = match picked {
            Ok(picked) => picked,
            Err(e) => return self.toast(e),
        };
        for t in &targets {
            match t {
                viewer::Target::File { .. } | viewer::Target::RemoteFile { .. } => {}
                viewer::Target::Note { text, .. } if text.starts_with("Folder") => {
                    return self.toast("Put the cursor on a file in each panel, or select two files, to compare them");
                }
                viewer::Target::Note { text, .. } => return self.toast(text.clone()),
                viewer::Target::Nothing => {
                    return self.toast("Put the cursor on a file in each panel, or select two files, to compare them");
                }
            }
        }
        self.close_quick_view();
        self.open_comparison(ctx, targets, in_panels, tabs);
    }

    /// Opens a comparison of `targets` (left, right): in the panels (with
    /// the current tabs of the panels `tabs` joined to it), or in a window.
    pub(super) fn open_comparison(&mut self, ctx: &egui::Context, targets: [viewer::Target; 2], in_panels: bool, tabs: [bool; 2]) {
        if in_panels {
            return self.diff_in_panels(ctx, targets, tabs);
        }
        if let Some(text) = targets.iter().find_map(|t| match t {
            viewer::Target::Note { text, .. } => Some(text.clone()),
            _ => None,
        }) {
            return self.toast(text);
        }
        self.next_prompt += 1;
        self.palette.close();
        self.status.close();
        self.viewers.push(ViewerWindow::comparing(ctx, self.next_prompt, targets, self.settings.diff_options));
        self.announce("Comparing files: left before, right after");
    }

    /// Compare mode, with the cursor on a file (on both sides, or on one:
    /// Shift+F3 shows it in the panels, the other side empty, without
    /// leaving compare mode).
    pub(super) fn compared_file(&self) -> bool {
        let p = self.panel(self.active);
        self.compared(p.uid) && p.pair_at(p.cursor).is_some_and(|pair| !pair.is_dir && (pair.left.is_some() || pair.right.is_some()))
    }

    /// Shift+F3 in compare mode, on a pair of files: they are compared in
    /// the panels, each where its list was (compare mode goes on below).
    pub(super) fn diff_in_panels(&mut self, ctx: &egui::Context, targets: [viewer::Target; 2], tabs: [bool; 2]) {
        if let Some(text) = targets.iter().find_map(|t| match t {
            viewer::Target::Note { text, .. } => Some(text.clone()),
            _ => None,
        }) {
            return self.toast(text);
        }
        self.palette.close();
        self.status.close();
        self.viewer_focus = false;
        self.terminal_focus = false;
        self.diff = Some(viewer::PanelComparison::new(ctx, targets, self.settings.diff_options));
        self.diff_tabs = tabs;
        self.announce("Comparing files in the panels: left before, right after");
    }

    /// The comparison in the panels closes: the lists are back as they were.
    pub(super) fn close_diff(&mut self) {
        if self.diff.take().is_some() {
            let place = self.panel(self.active).display_path();
            self.announce(place);
        }
    }

    /// What the comparison in the panels asked for.
    pub(super) fn diff_action(&mut self, ctx: &egui::Context, a: viewer::Action) {
        match a {
            viewer::Action::Close => self.close_diff(),
            // F3 or its button: into a window of its own.
            viewer::Action::PopOut => {
                if let Some(d) = self.diff.take() {
                    self.next_prompt += 1;
                    self.viewers.push(ViewerWindow::from_panels(ctx, self.next_prompt, d));
                }
            }
            viewer::Action::Focus | viewer::Action::ToList => self.terminal_focus = false,
        }
    }

    /// The keys while files are compared in the panels: the comparison's
    /// own, and those of commands that don't need a list.
    pub(super) fn diff_keys(&mut self, ctx: &egui::Context) {
        let keymap = &self.keymap;
        let Some(d) = &mut self.diff else { return };
        let mut actions = Vec::new();
        let mut commands = Vec::new();
        ctx.input_mut(|i| {
            i.events.retain(|e| {
                let action = match e {
                    egui::Event::Key { key, physical_key, pressed: true, modifiers, .. } => {
                        keymap.event_action(*key, *physical_key, *modifiers)
                    }
                    _ => None,
                };
                // Before the viewer takes their keys for itself (F3): Ctrl+Shift+F3
                // closes the comparison, Ctrl+F3 moves it into a window, and
                // Ctrl+U swaps the panels, and the files with them.
                if let Some(KeyAction::Run(
                    cmd @ (CommandId::CompareFiles | CommandId::CompareFilesInPanels | CommandId::SwapPanels),
                )) = action
                {
                    commands.push(cmd);
                    return false;
                }
                if let Some(a) = d.input(e) {
                    actions.extend(a);
                    return false;
                }
                match e {
                    // Not the terminal's keys: `handle_keys` takes those, as
                    // it knows where the keyboard is.
                    egui::Event::Key { pressed: true, .. } => match action {
                        Some(KeyAction::Run(cmd))
                            if (keeps_diff(cmd) || cmd == CommandId::QuickView)
                                && !matches!(cmd, CommandId::ToggleTerminal | CommandId::ExpandTerminal) =>
                        {
                            commands.push(cmd);
                            false
                        }
                        _ => true,
                    },
                    // Typing doesn't start a search in a list under it.
                    egui::Event::Text(_) | egui::Event::Paste(_) => false,
                    _ => true,
                }
            })
        });
        if !actions.is_empty() || !commands.is_empty() {
            self.mouse_mode = false;
        }
        for a in actions {
            self.diff_action(ctx, a);
        }
        for cmd in commands {
            self.run(ctx, cmd);
        }
    }

    /// What viewing row `r` of side `side`'s list shows (a file, or a note
    /// on why it can't be viewed).
    pub(super) fn row_target(&self, side: usize, r: &Row) -> viewer::Target {
        let p = self.panel(side);
        if self.found_in_archive(side, &r.entry.name) {
            return viewer::Target::Note {
                title: r.entry.name.clone(),
                text: "Items found inside archives can't be viewed from search results; press Enter to open the archive".to_owned(),
            };
        }
        let path = path::join(&p.listing.path, &r.entry.name, &p.sep);
        match &self.hosts[p.plugin] {
            Some(host) if host.info.local => viewer::Target::File { path, name: r.entry.name.clone(), place: None },
            Some(host) if host.info.ops.iter().any(|op| op == xcmd_protocol::op::READ) => {
                viewer::Target::RemoteFile { path, name: r.entry.name.clone(), host: viewer::RemoteHost(host.clone()) }
            }
            _ => viewer::Target::Note { title: r.entry.name.clone(), text: "Files from here can't be viewed yet".to_owned() },
        }
    }

    /// F3: the file under the cursor in a viewer window. With the quick
    /// view open, its file goes to a window instead (and the quick view closes).
    pub(super) fn view_command(&mut self, ctx: &egui::Context) {
        if self.pane.is_none() && self.compared(self.panel(self.active).uid) {
            let p = self.panel(self.active);
            let sides = p.pair_at(p.cursor).filter(|pair| !pair.is_dir).map(|pair| [pair.left.is_some(), pair.right.is_some()]);
            // A file on one side only: viewed as any file is (also from
            // the blank row on the other side).
            if let Some([left, _]) = sides.filter(|s| s[0] != s[1]) {
                match self.cursor_target(if left { 0 } else { 1 }) {
                    target @ (viewer::Target::File { .. } | viewer::Target::RemoteFile { .. }) => {
                        return self.open_viewer_window(ctx, target);
                    }
                    viewer::Target::Note { text, .. } => return self.toast(text),
                    _ => {}
                }
            }
            if sides == Some([true, true]) {
                let targets = [self.cursor_target(0), self.cursor_target(1)];
                if let Some(text) = targets.iter().find_map(|t| match t {
                    viewer::Target::Note { text, .. } => Some(text.clone()),
                    _ => None,
                }) { return self.toast(text); }
                self.next_prompt += 1;
                self.palette.close();
                self.status.close();
                self.viewers.push(ViewerWindow::comparing(ctx, self.next_prompt, targets, self.settings.diff_options));
                self.announce("Comparing files: left before, right after");
                return;
            }
        }
        // The quick view's table: its grid in a window, as it is.
        if let Some(grid) = self.pane.as_mut().and_then(|p| p.grid.take()) {
            self.close_quick_view();
            self.next_prompt += 1;
            self.announce(format!("Viewing the rows of {}", grid.name));
            self.grids.push(crate::grid::GridWindow::of(ctx, self.next_prompt, grid));
            return;
        }
        // A table (a folder its plugin can show as rows): a grid.
        if self.pane.is_none() {
            if let Some((host, path, name)) = self.cursor_table(self.active) {
                return self.open_grid(ctx, host, path, &name);
            }
        }
        // The quick view's file: its viewer in a window, as it is.
        if self.pane.as_ref().is_some_and(|p| matches!(p.viewer.target(), viewer::Target::File { .. } | viewer::Target::RemoteFile { .. })) {
            if let Some(pane) = self.pane.take() {
                self.viewer_focus = false;
                self.move_to_window(ctx, pane.viewer);
            }
            return;
        }
        let target = match self.pane.as_ref() {
            Some(p) => p.viewer.target().clone(),
            None => self.cursor_target(self.active),
        };
        match target {
            viewer::Target::File { .. } | viewer::Target::RemoteFile { .. } => {
                self.close_quick_view();
                self.open_viewer_window(ctx, target);
            }
            viewer::Target::Note { text, .. } if self.pane.is_none() && text.contains("can't") => self.toast(text),
            _ if self.pane.is_none() => self.toast("Put the cursor on a file to view it (F3)"),
            _ => {}
        }
    }

    /// The folder under side `side`'s cursor, if its plugin shows it as a
    /// table (it is listed in a folder of a layout with `rows`): the
    /// plugin, its path and name.
    pub(super) fn cursor_table(&self, side: usize) -> Option<(Arc<PluginHost>, String, String)> {
        let p = self.panel(side);
        let host = self.hosts.get(p.plugin)?.as_ref()?;
        if !host.info.supports(xcmd_protocol::op::ROWS) || p.in_search() {
            return None;
        }
        let layout = host.info.layout_at(&p.listing.path, p.listing.layout.as_deref())?;
        if !host.info.layouts.iter().any(|l| l.key == layout && l.rows) {
            return None;
        }
        match p.item(p.cursor) {
            Some(Item::Row(r)) if r.entry.is_dir() => {
                Some((host.clone(), path::join(&p.listing.path, &r.entry.name, &p.sep), r.entry.name.clone()))
            }
            _ => None,
        }
    }

    /// Where a grid's Export to CSV offers to write: the folder of the list
    /// on `side`, if it is a local one.
    pub(super) fn export_dir(&self, side: usize) -> Option<std::path::PathBuf> {
        let p = self.panel(side);
        (p.plugin == LOCAL && !p.in_search() && !p.listing.path.is_empty()).then(|| std::path::PathBuf::from(&p.listing.path))
    }

    /// A table's rows in a window of their own.
    pub(super) fn open_grid(&mut self, ctx: &egui::Context, host: Arc<PluginHost>, path: String, name: &str) {
        self.next_prompt += 1;
        self.palette.close();
        self.status.close();
        self.announce(format!("Viewing the rows of {name}"));
        let mut window = crate::grid::GridWindow::new(ctx, self.next_prompt, host, path, name);
        window.grid.export_dir = self.export_dir(1 - self.active);
        self.grids.push(window);
    }

    /// Draws the grid windows; closes those that were closed.
    pub(super) fn show_grids(&mut self, ctx: &egui::Context, theme: &Theme) {
        // Cells to view in windows of their own (F3 in a grid).
        let mut cells: Vec<Viewer> = self.grids.iter_mut().filter_map(|w| w.grid.take_cell_window(ctx)).collect();
        cells.extend(self.pane.as_mut().and_then(|p| p.grid.as_mut()).and_then(|g| g.take_cell_window(ctx)));
        cells.extend(self.pane.as_mut().and_then(|p| p.viewer.take_cell_window(ctx)));
        cells.extend(self.viewers.iter_mut().filter_map(|w| w.viewer.take_cell_window(ctx)));
        for viewer in cells {
            self.move_to_window(ctx, viewer);
        }
        // Archives Enter asked to open as folders, in any viewer.
        let mut archives: Vec<viewer::Target> = Vec::new();
        if let Some(pane) = &mut self.pane {
            archives.extend(pane.viewer.take_archive_request());
            archives.extend(pane.grid.as_mut().and_then(|g| g.take_archive_request()));
        }
        archives.extend(self.viewers.iter_mut().filter_map(|w| w.viewer.take_archive_request()));
        archives.extend(self.grids.iter_mut().filter_map(|w| w.grid.take_archive_request()));
        for target in archives {
            self.open_archive(ctx, target);
        }
        if self.grids.is_empty() {
            return;
        }
        let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
        let before = self.grids.len();
        self.grids.retain_mut(|w| w.show(ctx, &env));
        if self.grids.len() < before {
            ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Focus);
        }
    }

    /// An archive the viewer showed (Enter there): opened as a folder in
    /// the side with the list, as Enter on it there does.
    pub(super) fn open_archive(&mut self, ctx: &egui::Context, target: viewer::Target) {
        let (plugin, dir, name) = match &target {
            viewer::Target::File { path, .. } => {
                let path = std::path::Path::new(path);
                let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return };
                (LOCAL, dir.to_string_lossy().into_owned(), name.to_string_lossy().into_owned())
            }
            viewer::Target::RemoteFile { path, host, .. } => {
                let Some(plugin) = self.hosts.iter().position(|h| h.as_ref().is_some_and(|h| Arc::ptr_eq(h, &host.0))) else {
                    return self.toast("The archive's plugin isn't open any more");
                };
                let sep = host.0.info.sep.clone();
                let (dir, name) = path.rsplit_once(sep.as_str()).map_or((String::new(), path.clone()), |(d, n)| (d.to_owned(), n.to_owned()));
                // (The top of a path that starts with the separator.)
                let dir = if dir.is_empty() && path.starts_with(sep.as_str()) { sep } else { dir };
                (plugin, dir, name)
            }
            _ => return,
        };
        // In the side with the list: the quick view (which may be showing
        // it) closes.
        self.close_quick_view();
        let idx = self.active;
        self.go_to_crumb(idx, plugin, dir.clone(), Some(name.clone()));
        self.open_container(idx, dir, name.clone(), Some(name));
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Focus);
    }

    pub(super) fn open_viewer_window(&mut self, ctx: &egui::Context, target: viewer::Target) {
        let mut viewer = Viewer::new(ctx);
        viewer.follow(target);
        self.move_to_window(ctx, viewer);
    }

    /// `viewer` in a window of its own, as it is (see `ViewerWindow::of`).
    pub(super) fn move_to_window(&mut self, ctx: &egui::Context, viewer: Viewer) {
        self.next_prompt += 1;
        self.palette.close();
        self.status.close();
        if let viewer::Target::File { name, .. } | viewer::Target::RemoteFile { name, .. } = viewer.target() {
            self.announce(format!("Viewing {name}"));
        }
        self.viewers.push(ViewerWindow::of(ctx, self.next_prompt, viewer));
    }

    /// Shift+F3: opens the quick view in the other side, or closes it.
    pub(super) fn toggle_quick_view(&mut self, ctx: &egui::Context) {
        if self.pane.is_some() {
            return self.close_quick_view();
        }
        self.palette.close();
        self.status.close();
        let mut viewer = Viewer::new(ctx);
        viewer.follow(self.cursor_target(self.active));
        let dir = self.export_dir(1 - self.active);
        let grid = self.cursor_table(self.active).map(|(host, path, name)| crate::grid::Grid::new(host, path, name)).map(|mut g| {
            g.export_dir = dir;
            g
        });
        self.pane = Some(Pane { side: 1 - self.active, viewer, grid });
        self.viewer_focus = false;
        self.announce("Quick view");
    }

    pub(super) fn pane_action(&mut self, ctx: &egui::Context, a: viewer::Action) {
        match a {
            viewer::Action::Focus => self.viewer_focus = true,
            viewer::Action::ToList => self.viewer_focus = false,
            viewer::Action::PopOut => self.view_command(ctx),
            viewer::Action::Close => self.close_quick_view(),
        }
    }

    /// The quick view shows what is under the active list's cursor; true
    /// if that changed. It closes when its own side becomes the active one
    /// (a click on its tabs, a command for that side…), so the list there is
    /// seen again.
    pub(super) fn follow_cursor(&mut self) -> bool {
        if self.pane.as_ref().is_some_and(|p| p.side == self.active) {
            self.close_quick_view();
            return true;
        }
        let Some(pane) = &self.pane else { return false };
        // A table: its rows (opened again only for another table).
        let table = self.cursor_table(self.active);
        let grid_changed = match (&pane.grid, &table) {
            (Some(g), Some((_, path, _))) => g.path != *path,
            (None, None) => false,
            _ => true,
        };
        let target = self.cursor_target(self.active);
        if *pane.viewer.target() == target && !grid_changed {
            return false;
        }
        let dir = self.pane.as_ref().and_then(|p| self.export_dir(p.side));
        if let Some(pane) = &mut self.pane {
            if grid_changed {
                pane.grid = table.map(|(host, path, name)| crate::grid::Grid::new(host, path, name)).map(|mut g| {
                    g.export_dir = dir;
                    g
                });
            }
            pane.viewer.follow(target);
        }
        true
    }

    pub(super) fn close_quick_view(&mut self) {
        if self.pane.take().is_some() {
            self.viewer_focus = false;
        }
    }

    /// Draws the viewer windows; closes those that were closed.
    pub(super) fn show_viewers(&mut self, ctx: &egui::Context, theme: &Theme) {
        let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
        let before = self.viewers.len();
        self.viewers.retain_mut(|w| w.show(ctx, &env));
        // Options changed in a comparison's bar are remembered for the next.
        let mut latest = self.diff.as_mut().and_then(|d| d.take_options());
        for w in &mut self.viewers {
            latest = w.take_compare_options().or(latest);
        }
        if let Some(o) = latest {
            self.settings.diff_options = o;
            self.mark_settings_dirty();
        }
        if self.viewers.len() < before {
            // Back to the file list.
            ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Focus);
        }
    }
}
