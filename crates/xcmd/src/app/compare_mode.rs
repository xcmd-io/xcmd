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

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use eframe::egui::{self, pos2, FontId, Rect, Ui};
use xcmd_core::compare::{self, Content, Options, Pairs, Side as CompareSide};
use xcmd_core::compare_content::{self, Comparer, Job, PluginReader, Reader, Verdict};
use xcmd_core::copy_differences;
use xcmd_core::listing::FolderSize;
use xcmd_core::listing::Sort;
use xcmd_core::path;
use xcmd_protocol::{code, op, Request, Value};

use super::{Pending, XcmdApp};
use crate::fmt;
use crate::op_dlg::{Op, OpAction, Stage};
use crate::panel::{CompareView, Panel};
use crate::status::{TaskId, TaskInfo};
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
    /// Made again because a folder changed by itself: the rows in view stay
    /// where they are.
    in_place: bool,
    /// What comparing contents found (Space, Alt+Shift+Enter), by the two
    /// items as they were.
    content: HashMap<ContentKey, Content>,
    /// Comparisons of contents running.
    runs: Vec<ContentRun>,
    next_run: u64,
}

impl Compare {
    /// The pairs are about to be made again because a folder changed by
    /// itself: the rows in view stay where they are.
    pub(super) fn keep_in_place(&mut self) {
        self.in_place = true;
    }
}

/// Two compared items as they were: on each side its plugin, path, size
/// (files only: a folder's is added up by the comparison) and time. If
/// either changes, what was found no longer applies.
type ContentKey = [(usize, String, Option<i64>, Option<i64>); 2];

/// Contents being compared (one Space, or one Alt+Shift+Enter).
struct ContentRun {
    id: u64,
    comparer: Comparer,
    jobs: Vec<RunJob>,
    /// Which jobs have a result.
    done: Vec<bool>,
    /// Folders still being compared: how many items were already found to
    /// differ (shown as different before the comparison ends).
    early: Vec<u64>,
    /// What it compares, for the background tasks.
    path: String,
}

/// One pair being compared: its key, and where its items are on each side
/// (for the folders' sizes found).
struct RunJob {
    key: ContentKey,
    /// Folders: their sizes are shown as they are added up.
    is_dir: bool,
    dirs: [String; 2],
    names: [String; 2],
}

/// The key of the item at view position `pos` of panel `p`.
fn item_key(p: &Panel, pos: usize) -> Option<(usize, String, Option<i64>, Option<i64>)> {
    let row = p.listing.get(pos)?;
    let columns = p.listing.columns();
    let value = |c: Option<usize>| c.and_then(|c| columns.value(row, c)).and_then(Value::as_i64);
    let size = if row.entry.is_dir() { None } else { value(compare::size_column(columns)) };
    let time = value(compare::time_column(columns));
    Some((p.plugin, p.child_path(&row.entry.name), size, time))
}

/// A copy or move into a folder that compare mode showed as missing: the
/// folder is being created first (by request `req`), then the operation
/// (found by what it acts on) starts.
pub(super) struct Creating {
    req: u64,
    uid: u64,
    dir: String,
    names: Vec<String>,
    op: Op,
}

/// What the compare bar shows (made before the panels are drawn).
pub(super) struct BarView {
    counts: compare::Counts,
    only_differences: bool,
    ignore_hour: bool,
    /// Why the differences can't be copied to the right, to the left.
    blocked: [Option<&'static str>; 2],
}

pub(super) enum BarAction {
    OnlyDifferences,
    IgnoreHour,
    CopyRight,
    CopyLeft,
    Close,
}

/// Folder sizes found by comparing contents: (folder, name, what is in it
/// and whether that is all of it); None: not known after all.
type FolderSizes = Vec<(String, String, Option<(compare_content::Totals, bool)>)>;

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
        let opts = Options {
            case_sensitive: sensitive(roots[0].0) && sensitive(roots[1].0),
            loses_times: [0, 1].map(|s| self.loses_times(roots[s].0)),
            ..Options::default()
        };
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
            in_place: false,
            content: HashMap::new(),
            runs: Vec::new(),
            next_run: 1,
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

    /// Files copied to this plugin get the time of the copy: it takes files
    /// but no times (as S3; archives keep them).
    fn loses_times(&self, plugin: usize) -> bool {
        self.mount_parents[plugin].is_none()
            && self.hosts[plugin].as_ref().is_some_and(|h| !h.info.local && h.info.supports(op::WRITE) && !h.info.supports(op::MTIME))
    }

    /// Back to the usual panels: each tab stays in its folder, with the
    /// cursor on the item it was on (if that is on its side).
    pub(super) fn end_compare(&mut self) {
        let Some(c) = self.compare.take() else { return };
        self.finish_compare(c);
        self.announce("Compare mode ended");
        self.toast("Compare mode ended");
    }

    fn finish_compare(&mut self, mut c: Compare) {
        self.drop_runs(&mut c);
        // Copy dialogs no longer offer to create a compared folder.
        for o in &mut self.ops {
            if let Some(d) = &mut o.dlg.dest {
                d.creates = None;
            }
        }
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
        // Leaving the folder stops comparing what is in it.
        self.stop_content_runs();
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
        self.stop_content_runs();
        for side in 0..2 {
            let p = self.panel(side);
            let path = p.listing.path.clone();
            self.navigate(side, path, None);
        }
        // What was found of contents is found again on request.
        if let Some(c) = &mut self.compare {
            c.content.clear();
            c.stale = true;
        }
    }

    /// The commands about compare mode other than Shift+F2.
    /// Alt+↓ / Alt+↑ in compare mode: the cursor to the next / previous
    /// pair of files that differ (new, deleted or changed; not those whose
    /// contents were found the same), in both panels.
    pub(super) fn go_to_changed_file(&mut self, next: bool) {
        let a = self.active;
        if !self.compared(self.panel(a).uid) {
            return self.toast("Not in compare mode (Shift+F2 compares the panels' folders)");
        }
        let p = self.panel(a);
        let Some(view) = &p.compare else { return };
        let pairs = &view.pairs;
        let changed = |i: usize| pairs.get(i).is_some_and(|p| !p.is_dir && p.differs() && !matches!(p.content, Content::Same));
        // UI rows: ".." first, then the pairs.
        let here = p.cursor.checked_sub(1);
        let found = if next {
            let from = here.map_or(0, |i| i + 1);
            (from..pairs.len()).find(|&i| changed(i))
        } else {
            (0..here.unwrap_or(0)).rev().find(|&i| changed(i))
        };
        match found {
            Some(i) => {
                self.panel_mut(a).set_cursor_row(i + 1);
                self.sync_compare();
            }
            None => self.toast(if next { "No later changed file" } else { "No earlier changed file" }),
        }
    }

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
        for (s, picked) in picked.iter_mut().enumerate() {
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
                    *picked += 1;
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
            c.opts.loses_times.swap(0, 1);
            for n in &mut c.rel {
                n.swap(0, 1);
            }
            // What was found of contents, with its sides swapped too.
            c.content = c.content.drain().map(|([a, b], found)| ([b, a], found)).collect();
            self.drop_runs(&mut c);
            c.stale = true;
        } else if cur != c.uids || self.pane.is_some() || (0..2).any(|s| self.panel(s).in_search()) {
            // Another tab, the quick view, or a search shown.
            self.finish_compare(c);
            self.announce("Compare mode ended");
            return true;
        }
        let mut changed = false;
        let a = self.active;
        if self.take_content_results(&mut c) {
            c.stale = true;
            changed = true;
        }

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

        // The pairs, made again when either list changed. `moved`: by how
        // many rows the one held on to did.
        let mut moved = None;
        let (l, r) = (&self.panel(0).listing, &self.panel(1).listing);
        if c.stale || !c.pairs.current(l, r) {
            let pairs = if c.content.is_empty() && c.runs.is_empty() {
                compare::compare(l, r, &c.sort, &c.opts)
            } else {
                // Being compared: with what already differs, if anything.
                let running: HashMap<&ContentKey, u64> = c
                    .runs
                    .iter()
                    .flat_map(|run| {
                        run.jobs.iter().zip(&run.done).zip(&run.early).filter(|((_, done), _)| !**done).map(|((j, _), early)| (&j.key, *early))
                    })
                    .collect();
                let (lp, rp) = (self.panel(0), self.panel(1));
                let found = |a: usize, b: usize| -> Content {
                    let (Some(ka), Some(kb)) = (item_key(lp, a), item_key(rp, b)) else { return Content::Unknown };
                    let key = [ka, kb];
                    match running.get(&key) {
                        Some(0) => Content::Comparing,
                        // (Found to differ already; the count may still grow.)
                        Some(&n) => Content::Differ(n),
                        None => c.content.get(&key).cloned().unwrap_or_default(),
                    }
                };
                compare::compare_with(l, r, &c.sort, &c.opts, &found)
            };
            // The row to hold on to: the cursor's, if it is in view, else the
            // first one there.
            let held = std::mem::take(&mut c.in_place).then(|| {
                let view = &self.panel(0).visible;
                let row = if view.contains(&c.row) || view.is_empty() { c.row } else { view.start };
                (row, row.checked_sub(1).and_then(|i| c.pairs.get(i)).map(|p| (p.name.clone(), p.is_dir)))
            });
            c.pairs = Arc::new(pairs);
            c.stale = false;
            for s in 0..2 {
                self.panel_mut(s).compare = Some(CompareView { side: CompareSide::of(s), pairs: c.pairs.clone() });
            }
            if let Some((name, dir)) = &c.cursor {
                // (From the history only the name is known: a folder first.)
                if let Some(i) = c.pairs.find(name, *dir).or_else(|| c.pairs.find(name, !*dir)) {
                    c.row = i + 1;
                }
            } else {
                c.row = 0;
            }
            // The row it is on now (one that went: nothing moves).
            moved = held.and_then(|(from, item)| {
                let to = match item {
                    Some((name, dir)) => c.pairs.find(&name, dir)? + 1,
                    None => 0,
                };
                Some(to as f32 - from as f32)
            });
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
        if let Some(rows) = moved {
            c.scroll = (c.scroll + rows * self.panel(0).row_height()).max(0.0);
            for s in 0..2 {
                self.panel_mut(s).scroll_to(c.scroll);
            }
        }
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
        self.note_folders_to_create();
        changed
    }

    /// A compared folder that isn't there, of `plugin`: its side and path.
    fn missing_compared(&self, plugin: usize) -> Option<(usize, String)> {
        self.compare.as_ref()?;
        (0..2).map(|s| self.panel(s)).enumerate().find(|(_, p)| p.plugin == plugin && p.listing.missing).map(|(s, p)| (s, p.listing.path.clone()))
    }

    /// Copy and Move dialogs whose destination is a compared folder that
    /// isn't there say that it will be created.
    fn note_folders_to_create(&mut self) {
        let missing: Vec<(usize, String)> = (0..2).filter(|&s| self.panel(s).listing.missing).map(|s| (self.panel(s).plugin, self.panel(s).listing.path.clone())).collect();
        for o in &mut self.ops {
            if !matches!(o.dlg.stage, Stage::Confirm) {
                continue;
            }
            let plugin = o.destination_plugin;
            if let Some(d) = &mut o.dlg.dest {
                d.creates = missing.iter().find(|(p, _)| *p == plugin).map(|(_, path)| path.clone());
            }
        }
    }

    /// Starting op `k` (Copy, Move) into a compared folder that isn't
    /// there: the folder is created first, below the compared folder, and
    /// the operation starts once it is (see `compare_folder_created`). True
    /// if so.
    pub(super) fn compare_create_first(&mut self, k: usize) -> bool {
        let o = &self.ops[k];
        let Some(dest) = &o.dlg.dest else { return false };
        let Some((side, missing)) = self.missing_compared(o.destination_plugin) else { return false };
        if dest.dir.trim() != missing || self.mount_parents[o.destination_plugin].is_some() {
            return false;
        }
        let Some(c) = &self.compare else { return false };
        if c.rel.is_empty() {
            return false; // the compared folder itself: nothing to create it in
        }
        let plugin = o.destination_plugin;
        let Some(host) = self.hosts[plugin].clone() else { return false };
        if !(host.info.local || host.info.supports(op::MKDIR)) {
            return false;
        }
        let base = c.roots[side].1.clone();
        let rel: Vec<&str> = c.rel.iter().map(|n| n[side].as_str()).collect();
        let name = rel.join(&host.info.sep);
        let id = host.next_id();
        if host.send(&Request::Mkdir { id, path: base.clone(), name: name.clone() }).is_err() {
            return false;
        }
        let uid = self.panel(side).uid;
        self.pending.insert(id, Pending::Mkdir { uid, dir: base, typed: name });
        self.request_plugins.insert(id, plugin);
        let o = &mut self.ops[k];
        self.compare_creating = Some(Creating { req: id, uid: o.uid, dir: o.dir.clone(), names: o.names.clone(), op: o.dlg.op });
        o.dlg.stage = Stage::Running;
        o.dlg.current = Some(format!("Creating {missing}"));
        true
    }

    /// The folder `compare_create_first` asked for was created (`error`:
    /// None), or not. True if the request was that one: the compared side
    /// is read again (it is there now), and the operation starts, or shows
    /// why the folder could not be made.
    pub(super) fn compare_folder_created(&mut self, req: u64, error: Option<(Option<String>, String)>) -> bool {
        if self.compare_creating.as_ref().is_none_or(|c| c.req != req) {
            return false;
        }
        let Some(made) = self.compare_creating.take() else { return false };
        let k = self.ops.iter().position(|o| o.uid == made.uid && o.dir == made.dir && o.names == made.names && o.dlg.op == made.op);
        let failed = error.filter(|(code_, _)| code_.as_deref() != Some(code::EXISTS));
        if let Some((_, message)) = failed {
            if let Some(k) = k {
                self.ops[k].dlg.refused(format!("The folder could not be created: {message}"));
            }
            return true;
        }
        for s in 0..2 {
            if self.panel(s).listing.missing {
                let path = self.panel(s).listing.path.clone();
                self.navigate(s, path, None);
            }
        }
        if let Some(k) = k {
            let o = &mut self.ops[k];
            o.dlg.stage = Stage::Confirm;
            o.dlg.current = None;
            if let Some(d) = &mut o.dlg.dest {
                d.creates = None;
            }
            self.op_action(k, OpAction::Start);
        }
        true
    }

    /// Space (`all`: false) in compare mode: the contents of the pair
    /// under the cursor are compared (two files byte by byte, two folders
    /// all the way down, which also adds up their sizes). Alt+Shift+Enter
    /// (`all`): the pairs with a selected item on either side, or else all
    /// pairs on both sides; pairs already found the same or different are
    /// not compared again (Ctrl+R forgets what was found).
    pub(super) fn compare_contents(&mut self, all: bool) {
        let Some(c) = &self.compare else { return };
        let (lp, rp) = (self.panel(0), self.panel(1));
        let pairs = c.pairs.clone();
        let selected = |p: &compare::Pair| {
            p.left.and_then(|v| lp.listing.get(v)).is_some_and(|r| lp.selected.contains(&r.entry.name))
                || p.right.and_then(|v| rp.listing.get(v)).is_some_and(|r| rp.selected.contains(&r.entry.name))
        };
        let chosen: Vec<&compare::Pair> = if all {
            let marked: Vec<&compare::Pair> = pairs.items.iter().filter(|p| selected(p)).collect();
            if marked.is_empty() { pairs.items.iter().collect() } else { marked }
        } else {
            lp.pair_at(lp.cursor).into_iter().collect()
        };
        let running: HashSet<&ContentKey> = c.runs.iter().flat_map(|run| run.jobs.iter().zip(&run.done).filter(|(_, d)| !**d).map(|(j, _)| &j.key)).collect();
        let readers: [Option<Arc<dyn Reader>>; 2] =
            [lp.plugin, rp.plugin].map(|plugin| self.hosts[plugin].clone().map(|h| Arc::new(PluginReader::new(h)) as Arc<dyn Reader>));
        let mut known: Vec<(ContentKey, Content)> = Vec::new();
        let mut work: Vec<(RunJob, Job)> = Vec::new();
        // Folders on one side only: their sizes are added up as usual.
        let mut sizes: [Vec<String>; 2] = [Vec::new(), Vec::new()];
        for p in chosen {
            let (Some(a), Some(b)) = (p.left, p.right) else {
                let (s, panel, pos) = match (p.left, p.right) {
                    (Some(a), _) => (0, lp, a),
                    (_, Some(b)) => (1, rp, b),
                    _ => continue,
                };
                let row = panel.listing.get(pos).filter(|r| r.entry.is_dir());
                // (With Alt+Shift+Enter, not those already added up.)
                if let Some(row) = row.filter(|r| !all || !r.folder_size.as_ref().is_some_and(|f| f.complete)) {
                    sizes[s].push(row.entry.name.clone());
                }
                continue;
            };
            let (Some(ka), Some(kb)) = (item_key(lp, a), item_key(rp, b)) else { continue };
            let key: ContentKey = [ka, kb];
            if running.contains(&key) || (all && matches!(c.content.get(&key), Some(Content::Same | Content::Differ(_)))) {
                continue;
            }
            // Files of different sizes differ: nothing to read.
            if !p.is_dir && key[0].2.is_some() && key[1].2.is_some() && key[0].2 != key[1].2 {
                known.push((key, Content::Differ(1)));
                continue;
            }
            let [Some(left), Some(right)] = &readers else {
                known.push((key, Content::Failed("The plugin is not available".to_owned())));
                continue;
            };
            let names = [lp.listing.get(a), rp.listing.get(b)].map(|r| r.map(|r| r.entry.name.clone()).unwrap_or_default());
            let job = Job {
                left: compare_content::Side { reader: left.clone(), path: key[0].1.clone() },
                right: compare_content::Side { reader: right.clone(), path: key[1].1.clone() },
                is_dir: p.is_dir,
                case_sensitive: c.opts.case_sensitive,
            };
            work.push((RunJob { key, is_dir: p.is_dir, dirs: [lp.listing.path.clone(), rp.listing.path.clone()], names }, job));
        }
        let what = if let [(one, _)] = &work[..] { one.key[0].1.clone() } else { lp.display_path() };
        let (n, waker) = (work.len() + known.len() + sizes[0].len() + sizes[1].len(), self.waker.clone());
        let Some(c) = &mut self.compare else { return };
        for (key, content) in known {
            c.content.insert(key, content);
        }
        if !work.is_empty() {
            let (jobs, run_jobs): (Vec<Job>, Vec<RunJob>) = work.into_iter().map(|(r, j)| (j, r)).unzip();
            let id = c.next_run;
            c.next_run += 1;
            let n = run_jobs.len();
            c.runs.push(ContentRun { id, comparer: Comparer::start(jobs, waker), done: vec![false; n], early: vec![0; n], jobs: run_jobs, path: what });
        }
        c.stale = true;
        for (s, names) in sizes.into_iter().enumerate() {
            if !names.is_empty() {
                self.calculate_sizes_on(s, names, !all);
            }
        }
        if all {
            if n == 0 {
                self.toast("Nothing to compare: no items on both sides that weren't compared already");
            } else {
                self.announce(format!("Comparing the contents of {}", fmt::plural(n, "item", "items")));
            }
        }
        self.sync_compare();
    }

    /// Takes what the comparisons of contents found: kept by the items'
    /// keys, and the folders' sizes shown. True if anything changed.
    fn take_content_results(&mut self, c: &mut Compare) -> bool {
        let mut changed = false;
        // Folder sizes: (folder, name, what is in it, whole); None: not
        // known after all (the comparison failed or stopped).
        let mut sizes: FolderSizes = Vec::new();
        // Every folder walked to the end, for the folder size cache.
        let mut walked: Vec<compare_content::FolderTotal> = Vec::new();
        c.runs.retain_mut(|run| {
            // (Asked first: a result may come in after the last one taken.)
            let running = run.comparer.is_running();
            // Trees read, even if their contents are still being compared.
            walked.extend(run.comparer.take_walked());
            // Folders still being compared: their sizes so far (whole once
            // both trees were read), and what already differs.
            for (i, now) in run.comparer.take_partial() {
                let job = &run.jobs[i];
                for (s, t) in now.totals.into_iter().enumerate() {
                    sizes.push((job.dirs[s].clone(), job.names[s].clone(), Some((t, now.listed))));
                }
                if run.early[i] != now.differ {
                    run.early[i] = now.differ;
                    changed = true;
                }
            }
            for (i, outcome) in run.comparer.take_results() {
                let job = &run.jobs[i];
                run.done[i] = true;
                changed = true;
                for s in 0..2 {
                    if job.is_dir {
                        let whole = outcome.totals.map(|t| (t[s], true));
                        sizes.push((job.dirs[s].clone(), job.names[s].clone(), whole));
                    }
                }
                let content = match outcome.verdict {
                    Verdict::Same => Content::Same,
                    Verdict::Differ { items } => Content::Differ(items),
                    Verdict::Failed(why) if why == "Stopped" => continue,
                    Verdict::Failed(why) => Content::Failed(why),
                };
                c.content.insert(job.key.clone(), content);
            }
            if !running {
                changed = true; // what it didn't do is no longer being compared
                for (job, done) in run.jobs.iter().zip(&run.done) {
                    if job.is_dir && !done {
                        for s in 0..2 {
                            sizes.push((job.dirs[s].clone(), job.names[s].clone(), None));
                        }
                    }
                }
            }
            running
        });
        for (s, (plugin, _)) in c.roots.iter().enumerate() {
            self.cache_compared_sizes(*plugin, s, &walked);
        }
        self.show_folder_sizes(sizes);
        changed
    }

    /// Folder sizes found by comparing contents, in the compared panels
    /// that still show the folders they are in.
    fn show_folder_sizes(&mut self, sizes: FolderSizes) {
        for (dir, name, size) in sizes {
            for s in 0..2 {
                let p = self.panel_mut(s);
                if p.listing.path != dir {
                    continue;
                }
                match size {
                    Some((t, complete)) => {
                        let size = FolderSize { bytes: Value::Int(t.bytes as i64), files: t.files, folders: t.folders, complete, cached: None };
                        p.listing.set_folder_size(&name, size);
                    }
                    None => p.listing.forget_unfinished_size(&name),
                }
            }
        }
    }

    /// Stops comparing contents (the folders' sizes not added up to the end
    /// are not shown).
    fn stop_content_runs(&mut self) {
        if let Some(mut c) = self.compare.take() {
            self.drop_runs(&mut c);
            self.compare = Some(c);
        }
    }

    fn drop_runs(&mut self, c: &mut Compare) {
        let mut sizes = Vec::new();
        let mut walked = Vec::new();
        for run in c.runs.drain(..) {
            run.comparer.stop();
            // The trees read before it stopped: their sizes are kept.
            walked.extend(run.comparer.take_walked());
            for (job, done) in run.jobs.iter().zip(&run.done) {
                if job.is_dir && !done {
                    for s in 0..2 {
                        sizes.push((job.dirs[s].clone(), job.names[s].clone(), None));
                    }
                }
            }
        }
        for (s, (plugin, _)) in c.roots.iter().enumerate() {
            self.cache_compared_sizes(*plugin, s, &walked);
        }
        self.show_folder_sizes(sizes);
    }

    /// Comparisons of contents still running (tests wait for them).
    #[cfg(test)]
    pub(super) fn compare_busy(&self) -> bool {
        self.compare.as_ref().is_some_and(|c| c.runs.iter().any(|r| r.comparer.is_running()))
    }

    /// The comparisons of contents, as background tasks.
    pub(super) fn compare_tasks(&self) -> Vec<TaskInfo> {
        let Some(c) = &self.compare else { return Vec::new() };
        c.runs
            .iter()
            .filter(|r| r.comparer.is_running())
            .map(|r| {
                let (done, total, bytes) = r.comparer.progress();
                TaskInfo {
                    id: TaskId::Compare(r.id),
                    title: "Comparing contents".to_owned(),
                    path: r.path.clone(),
                    place: "Compare mode".to_owned(),
                    progress: format!("{done} of {}, {} read", fmt::plural(total, "item", "items"), fmt::size(bytes)),
                    started: r.comparer.started,
                }
            })
            .collect()
    }

    /// Stops comparison `id` (from the background tasks).
    pub(super) fn stop_compare_run(&mut self, id: u64) {
        if let Some(r) = self.compare.as_ref().and_then(|c| c.runs.iter().find(|r| r.id == id)) {
            r.comparer.stop();
        }
    }

    /// Alt+← / Alt+→ in compare mode: both tabs move through their
    /// histories together, if both places they come to are below the
    /// compared folders, at the same place there (compare mode moved them
    /// there together). True if so; otherwise compare mode isn't for it.
    pub(super) fn compare_history(&mut self, back: bool) -> bool {
        let Some(c) = &self.compare else { return false };
        let mut found = Vec::new();
        for (s, (plugin, root)) in c.roots.iter().enumerate() {
            let p = self.panel(s);
            let here = p.visit();
            let stack = if back { &p.back } else { &p.forward };
            let Some(v) = stack.iter().rev().find(|v| !v.same(&here)) else { return false };
            if v.search.is_some() || v.plugin != *plugin {
                return false;
            }
            let Some(rel) = below_root(root, &v.path, &p.sep) else { return false };
            found.push((rel, v.select.clone()));
        }
        let key = |n: &str| compare::name_key(n, c.opts.case_sensitive);
        let (left, right) = (&found[0].0, &found[1].0);
        if left.len() != right.len() || left.iter().zip(right).any(|(a, b)| key(a) != key(b)) {
            return false;
        }
        let rel: Vec<[String; 2]> = left.iter().cloned().zip(right.iter().cloned()).map(|(a, b)| [a, b]).collect();
        let select = found[self.active].1.clone();
        // As go_history does, on both sides.
        let mut targets = Vec::new();
        for s in 0..2 {
            let p = self.panel_mut(s);
            let here = p.visit();
            let (from, to) = if back { (&mut p.back, &mut p.forward) } else { (&mut p.forward, &mut p.back) };
            let Some(visit) = std::iter::from_fn(|| from.pop()).find(|v| !v.same(&here)) else { return false };
            to.push(here);
            p.history_nav = true;
            p.next_search = None;
            targets.push((visit.plugin, visit.path));
        }
        self.stop_content_runs();
        let Some(c) = &mut self.compare else { return false };
        c.rel = rel;
        c.cursor = select.map(|n| (n, true));
        c.row = 0;
        c.stale = true;
        self.compare_nav = true;
        for (s, (plugin, path)) in targets.into_iter().enumerate() {
            let tab = self.sides[s].current;
            self.navigate_plugin(s, tab, plugin, path, None, None);
        }
        self.compare_nav = false;
        self.sync_compare();
        true
    }

    /// What the compare bar shows, if compare mode is on.
    pub(super) fn compare_bar_view(&self) -> Option<BarView> {
        let c = self.compare.as_ref()?;
        Some(BarView {
            counts: c.pairs.counts,
            only_differences: c.opts.only_differences,
            ignore_hour: c.opts.ignore_hour,
            blocked: [0, 1].map(|source| self.differences_blocked(source)),
        })
    }

    pub(super) fn compare_bar_action(&mut self, ctx: &egui::Context, a: BarAction) {
        use crate::palette::CommandId as C;
        match a {
            BarAction::OnlyDifferences => self.compare_command(C::CompareOnlyDifferences),
            BarAction::IgnoreHour => self.compare_command(C::CompareIgnoreHour),
            BarAction::CopyRight => self.start_copy_differences(ctx, true),
            BarAction::CopyLeft => self.start_copy_differences(ctx, false),
            BarAction::Close => self.end_compare(),
        }
    }

    /// What *Copy differences* compares, from side `source` (0 left, 1
    /// right) to the other: the compared folders as the panels show them,
    /// by the same rules.
    pub(super) fn differences_job(&self, source: usize) -> Option<copy_differences::Job> {
        let c = self.compare.as_ref()?;
        let target = 1 - source;
        let (from, to) = (self.panel(source), self.panel(target));
        let (here, there) = (self.hosts[from.plugin].clone()?, self.hosts[to.plugin].clone()?);
        let mut missing = Vec::new();
        if to.listing.missing {
            // Its folders above that may be missing too, below the compared
            // one.
            let names: Vec<String> = c.rel.iter().map(|names| names[target].clone()).collect();
            let root = &c.roots[target].1;
            missing = (1..=names.len()).map(|n| compare::below(root, &names[..n], &there.info.sep, there.info.local)).collect();
            if missing.is_empty() {
                missing.push(to.listing.path.clone());
            }
        }
        let mut contents = HashMap::new();
        for (key, found) in &c.content {
            let same = match found {
                Content::Same => true,
                Content::Differ(_) => false,
                _ => continue,
            };
            let (a, b) = (&key[source], &key[target]);
            if (a.0, b.0) == (from.plugin, to.plugin) {
                let seen = [a, b].map(|k| copy_differences::Seen { size: k.2, modified: k.3 });
                contents.insert((a.1.clone(), b.1.clone()), (seen, same));
            }
        }
        Some(copy_differences::Job {
            source: here,
            source_dir: from.listing.path.clone(),
            target: there,
            target_dir: to.listing.path.clone(),
            missing,
            only: self.differences_scope(c.opts.case_sensitive),
            options: Options { loses_times: [c.opts.loses_times[source], c.opts.loses_times[target]], ..c.opts },
            contents,
        })
    }
}

/// The folder names leading from `root` to `path` (empty: `root` itself),
/// or None if `path` is not `root` or below it.
fn below_root(root: &str, path: &str, sep: &str) -> Option<Vec<String>> {
    let rest = path.strip_prefix(root)?;
    // "/a" is not below "/ab"; a root that ends with the separator ("C:\",
    // "/") is followed by a name directly.
    if !rest.is_empty() && !root.ends_with(sep) && !rest.starts_with(sep) {
        return None;
    }
    Some(rest.split(sep).filter(|n| !n.is_empty()).map(str::to_owned).collect())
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

/// The bar at the bottom of the two panels in compare mode (inside their
/// joined border, below a line): how many items are new, deleted, changed
/// and the same, and its switches. Where the panels are, their headers say.
pub(super) fn compare_bar(ui: &mut Ui, rect: Rect, view: &BarView, theme: &Theme) -> Vec<BarAction> {
    use crate::viewer::{cross, header_button, Ak};
    let mut actions = Vec::new();
    let painter = ui.painter_at(rect);
    let id = egui::Id::unique("xcmd-compare-bar");
    let y = rect.center().y;
    let font = FontId::proportional(12.5);
    // From the right: close, then the switches.
    let mut x = rect.right() - 6.0;
    let (r, close) = header_button(ui, theme, id.with("close"), &mut x, y, 26.0, false, true, "End compare mode (Shift+F2)", Ak::Button);
    cross(&painter, r.center(), theme.muted);
    if close {
        actions.push(BarAction::Close);
    }
    x -= 6.0;
    let switches = [
        ("Ignore 1 h", "Ignore 1 h: times exactly an hour apart are the same (FAT drives, daylight saving time)", view.ignore_hour, BarAction::IgnoreHour),
        ("Only differences", "Only differences: hide the items that are the same", view.only_differences, BarAction::OnlyDifferences),
    ];
    for (label, tip, on, action) in switches {
        let w = ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), font.clone(), theme.text)).size().x + 16.0;
        let (r, clicked) = header_button(ui, theme, id.with(label), &mut x, y, w, on, true, tip, Ak::Toggle(on));
        painter.text(r.center(), egui::Align2::CENTER_CENTER, label, font.clone(), theme.text);
        if clicked {
            actions.push(action);
        }
    }
    // Then the copies, each its way.
    x -= 10.0;
    let copies = [
        ("Copy →", "Copy differences to the right: what is new or changed on the left", view.blocked[0], BarAction::CopyRight),
        ("← Copy", "Copy differences to the left: what is new or changed on the right", view.blocked[1], BarAction::CopyLeft),
    ];
    for (label, tip, blocked, action) in copies {
        let w = ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), font.clone(), theme.text)).size().x + 16.0;
        let tip = blocked.map_or_else(|| tip.to_owned(), |why| format!("{tip}\n{why}"));
        let (r, clicked) = header_button(ui, theme, id.with(label), &mut x, y, w, false, blocked.is_none(), &tip, Ak::Button);
        painter.text(r.center(), egui::Align2::CENTER_CENTER, label, font.clone(), if blocked.is_none() { theme.text } else { theme.disabled });
        if clicked {
            actions.push(action);
        }
    }
    // From the left: the counts, each in the color of its rows' marks (as
    // many as there is room for).
    let n = &view.counts;
    let counts = [
        ("+", n.new, "new", theme.added),
        ("−", n.deleted, "deleted", theme.removed),
        ("~", n.changed + n.collisions, "changed", theme.changed),
        ("=", n.same, "same", theme.muted),
    ];
    let end = x - 8.0;
    let mut at = rect.left() + 12.0;
    let mut said = Vec::new();
    for (mark, count, what, color) in counts {
        let galley = ui.fonts_mut(|f| f.layout_no_wrap(format!("{mark} {count} {what}"), FontId::proportional(13.0), color));
        let w = galley.size().x;
        if at + w > end {
            break;
        }
        painter.galley(pos2(at, y - galley.size().y / 2.0), galley, color);
        at += w + 18.0;
        said.push(format!("{count} {what}"));
    }
    ui.ctx().accesskit_node_builder(id.with("counts"), |b| {
        b.set_role(egui::accesskit::Role::Label);
        b.set_label(format!("Compared: {}", said.join(", ")));
        b.set_bounds(crate::viewer::ak(Rect::from_min_max(pos2(rect.left() + 12.0, rect.top()), pos2(at.max(rect.left() + 13.0), rect.bottom()))));
    });
    actions
}
