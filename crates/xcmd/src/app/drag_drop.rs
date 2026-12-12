//! Dragging items out of xcmd and dropping files into it, and the system
//! clipboard with files (Ctrl+C, Ctrl+X, Ctrl+V).

use super::*;

impl XcmdApp {
    /// Items dragged from a panel left the window: the drag goes on in the
    /// system (Windows, macOS), so they can be dropped into Explorer,
    /// Finder or any other program that takes files. Returns true if it did
    /// (the drag is over for egui then). The folder they came from is read
    /// again afterwards, in case they were moved: on Windows when this
    /// returns, on macOS when the system says the drag ended.
    pub(super) fn drag_out(&mut self, ctx: &egui::Context, d: &DragItems) -> bool {
        if self.dragged_out || d.dir.is_empty() || !self.hosts[d.plugin].as_ref().is_some_and(|h| h.info.local) {
            return false;
        }
        // Items found inside archives aren't files of their own.
        let in_archive = self.tab_index(d.uid).and_then(|(s, t)| self.sides[s].tabs[t].results.as_ref())
            .is_some_and(|r| d.items.iter().any(|(n, _)| r.archive_of(n).is_some()));
        if in_archive {
            return false;
        }
        let ppp = ctx.pixels_per_point();
        let pos = owner::cursor_pos(self.main_window)
            .map(|(x, y)| egui::pos2(x / ppp, y / ppp))
            .or_else(|| ctx.input(|i| i.pointer.latest_pos()));
        if pos.map_or(true, |p| ctx.viewport_rect().contains(p)) {
            return false;
        }
        self.dragged_out = true; // once per drag, also where unsupported
        let Some((s, t)) = self.tab_index(d.uid) else { return false };
        let sep = self.sides[s].tabs[t].sep.clone();
        let paths: Vec<String> = d.items.iter().map(|(n, _)| path::join(&d.dir, n, &sep)).collect();
        let Some(outcome) = crate::os_drag::drag_out(self.main_window, &paths) else {
            // macOS can start one only while it handles a mouse event: tried
            // again in the next frame.
            if cfg!(target_os = "macos") {
                self.dragged_out = false;
            }
            return false;
        };
        egui::DragAndDrop::clear_payload(ctx);
        let plugin = self.sides[s].tabs[t].plugin;
        if outcome == crate::os_drag::Outcome::Started {
            self.drag_out_pending = Some((plugin, d.dir.clone(), d.items.len()));
        } else {
            self.dragged_out_ended(plugin, &d.dir, d.items.len(), outcome);
        }
        true
    }

    /// A drag out of xcmd ended. Whatever happened, the folder may have
    /// changed (a move, or a copy dropped back into it): it is read again
    /// wherever it is shown.
    pub(super) fn dragged_out_ended(&mut self, plugin: usize, dir: &str, count: usize, outcome: crate::os_drag::Outcome) {
        self.reread_folder(plugin, dir);
        if outcome == crate::os_drag::Outcome::Moved {
            self.toast(format!("Moved {}", fmt::plural(count, "item", "items")));
        }
    }

    /// Files dragged in from another program (Explorer…): the panel under
    /// the mouse pointer is marked while they are over it, and a drop opens
    /// the Copy dialog into its folder.
    pub(super) fn external_drops(&mut self, ctx: &egui::Context) {
        let (hovering, dropped) = ctx.input(|i| (!i.raw.hovered_files.is_empty(), i.raw.dropped_files.clone()));
        for s in 0..2 {
            self.panel_mut(s).external_drop = false;
        }
        if !hovering && dropped.is_empty() {
            return;
        }
        let side = self.side_under_pointer(ctx);
        if hovering {
            let local = self.hosts[self.panel(side).plugin].as_ref().is_some_and(|h| h.info.local);
            let p = self.panel_mut(side);
            p.external_drop = local && !p.listing.path.is_empty();
            ctx.request_repaint(); // the pointer moves without telling us
        }
        let paths: Vec<std::path::PathBuf> = dropped.into_iter().map(|f| f.path().to_owned()).collect();
        if !paths.is_empty() {
            self.drop_files(ctx, side, paths);
        }
    }

    /// The side whose panel is under the mouse pointer (else the active one).
    pub(super) fn side_under_pointer(&self, ctx: &egui::Context) -> usize {
        let ppp = ctx.pixels_per_point();
        let pos = crate::owner::cursor_pos(self.main_window)
            .map(|(x, y)| egui::pos2(x / ppp, y / ppp))
            .or_else(|| ctx.input(|i| i.pointer.latest_pos()));
        pos.and_then(|p| (0..2).find(|&s| self.panel(s).last_rect.contains(p))).unwrap_or(self.active)
    }

    /// Files from another program were dropped onto side `side`: copy them
    /// into its folder (one dialog per folder they come from).
    pub(super) fn drop_files(&mut self, ctx: &egui::Context, side: usize, paths: Vec<std::path::PathBuf>) {
        self.transfer_paths(ctx, side, paths, Op::Copy, false);
    }

    /// Copies (or moves) files of this computer, given by their full paths,
    /// into the folder of `side`: their dialog opens, or with `start` they
    /// start at once (a paste, as in Explorer), showing their progress.
    pub(super) fn transfer_paths(&mut self, ctx: &egui::Context, side: usize, paths: Vec<std::path::PathBuf>, which: Op, start: bool) {
        let p = self.panel(side);
        if !self.hosts[p.plugin].as_ref().is_some_and(|h| h.info.local) {
            return self.toast("Transfers between local files and this plugin are not supported");
        }
        let (uid, dst, plugin) = (p.uid, p.listing.path.clone(), p.plugin);
        let past = which.past();
        if dst.is_empty() {
            return self.toast(format!("Open a folder to have the files {past} into it"));
        }
        if !self.hosts[p.plugin].as_ref().is_some_and(|h| h.info.supports(if which == Op::Move { op::MOVE } else { op::COPY })) {
            return self.toast(format!("Files can't be {past} here"));
        }
        let mut groups: Vec<(String, Vec<(String, bool)>)> = Vec::new();
        for path in paths {
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { continue };
            let parent = parent.to_string_lossy().into_owned();
            let item = (name.to_string_lossy().into_owned(), path.is_dir());
            match groups.iter_mut().find(|(d, _)| *d == parent) {
                Some((_, items)) => items.push(item),
                None => groups.push((parent, vec![item])),
            }
        }
        self.active = side;
        let sep = std::path::MAIN_SEPARATOR.to_string();
        for (dir, items) in groups {
            let names: Vec<String> = items.iter().map(|(n, _)| n.clone()).collect();
            self.open_transfer(ctx, which, uid, dir.clone(), &sep, items, dst.clone(), plugin);
            if start {
                let k = self.ops.iter().position(|o| o.plugin == plugin && o.dir == dir && o.names == names && o.dlg.op == which);
                if let Some(k) = k.filter(|&k| self.ops[k].req.is_none()) {
                    self.op_action(k, OpAction::Start);
                }
            }
        }
    }

    /// Ctrl+C / Ctrl+X: the selected items (or the one under the cursor) to
    /// the clipboard as files, for Explorer and other programs (and xcmd).
    pub(super) fn copy_to_clipboard(&mut self, cut: bool) {
        if self.refuse_archive_items(self.active) {
            return;
        }
        let verb = if cut { "cut" } else { "copied" };
        if !self.plugin_is_local() {
            return self.toast(format!("Items from here can't be {verb} to the clipboard yet"));
        }
        let p = self.panel(self.active);
        if p.listing.path.is_empty() {
            return self.toast(format!("Drives can't be {verb}; open one to {} what is on it", if cut { "cut" } else { "copy" }));
        }
        let targets = p.targets();
        if targets.is_empty() {
            return self.toast("Select an item first");
        }
        let (plugin, dir, sep) = (p.plugin, p.listing.path.clone(), p.sep.clone());
        let paths: Vec<String> = targets.iter().map(|(n, _)| path::join(&dir, n, &sep)).collect();
        if !crate::os_drag::set_clipboard(&paths, cut) {
            return self.toast("Error: could not put the items on the clipboard");
        }
        self.cut_from = cut.then_some((plugin, dir));
        let what = match &targets[..] {
            [(name, _)] => format!("“{name}”"),
            _ => fmt::plural(targets.len(), "item", "items"),
        };
        self.toast(format!("{} {what} to the clipboard", if cut { "Cut" } else { "Copied" }));
    }

    /// Ctrl+V: the files on the clipboard into the active panel's folder,
    /// started at once as in Explorer; cut ones are moved, and the
    /// clipboard emptied then. `asked`: from the palette, which says so if
    /// there are no files.
    pub(super) fn paste(&mut self, ctx: &egui::Context, asked: bool) {
        if !self.plugin_is_local() {
            return self.toast("Transfers between local files and this plugin are not supported");
        }
        let Some((paths, cut)) = crate::os_drag::clipboard_files() else {
            if asked {
                self.toast("No files on the clipboard");
            }
            return;
        };
        // Cmd+Option+V moves, as in Finder.
        let moves = cut || (cfg!(target_os = "macos") && ctx.input(|i| i.modifiers.alt));
        let which = if moves { Op::Move } else { Op::Copy };
        let side = self.active;
        self.transfer_paths(ctx, side, paths.iter().map(std::path::PathBuf::from).collect(), which, true);
        if cut {
            crate::os_drag::clear_clipboard_if(&paths);
            self.cut_from = None;
        }
    }

    /// Reads folder `dir` of `plugin` again wherever it is shown, keeping
    /// the cursors where they are.
    pub(super) fn reread_folder(&mut self, plugin: usize, dir: &str) {
        self.cache.remove(&(plugin, dir.to_owned()));
        self.sizes_changed(plugin, dir, &[]);
        let showing: Vec<(usize, usize, Option<String>)> = self
            .sides
            .iter()
            .enumerate()
            .flat_map(|(si, side)| side.tabs.iter().enumerate().map(move |(ti, tab)| (si, ti, tab)))
            .filter(|(_, _, tab)| tab.plugin == plugin && tab.listing.path == dir && !tab.in_search())
            .map(|(si, ti, tab)| (si, ti, tab.cursor_name()))
            .collect();
        for (si, ti, cursor) in showing {
            self.navigate_tab(si, ti, dir.to_owned(), cursor);
        }
    }

    /// Items dragged from a panel were dropped into folder `dst` (on side
    /// `side`): the Copy dialog, or with Shift held the Move dialog, opens
    /// with that destination (Ctrl copies, as without).
    pub(super) fn drop_items(&mut self, ctx: &egui::Context, side: usize, dst: String, items: Arc<DragItems>) {
        let which = drop_op(ctx.input(|i| i.modifiers));
        let name_op = if which == Op::Move { op::MOVE } else { op::COPY };
        let Some((s, t)) = self.tab_index(items.uid) else { return };
        if self.sides[s].tabs[t].results.as_ref().is_some_and(|r| items.items.iter().any(|(n, _)| r.archive_of(n).is_some())) {
            return self.toast("Items found inside archives can't be changed from search results; press Enter on one to open its archive");
        }
        let destination_plugin = self.panel(side).plugin;
        if destination_plugin != items.plugin {
            return self.toast("Drag transfers between plugins are not supported; use F5");
        }
        if !self.hosts[items.plugin].as_ref().is_some_and(|h| h.info.supports(name_op))
            && self.archive_root(items.plugin).is_none() {
            return self.toast(format!("Items can't be {} here", which.past()));
        }
        let sep = self.sides[s].tabs[t].sep.clone();
        self.active = side;
        self.open_transfer(ctx, which, items.uid, items.dir.clone(), &sep, items.items.clone(), dst, destination_plugin);
    }
}

/// What a drop does: Copy, or Move with Shift held (Ctrl: copy).
pub(super) fn drop_op(m: egui::Modifiers) -> Op {
    if m.shift && !m.command {
        Op::Move
    } else {
        Op::Copy
    }
}

/// While items are dragged: the pointer says whether they can be dropped
/// here (panels and tabs set the Copy pointer where they can), and whether
/// that copies or moves. On Windows it is the system's own drag pointer.
pub(super) fn drag_cursor(ctx: &egui::Context) {
    use crate::owner::DragCursor;
    let droppable = ctx.output(|o| o.cursor_icon) == CursorIcon::Copy;
    let cursor = match (droppable, drop_op(ctx.input(|i| i.modifiers))) {
        (false, _) => DragCursor::NoDrop,
        (true, Op::Move) => DragCursor::Move,
        (true, _) => DragCursor::Copy,
    };
    if owner::set_drag_cursor(cursor) {
        // Unchanged for egui, so it doesn't set its own pointer over ours.
        ctx.set_cursor_icon(CursorIcon::Default);
    } else {
        ctx.set_cursor_icon(match cursor {
            DragCursor::Copy => CursorIcon::Copy,
            DragCursor::Move => CursorIcon::Default,
            DragCursor::NoDrop => CursorIcon::NoDrop,
        });
    }
}

/// While items are dragged: what and what for, next to the mouse pointer.
pub(super) fn drag_label(ctx: &egui::Context, d: &DragItems, theme: &Theme) {
    let Some(pos) = ctx.input(|i| i.pointer.latest_pos()) else { return };
    let what = match &d.items[..] {
        [(name, _)] => format!("“{name}”"),
        items => fmt::plural(items.len(), "item", "items"),
    };
    let verb = drop_op(ctx.input(|i| i.modifiers)).verb();
    let text = format!("{verb} {what}");
    let hint = if verb == "Copy" { "Shift: move" } else { "" };
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("xcmd-drag-label")));
    let font = egui::FontId::proportional(12.5);
    let main = painter.layout_no_wrap(text, font.clone(), theme.text);
    let note = painter.layout_no_wrap(hint.to_owned(), font, theme.muted);
    let gap = if hint.is_empty() { 0.0 } else { 10.0 };
    let size = egui::vec2(main.size().x + gap + note.size().x + 20.0, 26.0);
    let rect = egui::Rect::from_min_size(pos + egui::vec2(16.0, 14.0), size);
    painter.rect(rect, 6.0, theme.raised, egui::Stroke::new(1.0_f32, theme.border), egui::StrokeKind::Middle);
    let y = rect.center().y - main.size().y / 2.0;
    let note_x = rect.left() + 10.0 + main.size().x + gap;
    painter.galley(egui::pos2(rect.left() + 10.0, y), main, theme.text);
    painter.galley(egui::pos2(note_x, y), note, theme.muted);
}
