//! Compare mode (Shift+F2): the current tabs of both panels as a
//! side-by-side diff of their folders. The left one is *before*, the right
//! one *after*; both list the same rows (see `xcmd_core::compare`), with a
//! blank row where a side has no item, and they move together: one cursor
//! row, one scroll position, one sort order and filter, and entering a
//! folder enters it on both sides (also where it doesn't exist).
//!
//! Going up from the compared folders keeps comparing their parents when
//! both folders have the same name (two copies of one tree); otherwise it
//! ends compare mode, as do Shift+F2 (or the bar's ×), going anywhere else
//! in either tab, switching tabs, the quick view, and Esc once Esc has
//! nothing else to do.

use std::sync::Arc;

use eframe::egui::{self, pos2, vec2, FontId, Rect, Stroke, Ui, UiBuilder};
use xcmd_core::compare::{self, Options, Pairs, Side as CompareSide};
use xcmd_core::listing::Sort;
use xcmd_core::path;

use super::XcmdApp;
use crate::fmt;
use crate::panel::CompareView;
use crate::theme::Theme;

/// The compare bar's height, below the panels.
pub(super) const BAR_H: f32 = 28.0;

pub(super) struct Compare {
    /// The compared tabs: left, right.
    uids: [u64; 2],
    /// The compared folders, as (plugin, path): left, right.
    roots: [(usize, String); 2],
    /// And as the panels showed them (for the bar).
    root_names: [String; 2],
    /// Where both tabs are below them: each folder's name on the left and
    /// on the right (they may differ in case).
    rel: Vec<[String; 2]>,
    opts: Options,
    pairs: Arc<Pairs>,
    /// The pair the cursor is on, by name (and whether a folder); None on
    /// "..". The cursor stays on it when the pairs are made again.
    cursor: Option<(String, bool)>,
    /// The cursor's row, as both panels have it.
    row: usize,
    scroll: f32,
    sort: Sort,
    filter: Option<String>,
    /// The pairs must be made again (the options changed).
    stale: bool,
}

/// What the compare bar shows (made before the panels are drawn).
pub(super) struct BarView {
    roots: [String; 2],
    rel: String,
    counts: compare::Counts,
    only_differences: bool,
    ignore_hour: bool,
}

pub(super) enum BarAction {
    OnlyDifferences,
    IgnoreHour,
    Close,
}

impl XcmdApp {
    /// Shift+F2: starts compare mode, or ends it.
    pub(super) fn toggle_compare(&mut self) {
        if self.compare.is_some() {
            return self.end_compare();
        }
        if self.pane.is_some() {
            self.close_quick_view();
        }
        for side in 0..2 {
            let p = self.panel(side);
            let which = if side == 0 { "left" } else { "right" };
            if p.in_search() {
                return self.toast(format!("The {which} panel shows what a search found: compare mode compares folders"));
            }
            if p.is_drives() {
                return self.toast(format!("The {which} panel shows the drives: open a folder to compare"));
            }
            if self.mounting.contains_key(&p.uid) {
                return self.toast(format!("The {which} panel is still opening an archive"));
            }
        }
        let roots = [0, 1].map(|s| (self.panel(s).plugin, self.panel(s).listing.path.clone()));
        if roots[0] == roots[1] {
            return self.toast("Both panels show the same folder: open another one in one of them to compare");
        }
        let sensitive = |plugin: usize| self.hosts[plugin].as_ref().is_none_or(|h| h.info.names.case_sensitive);
        let opts = Options { case_sensitive: sensitive(roots[0].0) && sensitive(roots[1].0), ..Options::default() };
        let uids = [self.panel(0).uid, self.panel(1).uid];
        let root_names = [self.panel(0).display_path(), self.panel(1).display_path()];
        let a = self.active;
        let (sort, filter) = (self.panel(a).sort.clone(), self.panel(a).filter.clone());
        let cursor = match self.panel(a).cursor_name() {
            Some(n) if n == crate::panel::UP_NAME => None,
            Some(n) => {
                let dir = self.panel(a).is_folder(&n);
                Some((n, dir))
            }
            None => None,
        };
        let (row, scroll) = (self.panel(a).cursor, self.panel(a).scroll_offset());
        self.compare = Some(Compare {
            uids,
            roots,
            root_names,
            rel: Vec::new(),
            opts,
            pairs: Arc::default(),
            cursor,
            row,
            scroll,
            sort: sort.clone(),
            filter: filter.clone(),
            stale: true,
        });
        // Both lists start as the active one is: sorted, filtered and
        // scrolled the same.
        let other = self.panel_mut(1 - a);
        if other.sort != sort {
            other.set_sort(sort.clone());
        }
        other.set_filter_text(filter.clone());
        other.scroll_to(scroll);
        self.sync_compare();
        let Some(c) = &self.compare else { return };
        let what = summary(&c.pairs.counts).unwrap_or_else(|| "no differences".to_owned());
        let msg = format!("Comparing {} with {}: {what}", c.root_names[0], c.root_names[1]);
        self.announce(msg);
    }

    /// Back to the usual panels: each tab stays in its folder, with the
    /// cursor on the item it was on (if that is on its side).
    pub(super) fn end_compare(&mut self) {
        let Some(c) = self.compare.take() else { return };
        self.finish_compare(c);
        self.announce("Compare mode ended");
        self.toast("Compare mode ended");
    }

    fn finish_compare(&mut self, c: Compare) {
        for uid in c.uids {
            let Some(p) = self.tab_by_uid(uid) else { continue };
            let at = p.pair_at(p.cursor).map(|pair| pair.name.clone());
            p.compare = None;
            // (Compare mode put the cursor where it goes, not this.)
            p.pending_select = None;
            p.refresh();
            match at {
                Some(name) if p.select_name(&name) => {}
                Some(_) => p.set_cursor_row(0),
                None => {}
            }
        }
    }

    /// Is this tab one of the compared ones?
    pub(super) fn compared(&self, uid: u64) -> bool {
        self.compare.as_ref().is_some_and(|c| c.uids.contains(&uid))
    }

    /// Both tabs go to `rel` below their compared folders, with the cursor
    /// on `select` (a pair, by name) once it is listed.
    fn compare_go(&mut self, rel: Vec<[String; 2]>, select: Option<(String, bool)>) {
        let Some(c) = &mut self.compare else { return };
        c.rel = rel;
        c.cursor = select;
        c.row = 0;
        c.stale = true;
        let targets: Vec<(usize, usize, String)> = (0..2)
            .map(|s| {
                let (plugin, root) = &c.roots[s];
                let names: Vec<String> = c.rel.iter().map(|n| n[s].clone()).collect();
                let (sep, local) = match &self.hosts[*plugin] {
                    Some(h) => (h.info.sep.clone(), h.info.local),
                    None => (self.sides[s].cur().sep.clone(), false),
                };
                (s, *plugin, compare::below(root, &names, &sep, local))
            })
            .collect();
        self.compare_nav = true;
        for (s, plugin, path) in targets {
            let tab = self.sides[s].current;
            self.navigate_plugin(s, tab, plugin, path, None, None);
        }
        self.compare_nav = false;
        self.sync_compare();
    }

    /// Enter (or a double-click) in compare mode on the cursor's row of
    /// side `idx`. A folder (on either side) is entered on both sides; ".."
    /// goes up. False: not compare mode's to do (a file: opened as usual).
    pub(super) fn compare_open(&mut self, idx: usize) -> bool {
        if !self.compared(self.panel(idx).uid) {
            return false;
        }
        let p = self.panel(idx);
        if p.cursor == 0 {
            self.compare_up();
            return true;
        }
        let Some(pair) = p.pair_at(p.cursor).cloned() else { return true };
        if pair.is_dir {
            let name_on = |s: usize| {
                let q = self.panel(s);
                let side = CompareSide::of(s);
                pair.on(side).and_then(|v| q.listing.get(v)).map_or_else(|| pair.name.clone(), |r| r.entry.name.clone())
            };
            let names = [name_on(0), name_on(1)];
            let mut rel = self.compare.as_ref().map(|c| c.rel.clone()).unwrap_or_default();
            rel.push(names);
            self.compare_go(rel, None);
            return true;
        }
        if pair.on(CompareSide::of(idx)).is_none() {
            let other = if idx == 0 { "right" } else { "left" };
            self.toast(format!("“{}” is only in the {other} folder", pair.name));
            return true;
        }
        false
    }

    /// Up in compare mode: both tabs go up, with the cursor on the folder
    /// they come from. From the compared folders too, if both have the same
    /// name: their parents are compared then. Otherwise compare mode ends
    /// and neither tab moves (the next Backspace goes up as usual).
    pub(super) fn compare_up(&mut self) {
        let Some(c) = &self.compare else { return };
        let mut rel = c.rel.clone();
        match rel.pop() {
            Some(names) => self.compare_go(rel, Some((names[0].clone(), true))),
            None => match self.compare_parents() {
                Some((parents, name)) => self.compare_climb(parents, name),
                None => self.end_compare(),
            },
        }
    }

    /// The compared folders' parents, and the left folder's name, if both
    /// folders have the same name (as the rows are paired) and a parent in
    /// the same plugin (not the top of a drive or of an archive).
    fn compare_parents(&self) -> Option<([String; 2], String)> {
        let c = self.compare.as_ref()?;
        let mut parents = [String::new(), String::new()];
        let mut names = [String::new(), String::new()];
        for s in 0..2 {
            let p = self.panel(s);
            let root = &c.roots[s].1;
            if p.mounted && root == &p.sep {
                return None;
            }
            let parent = p.listing.parent.clone().filter(|_| &p.listing.path == root).or_else(|| path::parent(root, &p.sep))?;
            // Not the drive list (nor a plugin's empty root): no folder there.
            if parent.is_empty() {
                return None;
            }
            let name = path::file_name(root, &p.sep);
            if name.is_empty() {
                return None;
            }
            parents[s] = parent;
            names[s] = name;
        }
        let key = |n: &str| compare::name_key(n, c.opts.case_sensitive);
        (key(&names[0]) == key(&names[1])).then(|| (parents, names[0].clone()))
    }

    /// Compares the parents of the compared folders from now on, with the
    /// cursor on the folder both tabs came from.
    fn compare_climb(&mut self, parents: [String; 2], name: String) {
        let Some(c) = &mut self.compare else { return };
        for (root, parent) in c.roots.iter_mut().zip(parents) {
            root.1 = parent;
        }
        self.compare_go(Vec::new(), Some((name, true)));
        let names = [self.panel(0).display_path(), self.panel(1).display_path()];
        let msg = format!("Comparing {} with {}", names[0], names[1]);
        if let Some(c) = &mut self.compare {
            c.root_names = names;
        }
        self.announce(msg);
    }

    /// Ctrl+R in compare mode: both folders are read again.
    pub(super) fn compare_refresh(&mut self) {
        for side in 0..2 {
            let p = self.panel(side);
            let path = p.listing.path.clone();
            self.navigate(side, path, None);
        }
        if let Some(c) = &mut self.compare {
            c.stale = true;
        }
    }

    /// The commands about compare mode other than Shift+F2.
    pub(super) fn compare_command(&mut self, cmd: crate::palette::CommandId) {
        use crate::palette::CommandId as C;
        let Some(c) = &mut self.compare else {
            return self.toast("Not in compare mode (Shift+F2 compares the panels' folders)");
        };
        match cmd {
            C::CompareOnlyDifferences => {
                c.opts.only_differences = !c.opts.only_differences;
                c.stale = true;
                let on = c.opts.only_differences;
                self.toast(if on { "Showing only differences" } else { "Showing all items" });
            }
            C::CompareIgnoreHour => {
                c.opts.ignore_hour = !c.opts.ignore_hour;
                c.stale = true;
                let on = c.opts.ignore_hour;
                self.toast(if on { "Times exactly an hour apart count as the same" } else { "Times an hour apart differ" });
            }
            C::SelectDifferences => self.select_differences(),
            _ => {}
        }
        self.sync_compare();
    }

    /// Selects, on each side, what is only there or newer there. Items
    /// that differ only in size (same time) are left for the user to pick.
    fn select_differences(&mut self) {
        let Some(c) = &self.compare else { return };
        let pairs = c.pairs.clone();
        let mut undecided = 0;
        let mut picked = [0, 0];
        for s in 0..2 {
            let side = CompareSide::of(s);
            let p = self.panel_mut(s);
            p.selected.clear();
            for pair in &pairs.items {
                let Some(row) = pair.on(side).and_then(|v| p.listing.get(v)) else { continue };
                let take = match pair.state {
                    compare::State::Deleted | compare::State::New => !pair.provisional,
                    compare::State::Changed => pair.newer == Some(side),
                    _ => false,
                };
                if take {
                    let name = row.entry.name.clone();
                    p.selected.insert(name);
                    picked[s] += 1;
                } else if s == 0 && pair.state == compare::State::Changed && pair.newer.is_none() {
                    undecided += 1;
                }
            }
        }
        let mut msg = format!("Selected {} on the left, {} on the right", picked[0], picked[1]);
        if undecided > 0 {
            msg.push_str(&format!("; {} differ only in size, not selected", fmt::plural(undecided, "item", "items")));
        }
        self.toast(msg);
    }

    /// Keeps compare mode's two tabs together, once a frame (and after
    /// input): ends it when a tab is no longer shown, makes the pairs again
    /// when either folder's list changed, and gives both panels the same
    /// cursor row, scroll position, sort order and filter. True if anything
    /// changed (the window is drawn again).
    pub(super) fn sync_compare(&mut self) -> bool {
        let Some(mut c) = self.compare.take() else { return false };
        let cur = [self.sides[0].cur().uid, self.sides[1].cur().uid];
        if cur == [c.uids[1], c.uids[0]] {
            // Swapped (Ctrl+U): the left one is still "before".
            c.uids.swap(0, 1);
            c.roots.swap(0, 1);
            c.root_names.swap(0, 1);
            for n in &mut c.rel {
                n.swap(0, 1);
            }
            c.stale = true;
        } else if cur != c.uids || self.pane.is_some() || (0..2).any(|s| self.panel(s).in_search()) {
            // Another tab, the quick view, or a search shown.
            self.finish_compare(c);
            self.announce("Compare mode ended");
            return true;
        }
        let mut changed = false;
        let a = self.active;

        // The cursor, wherever it was moved (keys move the active panel's,
        // a click either one's). Only while the pairs are the panels' rows.
        let current = c.pairs.current(&self.panel(0).listing, &self.panel(1).listing);
        if current && !c.stale {
            let rows = [self.panel(0).cursor, self.panel(1).cursor];
            let moved = [a, 1 - a].into_iter().find(|&s| rows[s] != c.row);
            if let Some(s) = moved {
                c.row = rows[s];
                c.cursor = c.row.checked_sub(1).and_then(|i| c.pairs.get(i)).map(|p| (p.name.clone(), p.is_dir));
                changed = true;
            }
        }

        // One sort order and one filter: whichever panel's changed.
        let sorts = [self.panel(0).sort.clone(), self.panel(1).sort.clone()];
        if let Some(s) = [a, 1 - a].into_iter().find(|&s| sorts[s] != c.sort) {
            c.sort = sorts[s].clone();
            c.stale = true;
        }
        let filters = [self.panel(0).filter.clone(), self.panel(1).filter.clone()];
        if let Some(s) = [a, 1 - a].into_iter().find(|&s| filters[s] != c.filter) {
            c.filter = filters[s].clone();
            c.stale = true;
        }
        for s in 0..2 {
            if self.panel(s).sort != c.sort {
                self.panel_mut(s).set_sort(c.sort.clone());
            }
            if self.panel(s).filter != c.filter {
                self.panel_mut(s).set_filter_text(c.filter.clone());
            }
        }

        // The pairs, made again when either list changed.
        let (l, r) = (&self.panel(0).listing, &self.panel(1).listing);
        if c.stale || !c.pairs.current(l, r) {
            c.pairs = Arc::new(compare::compare(l, r, &c.sort, &c.opts));
            c.stale = false;
            for s in 0..2 {
                self.panel_mut(s).compare = Some(CompareView { side: CompareSide::of(s), pairs: c.pairs.clone() });
            }
            if let Some((name, dir)) = &c.cursor {
                if let Some(i) = c.pairs.find(name, *dir) {
                    c.row = i + 1;
                }
            } else {
                c.row = 0;
            }
            changed = true;
        }

        // The same row and scroll position on both sides.
        for s in 0..2 {
            let p = self.panel_mut(s);
            if p.cursor != c.row {
                p.set_cursor_row(c.row);
                changed = true;
            }
        }
        c.row = self.panel(0).cursor;
        let offsets = [self.panel(0).scroll_offset(), self.panel(1).scroll_offset()];
        if (offsets[0] - offsets[1]).abs() > 0.5 {
            let from = [a, 1 - a].into_iter().find(|&s| (offsets[s] - c.scroll).abs() > 0.5).unwrap_or(a);
            c.scroll = offsets[from];
            self.panel_mut(1 - from).scroll_to(c.scroll);
            changed = true;
        } else {
            c.scroll = offsets[0];
        }
        self.compare = Some(c);
        changed
    }

    /// What the compare bar shows, if compare mode is on.
    pub(super) fn compare_bar_view(&self) -> Option<BarView> {
        let c = self.compare.as_ref()?;
        let rel = if c.rel.is_empty() {
            String::new()
        } else {
            let sep = &self.panel(0).sep;
            c.rel.iter().map(|n| format!("{sep}{}", n[0])).collect()
        };
        Some(BarView {
            roots: c.root_names.clone(),
            rel,
            counts: c.pairs.counts,
            only_differences: c.opts.only_differences,
            ignore_hour: c.opts.ignore_hour,
        })
    }

    pub(super) fn compare_bar_action(&mut self, a: BarAction) {
        use crate::palette::CommandId as C;
        match a {
            BarAction::OnlyDifferences => self.compare_command(C::CompareOnlyDifferences),
            BarAction::IgnoreHour => self.compare_command(C::CompareIgnoreHour),
            BarAction::Close => self.end_compare(),
        }
    }
}

/// "3 new, 1 deleted, 5 changed", or None if nothing differs.
fn summary(n: &compare::Counts) -> Option<String> {
    let mut parts = Vec::new();
    if n.new > 0 {
        parts.push(format!("{} new", n.new));
    }
    if n.deleted > 0 {
        parts.push(format!("{} deleted", n.deleted));
    }
    if n.changed > 0 {
        parts.push(format!("{} changed", n.changed));
    }
    if n.collisions > 0 {
        parts.push(fmt::plural(n.collisions, "name collision", "name collisions"));
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// The bar below the panels in compare mode: the compared folders, where
/// both tabs are below them, the counts, and its switches.
pub(super) fn compare_bar(ui: &mut Ui, rect: Rect, view: &BarView, theme: &Theme) -> Vec<BarAction> {
    let mut actions = Vec::new();
    let painter = ui.painter_at(rect);
    let inner = rect.shrink2(vec2(0.0, 2.0));
    painter.rect(inner, 6.0, theme.panel, Stroke::new(1.0_f32, theme.border), egui::StrokeKind::Inside);
    let mut child = ui.new_child(UiBuilder::new().max_rect(inner.shrink2(vec2(10.0, 0.0))).layout(egui::Layout::right_to_left(egui::Align::Center)));
    let ui = &mut child;
    ui.spacing_mut().item_spacing = vec2(10.0, 0.0);
    if ui.add(egui::Button::new("×").frame(false)).on_hover_text("End compare mode (Shift+F2)").clicked() {
        actions.push(BarAction::Close);
    }
    let mut only = view.only_differences;
    if ui.checkbox(&mut only, "Only differences").changed() {
        actions.push(BarAction::OnlyDifferences);
    }
    let mut hour = view.ignore_hour;
    if ui.checkbox(&mut hour, "Ignore 1 h").on_hover_text("Times exactly an hour apart count as the same (FAT drives, daylight saving time)").changed() {
        actions.push(BarAction::IgnoreHour);
    }
    let n = &view.counts;
    let counts = [
        (format!("+ {}", n.new), theme.added, "new"),
        (format!("− {}", n.deleted), theme.removed, "deleted"),
        (format!("~ {}", n.changed + n.collisions), theme.changed, "changed"),
        (format!("= {}", n.same), theme.muted, "same"),
    ];
    for (text, color, what) in counts.into_iter().rev() {
        ui.label(egui::RichText::new(text).color(color)).on_hover_text(what);
    }
    // What is left: the folders, shortened at the start if need be.
    let left = ui.available_rect_before_wrap();
    let text = format!("⇄  {}   →   {}   {}", view.roots[0], view.roots[1], view.rel);
    let galley = crate::panel::elide_start(ui, &text, FontId::proportional(13.0), theme.text, left.width().max(40.0));
    let at = pos2(left.left(), left.center().y - galley.size().y / 2.0);
    ui.painter().galley(at, galley, theme.text);
    actions
}
