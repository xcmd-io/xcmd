//! The grid's find bar (Ctrl+F) and Export to CSV (Ctrl+S).
//!
//! Both read the rows by position from the plugin, as the grid shows them
//! (in its sort), page by page, without keeping them: a search from the
//! cursor to the first match, an export from the first row to the last.
//! Each goes on while the grid is shown and stops on Esc.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use eframe::egui::{self, pos2, vec2, Align2, CursorIcon, Event, FontId, Key, Modifiers, Rect, Sense, Stroke, Ui};
use xcmd_core::csv_export::{Field, Options, Writer, DELIMITERS};
use xcmd_core::edit::LineEdit;
use xcmd_protocol::{Request, Response, RowValue};

use super::{copied, Grid, GridReplies};
use crate::theme::Theme;
use crate::viewer::{chevron, cross, edit_key, Action};

/// The find bar's height.
pub(super) const FIND_H: f32 = 30.0;
/// Rows looked at per frame (from pages read).
const LOOK_PER_FRAME: usize = 20_000;
/// Rows written per frame.
const WRITE_PER_FRAME: usize = 5_000;

/// The export's choices, as last made (while xcmd runs).
static LAST: Mutex<Option<Options>> = Mutex::new(None);

/// The find bar: its text, whether it has the keyboard, the search going
/// on and how the last one went.
pub(super) struct GridFind {
    edit: LineEdit,
    typing: bool,
    scan: Option<Scan>,
    status: Option<(String, bool)>,
}

/// A search: the cell after (or before) which it looks, which way, the
/// text in lower case, the row it is at, and the page it reads.
struct Scan {
    from: (u64, usize),
    forward: bool,
    needle: String,
    row: u64,
    page: Option<(u64, Vec<Vec<RowValue>>)>,
    fetch: Option<(u64, Box<dyn GridReplies>)>,
}

/// The Export to CSV dialog.
pub(super) struct ExportDialog {
    path: LineEdit,
    options: Options,
    problem: Option<String>,
    /// The file is there: Export again replaces it.
    confirm: bool,
}

/// An export going on.
pub(super) struct Export {
    path: PathBuf,
    part: PathBuf,
    writer: Option<Writer<BufWriter<File>>>,
    /// The columns written (the table's places, as shown).
    columns: Vec<usize>,
    /// The first row of the page being written, the page, and the row in
    /// it to write next.
    offset: u64,
    page: Option<Vec<Vec<RowValue>>>,
    at: usize,
    fetch: Option<Box<dyn GridReplies>>,
    /// Whole values of the row being written, read by its key: the
    /// column, and its value once here.
    whole: Vec<(usize, Option<String>)>,
    cell: Option<Box<dyn GridReplies>>,
    /// Long values written only as far as they were sent (no key).
    starts_only: u64,
}

impl Drop for Export {
    fn drop(&mut self) {
        // Not finished: the half-written file goes.
        if self.writer.take().is_some() {
            let _ = std::fs::remove_file(&self.part);
        }
    }
}

/// A name for a file: what Windows (or any system) can't have becomes `_`.
fn file_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\u{2215}') { '_' } else { c })
        .collect();
    let clean = clean.trim().trim_end_matches('.').to_owned();
    if clean.is_empty() { "rows".into() } else { clean }
}

fn home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_default()
}

/// Whether a value holds `needle` (lower case): its text as shown.
fn holds(value: &RowValue, needle: &str) -> bool {
    match value {
        RowValue::Null => false,
        v => copied(v).to_lowercase().contains(needle),
    }
}

impl GridFind {
    /// Stops a search going on.
    pub(super) fn stop(&mut self) {
        self.scan = None;
    }
}

/// ⤓: export.
pub(super) fn export_icon(p: &egui::Painter, c: egui::Pos2, color: egui::Color32) {
    let s = Stroke::new(1.4, color);
    p.line_segment([c + vec2(0.0, -6.0), c + vec2(0.0, 2.0)], s);
    p.line_segment([c + vec2(-3.5, -1.5), c + vec2(0.0, 2.0)], s);
    p.line_segment([c + vec2(3.5, -1.5), c + vec2(0.0, 2.0)], s);
    p.line_segment([c + vec2(-6.0, 6.0), c + vec2(6.0, 6.0)], s);
}

/// A magnifier: find.
pub(super) fn find_icon(p: &egui::Painter, c: egui::Pos2, color: egui::Color32) {
    let s = Stroke::new(1.4, color);
    p.circle_stroke(c + vec2(-1.5, -1.5), 4.5, s);
    p.line_segment([c + vec2(1.8, 1.8), c + vec2(6.0, 6.0)], s);
}

impl Grid {
    // ----------------------------------------------------------- find --

    /// Ctrl+F, F7: the find bar, with the keyboard.
    pub(super) fn open_find(&mut self) {
        match &mut self.find {
            Some(f) => {
                f.typing = true;
                f.edit.select_all();
            }
            None => self.find = Some(GridFind { edit: LineEdit::new(""), typing: true, scan: None, status: None }),
        }
    }

    pub(super) fn close_find(&mut self) {
        self.find = None;
    }

    /// Whether the grid takes `e` before whoever shows it (the viewer of a
    /// CSV file): its find bar's and export's keys and text.
    pub(crate) fn takes(&self, e: &Event) -> bool {
        self.export_dialog.is_some()
            || self.find_typing()
            || matches!(e, Event::Key { key: Key::F | Key::S, pressed: true, modifiers: m, .. } if m.command && !m.alt)
            || matches!(e, Event::Key { key: Key::F7, pressed: true, .. })
            || matches!(e, Event::Key { key: Key::Escape, pressed: true, .. } if self.find.is_some() || self.export.is_some())
    }

    /// Whether the find bar's field has the keyboard.
    pub(crate) fn find_typing(&self) -> bool {
        self.find.as_ref().is_some_and(|f| f.typing)
    }

    /// Stops a search going on; true if one was.
    pub(super) fn stop_find(&mut self) -> bool {
        let Some(f) = &mut self.find else { return false };
        if f.scan.take().is_some() {
            f.status = Some(("Stopped".into(), false));
            true
        } else {
            false
        }
    }

    /// Looks for the bar's text from the cursor on (`forward`), or before it.
    pub(super) fn find_next(&mut self, forward: bool) {
        let cursor = self.cursor;
        let Some(f) = &mut self.find else { return };
        let needle = f.edit.text().trim().to_lowercase();
        if needle.is_empty() {
            f.status = Some(("Type what to find".into(), true));
            return;
        }
        if !forward && cursor == (0, 0) {
            f.status = Some(("Not found above".into(), true));
            return;
        }
        f.status = None;
        f.scan = Some(Scan { from: cursor, forward, needle, row: cursor.0, page: None, fetch: None });
    }

    /// A key or text while the find bar's field has the keyboard.
    pub(super) fn find_input(&mut self, ctx: &egui::Context, e: &Event) -> Option<Option<Action>> {
        match e {
            Event::Text(t) | Event::Paste(t) => {
                let line: String = t.lines().next().unwrap_or("").chars().filter(|c| !c.is_control()).collect();
                if let Some(f) = &mut self.find {
                    f.edit.insert(&line);
                }
                Some(None)
            }
            Event::Copy => {
                if let Some(t) = self.find.as_ref().and_then(|f| f.edit.selected_text()) {
                    ctx.copy_text(t.to_owned());
                }
                Some(None)
            }
            Event::Cut => {
                if let Some(t) = self.find.as_mut().and_then(|f| f.edit.cut()) {
                    ctx.copy_text(t);
                }
                Some(None)
            }
            Event::Key { key, pressed: true, modifiers: m, .. } => self.find_key(*key, *m),
            _ => None,
        }
    }

    fn find_key(&mut self, key: Key, m: Modifiers) -> Option<Option<Action>> {
        match key {
            Key::Enter | Key::F3 if !m.command => self.find_next(!m.shift),
            Key::ArrowDown if !m.command => self.find_next(true),
            Key::ArrowUp if !m.command => self.find_next(false),
            Key::Escape if self.stop_find() => {}
            Key::Escape => self.close_find(),
            // The keyboard back to the rows, the bar staying.
            Key::Tab => {
                if let Some(f) = &mut self.find {
                    f.typing = false;
                }
            }
            Key::F if m.command => self.open_find(),
            _ => {
                let handled = self.find.as_mut().and_then(|f| edit_key(&mut f.edit, key, m)).is_some();
                // Ctrl+S, Ctrl+P and the like stay the grid's and the app's.
                if !handled {
                    return None;
                }
            }
        }
        Some(None)
    }

    /// Goes on with a search: looks at the rows read, asks for the next
    /// page. True if anything changed.
    pub(super) fn step_find(&mut self) -> bool {
        let Some(mut scan) = self.find.as_mut().and_then(|f| f.scan.take()) else { return false };
        let size = self.source.page_size();
        let columns = self.view.clone();
        let mut changed = false;
        let mut looked = 0;
        let outcome: Option<Result<(u64, usize), String>> = loop {
            if looked >= LOOK_PER_FRAME {
                break None;
            }
            let row = scan.row;
            if scan.forward && self.status.complete && row >= self.status.read {
                break Some(Err("Not found below".into()));
            }
            let page = row / size;
            // The row: as the grid has it, or from the page the search read.
            let values = match self.row(row) {
                Some(values) => Some(values.clone()),
                None => scan.page.as_ref().filter(|(p, _)| *p == page).and_then(|(_, rows)| rows.get((row % size) as usize).cloned()),
            };
            let Some(values) = values else {
                // The page that holds it: asked for, or read to its end.
                if scan.page.as_ref().is_some_and(|(p, _)| *p == page) {
                    break Some(Err(if scan.forward { "Not found below" } else { "Not found above" }.into()));
                }
                match &mut scan.fetch {
                    None => {
                        let id = self.source.next_id();
                        let request = Request::RowsFetch { id, target: self.open_id, offset: page * size, limit: size, to_end: false };
                        match self.source.request(&request) {
                            Ok(replies) => scan.fetch = Some((page, replies)),
                            Err(e) => break Some(Err(format!("{}: {e}", self.source.unavailable()))),
                        }
                        break None;
                    }
                    Some((asked, replies)) => {
                        let asked = *asked;
                        let mut ended = None;
                        while let Some(response) = replies.next() {
                            changed = true;
                            match response {
                                Response::Rows { rows, .. } => scan.page = Some((asked, rows)),
                                Response::Done { .. } => ended = Some(Ok(())),
                                Response::Error { message, .. } => ended = Some(Err(message)),
                                _ => {}
                            }
                        }
                        match ended {
                            None => break None,
                            Some(Err(message)) => break Some(Err(message)),
                            Some(Ok(())) => {
                                scan.fetch = None;
                                if scan.page.as_ref().is_none_or(|(p, _)| *p != asked) {
                                    scan.page = Some((asked, Vec::new()));
                                }
                                continue;
                            }
                        }
                    }
                }
            };
            looked += 1;
            // The cells to look at, in the order shown: past the cursor's
            // in its own row.
            let first = row == scan.from.0;
            let found = if scan.forward {
                (0..columns.len()).filter(|&v| !first || v > scan.from.1).find(|&v| values.get(columns[v]).is_some_and(|x| holds(x, &scan.needle)))
            } else {
                (0..columns.len()).rev().filter(|&v| !first || v < scan.from.1).find(|&v| values.get(columns[v]).is_some_and(|x| holds(x, &scan.needle)))
            };
            if let Some(v) = found {
                break Some(Ok((row, v)));
            }
            if scan.forward {
                scan.row += 1;
            } else if row == 0 {
                break Some(Err("Not found above".into()));
            } else {
                scan.row -= 1;
            }
        };
        match outcome {
            None => {
                if let Some(f) = &mut self.find {
                    f.status = Some((format!("Searching… row {}", super::fmt_count(scan.row + 1)), false));
                    f.scan = Some(scan);
                }
            }
            Some(Ok((row, column))) => {
                changed = true;
                self.move_to(row, column, false);
                if let Some(f) = &mut self.find {
                    f.status = None;
                }
            }
            Some(Err(message)) => {
                changed = true;
                if let Some(f) = &mut self.find {
                    f.status = Some((message, true));
                }
            }
        }
        changed
    }

    pub(super) fn find_busy(&self) -> bool {
        self.find.as_ref().is_some_and(|f| f.scan.is_some())
    }

    /// The find bar: the field, ↑ ↓, how it went, ✕.
    pub(super) fn find_bar(&mut self, ui: &mut Ui, bar: Rect, theme: &Theme, focused: bool) {
        let id = ui.scope_id().with("grid-find");
        let painter = ui.painter_at(bar);
        painter.rect_filled(bar, 0.0, theme.panel);
        painter.hline(bar.x_range(), bar.top() + 0.5, Stroke::new(1.0, theme.border));
        let Some(f) = self.find.as_mut() else { return };
        let y = bar.center().y;
        let close_r = Rect::from_min_size(pos2(bar.right() - 30.0, y - 10.0), vec2(24.0, 20.0));
        let field = Rect::from_min_max(pos2(bar.left() + 6.0, bar.top() + 4.0), pos2((bar.left() + 360.0).min(close_r.left() - 160.0).max(bar.left() + 120.0), bar.bottom() - 4.0));
        let typing = f.typing && focused;
        let border = if typing { Stroke::new(1.5_f32, theme.accent) } else { Stroke::new(1.0_f32, theme.border) };
        painter.rect(field, 6.0, theme.raised, border, egui::StrokeKind::Inside);
        let text_x = field.left() + 8.0;
        let max_w = field.width() - 16.0;
        let resp = ui.interact(field, id.with("field"), Sense::click_and_drag());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::Text);
        }
        if resp.is_pointer_button_down_on() {
            f.typing = true;
        }
        crate::panel::field_mouse(ui, &resp, &mut f.edit, text_x, max_w);
        if f.edit.is_empty() {
            painter.text(pos2(text_x, y), Align2::LEFT_CENTER, "Find in the rows (Enter)", FontId::proportional(13.5), theme.faint);
        }
        let bad = f.status.as_ref().is_some_and(|(_, bad)| *bad);
        crate::panel::draw_line_edit(ui, &painter, &f.edit, text_x, max_w, field, if bad { theme.error } else { theme.text }, typing, theme);
        let mut x = field.right() + 6.0;
        let mut button = |ui: &mut Ui, key: &str, tip: &str| {
            let r = Rect::from_min_size(pos2(x, y - 10.0), vec2(24.0, 20.0));
            x += 26.0;
            let resp = ui.interact(r, id.with(key), Sense::click());
            if resp.hovered() {
                ui.painter().rect_filled(r, 5.0, theme.hover);
            }
            let clicked = resp.on_hover_text(tip).clicked();
            (r, clicked)
        };
        let (r, up) = button(ui, "prev", "The match before (Shift+Enter)");
        chevron(&painter, r.center(), true, theme.text);
        let (r, down) = button(ui, "next", "The next match (Enter)");
        chevron(&painter, r.center(), false, theme.text);
        let status = self.find.as_ref().and_then(|f| f.status.clone());
        if let Some((text, bad)) = status {
            let w = (close_r.left() - x - 12.0).max(10.0);
            let galley = crate::panel::elide_end(ui, &text, FontId::proportional(12.5), if bad { theme.error } else { theme.muted }, w);
            painter.galley(pos2(x + 6.0, y - galley.size().y / 2.0), galley, theme.muted);
        }
        let close = ui.interact(close_r, id.with("close"), Sense::click());
        if close.hovered() {
            painter.rect_filled(close_r, 5.0, theme.hover);
        }
        cross(&painter, close_r.center(), theme.muted);
        if close.on_hover_text("Close the search (Esc)").clicked() {
            self.close_find();
        } else if up || down {
            if let Some(f) = &mut self.find {
                f.typing = true;
            }
            self.find_next(down);
        }
    }

    // --------------------------------------------------------- export --

    /// Ctrl+S: the Export to CSV dialog, for the file `<table>.csv` in the
    /// other panel's folder (or the home folder).
    pub(super) fn open_export(&mut self) {
        if self.schema.is_none() {
            return;
        }
        if self.export.is_some() {
            self.message = Some("Exporting already (Esc stops)".into());
            return;
        }
        let folder = self.export_dir.clone().unwrap_or_else(home);
        let path = folder.join(format!("{}.csv", file_name(&self.name)));
        let options = LAST.lock().ok().and_then(|o| *o).unwrap_or_default();
        let mut edit = LineEdit::new(&path.to_string_lossy());
        edit.select_all();
        self.export_dialog = Some(ExportDialog { path: edit, options, problem: None, confirm: false });
    }

    /// A key or text while the export dialog is open: all of them are its.
    pub(super) fn export_input(&mut self, ctx: &egui::Context, e: &Event) -> Option<Option<Action>> {
        let Some(d) = &mut self.export_dialog else { return None };
        match e {
            Event::Text(t) | Event::Paste(t) => {
                let line: String = t.lines().next().unwrap_or("").chars().filter(|c| !c.is_control()).collect();
                d.path.insert(&line);
                d.confirm = false;
            }
            Event::Copy => {
                if let Some(t) = d.path.selected_text() {
                    ctx.copy_text(t.to_owned());
                }
            }
            Event::Key { key: Key::Escape, pressed: true, .. } => self.export_dialog = None,
            Event::Key { key: Key::Enter, pressed: true, .. } => self.start_export(),
            Event::Key { key, pressed: true, modifiers: m, .. } => {
                if edit_key(&mut d.path, *key, *m) == Some(true) {
                    d.confirm = false;
                }
            }
            _ => {}
        }
        Some(None)
    }

    /// Export in the dialog: checks the file and starts writing it.
    fn start_export(&mut self) {
        let Some(d) = &mut self.export_dialog else { return };
        let path = PathBuf::from(d.path.text().trim());
        let problem = if path.as_os_str().is_empty() || path.file_name().is_none() {
            Some("Enter the file to write".to_owned())
        } else if path.parent().is_some_and(|p| !p.as_os_str().is_empty() && !p.is_dir()) {
            Some(format!("There's no folder {}", path.parent().map(Path::display).map(|d| d.to_string()).unwrap_or_default()))
        } else if path.is_dir() {
            Some("That's a folder: enter a file".to_owned())
        } else if path.exists() && !d.confirm {
            d.confirm = true;
            Some("The file is there already: Export again to replace it".to_owned())
        } else {
            None
        };
        if let Some(problem) = problem {
            d.problem = Some(problem);
            return;
        }
        let options = d.options;
        if let Ok(mut last) = LAST.lock() {
            *last = Some(options);
        }
        let part = path.with_file_name(format!(".{}.xcmd-part", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
        let opened = File::create(&part).and_then(|file| Writer::new(BufWriter::new(file), options));
        let mut writer = match opened {
            Ok(writer) => writer,
            Err(e) => {
                if let Some(d) = &mut self.export_dialog {
                    d.problem = Some(format!("Can't write {}: {e}", part.display()));
                }
                return;
            }
        };
        let Some(schema) = &self.schema else { return };
        let columns = self.view.clone();
        let names: Vec<&str> = columns.iter().filter_map(|&c| schema.columns.get(c).map(|c| c.name.as_str())).collect();
        if let Err(e) = writer.header(&names) {
            let _ = std::fs::remove_file(&part);
            if let Some(d) = &mut self.export_dialog {
                d.problem = Some(format!("Can't write {}: {e}", part.display()));
            }
            return;
        }
        self.export_dialog = None;
        self.export = Some(Export {
            path,
            part,
            writer: Some(writer),
            columns,
            offset: 0,
            page: None,
            at: 0,
            fetch: None,
            whole: Vec::new(),
            cell: None,
            starts_only: 0,
        });
    }

    /// Stops an export going on (its file is removed); true if one was.
    pub(super) fn stop_export(&mut self) -> bool {
        if self.export.take().is_some() {
            self.message = Some("Export stopped".into());
            true
        } else {
            false
        }
    }

    pub(super) fn export_busy(&self) -> bool {
        self.export.is_some()
    }

    /// The footer's note while exporting.
    pub(super) fn export_progress(&self) -> Option<String> {
        let export = self.export.as_ref()?;
        let rows = export.writer.as_ref().map_or(0, |w| w.rows);
        Some(format!("exporting: {} rows (Esc stops)", super::fmt_count(rows)))
    }

    /// Goes on with an export: reads pages, whole values of long cells,
    /// and writes rows. True if anything changed.
    pub(super) fn step_export(&mut self) -> bool {
        let Some(mut export) = self.export.take() else { return false };
        let size = self.source.page_size();
        let mut changed = false;
        let mut written = 0;
        let result: Result<bool, String> = 'run: loop {
            if written >= WRITE_PER_FRAME {
                break Ok(false);
            }
            // The page to write: asked for, coming, or here.
            if export.page.is_none() {
                match &mut export.fetch {
                    None => {
                        let id = self.source.next_id();
                        let request = Request::RowsFetch { id, target: self.open_id, offset: export.offset, limit: size, to_end: false };
                        match self.source.request(&request) {
                            Ok(replies) => export.fetch = Some(replies),
                            Err(e) => break Err(format!("{}: {e}", self.source.unavailable())),
                        }
                        break Ok(false);
                    }
                    Some(replies) => {
                        let mut ended = false;
                        while let Some(response) = replies.next() {
                            changed = true;
                            match response {
                                Response::Rows { rows, .. } => export.page = Some(rows),
                                Response::Done { .. } => ended = true,
                                Response::Error { message, .. } => break 'run Err(message),
                                _ => {}
                            }
                        }
                        if !ended {
                            break Ok(false);
                        }
                        export.fetch = None;
                        export.page.get_or_insert_with(Vec::new);
                        export.at = 0;
                    }
                }
            }
            let Some(page) = &export.page else { continue };
            if export.at >= page.len() {
                // Fewer than a page: the last.
                if (page.len() as u64) < size {
                    break Ok(true);
                }
                export.offset += size;
                export.page = None;
                continue;
            }
            let row = page[export.at].clone();
            // Long values cut short: read whole, one at a time, by the
            // row's key.
            let cells = self.schema.as_ref().is_some_and(|s| s.cells);
            if export.whole.is_empty() && cells {
                export.whole = export.columns.iter().filter(|&&c| matches!(row.get(c), Some(RowValue::Cut { .. }))).map(|&c| (c, None)).collect();
            }
            if let Some(i) = export.whole.iter().position(|(_, v)| v.is_none()) {
                let column = export.whole[i].0;
                match &mut export.cell {
                    None => {
                        let Some(schema) = &self.schema else { break Err("The table closed".into()) };
                        let id = self.source.next_id();
                        let name = self.source.column_key(column, &schema.columns[column]);
                        let request = Request::Cell { id, target: self.open_id, row: export.offset + export.at as u64, column: name };
                        match self.source.request(&request) {
                            Ok(replies) => export.cell = Some(replies),
                            Err(e) => break Err(format!("{}: {e}", self.source.unavailable())),
                        }
                        break Ok(false);
                    }
                    Some(replies) => {
                        let mut value = None;
                        while let Some(response) = replies.next() {
                            changed = true;
                            match response {
                                Response::CellValue { text, cut, .. } => {
                                    if cut {
                                        export.starts_only += 1;
                                    }
                                    value = Some(text);
                                }
                                Response::Error { message, .. } => break 'run Err(message),
                                _ => {}
                            }
                        }
                        match value {
                            Some(text) => {
                                export.whole[i].1 = Some(text);
                                export.cell = None;
                                continue;
                            }
                            None => break Ok(false),
                        }
                    }
                }
            }
            let kinds: Vec<bool> = export
                .columns
                .iter()
                .map(|&c| self.schema.as_ref().and_then(|s| s.columns.get(c)).is_some_and(|c| c.kind == "number"))
                .collect();
            let texts: Vec<Option<String>> = export
                .columns
                .iter()
                .map(|&c| match (row.get(c), export.whole.iter().find(|(w, _)| *w == c)) {
                    (_, Some((_, Some(whole)))) => Some(whole.clone()),
                    (None | Some(RowValue::Null), _) => None,
                    (Some(v), _) => Some(copied(v)),
                })
                .collect();
            if !cells {
                export.starts_only += export.columns.iter().filter(|&&c| matches!(row.get(c), Some(RowValue::Cut { .. }))).count() as u64;
            }
            let fields = texts.iter().zip(&kinds).map(|(t, &number)| match t {
                None => Field::Null,
                Some(t) if number => Field::Number(t),
                Some(t) => Field::Text(t),
            });
            let Some(writer) = &mut export.writer else { break Err("The export ended".into()) };
            if let Err(e) = writer.row(fields) {
                break Err(format!("Can't write {}: {e}", export.part.display()));
            }
            export.whole.clear();
            export.at += 1;
            written += 1;
            changed = true;
        };
        match result {
            Ok(false) => self.export = Some(export),
            Ok(true) => {
                let rows = export.writer.as_ref().map_or(0, |w| w.rows);
                let finished = export.writer.take().map(|w| w.finish().and_then(|mut out| out.flush()));
                let moved = match finished {
                    Some(Ok(())) => std::fs::rename(&export.part, &export.path),
                    Some(Err(e)) => Err(e),
                    None => Ok(()),
                };
                self.message = Some(match moved {
                    Ok(()) if export.starts_only > 0 => format!(
                        "Exported {} rows to {}; {} long values only as far as they were read (the table has no key)",
                        super::fmt_count(rows),
                        export.path.display(),
                        super::fmt_count(export.starts_only)
                    ),
                    Ok(()) => format!("Exported {} rows to {}", super::fmt_count(rows), export.path.display()),
                    Err(e) => {
                        let _ = std::fs::remove_file(&export.part);
                        format!("Couldn't write {}: {e}", export.path.display())
                    }
                });
                changed = true;
            }
            Err(message) => {
                self.message = Some(format!("The export failed: {message}"));
                changed = true;
            }
        }
        changed
    }

    /// The export dialog, over the rows.
    pub(super) fn export_ui(&mut self, ui: &mut Ui, area: Rect, theme: &Theme) {
        let Some(d) = &mut self.export_dialog else { return };
        let id = ui.scope_id().with("grid-export");
        let w = (area.width() - 40.0).clamp(280.0, 520.0);
        let rect = Rect::from_center_size(area.center(), vec2(w, 214.0));
        let painter = ui.painter().clone();
        // Clicks don't reach the rows under it.
        ui.interact(rect, id.with("back"), Sense::click_and_drag());
        painter.rect(rect, 8.0, theme.raised, Stroke::new(1.0, theme.border_active), egui::StrokeKind::Inside);
        let left = rect.left() + 16.0;
        let mut y = rect.top() + 22.0;
        painter.text(pos2(left, y), Align2::LEFT_CENTER, "Export to CSV", FontId::proportional(15.0), theme.text);
        y += 26.0;
        let field = Rect::from_min_size(pos2(left, y - 13.0), vec2(rect.width() - 32.0, 26.0));
        painter.rect(field, 6.0, theme.panel, Stroke::new(1.5, theme.accent), egui::StrokeKind::Inside);
        let resp = ui.interact(field, id.with("path"), Sense::click_and_drag());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::Text);
        }
        crate::panel::field_mouse(ui, &resp, &mut d.path, field.left() + 8.0, field.width() - 16.0);
        crate::panel::draw_line_edit(ui, &painter, &d.path, field.left() + 8.0, field.width() - 16.0, field, theme.text, true, theme);
        y += 30.0;
        // Delimiter: one of three.
        painter.text(pos2(left, y), Align2::LEFT_CENTER, "Separated by", FontId::proportional(13.0), theme.muted);
        let mut x = left + 96.0;
        for (c, label) in DELIMITERS {
            let on = d.options.delimiter == c;
            let galley = ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), FontId::proportional(13.0), theme.text));
            let r = Rect::from_min_size(pos2(x, y - 11.0), vec2(galley.size().x + 28.0, 22.0));
            let resp = ui.interact(r, id.with(label), Sense::click());
            if resp.hovered() {
                painter.rect_filled(r, 5.0, theme.hover);
            }
            let dot = pos2(r.left() + 10.0, y);
            painter.circle_stroke(dot, 6.0, Stroke::new(1.0, if on { theme.accent } else { theme.border_active }));
            if on {
                painter.circle_filled(dot, 3.5, theme.accent);
            }
            painter.galley(pos2(r.left() + 22.0, y - galley.size().y / 2.0), galley, theme.text);
            if resp.clicked() {
                d.options.delimiter = c;
            }
            x = r.right() + 8.0;
        }
        y += 28.0;
        // Options: checkboxes.
        let mut x = left;
        for (key, label) in [("bom", "UTF-8 with BOM (for Excel)"), ("header", "Column names first"), ("comma", "Decimal comma")] {
            let on = match key {
                "bom" => d.options.bom,
                "header" => d.options.header,
                _ => d.options.decimal_comma,
            };
            let galley = ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), FontId::proportional(13.0), theme.text));
            let r = Rect::from_min_size(pos2(x, y - 11.0), vec2(galley.size().x + 28.0, 22.0));
            let resp = ui.interact(r, id.with(key), Sense::click());
            if resp.hovered() {
                painter.rect_filled(r, 5.0, theme.hover);
            }
            let bx = Rect::from_center_size(pos2(r.left() + 10.0, y), vec2(13.0, 13.0));
            painter.rect(bx, 3.0, if on { theme.accent } else { theme.panel }, Stroke::new(1.0, if on { theme.accent } else { theme.border_active }), egui::StrokeKind::Inside);
            if on {
                painter.line_segment([pos2(bx.left() + 3.0, y), pos2(bx.left() + 5.5, y + 3.0)], Stroke::new(1.6, theme.selected_text));
                painter.line_segment([pos2(bx.left() + 5.5, y + 3.0), pos2(bx.right() - 2.5, y - 3.5)], Stroke::new(1.6, theme.selected_text));
            }
            painter.galley(pos2(r.left() + 22.0, y - galley.size().y / 2.0), galley, theme.text);
            if resp.clicked() {
                match key {
                    "bom" => d.options.bom = !d.options.bom,
                    "header" => d.options.header = !d.options.header,
                    _ => d.options.decimal_comma = !d.options.decimal_comma,
                }
            }
            x = r.right() + 10.0;
            if x > rect.right() - 160.0 {
                x = left;
                y += 24.0;
            }
        }
        if x != left {
            y += 24.0;
        }
        // What's wrong (or Excel's note), then the buttons.
        let note = d.problem.clone().unwrap_or_else(|| "Rows are read in the grid's order, the columns as shown.".into());
        let galley = crate::panel::elide_end(ui, &note, FontId::proportional(12.5), if d.problem.is_some() { theme.error } else { theme.muted }, rect.width() - 32.0);
        painter.galley(pos2(left, y - galley.size().y / 2.0 + 4.0), galley, theme.muted);
        let by = rect.bottom() - 24.0;
        let cancel_r = Rect::from_min_size(pos2(rect.right() - 16.0 - 84.0, by - 13.0), vec2(84.0, 26.0));
        let export_r = Rect::from_min_size(pos2(cancel_r.left() - 8.0 - 84.0, by - 13.0), vec2(84.0, 26.0));
        let export = ui.interact(export_r, id.with("export"), Sense::click());
        painter.rect_filled(export_r, 6.0, if export.hovered() { theme.border_active } else { theme.accent });
        painter.text(export_r.center(), Align2::CENTER_CENTER, if d.confirm { "Replace" } else { "Export" }, FontId::proportional(13.5), theme.selected_text);
        let cancel = ui.interact(cancel_r, id.with("cancel"), Sense::click());
        painter.rect(cancel_r, 6.0, if cancel.hovered() { theme.hover } else { theme.panel }, Stroke::new(1.0, theme.border), egui::StrokeKind::Inside);
        painter.text(cancel_r.center(), Align2::CENTER_CENTER, "Cancel", FontId::proportional(13.5), theme.text);
        if export.on_hover_text("Export (Enter)").clicked() {
            self.start_export();
        } else if cancel.on_hover_text("Cancel (Esc)").clicked() {
            self.export_dialog = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    use xcmd_protocol::GridColumn;

    use crate::grid::GridSource;

    struct Replies(std::collections::VecDeque<Response>);

    impl GridReplies for Replies {
        fn next(&mut self) -> Option<Response> {
            self.0.pop_front()
        }
    }

    /// A table of `rows` rows: id, name (`row 7`), price (`7.5`); the name
    /// of row 5 is long, cut short.
    struct Table {
        rows: u64,
        next: AtomicU64,
        cells: Arc<Mutex<Vec<u64>>>,
    }

    fn row(i: u64) -> Vec<RowValue> {
        let name = if i == 5 { RowValue::Cut { text: "a long".into(), len: 9000 } } else { RowValue::Text(format!("row {i}")) };
        vec![RowValue::Int(i as i64), name, RowValue::Float(i as f64 + 0.5)]
    }

    impl GridSource for Table {
        fn next_id(&self) -> u64 {
            self.next.fetch_add(1, Ordering::Relaxed)
        }

        fn request(&self, request: &Request) -> std::io::Result<Box<dyn GridReplies>> {
            let column = |name: &str, kind: &str| GridColumn { name: name.into(), kind: kind.into(), sql: String::new(), null: false, key: name == "id", sortable: true };
            let responses = match request {
                Request::RowsOpen { id, .. } => vec![
                    Response::Schema { id: *id, columns: vec![column("id", "number"), column("name", "text"), column("price", "number")], rows_estimate: Some(self.rows), cells: true, note: None },
                    Response::RowsStatus { id: *id, read: self.rows, complete: true, sorting: false, reopened: false },
                ],
                Request::RowsFetch { id, offset, limit, .. } => {
                    let rows = (*offset..(*offset + *limit).min(self.rows)).map(row).collect();
                    vec![Response::Rows { id: *id, offset: *offset, rows }, Response::Done { id: *id, path: None, parent: None, name: None }]
                }
                Request::Cell { id, row, .. } => {
                    self.cells.lock().unwrap().push(*row);
                    vec![Response::CellValue { id: *id, text: "a long name; \"quoted\"".into(), binary: false, cut: false }]
                }
                other => panic!("unexpected {other:?}"),
            };
            Ok(Box::new(Replies(responses.into())))
        }

        fn name(&self) -> &str {
            "table"
        }

        fn separator(&self) -> &str {
            "/"
        }
    }

    fn grid(rows: u64) -> (Grid, Arc<Mutex<Vec<u64>>>) {
        let cells = Arc::new(Mutex::new(Vec::new()));
        let table = Table { rows, next: AtomicU64::new(1), cells: cells.clone() };
        let mut grid = Grid::with_source(Box::new(table), "/db/Tables/t".into(), "dbo.T".into());
        grid.poll();
        (grid, cells)
    }

    fn key(key: Key, shift: bool) -> Event {
        Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers { shift, ..Modifiers::NONE } }
    }

    /// Polls until nothing goes on.
    fn settle(grid: &mut Grid) {
        for _ in 0..10_000 {
            grid.poll();
            if !grid.find_busy() && !grid.export_busy() {
                return;
            }
        }
        panic!("still busy");
    }

    #[test]
    fn find_goes_from_the_cursor_through_pages_both_ways() {
        let ctx = egui::Context::default();
        let (mut grid, _) = grid(1000);
        grid.input(&ctx, &Event::Key { key: Key::F, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::COMMAND }, true);
        assert!(grid.find_typing());
        grid.input(&ctx, &Event::Text("ROW 777".into()), true);
        grid.input(&ctx, &key(Key::Enter, false), true);
        settle(&mut grid);
        assert_eq!(grid.cursor, (777, 1), "found in the name column, past many pages");
        // Back: the last row before it with "row 1".
        grid.find.as_mut().unwrap().edit = LineEdit::new("row 1");
        grid.input(&ctx, &key(Key::Enter, true), true);
        settle(&mut grid);
        assert_eq!(grid.cursor, (199, 1));
        // Not there: said so, the cursor stays.
        grid.find.as_mut().unwrap().edit = LineEdit::new("nowhere");
        grid.input(&ctx, &key(Key::Enter, false), true);
        settle(&mut grid);
        assert_eq!(grid.cursor, (199, 1));
        assert_eq!(grid.find.as_ref().unwrap().status, Some(("Not found below".into(), true)));
        // Esc closes the bar, then the next one closes the grid.
        assert_eq!(grid.input(&ctx, &key(Key::Escape, false), true), Some(None));
        assert!(grid.find.is_none());
        assert_eq!(grid.input(&ctx, &key(Key::Escape, false), true), Some(Some(Action::Close)));
    }

    #[test]
    fn export_writes_every_row_with_long_values_whole() {
        let ctx = egui::Context::default();
        let (mut grid, cells) = grid(450);
        let dir = std::env::temp_dir().join(format!("xcmd-grid-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        grid.export_dir = Some(dir.clone());
        grid.input(&ctx, &Event::Key { key: Key::S, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::COMMAND }, true);
        let d = grid.export_dialog.as_mut().expect("the dialog");
        assert_eq!(PathBuf::from(d.path.text()), dir.join("dbo.T.csv"));
        d.options = Options { delimiter: ';', bom: true, header: true, decimal_comma: true };
        grid.input(&ctx, &key(Key::Enter, false), true);
        assert!(grid.export_dialog.is_none());
        settle(&mut grid);
        let text = std::fs::read_to_string(dir.join("dbo.T.csv")).unwrap();
        let lines: Vec<&str> = text.split("\r\n").collect();
        assert_eq!(lines[0], "\u{feff}id;name;price");
        assert_eq!(lines[1], "0;row 0;0,5");
        assert_eq!(lines[6], "5;\"a long name; \"\"quoted\"\"\";5,5", "read whole by its key");
        assert_eq!(lines.len(), 452, "every row, then the last line break");
        assert_eq!(*cells.lock().unwrap(), [5]);
        assert!(grid.message.as_deref().unwrap().starts_with("Exported 450 rows"), "{:?}", grid.message);
        // Again: the file is there, so it asks first.
        grid.open_export();
        grid.input(&ctx, &key(Key::Enter, false), true);
        assert!(grid.export_dialog.as_ref().unwrap().confirm);
        // Esc cancels; an export stopped leaves no file behind.
        grid.input(&ctx, &key(Key::Escape, false), true);
        assert!(grid.export_dialog.is_none());
        std::fs::remove_file(dir.join("dbo.T.csv")).unwrap();
        grid.open_export();
        grid.input(&ctx, &key(Key::Enter, false), true);
        assert!(grid.export_busy());
        grid.input(&ctx, &key(Key::Escape, false), true);
        assert!(!grid.export_busy());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "nothing left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn table_names_make_file_names() {
        assert_eq!(file_name("dbo.Customers"), "dbo.Customers");
        assert_eq!(file_name("a\u{2215}b:c?"), "a_b_c_");
        assert_eq!(file_name(" ."), "rows");
    }

    #[test]
    fn a_value_holds_text_in_any_case() {
        assert!(holds(&RowValue::Text("Hello World".into()), "world"));
        assert!(holds(&RowValue::Int(1234), "23"));
        assert!(!holds(&RowValue::Null, "null"));
        assert!(holds(&RowValue::Cut { text: "long start".into(), len: 9000 }, "start"));
    }
}
