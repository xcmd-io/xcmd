//! A table's rows in a grid (F3 on a table of a database, in a window;
//! Shift+F3, in the quick view beside the list): the plugin
//! keeps one query open (`rows_open`) and the grid asks for the pages it
//! shows (`rows_fetch`), so a table of any size opens at once and only
//! what is looked at is read.
//!
//! Rows are fetched in pages of [`PAGE`]; only those near what is shown
//! are kept. Scrolling is by row, not by pixel, so tables with billions of
//! rows scroll as well as small ones. Clicking a header sorts on the
//! server (Shift: by more columns); Ctrl+End reads to the end; Ctrl+C
//! copies the selection as tab-separated text.
//!
//! A cell's whole value is shown in the standard viewer: below the rows
//! (Shift+F3 or Enter, following the cursor) or in a window (F3). It is
//! written to a file of its own for that (see `scratch`).

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{self, pos2, vec2, Align2, CornerRadius, Event, FontId, Key, Rect, Sense, Stroke, StrokeKind, Ui, Vec2};
use xcmd_core::host::{PluginHost, Replies};
use xcmd_protocol::{GridColumn, Request, Response, RowValue, SortKey};

mod tools;

use crate::dialog::{DialogWindow, WindowEnv};
use crate::theme::Theme;
use crate::viewer::{cross, header_button, pop_out_icon, Action, Ak, Look, Target, Viewer};

/// Rows per fetch.
pub const PAGE: u64 = 200;
/// Pages kept around what is shown.
const KEEP: u64 = 30;
/// Fetches at once.
const IN_FLIGHT: usize = 3;
/// The header with the table's name, as the viewer's.
const TITLE_H: f32 = 38.0;
const HEADER_H: f32 = 24.0;
const FOOTER_H: f32 = 24.0;
const BAR: f32 = 12.0;
/// The share of the height the cell's viewer takes at first, and the
/// least room either part keeps.
const PANE_SHARE: f32 = 0.45;
const PANE_MIN: f32 = 80.0;
/// The widest a binary column is made to fit its values.
const BINARY_W: f32 = 140.0;
/// Characters of a value shown in a cell.
const SHOWN: usize = 300;

/// A nonblocking response stream; dropping it cancels unfinished work.
pub(crate) trait GridReplies: Send {
    fn next(&mut self) -> Option<Response>;
}

impl GridReplies for Replies {
    fn next(&mut self) -> Option<Response> {
        self.recv_timeout(Duration::ZERO).ok()
    }
}

/// Supplies the same row, status and cell responses as a table plugin.
pub(crate) trait GridSource: Send + Sync {
    fn next_id(&self) -> u64;
    fn request(&self, request: &Request) -> io::Result<Box<dyn GridReplies>>;
    fn name(&self) -> &str;
    fn separator(&self) -> &str;
    fn column_key(&self, _index: usize, column: &GridColumn) -> String {
        column.name.clone()
    }
    fn cache_pages(&self) -> usize {
        usize::MAX
    }
    fn page_size(&self) -> u64 {
        PAGE
    }
    fn sorting_label(&self) -> &str {
        "sorting on the server…"
    }
    fn unavailable(&self) -> &'static str {
        "The plugin isn't answering"
    }
    fn unavailable_cell(&self) -> &'static str {
        "only its start: the plugin isn't answering"
    }
    fn missing_value(&self) -> Option<RowValue> {
        None
    }
    fn copy_full_cell(&self) -> bool {
        false
    }
}

struct PluginSource(Arc<PluginHost>);

impl GridSource for PluginSource {
    fn next_id(&self) -> u64 {
        self.0.next_id()
    }

    fn request(&self, request: &Request) -> io::Result<Box<dyn GridReplies>> {
        self.0.request(request).map(|replies| Box::new(replies) as Box<dyn GridReplies>)
    }

    fn name(&self) -> &str {
        &self.0.info.name
    }

    fn separator(&self) -> &str {
        &self.0.info.sep
    }
}

/// What the table is: its columns, about how many rows, whether whole
/// values can be read, a note (`Dirty read`).
#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    pub columns: Vec<GridColumn>,
    pub estimate: Option<u64>,
    pub cells: bool,
    pub note: Option<String>,
}

/// How far reading the table got.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub read: u64,
    pub complete: bool,
    pub sorting: bool,
    pub reopened: bool,
}

/// The cursor's cell in the viewer, below the rows (Shift+F3, Enter).
/// A cell for a viewer window (F3): the viewer below the rows, moved there
/// as it is, or a value read for a new one.
enum CellWindow {
    Moved(Box<Viewer>),
    Read(Target),
}

struct CellPane {
    viewer: Viewer,
    /// The cell shown, or being read to be shown (None: none yet, or the
    /// rows were read again).
    at: Option<(u64, usize)>,
    /// Its whole value, being read.
    fetch: Option<Box<dyn GridReplies>>,
    /// The file it is shown from, removed when another is shown.
    file: Option<PathBuf>,
    /// It has the keyboard (not the rows).
    focused: bool,
    /// The share of the height it takes.
    share: f32,
}

/// What a cell holds, to be viewed.
enum Content {
    /// Its bytes (a text's in UTF-8), and a note for the title.
    Bytes(Vec<u8>, Option<&'static str>),
    Null,
    /// Being read whole.
    Fetch(Box<dyn GridReplies>),
    /// Its row isn't read yet.
    Missing,
}

/// A table's columns as they were left (by name, so they survive the
/// table changing): those shown in their order, those hidden, the widths.
#[derive(Clone, Debug, Default)]
struct Layout {
    shown: Vec<String>,
    hidden: Vec<String>,
    widths: Vec<(String, f32)>,
}

impl Layout {
    /// Lays out `columns` so: the shown in their order, then any new ones;
    /// true if it had widths.
    fn apply(&self, columns: &[String], view: &mut Vec<usize>, widths: &mut [f32]) -> bool {
        let place = |name: &str| columns.iter().position(|c| c == name);
        let mut shown: Vec<usize> = self.shown.iter().filter_map(|n| place(n)).collect();
        for (c, column) in columns.iter().enumerate() {
            if !shown.contains(&c) && !self.hidden.contains(column) {
                shown.push(c);
            }
        }
        if !shown.is_empty() {
            *view = shown;
        }
        for (name, w) in &self.widths {
            if let Some(c) = place(name) {
                widths[c] = *w;
            }
        }
        !self.widths.is_empty()
    }
}

/// The column layouts left, by table (see [`Grid::layout_key`]): kept
/// while the app runs, not saved.
static LAYOUTS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Layout>>> = std::sync::LazyLock::new(Default::default);

fn kept_layout(key: &str) -> Option<Layout> {
    LAYOUTS.lock().ok()?.get(key).cloned()
}

/// A header pressed (see `Grid::col_move`): its column (its place in the
/// table), where it was grabbed from its left edge, where the pointer was
/// pressed, and whether it has moved far enough to be a move.
struct ColMove {
    column: usize,
    grab_dx: f32,
    from_x: f32,
    moving: bool,
}

/// How far a pressed header is dragged before it moves (as in the file
/// list).
const MOVE_DRAG: f32 = 6.0;

/// A header being moved (`m`), with the pointer at `x` and the columns
/// shown (`view`, their widths `ws`, starting at `origin`): its place
/// shown, its left edge from the first column's now, and the place it
/// would go to.
fn plan_move(view: &[usize], ws: &[f32], origin: f32, m: &ColMove, x: f32) -> Option<(usize, f32, usize)> {
    let from = view.iter().position(|&c| c == m.column)?;
    let w = ws[from];
    let end: f32 = ws.iter().sum();
    let left = (x - origin - m.grab_dx).clamp(0.0, (end - w).max(0.0));
    let to = crate::tabs::drop_index_gap(ws, Some(from), w, left + w / 2.0, 0.0);
    Some((from, left, to))
}

/// What the columns' menu was asked.
enum ColumnsMenu {
    /// Show or hide the table's column (its place).
    Toggle(usize),
    Reset,
}

/// The columns' menu (right-click on a header): each column, ticked if
/// shown; then putting them back as the table has them.
fn columns_menu(ui: &mut Ui, columns: &[GridColumn], view: &[usize]) -> Option<ColumnsMenu> {
    let mut choice = None;
    for (c, column) in columns.iter().enumerate() {
        let mut shown = view.contains(&c);
        let last = shown && view.len() == 1;
        if ui.add_enabled(!last, egui::Checkbox::new(&mut shown, &column.name)).clicked() {
            choice = Some(ColumnsMenu::Toggle(c));
        }
    }
    ui.separator();
    if ui.button("Reset columns").clicked() {
        choice = Some(ColumnsMenu::Reset);
        ui.close();
    }
    choice
}

/// Bytes from hex digits (`0x` first or not); what isn't a pair of hex
/// digits ends them.
fn unhex(text: &str) -> Vec<u8> {
    let digits = text.trim().strip_prefix("0x").or_else(|| text.trim().strip_prefix("0X")).unwrap_or(text.trim()).as_bytes();
    digits
        .chunks(2)
        .map_while(|pair| std::str::from_utf8(pair).ok().and_then(|p| u8::from_str_radix(p, 16).ok()).filter(|_| pair.len() == 2))
        .collect()
}

pub struct Grid {
    source: Box<dyn GridSource>,
    pub path: String,
    /// The table's name, as its folder's item is named.
    pub name: String,
    open: Option<Box<dyn GridReplies>>,
    /// The open table's request id.
    open_id: u64,
    pub schema: Option<Schema>,
    pub status: Status,
    pub error: Option<String>,
    pub sort: Vec<SortKey>,
    pages: HashMap<u64, Vec<Vec<RowValue>>>,
    fetching: HashMap<u64, Box<dyn GridReplies>>,
    to_end: Option<Box<dyn GridReplies>>,
    /// Go to the last row once all are read (Ctrl+End).
    go_end: bool,
    /// The cell with the cursor (row, column), and where a selection
    /// started.
    pub cursor: (u64, usize),
    pub anchor: Option<(u64, usize)>,
    /// The first row shown, and how far the columns are scrolled.
    pub top: u64,
    left: f32,
    /// Each column's width, by its place in the table.
    widths: Vec<f32>,
    /// The columns shown, in the order shown (their places in the table);
    /// the cursor's and the selection's columns are places in this.
    view: Vec<usize>,
    /// A header pressed, perhaps being dragged to move its column; and a
    /// count that gives the slides new ids when a move starts or ends.
    col_move: Option<ColMove>,
    col_gen: u64,
    /// Whether the widths were fitted to the first rows read (or set by
    /// the user), so they stay as they are.
    fitted: bool,
    pane: Option<CellPane>,
    /// A cell's value being read to be viewed in a window (F3), and the
    /// viewer's target once it is: the app opens the window.
    window_fetch: Option<(u64, usize, Box<dyn GridReplies>)>,
    copy_fetch: Option<(Box<dyn GridReplies>, egui::Context, Option<String>)>,
    cell_window: Option<CellWindow>,
    /// Rows that fit (as last drawn).
    fit: u64,
    /// Rows of wheel scrolling not yet whole.
    wheel: f32,
    /// The cursor moved: its column is scrolled into view when drawn.
    reveal: bool,
    resizing: Option<(usize, f32, f32)>,
    /// What to tell the user once (a copy that missed rows…).
    pub message: Option<String>,
    /// The find bar (Ctrl+F), and Export to CSV (Ctrl+S): its dialog, the
    /// export going on, and the folder it offers (the other panel's).
    find: Option<tools::GridFind>,
    export_dialog: Option<tools::ExportDialog>,
    export: Option<tools::Export>,
    pub export_dir: Option<PathBuf>,
}

impl Grid {
    pub fn new(host: Arc<PluginHost>, path: String, name: String) -> Self {
        Self::with_source(Box::new(PluginSource(host)), path, name)
    }

    pub(crate) fn with_source(source: Box<dyn GridSource>, path: String, name: String) -> Self {
        let mut grid = Grid {
            source,
            path,
            name,
            open: None,
            open_id: 0,
            schema: None,
            status: Status::default(),
            error: None,
            sort: Vec::new(),
            pages: HashMap::new(),
            fetching: HashMap::new(),
            to_end: None,
            go_end: false,
            cursor: (0, 0),
            anchor: None,
            top: 0,
            left: 0.0,
            widths: Vec::new(),
            view: Vec::new(),
            col_move: None,
            col_gen: 0,
            fitted: false,
            pane: None,
            window_fetch: None,
            copy_fetch: None,
            cell_window: None,
            fit: 20,
            wheel: 0.0,
            reveal: false,
            resizing: None,
            message: None,
            find: None,
            export_dialog: None,
            export: None,
            export_dir: None,
        };
        grid.open();
        grid
    }

    /// Opens the table (again, sorted as `sort` says): what was read goes.
    fn open(&mut self) {
        self.open = None;
        self.fetching.clear();
        self.to_end = None;
        self.go_end = false;
        self.pages.clear();
        self.status = Status::default();
        self.error = None;
        // The rows are read again: the cell's viewer reads its cell again.
        if let Some(pane) = &mut self.pane {
            pane.at = None;
            pane.fetch = None;
        }
        self.window_fetch = None;
        self.copy_fetch = None;
        // A search or an export reads rows by position: not of another sort.
        self.export = None;
        if let Some(f) = &mut self.find {
            f.stop();
        }
        self.open_id = self.source.next_id();
        let request = Request::RowsOpen { id: self.open_id, path: self.path.clone(), sort: self.sort.clone() };
        match self.source.request(&request) {
            Ok(replies) => self.open = Some(replies),
            Err(e) => self.error = Some(format!("{}: {e}", self.source.unavailable())),
        }
    }

    /// Takes what the plugin sent; true if anything changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        let next = |r: &mut Box<dyn GridReplies>| r.next();
        let key = self.layout_key();
        if let Some(open) = &mut self.open {
            while let Some(response) = next(open) {
                changed = true;
                match response {
                    Response::Schema { columns, rows_estimate, cells, note, .. } => {
                        if self.widths.len() != columns.len() {
                            self.widths = columns.iter().map(default_width).collect();
                            self.view = (0..columns.len()).collect();
                            // As the columns were left the last time this
                            // table was shown (while the app runs).
                            if let Some(kept) = kept_layout(&key) {
                                let keys = columns.iter().enumerate().map(|(i, c)| self.source.column_key(i, c)).collect::<Vec<_>>();
                                self.fitted |= kept.apply(&keys, &mut self.view, &mut self.widths);
                            }
                        }
                        self.cursor.1 = self.cursor.1.min(self.view.len().saturating_sub(1));
                        self.schema = Some(Schema { columns, estimate: rows_estimate, cells, note });
                    }
                    Response::RowsStatus { read, complete, sorting, reopened, .. } => {
                        self.status = Status { read, complete, sorting, reopened };
                    }
                    Response::Error { message, code, .. } if code.as_deref() != Some(xcmd_protocol::code::CANCELLED) => {
                        self.error = Some(message);
                    }
                    _ => {}
                }
            }
        }
        let mut done = Vec::new();
        for (&page, replies) in &mut self.fetching {
            while let Some(response) = next(replies) {
                changed = true;
                match response {
                    Response::Rows { rows, .. } => {
                        if !self.fitted && page == 0 {
                            if let Some(schema) = &self.schema {
                                self.widths = fit_widths(&schema.columns, &rows);
                                self.fitted = true;
                            }
                        }
                        self.pages.insert(page, rows);
                    }
                    Response::Done { .. } => done.push(page),
                    Response::Error { message, code, .. } => {
                        if code.as_deref() != Some(xcmd_protocol::code::CANCELLED) {
                            self.error = Some(message);
                        }
                        done.push(page);
                    }
                    _ => {}
                }
            }
        }
        for page in done {
            self.fetching.remove(&page);
        }
        if let Some(replies) = &mut self.to_end {
            while let Some(response) = next(replies) {
                changed = true;
                match response {
                    Response::Done { .. } => {
                        self.to_end = None;
                        break;
                    }
                    Response::Error { message, code, .. } => {
                        if code.as_deref() != Some(xcmd_protocol::code::CANCELLED) {
                            self.error = Some(message);
                        }
                        self.go_end = false;
                        self.to_end = None;
                        break;
                    }
                    _ => {}
                }
            }
        }
        if self.go_end && self.status.complete {
            self.go_end = false;
            self.to_end = None;
            self.move_to(self.status.read.saturating_sub(1), self.cursor.1, false);
            changed = true;
        }
        let fetched = self.pane.as_mut().and_then(|p| Some((p.at?, Self::fetched(p.fetch.as_deref_mut()?)?)));
        if let Some(((row, column), content)) = fetched {
            changed = true;
            let target = self.cell_target(row, column, content);
            if let Some(pane) = &mut self.pane {
                pane.fetch = None;
                Self::show_in_pane(pane, target);
            }
        }
        if let Some((row, column, replies)) = &mut self.window_fetch {
            if let Some(content) = Self::fetched(replies.as_mut()) {
                changed = true;
                let (row, column) = (*row, *column);
                self.window_fetch = None;
                self.cell_window = Some(CellWindow::Read(self.cell_target(row, column, content)));
            }
        }
        let copied = self.copy_fetch.as_mut().and_then(|(replies, _, _)| Self::fetched(replies.as_mut()));
        if let Some(content) = copied {
            changed = true;
            let (_, ctx, header) = self.copy_fetch.take().expect("pending cell copy");
            match content {
                Content::Bytes(bytes, None) => match String::from_utf8(bytes) {
                    Ok(value) => {
                        let text = match header {
                            Some(header) => format!("{header}\n{value}\n"),
                            None => value,
                        };
                        ctx.copy_text(text);
                        self.message = Some("Copied".into());
                    }
                    Err(error) => self.message = Some(format!("Couldn't copy the cell: {error}")),
                },
                Content::Bytes(bytes, Some(note)) => {
                    self.message = Some(format!("Couldn't copy the cell: {note}: {}", String::from_utf8_lossy(&bytes)));
                }
                _ => self.message = Some("Couldn't copy the cell".into()),
            }
        }
        changed |= self.step_find();
        changed |= self.step_export();
        changed
    }

    /// Something is still coming (repaint until it is).
    pub fn busy(&self) -> bool {
        !self.fetching.is_empty()
            || self.to_end.is_some()
            || self.pane.as_ref().is_some_and(|p| p.fetch.is_some())
            || self.window_fetch.is_some()
            || self.copy_fetch.is_some()
            || self.find_busy()
            || self.export_busy()
            || self.schema.is_none() && self.error.is_none()
    }

    /// Rows there are, as far as known: all read, or about as many as the
    /// table has (and at least as many as read).
    pub fn rows(&self) -> u64 {
        if self.status.complete {
            self.status.read
        } else {
            self.schema.as_ref().and_then(|s| s.estimate).unwrap_or(0).max(self.status.read)
        }
    }

    /// The columns shown.
    fn columns(&self) -> usize {
        self.schema.as_ref().map_or(0, |_| self.view.len())
    }

    /// Where this table's column layout is kept while the app runs.
    fn layout_key(&self) -> String {
        format!("{}\n{}", self.source.name(), self.path)
    }

    /// Keeps the columns' layout for this table (while the app runs).
    fn keep_layout(&self) {
        let Some(schema) = &self.schema else { return };
        let names = |places: &mut dyn Iterator<Item = usize>| {
            places.filter_map(|i| schema.columns.get(i).map(|c| self.source.column_key(i, c))).collect::<Vec<_>>()
        };
        let layout = Layout {
            shown: names(&mut self.view.iter().copied()),
            hidden: names(&mut (0..schema.columns.len()).filter(|c| !self.view.contains(c))),
            widths: schema.columns.iter().enumerate().map(|(i, c)| self.source.column_key(i, c)).zip(self.widths.iter().copied()).collect(),
        };
        if let Ok(mut kept) = LAYOUTS.lock() {
            kept.insert(self.layout_key(), layout);
        }
    }

    /// The column shown at place `at` (its place in the table).
    fn column_at(&self, at: usize) -> Option<usize> {
        self.view.get(at).copied()
    }

    /// Moves the column shown at place `from` to place `to`.
    pub fn move_column(&mut self, from: usize, to: usize) {
        if from >= self.view.len() || to >= self.view.len() {
            return;
        }
        let under = self.column_at(self.cursor.1);
        let column = self.view.remove(from);
        self.view.insert(to, column);
        self.keep_cursor(under);
        self.keep_layout();
    }

    /// Shows or hides the table's column `column`; the last one shown
    /// stays.
    pub fn toggle_column(&mut self, column: usize) {
        let under = self.column_at(self.cursor.1);
        match self.view.iter().position(|&c| c == column) {
            Some(_) if self.view.len() == 1 => return,
            Some(at) => {
                self.view.remove(at);
            }
            // Back where it is in the table, among those shown.
            None => {
                let at = self.view.iter().position(|&c| c > column).unwrap_or(self.view.len());
                self.view.insert(at, column);
            }
        }
        self.keep_cursor(under);
        self.keep_layout();
    }

    /// All the table's columns shown, in its order, as wide as fit them.
    pub fn reset_columns(&mut self) {
        let under = self.column_at(self.cursor.1);
        let n = self.schema.as_ref().map_or(0, |s| s.columns.len());
        self.view = (0..n).collect();
        if let (Some(schema), Some(rows)) = (&self.schema, self.pages.get(&0)) {
            self.widths = fit_widths(&schema.columns, rows);
        }
        self.keep_cursor(under);
        if let Ok(mut kept) = LAYOUTS.lock() {
            kept.remove(&self.layout_key());
        }
    }

    /// The cursor stays on column `column` where it is now shown (or the
    /// nearest place); the selection ends.
    fn keep_cursor(&mut self, column: Option<usize>) {
        let at = column.and_then(|c| self.view.iter().position(|&v| v == c)).unwrap_or(self.cursor.1);
        self.cursor.1 = at.min(self.view.len().saturating_sub(1));
        self.anchor = None;
    }

    /// Row `row`'s values, if they are here.
    pub fn row(&self, row: u64) -> Option<&Vec<RowValue>> {
        let size = self.source.page_size();
        self.pages.get(&(row / size))?.get((row % size) as usize)
    }

    /// Asks for the pages of rows `first..first + count` (and the next) that
    /// aren't here, a few at once; forgets pages far from them.
    pub fn want(&mut self, first: u64, count: u64) {
        if self.open.is_none() || self.schema.is_none() || self.error.is_some() {
            return;
        }
        let size = self.source.page_size();
        let (from, to) = (first / size, first.saturating_add(count) / size + 1);
        self.pages.retain(|&p, _| p + KEEP >= from && p <= to + KEEP);
        let visible_pages = usize::try_from(to - from + 1).unwrap_or(usize::MAX);
        while self.pages.len() > self.source.cache_pages().max(visible_pages) {
            let farthest = self.pages.keys().max_by_key(|&&p| p.abs_diff(from)).copied();
            if let Some(page) = farthest {
                self.pages.remove(&page);
            } else {
                break;
            }
        }
        for page in from..=to {
            if self.fetching.len() >= IN_FLIGHT {
                break;
            }
            let past_end = self.status.complete && page * size >= self.status.read;
            if self.pages.contains_key(&page) || self.fetching.contains_key(&page) || past_end {
                continue;
            }
            let id = self.source.next_id();
            let request = Request::RowsFetch { id, target: self.open_id, offset: page * size, limit: size, to_end: false };
            match self.source.request(&request) {
                Ok(replies) => {
                    self.fetching.insert(page, replies);
                }
                Err(e) => {
                    self.error = Some(format!("{}: {e}", self.source.unavailable()));
                    break;
                }
            }
        }
    }

    /// A header clicked: sorts by that column (ascending, descending, not
    /// at all); `more`: besides the columns sorted by already.
    pub fn sort_by(&mut self, column: usize, more: bool) {
        let Some(c) = self.schema.as_ref().and_then(|s| s.columns.get(column)) else { return };
        if !c.sortable {
            self.message = Some(format!("{} ({}) can't be sorted by", c.name, c.sql));
            return;
        }
        let name = self.source.column_key(column, c);
        let at = self.sort.iter().position(|k| k.column == name);
        match (at, more) {
            (Some(i), _) if !self.sort[i].desc => self.sort[i].desc = true,
            (Some(i), true) => {
                self.sort.remove(i);
            }
            (Some(_), false) => self.sort.clear(),
            (None, true) => self.sort.push(SortKey { column: name, desc: false }),
            (None, false) => self.sort = vec![SortKey { column: name, desc: false }],
        }
        self.top = 0;
        self.cursor.0 = 0;
        self.anchor = None;
        self.open();
    }

    /// Ctrl+End: reads every row, then goes to the last.
    pub fn go_to_end(&mut self) {
        if self.status.complete {
            return self.move_to(self.status.read.saturating_sub(1), self.cursor.1, false);
        }
        if self.to_end.is_none() {
            let id = self.source.next_id();
            let request = Request::RowsFetch { id, target: self.open_id, offset: 0, limit: 0, to_end: true };
            match self.source.request(&request) {
                Ok(replies) => self.to_end = Some(replies),
                Err(e) => self.error = Some(format!("{}: {e}", self.source.unavailable())),
            }
        }
        self.go_end = true;
    }

    /// Stops reading to the end; true if it was.
    pub fn stop(&mut self) -> bool {
        self.go_end = false;
        self.to_end.take().is_some()
    }

    /// Moves the cursor (selecting from where it was: `select`) and
    /// scrolls it into view.
    pub fn move_to(&mut self, row: u64, column: usize, select: bool) {
        let rows = self.rows().max(1);
        let row = row.min(rows - 1);
        let column = column.min(self.columns().saturating_sub(1));
        if select {
            self.anchor.get_or_insert(self.cursor);
        } else {
            self.anchor = None;
        }
        self.cursor = (row, column);
        self.reveal = true;
        let fit = self.fit.max(1);
        if row < self.top {
            self.top = row;
        } else if row >= self.top + fit {
            self.top = row + 1 - fit;
        }
    }

    /// The selected rows and columns (the cursor's cell if nothing else).
    pub fn selection(&self) -> (std::ops::RangeInclusive<u64>, std::ops::RangeInclusive<usize>) {
        let (a, b) = (self.anchor.unwrap_or(self.cursor), self.cursor);
        (a.0.min(b.0)..=a.0.max(b.0), a.1.min(b.1)..=a.1.max(b.1))
    }

    /// The selection as tab-separated text (`header`: with the columns'
    /// names first), and how many of its rows weren't here to copy.
    pub fn copy(&self, header: bool) -> (String, u64) {
        let Some(schema) = &self.schema else { return (String::new(), 0) };
        let (rows, columns) = self.selection();
        let mut out = String::new();
        if header {
            let names: Vec<&str> = columns.clone().filter_map(|c| self.column_at(c).and_then(|c| schema.columns.get(c)).map(|c| c.name.as_str())).collect();
            out.push_str(&names.join("\t"));
            out.push('\n');
        }
        let mut missing = rows.end().saturating_sub(*rows.start()).saturating_add(1);
        let mut pages = self.pages.iter().collect::<Vec<_>>();
        pages.sort_unstable_by_key(|(page, _)| **page);
        let size = self.source.page_size();
        for (&page, values) in pages {
            for (index, row) in values.iter().take(size as usize).enumerate() {
                let Some(r) = page.checked_mul(size).and_then(|start| start.checked_add(index as u64)) else { continue };
                if !rows.contains(&r) {
                    continue;
                }
                let cells: Vec<String> = columns.clone().map(|c| self.column_at(c).and_then(|c| row.get(c)).map(copied).unwrap_or_default()).collect();
                out.push_str(&cells.join("\t"));
                out.push('\n');
                missing = missing.saturating_sub(1);
            }
        }
        (out, missing)
    }

    /// A cell's value whole, as the plugin sent it: None while it is
    /// still coming.
    fn fetched(replies: &mut dyn GridReplies) -> Option<Content> {
        while let Some(response) = replies.next() {
            match response {
                Response::CellValue { text, binary, cut, .. } => {
                    let bytes = if binary { unhex(&text) } else { text.into_bytes() };
                    return Some(Content::Bytes(bytes, cut.then_some("cut short: longer than can be shown")));
                }
                Response::Error { message, .. } => {
                    return Some(Content::Bytes(message.into_bytes(), Some("couldn't be read")));
                }
                _ => {}
            }
        }
        None
    }

    /// What cell (`row`, `column`) holds: from the rows read, or asked of
    /// the plugin whole if it was cut short.
    fn content(&self, row: u64, column: usize) -> Content {
        let Some(schema) = &self.schema else { return Content::Missing };
        let Some(values) = self.row(row) else { return Content::Missing };
        let Some(value) = values.get(column).cloned().or_else(|| self.source.missing_value()) else { return Content::Missing };
        let binary = schema.columns.get(column).is_some_and(|c| c.kind == "binary");
        let bytes = |text: &str| if binary { unhex(text) } else { text.as_bytes().to_vec() };
        match value {
            RowValue::Null => Content::Null,
            RowValue::Cut { text, .. } if schema.cells => {
                let id = self.source.next_id();
                let name = self.source.column_key(column, &schema.columns[column]);
                match self.source.request(&Request::Cell { id, target: self.open_id, row, column: name }) {
                    Ok(replies) => Content::Fetch(replies),
                    Err(_) => Content::Bytes(bytes(&text), Some(self.source.unavailable_cell())),
                }
            }
            RowValue::Cut { text, .. } => Content::Bytes(bytes(&text), Some("only its start: the table has no key to read it by")),
            value => Content::Bytes(bytes(&copied(&value)), None),
        }
    }

    /// What the viewer shows for cell (`row`, `column`) holding `content`
    /// (bytes, or NULL).
    fn cell_target(&self, row: u64, column: usize, content: Content) -> Target {
        let column = self.schema.as_ref().and_then(|s| s.columns.get(column)).map_or("", |c| c.name.as_str());
        // The name is the column's; the table and the row are where it is
        // shown as being from (the header's path).
        let mut name = column.to_owned();
        let place = crate::viewer::Place { at: self.path.clone(), item: row_locator(self.schema.as_ref().map_or(&[][..], |s| &s.columns[..]), self.row(row), row) };
        match content {
            Content::Bytes(bytes, note) => {
                if let Some(note) = note {
                    name = format!("{name} ({note})");
                }
                match crate::scratch::write("cell", &bytes) {
                    Ok(path) => Target::File { path: path.to_string_lossy().into_owned(), name, place: Some(place) },
                    Err(e) => Target::Note { title: name, text: format!("The value couldn't be written to a file to view: {e}") },
                }
            }
            Content::Null => Target::Note { title: name, text: "NULL".into() },
            Content::Fetch(_) | Content::Missing => Target::Note { title: name, text: "Reading…".into() },
        }
    }

    /// Shows `target` in the cell's viewer; the file of the one before is
    /// removed.
    fn show_in_pane(pane: &mut CellPane, target: Target) {
        let file = match &target {
            Target::File { path, .. } => Some(PathBuf::from(path)),
            _ => None,
        };
        pane.viewer.follow(target);
        if let Some(old) = std::mem::replace(&mut pane.file, file) {
            crate::scratch::remove(&old);
        }
    }

    /// The cell's viewer follows the cursor (each frame).
    fn follow_cell(&mut self) {
        let Some(pane) = &self.pane else { return };
        let (row, at) = self.cursor;
        let Some(column) = self.column_at(at) else { return };
        if pane.at == Some((row, column)) {
            return;
        }
        let content = self.content(row, column);
        if matches!(content, Content::Missing) {
            return;
        }
        let pane = self.pane.as_mut().unwrap();
        pane.at = Some((row, column));
        pane.fetch = None;
        match content {
            Content::Fetch(replies) => pane.fetch = Some(replies),
            content => {
                let target = self.cell_target(row, column, content);
                Self::show_in_pane(self.pane.as_mut().unwrap(), target);
            }
        }
    }

    /// Shift+F3 and Enter: the cursor's cell in the viewer below the rows
    /// (Shift+F3 again closes it).
    fn toggle_cell_pane(&mut self, ctx: &egui::Context, toggle: bool) {
        if self.pane.is_some() {
            if toggle {
                self.close_cell_pane();
            }
            return;
        }
        self.pane = Some(CellPane { viewer: Viewer::new(ctx), at: None, fetch: None, file: None, focused: false, share: PANE_SHARE });
        self.follow_cell();
    }

    fn close_cell_pane(&mut self) {
        if let Some(file) = self.pane.take().and_then(|p| p.file) {
            crate::scratch::remove(&file);
        }
    }

    /// F3: the cursor's cell in a viewer window (the app opens it).
    fn view_cell_in_window(&mut self) {
        // The viewer below the rows, showing it: moved into the window.
        let (row, at) = self.cursor;
        let Some(column) = self.column_at(at) else { return };
        if self.pane.as_ref().is_some_and(|p| p.at == Some((row, column)) && p.fetch.is_none()) {
            return self.pane_action(Action::PopOut);
        }
        self.close_cell_pane();
        match self.content(row, column) {
            Content::Missing => self.message = Some("That row isn't read yet".into()),
            Content::Fetch(replies) => self.window_fetch = Some((row, column, replies)),
            content => self.cell_window = Some(CellWindow::Read(self.cell_target(row, column, content))),
        }
    }

    /// How far the columns are scrolled (tests).
    #[cfg(test)]
    pub fn scrolled(&self) -> f32 {
        self.left
    }

    /// What the cell's viewer shows (tests).
    #[cfg(test)]
    pub fn cell_shown(&self) -> Option<Target> {
        self.pane.as_ref().map(|p| p.viewer.target().clone())
    }

    /// Which viewer shows the cell (tests).
    #[cfg(test)]
    pub fn cell_uid(&self) -> Option<u64> {
        self.pane.as_ref().map(|p| p.viewer.uid())
    }

    /// The cell's viewer follows the cursor, as drawing does (tests).
    #[cfg(test)]
    pub fn poll_cell(&mut self) {
        self.poll();
        self.follow_cell();
    }

    /// The cell's value, if it is an archive Enter asked to open as a
    /// folder (see `Viewer::take_archive_request`).
    pub fn take_archive_request(&mut self) -> Option<Target> {
        self.pane.as_mut()?.viewer.take_archive_request()
    }

    pub(crate) fn pane_focused(&self) -> bool {
        self.pane.as_ref().is_some_and(|p| p.focused)
    }

    /// A cell to view in a window of its own (F3), once its value is
    /// read: the viewer below the rows as it was (its mode, scroll,
    /// selection…), or a new one.
    pub fn take_cell_window(&mut self, ctx: &egui::Context) -> Option<Viewer> {
        if let Some(viewer) = self.pane.as_mut().and_then(|p| p.viewer.take_cell_window(ctx)) {
            return Some(viewer);
        }
        Some(match self.cell_window.take()? {
            CellWindow::Moved(viewer) => *viewer,
            CellWindow::Read(target) => {
                let mut viewer = Viewer::new(ctx);
                viewer.follow(target);
                viewer
            }
        })
    }

    /// What the cell's viewer asks for.
    fn pane_action(&mut self, action: Action) {
        match action {
            Action::Focus => {
                if let Some(pane) = &mut self.pane {
                    pane.focused = true;
                }
            }
            Action::ToList => {
                if let Some(pane) = &mut self.pane {
                    pane.focused = false;
                }
            }
            Action::Close => self.close_cell_pane(),
            // Moved into a window, as the quick view's file is: the pane
            // closes, its file goes with the window's viewer.
            Action::PopOut => {
                if let Some(pane) = self.pane.take() {
                    self.cell_window = Some(CellWindow::Moved(Box::new(pane.viewer)));
                }
            }
        }
    }

    /// A key for the grid; None if it isn't one (it stays for others),
    /// Some(action) if it was used. Esc closes the cell's viewer, then
    /// stops reading, then closes the grid; Shift+F3 or Enter show the
    /// cursor's cell below the rows, F3 in a window; Tab goes between the
    /// rows and the cell's viewer, then (in the quick view) to the list.
    /// The cell's viewer, while it has the keyboard, takes the keys first.
    pub fn input(&mut self, ctx: &egui::Context, e: &Event, in_window: bool) -> Option<Option<Action>> {
        if self.export_dialog.is_some() {
            return self.export_input(ctx, e);
        }
        if self.find_typing() {
            if let Some(action) = self.find_input(ctx, e) {
                return Some(action);
            }
        }
        if let Some(pane) = self.pane.as_mut().filter(|p| p.focused) {
            if let Some(action) = pane.viewer.input(e, false) {
                if let Some(action) = action {
                    self.pane_action(action);
                }
                return Some(None);
            }
        }
        let Event::Key { key, pressed: true, modifiers: m, .. } = e else {
            return match e {
                Event::Copy => {
                    self.copy_to(ctx, false);
                    Some(None)
                }
                _ => None,
            };
        };
        let (row, column) = self.cursor;
        let fit = self.fit.max(1);
        let select = m.shift;
        if self.go_end
            && matches!(key, Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight | Key::PageUp | Key::PageDown | Key::Space | Key::Home | Key::End)
            && !(*key == Key::End && m.command)
        {
            self.stop();
        }
        match key {
            Key::F if m.command => self.open_find(),
            Key::F7 => self.open_find(),
            Key::S if m.command => self.open_export(),
            Key::Escape if self.stop_export() => {}
            Key::Escape if self.stop_find() => {}
            Key::Escape if self.pane.is_some() => self.close_cell_pane(),
            Key::Escape if self.stop() => self.message = Some("Stopped reading".into()),
            Key::Escape if self.find.is_some() => self.close_find(),
            Key::Escape => return Some(Some(Action::Close)),
            Key::F3 if m.shift => self.toggle_cell_pane(ctx, true),
            Key::F3 => self.view_cell_in_window(),
            Key::Tab if self.pane.is_some() => {
                if let Some(pane) = &mut self.pane {
                    pane.focused = true;
                }
            }
            Key::Tab if !in_window => return Some(Some(Action::ToList)),
            Key::ArrowDown => self.move_to(row + 1, column, select),
            Key::ArrowUp => self.move_to(row.saturating_sub(1), column, select),
            Key::ArrowRight => self.move_to(row, column + 1, select),
            Key::ArrowLeft => self.move_to(row, column.saturating_sub(1), select),
            Key::PageDown | Key::Space => {
                self.top = self.top.saturating_add(fit).min(self.rows().saturating_sub(fit));
                self.move_to(row + fit, column, select);
            }
            Key::PageUp => {
                self.top = self.top.saturating_sub(fit);
                self.move_to(row.saturating_sub(fit), column, select);
            }
            Key::Home if m.command => self.move_to(0, column, select),
            Key::End if m.command => {
                if select {
                    self.anchor.get_or_insert(self.cursor);
                }
                self.go_to_end();
            }
            Key::Home => self.move_to(row, 0, select),
            Key::End => self.move_to(row, usize::MAX, select),
            Key::Enter => self.toggle_cell_pane(ctx, false),
            Key::C if m.command => self.copy_to(ctx, m.shift),
            Key::A if m.command => {
                self.anchor = Some((0, 0));
                self.cursor = (self.rows().saturating_sub(1), self.columns().saturating_sub(1));
            }
            Key::F5 => self.open(),
            _ => return None,
        }
        Some(None)
    }

    fn copy_to(&mut self, ctx: &egui::Context, header: bool) {
        let (rows, columns) = self.selection();
        if self.source.copy_full_cell() && rows.start() == rows.end() && columns.start() == columns.end() {
            let row = *rows.start();
            if let Some(column) = self.column_at(*columns.start()) {
                if matches!(self.row(row).and_then(|r| r.get(column)), Some(RowValue::Cut { .. })) {
                    match self.content(row, column) {
                        Content::Fetch(replies) => {
                            let name = header.then(|| self.schema.as_ref().and_then(|s| s.columns.get(column)).map_or("", |c| c.name.as_str()).to_owned());
                            self.copy_fetch = Some((replies, ctx.clone(), name));
                            self.message = Some("Copying…".into());
                        }
                        _ => self.message = Some("Couldn't read the whole cell to copy".into()),
                    }
                    return;
                }
            }
        }
        let clipped = self.source.copy_full_cell() && self.pages.iter().any(|(&page, values)| {
            values.iter().take(self.source.page_size() as usize).enumerate().any(|(i, row)| {
                let Some(r) = page.checked_mul(self.source.page_size()).and_then(|start| start.checked_add(i as u64)) else { return false };
                rows.contains(&r) && columns.clone().any(|c| self.column_at(c).and_then(|c| row.get(c)).is_some_and(|v| matches!(v, RowValue::Cut { .. })))
            })
        });
        let (text, missing) = self.copy(header);
        ctx.copy_text(text);
        self.message = Some(match (missing, clipped) {
            (0, false) => "Copied".into(),
            (0, true) => "Copied previews of long cells; select one cell to copy it in full".into(),
            (n, false) => format!("Copied; {n} rows weren't read and were left out (select fewer, or scroll through them first)"),
            (n, true) => format!("Copied previews of long cells; {n} rows weren't read and were left out"),
        });
    }

    /// Draws it in `ui`'s space, as the viewer is drawn: a header with the
    /// table's name (in a window, and the folder it is in; in the quick
    /// view, buttons to open it in a window and to close it), then the rows.
    pub fn show(&mut self, ui: &mut Ui, look: Look<'_>) -> Vec<Action> {
        let theme = look.theme;
        let mut actions = Vec::new();
        let outer = ui.available_rect_before_wrap();
        ui.allocate_rect(outer, Sense::hover());
        if ui.rect_contains_pointer(outer) && ui.input(|i| i.pointer.any_pressed()) {
            actions.push(Action::Focus);
        }
        let painter = ui.painter().clone();
        if look.in_window {
            painter.rect_filled(outer, 0.0, theme.panel);
        } else if !look.joined {
            let border = if look.focused { theme.border_active } else { theme.border };
            crate::panel::outline(&painter, outer, look.attached, theme.panel, Stroke::new(1.0_f32, border));
        }
        let title = Rect::from_min_size(outer.min, vec2(outer.width(), TITLE_H));
        let mut x = title.right() - 8.0;
        let y = title.center().y;
        if !look.in_window {
            let id = ui.scope_id().with("grid-title");
            let (r, close) = header_button(ui, theme, id.with("close"), &mut x, y, 26.0, false, true, "Close (Esc, Shift+F3)", Ak::Button);
            cross(&painter, r.center(), theme.muted);
            if close {
                actions.push(Action::Close);
            }
            let (r, pop) = header_button(ui, theme, id.with("pop"), &mut x, y, 26.0, false, true, "Open in a window (F3)", Ak::Button);
            pop_out_icon(&painter, r.center(), theme.muted);
            if pop {
                actions.push(Action::PopOut);
            }
        }
        {
            let id = ui.scope_id().with("grid-tools");
            let open = self.schema.is_some();
            let (r, export) = header_button(ui, theme, id.with("export"), &mut x, y, 26.0, false, open, "Export to CSV (Ctrl+S)", Ak::Button);
            tools::export_icon(&painter, r.center(), theme.muted);
            let (r, find) = header_button(ui, theme, id.with("find"), &mut x, y, 26.0, self.find.is_some(), open, "Find in the rows (Ctrl+F)", Ak::Button);
            tools::find_icon(&painter, r.center(), theme.muted);
            if export {
                self.open_export();
                actions.push(Action::Focus);
            }
            if find {
                self.open_find();
                actions.push(Action::Focus);
            }
        }
        self.title(ui, title, &look, x);
        // (No line under the title: the column headers line up with the
        // file list's beside it.)
        let body = Rect::from_min_max(pos2(outer.left() + 1.0, title.bottom()), pos2(outer.right() - 1.0, outer.bottom() - 1.0));
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(body));
        self.rows_ui(&mut child, theme, look.focused);
        actions
    }

    /// The table's name; in a window, the folder it is in after it (the
    /// quick view has its list beside it). The whole path on hover.
    fn title(&self, ui: &mut Ui, header: Rect, look: &Look<'_>, right: f32) {
        let theme = look.theme;
        let color = if look.focused || look.in_window { theme.text } else { theme.muted };
        let sep = self.source.separator().to_owned();
        let max_w = (right - header.left() - 20.0).max(30.0);
        let (galley, _) = crate::panel::elide_name(ui, &self.name, FontId::proportional(15.0), color, false, max_w, &sep);
        let y = header.center().y;
        let name_rect = Rect::from_min_size(pos2(header.left() + 12.0, y - galley.size().y / 2.0), galley.size());
        ui.painter().galley(name_rect.min, galley, color);
        let mut hover = name_rect;
        if look.in_window {
            let folder = xcmd_core::path::parent(&self.path, &sep).unwrap_or_default();
            let room = max_w - name_rect.width() - 14.0;
            if !folder.is_empty() && room > 40.0 {
                let galley = crate::panel::elide_start(ui, &folder, FontId::proportional(12.5), theme.muted, room);
                let at = pos2(name_rect.right() + 14.0, y - galley.size().y / 2.0);
                hover = hover.union(Rect::from_min_size(at, galley.size()));
                ui.painter().galley(at, galley, theme.muted);
            }
        }
        ui.interact(hover, ui.scope_id().with("grid-path"), Sense::hover()).on_hover_text(&self.path);
    }

    /// The rows, their header, the value pane and the footer, in `ui`'s
    /// space. The cursor's cell has the accent border only while the grid
    /// has the keyboard (`focused`); otherwise it is shaded as selected.
    pub(crate) fn rows_ui(&mut self, ui: &mut Ui, theme: &Theme, focused: bool) {
        self.poll();
        self.follow_cell();
        // A cell for a window: the app opens it next frame. (Not asked for
        // where keys are handled: egui's input is locked there.)
        if self.cell_window.is_some() {
            ui.ctx().request_repaint();
        }
        let font = FontId::proportional(13.0);
        let row_h = (ui.fonts_mut(|f| f.row_height(&font)) + 8.0).ceil();
        let full = ui.available_rect_before_wrap();
        ui.allocate_rect(full, Sense::hover());
        let painter = ui.painter_at(full);
        // The viewer's background (white in the light theme).
        painter.rect_filled(full, CornerRadius::ZERO, theme.panel);
        let footer = Rect::from_min_max(pos2(full.left(), full.bottom() - FOOTER_H), full.max);
        // The find bar, above the footer.
        let find_rect = self.find.as_ref().map(|_| Rect::from_min_max(pos2(full.left(), footer.top() - tools::FIND_H), pos2(full.right(), footer.top())));
        let low = find_rect.map_or(footer.top(), |r| r.top());
        // The cell's viewer, below the rows, as tall as its share (both
        // keep some room).
        let pane_rect = self.pane.as_ref().map(|p| {
            let room = low - full.top();
            let h = (room * p.share).clamp(PANE_MIN.min(room / 2.0), (room - PANE_MIN).max(room / 2.0));
            Rect::from_min_max(pos2(full.left(), low - h), pos2(full.right(), low))
        });
        let area = Rect::from_min_max(full.min, pos2(full.right(), pane_rect.map_or(low, |r| r.top())));
        let Some(schema) = self.schema.clone() else {
            let text = self.error.clone().unwrap_or_else(|| "Opening…".into());
            let color = if self.error.is_some() { theme.error } else { theme.muted };
            painter.text(area.center(), Align2::CENTER_CENTER, text, font, color);
            self.footer(ui, &painter, footer, theme);
            return;
        };
        let rows = self.rows();
        let digits = rows.max(1).to_string().len() as f32;
        let gutter = 16.0 + digits * 8.0;
        // The widths of the columns shown, in the order shown.
        let ws: Vec<f32> = self.view.iter().map(|&c| self.widths.get(c).copied().unwrap_or(80.0)).collect();
        let content_w: f32 = ws.iter().sum();
        let body = Rect::from_min_max(pos2(area.left() + gutter, area.top() + HEADER_H), pos2(area.right() - BAR, area.bottom() - BAR));
        self.fit = ((body.height() / row_h).floor() as u64).max(1);
        // Scrolling: by rows (the wheel, the bar), and sideways in points.
        let hovered = ui.rect_contains_pointer(area);
        if hovered {
            let (delta, shift) = ui.input(|i| (i.smooth_scroll_delta, i.modifiers.shift));
            if shift || delta.x != 0.0 {
                self.left -= if shift { delta.y } else { delta.x };
            }
            if !shift && delta.y != 0.0 {
                self.wheel -= delta.y / row_h;
                let whole = self.wheel.trunc();
                self.wheel -= whole;
                self.top = (self.top as i64 + whole as i64).max(0) as u64;
            }
        }
        // Middle-button autoscroll, as in the panels and the viewer.
        let axes = egui::Vec2b::new(content_w > body.width(), rows > self.fit);
        let auto = crate::autoscroll::delta(ui, ui.scope_id().with("grid-body"), body, axes);
        if auto != Vec2::ZERO {
            self.left += auto.x;
            self.wheel += auto.y / row_h;
            let whole = self.wheel.trunc();
            self.wheel -= whole;
            self.top = (self.top as i64 + whole as i64).max(0) as u64;
        }
        self.top = self.top.min(rows.saturating_sub(self.fit));
        // The cursor's column, after it moved: whole in view (its start, if
        // it is wider than the view).
        if std::mem::take(&mut self.reveal) {
            let c = self.cursor.1.min(ws.len());
            let x0: f32 = ws[..c].iter().sum();
            let x1 = x0 + ws.get(c).copied().unwrap_or(0.0);
            if x0 < self.left || x1 - x0 > body.width() {
                self.left = x0;
            } else if x1 > self.left + body.width() {
                self.left = x1 - body.width();
            }
        }
        self.left = self.left.clamp(0.0, (content_w - body.width()).max(0.0));
        self.want(self.top, self.fit);
        let (sel_rows, sel_cols) = self.selection();
        // Columns: where each is.
        let origin = body.left() - self.left;
        let place = |ws: &[f32]| {
            let mut xs = Vec::with_capacity(ws.len());
            let mut x = origin;
            for w in ws {
                xs.push(x);
                x += w;
            }
            xs
        };
        let mut ws = ws;
        let mut xs = place(&ws);
        let header = Rect::from_min_max(area.min, pos2(area.right(), area.top() + HEADER_H));
        let head_clip = Rect::from_min_max(pos2(body.left(), header.top()), pos2(body.right(), header.bottom()));
        // Moving a column, as in the file list: the header pressed follows
        // the pointer and the others slide aside to make room; released,
        // it goes to the place its middle is nearest.
        let (latest, pressed, down) = ui.input(|i| (i.pointer.latest_pos(), i.pointer.primary_pressed(), i.pointer.primary_down()));
        // Where a header can be pressed: its width but the edges (which
        // resize).
        let hit = |xs: &[f32], ws: &[f32], c: usize| {
            let x0 = xs[c] + if c > 0 { 4.0 } else { 0.0 };
            Rect::from_min_max(pos2(x0, header.top()), pos2(xs[c] + ws[c] - 4.0, header.bottom())).intersect(head_clip)
        };
        let mut moved = false;
        if !down {
            if let Some(m) = self.col_move.take() {
                if m.moving {
                    moved = true;
                    // New ids for the slides: the new order shows as it is.
                    self.col_gen += 1;
                    if let Some((from, _, to)) = latest.and_then(|p| plan_move(&self.view, &ws, origin, &m, p.x)) {
                        if from != to {
                            self.move_column(from, to);
                            ws = self.view.iter().map(|&c| self.widths.get(c).copied().unwrap_or(80.0)).collect();
                            xs = place(&ws);
                        }
                    }
                }
            }
        }
        if pressed && self.resizing.is_none() && self.col_move.is_none() {
            if let Some(p) = latest.filter(|&p| head_clip.contains(p) && ui.rect_contains_pointer(head_clip)) {
                if let Some(c) = (0..ws.len()).find(|&c| hit(&xs, &ws, c).contains(p)) {
                    self.col_move = Some(ColMove { column: self.view[c], grab_dx: p.x - xs[c], from_x: p.x, moving: false });
                }
            }
        }
        if let (Some(m), Some(p)) = (&mut self.col_move, latest) {
            if !m.moving && (p.x - m.from_x).abs() > MOVE_DRAG {
                m.moving = true;
                // The slides start from where the headers are.
                self.col_gen += 1;
            }
        }
        let moving = self.col_move.as_ref().filter(|m| m.moving).and_then(|m| latest.and_then(|p| plan_move(&self.view, &ws, origin, m, p.x)));
        let mut offsets = vec![0.0; ws.len()];
        if let Some((from, left, to)) = moving {
            let shift = crate::tabs::shifts_gap(&ws, Some(from), Some(to), ws[from], 0.0);
            for (c, offset) in offsets.iter_mut().enumerate() {
                *offset = if c == from {
                    left - (xs[from] - origin)
                } else {
                    let id = ui.scope_id().with(("grid-col-shift", self.col_gen, c));
                    ui.ctx().animate_value_with_time(id, shift[c], crate::system::motion(crate::tabs::SLIDE_TIME))
                };
            }
            ui.ctx().request_repaint();
        }
        // Where each is drawn, and in what order: the one moved last, on top.
        let floating = moving.map(|(from, _, _)| from);
        let drawn: Vec<f32> = xs.iter().zip(&offsets).map(|(x, o)| x + o).collect();
        let order: Vec<usize> = (0..ws.len()).filter(|&c| Some(c) != floating).chain(floating).collect();
        // Rows. (A value cut short in the cell under the pointer: its tip.)
        let pointer = ui.ctx().pointer_hover_pos().filter(|_| ui.rect_contains_pointer(body));
        let mut tip: Option<(String, Rect)> = None;
        let clip = painter.with_clip_rect(Rect::from_min_max(pos2(area.left(), body.top()), body.max));
        // The rows have the keyboard, not the cell's viewer below them.
        let rows_focused = focused && !self.pane.as_ref().is_some_and(|p| p.focused);
        // Cells scrolled to the left go under the row numbers, not over them.
        let cells = painter.with_clip_rect(body.intersect(painter.clip_rect()));
        // The column being moved: see-through, so the values under it stay
        // readable.
        let mut faded = cells.clone();
        faded.set_opacity(0.55);
        let waiting_for_sorted_rows = !self.sort.is_empty()
            && self.pages.is_empty()
            && self.error.is_none()
            && (self.status.sorting || !self.fetching.is_empty());
        if waiting_for_sorted_rows {
            let text = if self.status.sorting {
                if self.status.read == 0 {
                    self.source.sorting_label().to_owned()
                } else {
                    format!("{} · {} rows read", self.source.sorting_label(), fmt_count(self.status.read))
                }
            } else {
                "Loading sorted rows…".to_owned()
            };
            cells.text(body.center(), Align2::CENTER_CENTER, text, font.clone(), theme.muted);
        }
        for i in 0..=self.fit {
            if waiting_for_sorted_rows {
                break;
            }
            let r = self.top + i;
            if r >= rows {
                break;
            }
            let y = body.top() + i as f32 * row_h;
            let line = Rect::from_min_size(pos2(area.left(), y), vec2(area.width(), row_h));
            if r % 2 == 1 {
                clip.rect_filled(line, CornerRadius::ZERO, theme.text.gamma_multiply(0.025));
            }
            clip.text(pos2(area.left() + gutter - 6.0, line.center().y), Align2::RIGHT_CENTER, (r + 1).to_string(), font.clone(), theme.faint);
            let values = self.row(r);
            for &c in &order {
                let (cx, w) = (drawn[c], ws[c]);
                if cx + w < body.left() || cx > body.right() {
                    continue;
                }
                let paint = if Some(c) == floating { &faded } else { &cells };
                // (`c`: its place shown; `s`: in the table.)
                let s = self.view[c];
                let cell = Rect::from_min_size(pos2(cx, y), vec2(w, row_h));
                let selected = sel_rows.contains(&r) && sel_cols.contains(&c);
                let at_cursor = (r, c) == self.cursor;
                if selected || (at_cursor && !rows_focused) {
                    paint.rect_filled(cell, CornerRadius::ZERO, theme.selection_inactive);
                }
                if at_cursor && rows_focused {
                    paint.rect_stroke(cell.shrink(0.5), CornerRadius::ZERO, Stroke::new(1.5, theme.accent), StrokeKind::Inside);
                }
                let column = &schema.columns[s];
                let fallback = values.filter(|row| row.get(s).is_none()).and_then(|_| self.source.missing_value());
                let value = values.and_then(|row| row.get(s)).or(fallback.as_ref());
                let (text, color) = match value {
                    None => ("…".to_owned(), theme.faint),
                    Some(RowValue::Null) => ("NULL".to_owned(), theme.faint),
                    Some(v) => (shown(v), theme.text),
                };
                let inner = cell.shrink2(vec2(6.0, 0.0));
                let cell_painter = paint.with_clip_rect(inner.intersect(paint.clip_rect()));
                let right = column.kind == "number" && value.is_some_and(|v| !matches!(v, RowValue::Null));
                // Too long for the column: cut with …, whole when hovered.
                let galley = crate::panel::elide_end(ui, &text, font.clone(), color, inner.width().max(8.0));
                // (A cut galley still holds the whole text: `elided` says.)
                let cut = galley.elided;
                let x = if right { inner.right() - galley.size().x } else { inner.left() };
                cell_painter.galley(pos2(x, inner.center().y - galley.size().y / 2.0), galley, color);
                if cut && floating.is_none() && pointer.is_some_and(|p| cell.contains(p) && body.contains(p)) {
                    tip = Some((text, cell.intersect(body)));
                }
            }
        }
        // The header, over the rows: as the file list's column headers,
        // plain, a line under them.
        painter.hline(header.x_range(), header.bottom() - 0.5, Stroke::new(1.0, theme.border));
        let head = painter.with_clip_rect(head_clip.intersect(painter.clip_rect()));
        let mut menu: Option<ColumnsMenu> = None;
        for &c in &order {
            let (w, s) = (ws[c], self.view[c]);
            let column = &schema.columns[s];
            let cell = Rect::from_min_size(pos2(drawn[c], header.top()), vec2(w, HEADER_H));
            let home = Rect::from_min_size(pos2(xs[c], header.top()), vec2(w, HEADER_H));
            if (cell.right() < body.left() || cell.left() > body.right()) && (home.right() < body.left() || home.left() > body.right()) {
                continue;
            }
            // Clicking sorts (Shift: by one more column); dragging moves the
            // column (above); the edge resizes; right-click: the columns' menu.
            let resp = ui.interact(hit(&xs, &ws, c), ui.scope_id().with(("grid-head", s)), Sense::click());
            let still = self.resizing.is_none() && self.col_move.as_ref().is_none_or(|m| !m.moving);
            if Some(c) == floating {
                // Drawn as when hovered, over what is under it.
                let rect = cell.shrink2(vec2(2.0, 2.0));
                head.rect_filled(rect, 4.0, theme.panel);
                head.rect_filled(rect, 4.0, theme.hover);
            } else if resp.hovered() && column.sortable && still {
                head.rect_filled(cell.shrink2(vec2(2.0, 2.0)), 4.0, theme.hover);
            }
            // The label as the file list's: muted, the sorted column's in
            // text color with an arrow after it (before it, right-aligned),
            // and a key column's in the accent color.
            let sorted = self.sort.iter().position(|k| k.column == self.source.column_key(s, column));
            let color = if column.key { theme.accent } else if sorted.is_some() { theme.text } else { theme.muted };
            let number = (sorted.is_some() && self.sort.len() > 1).then(|| sorted.map_or(0, |i| i + 1).to_string());
            let small = FontId::proportional(10.0);
            let number_w = number.as_ref().map_or(0.0, |n| ui.fonts_mut(|f| f.layout_no_wrap(n.clone(), small.clone(), color).size().x) + 2.0);
            let arrow = if sorted.is_some() { 13.0 + number_w } else { 0.0 };
            let inner = cell.shrink2(vec2(6.0, 0.0));
            let galley = crate::panel::elide_end(ui, &column.name, FontId::proportional(12.0), color, (inner.width() - arrow).max(8.0));
            let size = galley.size();
            let right = column.kind == "number";
            let left = if right { inner.right() - size.x } else { inner.left() };
            let text = Rect::from_min_size(pos2(left, cell.center().y - size.y / 2.0), size);
            let label = head.with_clip_rect(inner.intersect(head.clip_rect()));
            label.galley(text.min, galley, color);
            if let Some(i) = sorted {
                let tx = if right { text.left() - 9.0 - number_w } else { text.right() + 6.0 };
                crate::panel::triangle(&label, pos2(tx, cell.center().y), self.sort[i].desc, theme.muted);
                if let Some(n) = number {
                    label.text(pos2(tx + 5.0, cell.center().y), Align2::LEFT_CENTER, n, small, theme.muted);
                }
            }
            // Its edge resizes it.
            let edge = Rect::from_min_max(pos2(home.right() - 4.0, home.top()), pos2(home.right() + 4.0, home.bottom())).intersect(head_clip);
            let edge_resp = ui.interact(edge, ui.scope_id().with(("grid-edge", s)), Sense::drag());
            if (edge_resp.hovered() && self.col_move.is_none()) || edge_resp.dragged() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            }
            if edge_resp.drag_started() && self.col_move.is_none() {
                self.resizing = Some((s, edge_resp.interact_pointer_pos().map_or(0.0, |p| p.x), w));
                self.fitted = true;
            }
            if let (Some((rc, start, from)), Some(p)) = (self.resizing, edge_resp.interact_pointer_pos()) {
                if rc == s && edge_resp.dragged() {
                    self.widths[s] = (from + p.x - start).max(40.0);
                }
            }
            if edge_resp.drag_stopped() && self.resizing.is_some() {
                self.resizing = None;
                self.keep_layout();
            }
            let tip = format!("{} · {}{}", column.name, column.sql, if column.key { " · key" } else { "" });
            let resp = if still && self.col_move.is_none() { resp.on_hover_text(tip) } else { resp };
            if resp.clicked() && !moved {
                let more = ui.input(|i| i.modifiers.shift);
                self.sort_by(s, more);
            }
            resp.context_menu(|ui| {
                if let Some(choice) = columns_menu(ui, &schema.columns, &self.view) {
                    menu = Some(choice);
                }
            });
        }
        // Right of the last column: the same menu.
        let rest = Rect::from_min_max(pos2(xs.last().map_or(body.left(), |x| x + ws.last().copied().unwrap_or(0.0)).max(body.left()), header.top()), pos2(body.right(), header.bottom()));
        if rest.width() > 1.0 {
            ui.interact(rest, ui.scope_id().with("grid-head-rest"), Sense::click()).context_menu(|ui| {
                if let Some(choice) = columns_menu(ui, &schema.columns, &self.view) {
                    menu = Some(choice);
                }
            });
        }
        match menu {
            Some(ColumnsMenu::Toggle(column)) => self.toggle_column(column),
            Some(ColumnsMenu::Reset) => self.reset_columns(),
            None => {}
        }
        // Clicking a cell puts the cursor on it (Shift: selects to it).
        let body_resp = ui.interact(body, ui.scope_id().with("grid-body"), Sense::click());
        let body_resp = match tip {
            // Under the cell, not under the whole table.
            Some((tip, cell)) => {
                let mut tooltip = egui::Tooltip::for_enabled(&body_resp);
                tooltip.popup = tooltip.popup.anchor(cell);
                tooltip.show(|ui| {
                    ui.set_max_width(560.0);
                    ui.label(tip);
                });
                body_resp
            }
            None => body_resp,
        };
        if body_resp.clicked() || body_resp.double_clicked() {
            if let Some(pane) = &mut self.pane {
                pane.focused = false;
            }
        }
        if let Some(p) = body_resp.interact_pointer_pos().filter(|_| body_resp.clicked() || body_resp.double_clicked()) {
            let r = self.top + ((p.y - body.top()) / row_h) as u64;
            if let Some(c) = xs.iter().zip(&ws).position(|(&cx, &w)| p.x >= cx && p.x < cx + w) {
                let select = ui.input(|i| i.modifiers.shift);
                self.move_to(r, c, select);
                if body_resp.double_clicked() {
                    self.toggle_cell_pane(ui.ctx(), false);
                }
            }
        }
        self.scrollbars(ui, &painter, area, body, rows, content_w, theme);
        if let Some(rect) = pane_rect {
            self.cell_pane(ui, rect, theme, focused, low - full.top());
        }
        if let Some(rect) = find_rect {
            self.find_bar(ui, rect, theme, focused);
        }
        self.export_ui(ui, area, theme);
        self.footer(ui, &painter, footer, theme);
        if self.error.is_none() && (self.busy() || !self.status.complete && self.status.read < self.top + self.fit) {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn scrollbars(&mut self, ui: &mut Ui, painter: &egui::Painter, area: Rect, body: Rect, rows: u64, content_w: f32, theme: &Theme) {
        // Vertical: the thumb's place is the first row's, by fraction (so
        // any number of rows fits).
        let track = Rect::from_min_max(pos2(area.right() - BAR, body.top()), pos2(area.right(), body.bottom()));
        painter.rect_filled(track, CornerRadius::ZERO, theme.panel);
        if rows > self.fit && track.height() > 0.0 {
            let span = (rows - self.fit) as f64;
            let thumb_h = (track.height() * (self.fit as f32 / rows as f32)).max(24.0).min(track.height().max(0.0));
            let room = track.height() - thumb_h;
            let y = track.top() + (self.top as f64 / span) as f32 * room;
            let thumb = Rect::from_min_size(pos2(track.left() + 2.0, y), vec2(BAR - 4.0, thumb_h));
            let resp = ui.interact(track, ui.scope_id().with("grid-vbar"), Sense::click_and_drag());
            painter.rect_filled(thumb, CornerRadius::same(3), if resp.dragged() { theme.muted } else { theme.faint });
            if let Some(p) = resp.interact_pointer_pos().filter(|_| resp.dragged() || resp.clicked()) {
                let at = ((p.y - track.top() - thumb_h / 2.0) / room.max(1.0)).clamp(0.0, 1.0) as f64;
                self.top = (at * span).round() as u64;
                if !self.status.complete && self.status.read < self.top {
                    self.message = Some(format!("Reading up to row {}…", self.top + 1));
                }
            }
        }
        // Sideways.
        let track = Rect::from_min_max(pos2(body.left(), area.bottom() - BAR), pos2(body.right(), area.bottom()));
        painter.rect_filled(track, CornerRadius::ZERO, theme.panel);
        if content_w > body.width() && track.width() > 0.0 {
            let thumb_w = (track.width() * body.width() / content_w).max(24.0).min(track.width().max(0.0));
            let room = track.width() - thumb_w;
            let x = track.left() + self.left / (content_w - body.width()) * room;
            let thumb = Rect::from_min_size(pos2(x, track.top() + 2.0), vec2(thumb_w, BAR - 4.0));
            let resp = ui.interact(track, ui.scope_id().with("grid-hbar"), Sense::click_and_drag());
            painter.rect_filled(thumb, CornerRadius::same(3), if resp.dragged() { theme.muted } else { theme.faint });
            if let Some(p) = resp.interact_pointer_pos().filter(|_| resp.dragged() || resp.clicked()) {
                let at = ((p.x - track.left() - thumb_w / 2.0) / room.max(1.0)).clamp(0.0, 1.0);
                self.left = at * (content_w - body.width());
            }
        }
    }

    /// The cell's viewer in `rect`, under a line that can be dragged to
    /// share the height (`room`) differently.
    fn cell_pane(&mut self, ui: &mut Ui, rect: Rect, theme: &Theme, focused: bool, room: f32) {
        let Some(pane) = &mut self.pane else { return };
        let line = Rect::from_min_max(pos2(rect.left(), rect.top() - 3.0), pos2(rect.right(), rect.top() + 3.0));
        let resp = ui.interact(line, ui.scope_id().with("grid-split"), Sense::drag());
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
        }
        if resp.dragged() {
            pane.share = (pane.share - resp.drag_delta().y / room.max(1.0)).clamp(0.1, 0.9);
        }
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
        let look = Look { theme, focused: focused && pane.focused, in_window: false, attached: None, joined: false };
        let actions = pane.viewer.show(&mut child, look);
        for action in actions {
            self.pane_action(action);
        }
    }

    fn footer(&mut self, ui: &mut Ui, painter: &egui::Painter, rect: Rect, theme: &Theme) {
        painter.rect_filled(rect, CornerRadius::ZERO, theme.panel);
        painter.hline(rect.x_range(), rect.top() + 0.5, Stroke::new(1.0, theme.border));
        let (text, color) = match (&self.error, &self.message) {
            (Some(e), _) => (e.clone(), theme.error),
            (None, Some(m)) => (format!("{} · {m}", self.summary()), theme.muted),
            (None, None) => (self.summary(), theme.muted),
        };
        painter.with_clip_rect(rect.shrink(4.0)).text(rect.left_center() + vec2(8.0, 0.0), Align2::LEFT_CENTER, text.clone(), FontId::proportional(12.0), color);
        // Cut to a line: whole on hover, copied from its menu.
        let resp = ui.interact(rect, ui.scope_id().with("grid-footer"), Sense::click());
        let resp = resp.on_hover_ui(|ui| {
            ui.set_max_width(560.0);
            ui.label(&text);
            ui.label(egui::RichText::new("Right-click to copy it").color(theme.muted).size(11.0));
        });
        resp.context_menu(|ui| {
            let what = if self.error.is_some() { "Copy error" } else { "Copy" };
            if ui.button(what).clicked() {
                ui.ctx().copy_text(text.clone());
                ui.close();
            }
        });
    }

    /// The footer: where the cursor is, how far reading got, the sort.
    pub fn summary(&self) -> String {
        let Some(schema) = &self.schema else { return "Opening…".into() };
        let rows = self.rows();
        let of = if self.status.complete { fmt_count(rows) } else { format!("about {}", fmt_count(rows)) };
        let mut parts = vec![format!("Row {} of {of}", fmt_count(self.cursor.0 + 1))];
        if !self.status.complete {
            parts.push(if self.status.sorting {
                format!("{} · {} rows read", self.source.sorting_label(), fmt_count(self.status.read))
            } else if self.to_end.is_some() && self.export.is_none() {
                format!("reading: {} so far (Esc stops)", fmt_count(self.status.read))
            } else {
                format!("{} read", fmt_count(self.status.read))
            });
        }
        if let Some(progress) = self.export_progress() {
            parts.push(progress);
        }
        if !self.sort.is_empty() {
            let by: Vec<String> = self.sort.iter().map(|k| {
                let name = schema.columns.iter().enumerate().find(|(i, c)| self.source.column_key(*i, c) == k.column)
                    .map_or(k.column.as_str(), |(_, c)| c.name.as_str());
                format!("{}{}", name, if k.desc { " ▼" } else { "" })
            }).collect();
            parts.push(format!("sorted by {}", by.join(", ")));
        }
        if let Some(note) = &schema.note {
            parts.push(note.clone());
        }
        if self.status.reopened {
            parts.push("read again after a pause".into());
        }
        parts.join(" · ")
    }
}

/// A count with thousands separated: `1,250,000`.
fn fmt_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(d);
    }
    out
}

/// A column's width at first, by what it holds.
fn default_width(c: &GridColumn) -> f32 {
    let name = 24.0 + c.name.chars().count() as f32 * 7.5;
    let by_kind: f32 = match c.kind.as_str() {
        "number" => 90.0,
        "bool" => 60.0,
        "date" => 170.0,
        "binary" => BINARY_W,
        _ => 200.0,
    };
    by_kind.max(name).min(360.0)
}

/// Widths that fit the columns' names and their values in `rows` (the
/// first page), within 50–360 points.
fn fit_widths(columns: &[GridColumn], rows: &[Vec<RowValue>]) -> Vec<f32> {
    let px = |chars: usize| chars as f32 * 7.2 + 16.0;
    columns
        .iter()
        .enumerate()
        .map(|(c, column)| {
            // The name, with room for the sort arrow and the key mark.
            let name = px(column.name.chars().count()) + 14.0;
            let longest = rows
                .iter()
                .filter_map(|row| row.get(c))
                .map(|v| match v {
                    RowValue::Null => 4,
                    v => shown(v).chars().count(),
                })
                .max()
                .unwrap_or(0);
            // Binary as hex says little past its start (a signature):
            // narrower, with the rest on hover or in the cell's viewer.
            let max = if column.kind == "binary" { BINARY_W } else { 360.0 };
            name.max(px(longest).min(max)).clamp(50.0, 360.0).ceil()
        })
        .collect()
}

/// A value in one line, as a cell shows it.
fn shown(v: &RowValue) -> String {
    let text = match v {
        RowValue::Cut { text, len } => format!("{text}… ({})", crate::fmt::size(*len)),
        v => copied(v),
    };
    let one_line: String = text.chars().take(SHOWN).map(|c| if c.is_control() { ' ' } else { c }).collect();
    one_line
}

/// A value as copied (and shown whole): as is; NULL as nothing.
/// Which row `row` is, by its key, as a query would pick it (`Id=7`,
/// `Code='A1', Line=2`); `row 8` without a key, or while a key value isn't
/// all here (`values`: the row's, if read).
fn row_locator(columns: &[GridColumn], values: Option<&Vec<RowValue>>, row: u64) -> String {
    let by_number = || format!("row {}", row + 1);
    let Some(values) = values else { return by_number() };
    let mut parts = Vec::new();
    for (c, column) in columns.iter().enumerate().filter(|(_, c)| c.key) {
        let value = match values.get(c) {
            Some(RowValue::Null) => "NULL".to_owned(),
            Some(RowValue::Int(i)) => i.to_string(),
            Some(RowValue::Float(f)) => f.to_string(),
            Some(RowValue::Bool(b)) => if *b { "1" } else { "0" }.to_owned(),
            Some(RowValue::Text(t)) if column.kind == "number" => t.clone(),
            Some(RowValue::Text(t)) => format!("'{}'", t.replace('\'', "''")),
            Some(RowValue::Cut { .. }) | None => return by_number(),
        };
        parts.push(format!("{}={value}", column.name));
    }
    if parts.is_empty() { by_number() } else { parts.join(", ") }
}

fn copied(v: &RowValue) -> String {
    match v {
        RowValue::Null => String::new(),
        RowValue::Int(i) => i.to_string(),
        RowValue::Float(f) => f.to_string(),
        RowValue::Text(t) => t.clone(),
        RowValue::Bool(b) => if *b { "1" } else { "0" }.to_owned(),
        RowValue::Cut { text, .. } => text.clone(),
    }
}

/// A grid in a window of its own (F3 on a table).
pub struct GridWindow {
    pub win: DialogWindow,
    pub grid: Grid,
}

impl GridWindow {
    pub fn new(ctx: &egui::Context, n: u64, host: Arc<PluginHost>, path: String, name: &str) -> Self {
        Self::of(ctx, n, Grid::new(host, path, name.to_owned()))
    }

    /// A grid (the quick view's) in a window of its own, as it is.
    pub fn of(ctx: &egui::Context, n: u64, grid: Grid) -> Self {
        let win = DialogWindow::new(ctx, n, format!("{} — Cross Commander", grid.name)).resizable(vec2(1000.0, 640.0), vec2(480.0, 260.0)).standalone();
        GridWindow { win, grid }
    }

    /// Shows the window for this frame; false when it is to close.
    pub fn show(&mut self, ctx: &egui::Context, env: &WindowEnv<'_>) -> bool {
        let grid = &mut self.grid;
        let theme = env.theme;
        let shown = self.win.show(ctx, env, |ui, _own_window| {
            // Its keys: its own window's, or (drawn inside the main window)
            // the main window's, which then leaves them to it.
            // (Handled outside egui's lock on the input: a key may copy,
            // or ask for a repaint, which take it too.)
            let mut close = false;
            let ctx = ui.ctx().clone();
            let events = ui.input(|i| i.events.clone());
            let used: Vec<bool> = events
                .iter()
                .map(|e| match grid.input(&ctx, e, true) {
                    Some(action) => {
                        close |= action == Some(Action::Close);
                        true
                    }
                    None => false,
                })
                .collect();
            take_events(ui.ctx(), &events, &used);
            close |= grid.show(ui, Look { theme, focused: true, in_window: true, attached: None, joined: false }).contains(&Action::Close);
            close
        });
        !(shown.close_requested || shown.inner.unwrap_or(false))
    }
}

/// Takes the events `used` (of `events`, this frame's as they were) out of
/// the input, so nothing else gets them.
pub fn take_events(ctx: &egui::Context, events: &[Event], used: &[bool]) {
    if !used.contains(&true) {
        return;
    }
    ctx.input_mut(|i| {
        let mut n = 0;
        i.events.retain(|e| {
            // (The same events, in the same order, unless something else
            // took some meanwhile: then by what they are.)
            let at = (n..events.len()).find(|&k| events[k] == *e);
            let keep = at.is_none_or(|k| !used[k]);
            if let Some(k) = at {
                n = k + 1;
            }
            keep
        });
    });
}

impl Drop for Grid {
    fn drop(&mut self) {
        // Dropping the open table's replies cancels it: the plugin stops
        // its query.
        self.to_end = None;
        self.fetching.clear();
        self.open = None;
        self.close_cell_pane();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    struct TestReplies(VecDeque<Response>);

    impl GridReplies for TestReplies {
        fn next(&mut self) -> Option<Response> {
            self.0.pop_front()
        }
    }

    struct TestSource {
        next: AtomicU64,
        requests: Arc<Mutex<Vec<Request>>>,
    }

    impl GridSource for TestSource {
        fn next_id(&self) -> u64 {
            self.next.fetch_add(1, Ordering::Relaxed)
        }

        fn request(&self, request: &Request) -> io::Result<Box<dyn GridReplies>> {
            self.requests.lock().unwrap().push(request.clone());
            let responses = match request {
                Request::RowsOpen { id, .. } => vec![
                    Response::Schema {
                        id: *id,
                        columns: vec![GridColumn {
                            name: "value".into(),
                            kind: "text".into(),
                            sql: String::new(),
                            null: false,
                            key: false,
                            sortable: true,
                        }],
                        rows_estimate: Some(1),
                        cells: true,
                        note: None,
                    },
                    Response::RowsStatus { id: *id, read: 1, complete: true, sorting: false, reopened: false },
                ],
                Request::RowsFetch { id, offset, .. } => vec![
                    Response::Rows { id: *id, offset: *offset, rows: vec![vec![RowValue::Cut { text: "start".into(), len: 20 }]] },
                    Response::Done { id: *id, path: None, parent: None, name: None },
                ],
                Request::Cell { id, .. } => vec![Response::CellValue { id: *id, text: "complete value".into(), binary: false, cut: false }],
                _ => panic!("unexpected grid request"),
            };
            Ok(Box::new(TestReplies(responses.into())))
        }

        fn name(&self) -> &str {
            "test source"
        }

        fn separator(&self) -> &str {
            "/"
        }
    }

    #[test]
    fn grid_routes_rows_sort_and_cells_to_non_plugin_source() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let source = TestSource { next: AtomicU64::new(1), requests: requests.clone() };
        let mut grid = Grid::with_source(Box::new(source), "/test-source-grid".into(), "test".into());
        assert!(grid.poll());
        grid.want(0, 1);
        assert!(grid.poll());
        assert_eq!(grid.rows(), 1);
        assert_eq!(grid.copy(false), ("start\n".into(), 0));
        let Content::Fetch(mut replies) = grid.content(0, 0) else { panic!("expected full cell request") };
        let Some(Content::Bytes(value, None)) = Grid::fetched(replies.as_mut()) else { panic!("expected full cell value") };
        assert_eq!(value, b"complete value");
        grid.anchor = Some((0, 0));
        grid.cursor = (1_000_000_000, 0);
        assert_eq!(grid.copy(false), ("start\n".into(), 1_000_000_000));
        grid.status.complete = false;
        grid.go_to_end();
        assert!(grid.go_end);
        let event = egui::Event::Key { key: Key::ArrowUp, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
        assert_eq!(grid.input(&egui::Context::default(), &event, true), Some(None));
        assert!(!grid.go_end);
        assert!(grid.to_end.is_none());
        grid.sort_by(0, false);
        assert!(matches!(requests.lock().unwrap().last(), Some(Request::RowsOpen { sort, .. }) if sort == &[SortKey { column: "value".into(), desc: false }]));
    }

    #[test]
    fn sorting_shows_progress_instead_of_cell_placeholders() {
        let source = TestSource { next: AtomicU64::new(1), requests: Arc::new(Mutex::new(Vec::new())) };
        let mut grid = Grid::with_source(Box::new(source), "/sorting-grid".into(), "test".into());
        grid.poll();
        grid.sort = vec![SortKey { column: "value".into(), desc: false }];
        grid.status = Status { read: 1_234, complete: false, sorting: true, reopened: false };
        let ctx = egui::Context::default();
        let output = ctx.run_ui(
            egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(800.0, 500.0))), ..Default::default() },
            |ui| grid.rows_ui(ui, &Theme::light(), true),
        );
        assert!(output.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == "sorting on the server… · 1,234 rows read")));
        assert!(!output.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == "…")));
        output.drop_without_applying_deltas();
    }

    #[test]
    fn binary_values_are_read_back_from_hex() {
        assert_eq!(unhex("0x89504E47"), [0x89, 0x50, 0x4e, 0x47]);
        assert_eq!(unhex("cafe"), [0xca, 0xfe]);
        // What isn't hex ends it: the "… (2.4 MB)" of a value cut short.
        assert_eq!(unhex("0xABC… (2 KB)"), [0xab]);
        assert_eq!(unhex(""), Vec::<u8>::new());
    }

    #[test]
    fn counts_and_values_as_shown_and_copied() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(1_250_000), "1,250,000");
        assert_eq!(shown(&RowValue::Text("a\nb\tc".into())), "a b c");
        assert_eq!(copied(&RowValue::Bool(true)), "1");
        assert_eq!(copied(&RowValue::Null), "");
        assert!(shown(&RowValue::Cut { text: "abc".into(), len: 48_213 }).starts_with("abc… ("));
        let w = |kind: &str, name: &str| default_width(&GridColumn { name: name.into(), kind: kind.into(), sql: String::new(), null: false, key: false, sortable: true });
        assert_eq!(w("number", "Id"), 90.0);
        assert!(w("text", &"x".repeat(80)) <= 360.0);
    }

    #[test]
    fn a_row_is_named_by_its_key() {
        let col = |name: &str, kind: &str, key: bool| GridColumn { name: name.into(), kind: kind.into(), sql: String::new(), null: false, key, sortable: true };
        let text = |t: &str| RowValue::Text(t.into());
        let one = [col("Id", "number", true), col("Name", "text", false)];
        assert_eq!(row_locator(&one, Some(&vec![RowValue::Int(7), text("x")]), 3), "Id=7");
        let two = [col("Code", "text", true), col("Line", "number", true), col("Note", "text", false)];
        assert_eq!(row_locator(&two, Some(&vec![text("O'Neil"), text("12345678901234567890"), RowValue::Null]), 3), "Code='O''Neil', Line=12345678901234567890");
        assert_eq!(row_locator(&two, Some(&vec![RowValue::Null, RowValue::Int(2)]), 3), "Code=NULL, Line=2");
        // No key, a key value cut short, or the row not read: its number.
        assert_eq!(row_locator(&[col("Name", "text", false)], Some(&vec![text("x")]), 3), "row 4");
        assert_eq!(row_locator(&two, Some(&vec![RowValue::Cut { text: "lo".into(), len: 900 }, RowValue::Int(2)]), 3), "row 4");
        assert_eq!(row_locator(&one, None, 3), "row 4");
    }

    #[test]
    fn widths_fit_the_first_rows() {
        let col = |name: &str, kind: &str| GridColumn { name: name.into(), kind: kind.into(), sql: String::new(), null: true, key: false, sortable: true };
        let columns = [col("Id", "number"), col("Type", "text"), col("Notes", "text")];
        let rows = vec![
            vec![RowValue::Int(7), RowValue::Text("U".into()), RowValue::Text("y".repeat(500))],
            vec![RowValue::Int(12345), RowValue::Null, RowValue::Null],
        ];
        let w = fit_widths(&columns, &rows);
        // Short values: as wide as the name needs, not a default of 200.
        assert!(w[1] < 100.0, "{w:?}");
        assert!(w[0] >= 50.0 && w[0] < 100.0, "{w:?}");
        // Long ones: no wider than 360.
        assert_eq!(w[2], 360.0);
        // Binary: its start is enough.
        let w = fit_widths(&[col("Photo", "binary")], &[vec![RowValue::Text(format!("0x{}", "89".repeat(500)))]]);
        assert_eq!(w[0], BINARY_W);
    }
}
