//! One file panel: header with the path, sortable column header, a virtual
//! (only visible rows are laid out) list, and a footer with totals.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, accesskit, pos2, text::LayoutJob, text::TextWrapping, vec2, Align2, Color32, CursorIcon, FontId, Galley, Id,
    LayerId, Order, Painter, PointerButton, Pos2, Rect, Sense, Shape, Stroke, TextFormat, Ui,
};
use xcmd_core::listing::{split_ext, Columns, Listing, LoadState, Row, Sort};
use xcmd_core::path;
use xcmd_protocol::{ColumnType, Value};

use crate::fmt;
use crate::theme::Theme;

pub const ROW_H: f32 = 20.0;
const HEADER_H: f32 = 38.0;
const COLUMNS_H: f32 = 24.0;
const FOOTER_H: f32 = 26.0;
/// While a folder is loading, re-sort at most this often.
const REFRESH_EVERY: Duration = Duration::from_millis(100);
/// Clickable but never takes keyboard focus (keys are handled globally).
const CLICK: Sense = Sense::CLICK;
/// Rows can hold keyboard focus: the app keeps it on the cursor row so screen
/// readers announce the item under the cursor.
const ROW: Sense = Sense::CLICK.union(Sense::DRAG).union(Sense::FOCUSABLE);
pub const UP_NAME: &str = "..";
/// Middle-button autoscroll: moving this far from where the button went down
/// turns a press into a drag (same as egui's click distance, so a drag never
/// also counts as a middle-click).
const AUTOSCROLL_DRAG: f32 = 6.0;
/// No scrolling while the pointer is this close to the autoscroll origin.
const AUTOSCROLL_DEAD: f32 = 10.0;

/// Middle-button autoscroll, as in browsers and Windows apps: hold the
/// button and move the mouse to scroll; or middle-click (not on a folder)
/// and the list keeps scrolling with the pointer's distance from that spot
/// until the next click, key or wheel turn.
#[derive(Clone, Copy)]
struct Autoscroll {
    origin: Pos2,
    /// Clicked (button already released): runs until the next input.
    sticky: bool,
    /// Held and moved past `AUTOSCROLL_DRAG`.
    dragged: bool,
}

impl Autoscroll {
    fn scrolling(&self) -> bool {
        self.sticky || self.dragged
    }
}

pub enum PanelAction {
    Focus,
    /// Items dragged from a panel were dropped onto folder `dst` (this
    /// panel's folder, its parent, or a folder in it).
    Drop { dst: String, items: Arc<DragItems> },
    Activate,
    /// Middle-click on a folder: open it in a new background tab.
    OpenInNewTab,
    /// Sort by the column with this key (again: reverse).
    Sort(String),
}

/// What is being dragged: items of one folder, from the tab `uid`.
pub struct DragItems {
    pub uid: u64,
    pub plugin: usize,
    pub dir: String,
    /// Name and whether it is a folder.
    pub items: Vec<(String, bool)>,
}

impl DragItems {
    /// Can these be dropped into folder `dst` of plugin `plugin`? Not into
    /// the folder they are in, nor into one of them.
    pub fn can_drop(&self, plugin: usize, dst: &str, sep: &str) -> bool {
        plugin == self.plugin
            && !dst.is_empty()
            && dst != self.dir
            && !self.items.iter().any(|(n, d)| {
                let item = path::join(&self.dir, n, sep);
                *d && (dst == item || dst.starts_with(&format!("{}{sep}", item.trim_end_matches(sep))))
            })
    }
}

/// The items being dragged, if a drag from a panel is under way.
pub fn dragged(ctx: &egui::Context) -> Option<Arc<DragItems>> {
    egui::DragAndDrop::payload::<DragItems>(ctx)
}

/// Where a Shift range started, what was selected before it, and whether
/// it selects or deselects.
struct Anchor {
    at: usize,
    base: HashSet<String>,
    select: bool,
}

#[derive(Clone, Copy)]
pub enum Move {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

pub enum Item<'a> {
    Up,
    Row(&'a Row),
}

/// One tab: a folder view with its own cursor, sort order and scroll
/// position. Each side of the window holds one or more of these.
pub struct Panel {
    /// Stable id; plugin requests are routed back to the tab by it.
    pub uid: u64,
    /// Restored at start-up but not shown yet: read the folder on first view.
    pub needs_load: bool,
    /// Index of the plugin providing this panel's content.
    pub plugin: usize,
    pub listing: Listing,
    pub sep: String,
    pub sort: Sort,
    /// Cursor position in UI rows (row 0 is ".." when there is a parent).
    pub cursor: usize,
    /// Name to put the cursor on as soon as it shows up (e.g. the folder we
    /// just came up from).
    pub pending_select: Option<String>,
    /// Request id of the running `list` request.
    pub list_req: Option<u64>,
    /// Names whose details were already requested for the current listing.
    pub details_requested: HashSet<String>,
    /// The user cancelled reading details for this listing: only rows on
    /// screen are still asked for, not the rest of a lazy sort column.
    pub details_paused: bool,
    /// UI rows visible in the last frame.
    pub visible: Range<usize>,
    /// Widget id of the cursor row, if it was drawn this frame.
    pub cursor_row_id: Option<Id>,
    scroll_to_cursor: bool,
    scroll_offset: f32,
    viewport_h: f32,
    last_refresh: Instant,
    /// Folders shown before / after this one (Alt+← / Alt+→), with the item
    /// the cursor was on; the nearest last.
    pub back: Vec<(String, Option<String>)>,
    pub forward: Vec<(String, Option<String>)>,
    /// The next navigation moves through the history: not recorded in it.
    pub history_nav: bool,
    autoscroll: Option<Autoscroll>,
    /// The click that ended a sticky autoscroll: its release must not also
    /// select or open a row.
    swallow_click: bool,
    /// While items are dragged over this panel: the folder row they would
    /// be dropped into (else the panel's own folder).
    drop_row: Option<usize>,
    /// Where the panel was drawn last (for files dropped in from outside).
    pub last_rect: Rect,
    /// Where its current tab joins it (see `outline`).
    attached: Option<(f32, f32)>,
    /// Files from another program are dragged over the panel: drawn as a
    /// drop target.
    pub external_drop: bool,
    /// The panel was drawn as the drop target (its tab follows suit).
    pub drop_target: bool,
    /// Dragged items are over its tab (set before `show`): marked as the
    /// drop target as when they are over the panel.
    pub tab_target: bool,
    /// Selected items, by name (what Delete and other commands act on; the
    /// cursor item when empty). Kept while the folder is re-read.
    pub selected: HashSet<String>,
    /// A Shift+arrow (or Shift+click) range in progress.
    anchor: Option<Anchor>,
}

impl Panel {
    pub fn new(uid: u64, listing: Listing, sep: String) -> Self {
        Panel {
            uid,
            needs_load: false,
            plugin: 0,
            listing,
            sep,
            sort: Sort::default(),
            cursor: 0,
            pending_select: None,
            list_req: None,
            details_requested: HashSet::new(),
            details_paused: false,
            visible: 0..0,
            cursor_row_id: None,
            scroll_to_cursor: false,
            scroll_offset: 0.0,
            viewport_h: 0.0,
            last_refresh: Instant::now(),
            back: Vec::new(),
            forward: Vec::new(),
            history_nav: false,
            autoscroll: None,
            swallow_click: false,
            drop_row: None,
            last_rect: Rect::NOTHING,
            attached: None,
            external_drop: false,
            drop_target: false,
            tab_target: false,
            selected: HashSet::new(),
            anchor: None,
        }
    }

    /// Replaces the listing (navigation) and positions the cursor. The
    /// selection is kept only when it is the same folder again (refresh).
    pub fn reset(&mut self, listing: Listing, select: Option<String>) {
        if listing.path != self.listing.path {
            self.selected.clear();
        }
        self.anchor = None;
        self.listing = listing;
        self.cursor = 0;
        self.scroll_offset = 0.0;
        self.scroll_to_cursor = true;
        self.autoscroll = None;
        self.pending_select = select;
        self.details_requested.clear();
        self.details_paused = false;
        self.visible = 0..0;
        self.refresh();
    }

    pub fn has_up(&self) -> bool {
        path::parent(&self.listing.path, &self.sep).is_some()
    }

    fn up_offset(&self) -> usize {
        usize::from(self.has_up())
    }

    pub fn ui_len(&self) -> usize {
        self.listing.len() + self.up_offset()
    }

    pub fn item(&self, i: usize) -> Option<Item<'_>> {
        let up = self.up_offset();
        if i < up {
            Some(Item::Up)
        } else {
            self.listing.get(i - up).map(Item::Row)
        }
    }

    pub fn cursor_name(&self) -> Option<String> {
        match self.item(self.cursor)? {
            Item::Up => Some(UP_NAME.to_owned()),
            Item::Row(r) => Some(r.entry.name.clone()),
        }
    }

    fn select_name(&mut self, name: &str) -> bool {
        let pos = if name == UP_NAME && self.has_up() {
            Some(0)
        } else {
            self.listing.position_of(name).map(|p| p + self.up_offset())
        };
        match pos {
            Some(p) => {
                if p != self.cursor {
                    self.cursor = p;
                    self.scroll_to_cursor = true;
                }
                true
            }
            None => false,
        }
    }

    /// Re-sorts/filters the listing, keeping the cursor on the same item.
    pub fn refresh(&mut self) {
        let keep = if self.pending_select.is_none() { self.cursor_name() } else { None };
        self.listing.refresh_view();
        self.last_refresh = Instant::now();
        if let Some(name) = self.pending_select.clone() {
            if self.select_name(&name) {
                self.pending_select = None;
            }
        } else if let Some(name) = keep {
            self.select_name(&name);
        }
        let max = self.ui_len().saturating_sub(1);
        if self.cursor > max {
            self.cursor = max;
            self.scroll_to_cursor = true;
        }
        // Items that are gone (deleted, renamed) can't stay selected; while
        // the folder is still being read they may just not be back yet.
        if !self.listing.is_loading() && !self.selected.is_empty() {
            let listing = &self.listing;
            self.selected.retain(|n| listing.row_by_name(n).is_some());
        }
    }

    // ---------------------------------------------------------- selection --

    /// Name of the item at UI row `i` (not "..").
    fn name_at(&self, i: usize) -> Option<&str> {
        match self.item(i)? {
            Item::Row(r) => Some(r.entry.name.as_str()),
            Item::Up => None,
        }
    }

    /// Insert / Space: selects or deselects the item under the cursor;
    /// Insert also moves down.
    pub fn toggle_at_cursor(&mut self, advance: bool) {
        self.anchor = None;
        if let Some(name) = self.name_at(self.cursor).map(str::to_owned) {
            if !self.selected.remove(&name) {
                self.selected.insert(name);
            }
        }
        if advance {
            self.move_cursor(Move::Down);
        }
    }

    /// Shift+arrows: moves, and selects the range from where the Shift
    /// movement started to the cursor, or deselects it if that first item
    /// was selected. Items the range leaves again get their old state back.
    pub fn extend(&mut self, m: Move) {
        self.start_range();
        self.move_cursor_keep_anchor(m);
        self.apply_range();
    }

    /// Shift+click on UI row `i`: the same, from the cursor to row `i`.
    pub fn extend_to(&mut self, i: usize) {
        self.start_range();
        self.cursor = i;
        self.pending_select = None;
        self.apply_range();
    }

    fn start_range(&mut self) {
        if self.anchor.is_none() {
            // Starting on a selected item deselects; elsewhere (also "..") selects.
            let on_selected = self.name_at(self.cursor).is_some_and(|n| self.selected.contains(n));
            self.anchor = Some(Anchor { at: self.cursor, base: self.selected.clone(), select: !on_selected });
        }
    }

    fn apply_range(&mut self) {
        let Some(a) = &self.anchor else { return };
        let mut sel = a.base.clone();
        for i in a.at.min(self.cursor)..=a.at.max(self.cursor) {
            if let Some(n) = self.name_at(i) {
                if a.select {
                    sel.insert(n.to_owned());
                } else {
                    sel.remove(n);
                }
            }
        }
        self.selected = sel;
    }

    /// Ctrl+click on UI row `i`.
    pub fn toggle_at(&mut self, i: usize) {
        self.cursor = i;
        self.pending_select = None;
        self.toggle_at_cursor(false);
    }

    /// Selects (or deselects) every visible item; returns how many changed.
    pub fn select_all(&mut self, select: bool) -> usize {
        self.anchor = None;
        let before = self.selected.len();
        if select {
            for i in 0..self.listing.len() {
                if let Some(r) = self.listing.get(i) {
                    self.selected.insert(r.entry.name.clone());
                }
            }
            self.selected.len() - before
        } else {
            self.selected.clear();
            before
        }
    }

    /// `*`: selected items become unselected and the other way round.
    pub fn invert_selection(&mut self) {
        self.anchor = None;
        let mut sel = HashSet::new();
        for i in 0..self.listing.len() {
            if let Some(r) = self.listing.get(i) {
                if !self.selected.contains(&r.entry.name) {
                    sel.insert(r.entry.name.clone());
                }
            }
        }
        self.selected = sel;
    }

    /// The visible items `pattern` matches.
    pub fn matching(&self, pattern: &xcmd_core::select::Pattern) -> Vec<String> {
        (0..self.listing.len())
            .filter_map(|i| self.listing.get(i))
            .filter(|r| pattern.matches(&r.entry.name, r.entry.is_dir()))
            .map(|r| r.entry.name.clone())
            .collect()
    }

    /// How many folders and files `pattern` matches.
    pub fn matching_counts(&self, pattern: &xcmd_core::select::Pattern) -> (usize, usize) {
        (0..self.listing.len()).filter_map(|i| self.listing.get(i)).fold((0, 0), |(d, f), r| {
            match (pattern.matches(&r.entry.name, r.entry.is_dir()), r.entry.is_dir()) {
                (false, _) => (d, f),
                (true, true) => (d + 1, f),
                (true, false) => (d, f + 1),
            }
        })
    }

    /// What a command acts on: the selected items in list order, or else
    /// the item under the cursor. Each with whether it's a folder.
    /// The folder a drop onto row `i` goes to (None if it isn't a folder).
    fn drop_folder(&self, i: usize) -> Option<String> {
        match self.item(i)? {
            Item::Up => self.listing.parent.clone().filter(|p| !p.is_empty()),
            Item::Row(r) if r.entry.is_dir() && !self.listing.path.is_empty() => {
                Some(path::join(&self.listing.path, &r.entry.name, &self.sep))
            }
            Item::Row(_) => None,
        }
    }

    pub fn targets(&self) -> Vec<(String, bool)> {
        if self.selected.is_empty() {
            return match self.item(self.cursor) {
                Some(Item::Row(r)) => vec![(r.entry.name.clone(), r.entry.is_dir())],
                _ => Vec::new(),
            };
        }
        (0..self.listing.len())
            .filter_map(|i| self.listing.get(i))
            .filter(|r| self.selected.contains(&r.entry.name))
            .map(|r| (r.entry.name.clone(), r.entry.is_dir()))
            .collect()
    }

    /// Folders, files and bytes selected (as the footer shows them).
    fn selection_stats(&self) -> (usize, usize, u64) {
        let columns = self.listing.columns();
        let size_slot = columns.of_type(ColumnType::Size).and_then(|c| columns.slots[c]);
        let (mut dirs, mut files, mut bytes) = (0, 0, 0u64);
        for name in &self.selected {
            if let Some(r) = self.listing.row_by_name(name) {
                if r.entry.is_dir() {
                    dirs += 1;
                } else {
                    files += 1;
                    if let Some(slot) = size_slot {
                        bytes += r.entry.value(slot).as_i64().unwrap_or(0).max(0) as u64;
                    }
                }
            }
        }
        (dirs, files, bytes)
    }

    /// Applies pending changes, throttled while loading or while lazy values
    /// of the sort column keep arriving. Returns when the next refresh is
    /// due, if one is waiting.
    pub fn tick(&mut self) -> Option<Duration> {
        if !self.listing.is_dirty() {
            return None;
        }
        let since = self.last_refresh.elapsed();
        let throttle = self.listing.is_loading() || self.listing.lazy_sort_column().is_some();
        if !throttle || self.listing.is_empty() || since >= REFRESH_EVERY {
            self.refresh();
            None
        } else {
            Some(REFRESH_EVERY - since)
        }
    }

    pub fn set_sort(&mut self, sort: Sort) {
        self.listing.set_sort(sort.clone());
        self.sort = sort;
        self.refresh();
    }

    pub fn move_cursor(&mut self, m: Move) {
        self.anchor = None;
        self.move_cursor_keep_anchor(m);
    }

    fn move_cursor_keep_anchor(&mut self, m: Move) {
        let n = self.ui_len();
        if n == 0 {
            return;
        }
        let page = ((self.viewport_h / ROW_H) as usize).saturating_sub(1).max(1);
        self.cursor = match m {
            Move::Up => self.cursor.saturating_sub(1),
            Move::Down => self.cursor + 1,
            Move::PageUp => self.cursor.saturating_sub(page),
            Move::PageDown => self.cursor + page,
            Move::Home => 0,
            Move::End => n - 1,
        }
        .min(n - 1);
        self.pending_select = None;
        self.scroll_to_cursor = true;
    }

    /// Short name for the tab: the folder's own name.
    pub fn tab_label(&self) -> String {
        let p = &self.listing.path;
        if p.is_empty() {
            return "Drives".to_owned();
        }
        let name = path::file_name(p, &self.sep);
        if name.is_empty() {
            p.clone()
        } else {
            name
        }
    }

    pub fn display_path(&self) -> String {
        if self.listing.path.is_empty() {
            "Drives".to_owned()
        } else {
            self.listing.path.clone()
        }
    }

    // ---------------------------------------------------------------- UI --

    /// `hover`: draw mouse-hover highlights (off while the keyboard is in use).
    /// `tab_pos`: (number, count) when the side has several tabs.
    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut Ui,
        idx: usize,
        tab_pos: Option<(usize, usize)>,
        attached: Option<(f32, f32)>,
        active: bool,
        hover: bool,
        theme: &Theme,
    ) -> Vec<PanelAction> {
        let mut actions = Vec::new();
        let outer = ui.available_rect_before_wrap();
        self.last_rect = outer;
        self.attached = attached;
        ui.allocate_rect(outer, Sense::hover());
        if !active && ui.rect_contains_pointer(outer) && ui.input(|i| i.pointer.any_pressed()) {
            actions.push(PanelAction::Focus);
        }

        let painter = ui.painter().clone();
        // Stroke drawn inside `outer` (egui centres strokes on the edge), so
        // no part of the border can be clipped by the surrounding area.
        let border = if active { theme.border_active } else { theme.border };
        outline(&painter, outer, attached, theme.panel, Stroke::new(1.0_f32, border));

        // Header: path + status.
        let header = Rect::from_min_size(outer.min, vec2(outer.width(), HEADER_H));
        let status_w = 110.0;
        let path_w = (header.width() - 24.0 - status_w).max(40.0);
        let path_color = if active { theme.text } else { theme.muted };
        let galley = elide_start(ui, &self.display_path(), FontId::proportional(15.0), path_color, path_w, &self.sep);
        painter.galley(pos2(header.left() + 12.0, header.center().y - galley.size().y / 2.0), galley, path_color);
        let status_pos = pos2(header.right() - 12.0, header.center().y);
        if self.listing.is_loading() {
            spinner(&painter, status_pos - vec2(6.0, 0.0), 6.0, theme.accent, ui.input(|i| i.time));
            ui.ctx().request_repaint_after(Duration::from_millis(33));
        } else {
            let n = self.listing.len();
            painter.text(status_pos, Align2::RIGHT_CENTER, fmt::plural(n, "item", "items"), FontId::proportional(12.0), theme.faint);
        }

        // Column header: the plugin's columns, laid out to fit.
        let cols_rect = Rect::from_min_size(pos2(outer.left(), header.bottom()), vec2(outer.width(), COLUMNS_H));
        let columns = self.listing.columns().clone();
        let layout = ColLayout::new(cols_rect.width(), &columns);
        for (c, cell) in layout.cells.iter().enumerate() {
            let (x0, x1) = (cell.x0, cell.x1);
            let r = Rect::from_x_y_ranges(cols_rect.left() + x0 - 4.0..=cols_rect.left() + x1 + 4.0, cols_rect.y_range());
            let resp = ui.interact(r, ui.scope_id().with(("xcmd-col", idx, c)), CLICK);
            if hover && resp.hovered() && cell.sortable {
                painter.rect_filled(r.shrink2(vec2(0.0, 2.0)), 4.0, theme.hover);
            }
            let sorted = cell.sortable && self.sort.column == cell.key;
            let color = if sorted { theme.text } else { theme.muted };
            let font = FontId::proportional(12.0);
            let right = cell.kind.right_aligned();
            let (anchor, x) = if right {
                (Align2::RIGHT_CENTER, cols_rect.left() + x1)
            } else {
                (Align2::LEFT_CENTER, cols_rect.left() + x0)
            };
            let text_rect = painter.text(pos2(x, cols_rect.center().y), anchor, &cell.label, font, color);
            if sorted {
                let tx = if right { text_rect.left() - 9.0 } else { text_rect.right() + 6.0 };
                triangle(&painter, pos2(tx, cols_rect.center().y), self.sort.descending, theme.muted);
            }
            if resp.clicked() {
                actions.push(PanelAction::Focus);
                if cell.sortable {
                    actions.push(PanelAction::Sort(cell.key.clone()));
                }
            }
            ui.ctx().accesskit_node_builder(resp.id, |b| {
                b.set_role(accesskit::Role::ColumnHeader);
                b.set_bounds(ak_rect(r));
                let state = match (sorted, self.sort.descending) {
                    (true, false) => ", sorted ascending",
                    (true, true) => ", sorted descending",
                    _ => "",
                };
                b.set_label(format!("{}{state}", cell.label));
                if cell.sortable {
                    b.add_action(accesskit::Action::Click);
                }
            });
        }
        painter.hline(outer.left() + 1.0..=outer.right() - 1.0, cols_rect.bottom(), Stroke::new(1.0_f32, theme.border));

        // Footer.
        let footer = Rect::from_min_max(pos2(outer.left(), outer.bottom() - FOOTER_H), outer.max);
        painter.hline(outer.left() + 1.0..=outer.right() - 1.0, footer.top(), Stroke::new(1.0_f32, theme.border));
        let (footer_text, footer_color) = self.footer_text(theme);
        let footer_galley = elide_end(ui, &footer_text, FontId::proportional(12.0), footer_color, footer.width() - 24.0);
        painter.galley(pos2(footer.left() + 12.0, footer.center().y - footer_galley.size().y / 2.0), footer_galley, footer_color);

        // Rows.
        let list_rect = Rect::from_min_max(pos2(outer.left() + 1.0, cols_rect.bottom() + 1.0), pos2(outer.right() - 1.0, footer.top() - 1.0));
        let n = self.ui_len();
        if self.listing.is_empty() {
            let msg = match &self.listing.state {
                LoadState::Loading => "Loading…",
                LoadState::Complete if self.listing.stats().hidden > 0 => "Only hidden items (Ctrl+H to show)",
                LoadState::Complete => "This folder is empty",
                LoadState::Cancelled => "Reading was cancelled (F5 to read again)",
                LoadState::Failed(_) => "Could not read this folder",
            };
            let y = list_rect.top() + ROW_H * (self.up_offset() as f32 + 2.5);
            painter.text(pos2(list_rect.center().x, y), Align2::CENTER_CENTER, msg, FontId::proportional(13.0), theme.faint);
        }

        // Keyed by tab, so every tab keeps its own scroll position.
        let mut scroll = egui::ScrollArea::vertical().id_salt(("xcmd-panel-rows", self.uid)).auto_shrink([false, false]);
        let autoscroll_speed = self.autoscroll_input(ui, list_rect);
        if autoscroll_speed != 0.0 {
            let dt = ui.input(|i| i.stable_dt).min(0.1);
            let vh = if self.viewport_h > 0.0 { self.viewport_h } else { list_rect.height() };
            let max = (n as f32 * ROW_H - vh).max(0.0);
            scroll = scroll.vertical_scroll_offset((self.scroll_offset + autoscroll_speed * dt).clamp(0.0, max));
        } else if self.scroll_to_cursor {
            let vh = if self.viewport_h > 0.0 { self.viewport_h } else { list_rect.height() };
            let y = self.cursor as f32 * ROW_H;
            let mut off = self.scroll_offset;
            if y < off {
                off = y;
            } else if y + ROW_H > off + vh {
                off = y + ROW_H - vh;
            }
            scroll = scroll.vertical_scroll_offset(off.max(0.0));
            self.scroll_to_cursor = false;
        }

        let stale_dim = self.listing.is_loading();
        self.cursor_row_id = None;
        let ctx = ui.ctx().clone();
        let list_id = Id::unique(("xcmd-list", idx));
        ctx.accesskit_node_builder(list_id, |b| {
            b.set_role(accesskit::Role::ListBox);
            b.set_multiselectable();
            b.set_bounds(ak_rect(list_rect));
            let side = if idx == 0 { "Left" } else { "Right" };
            let mut name = format!("{side} panel, {}", self.display_path());
            if let Some((n, of)) = tab_pos {
                name = format!("{side} panel, tab {n} of {of}, {}", self.display_path());
            }
            if let LoadState::Failed(msg) = &self.listing.state {
                name.push_str(&format!(", error: {msg}"));
            }
            b.set_label(name);
        });
        ui.scope_builder(egui::UiBuilder::new().max_rect(list_rect).accessibility_parent(list_id), |ui| {
            ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
            // ScrollArea clips its content to its rect grown by
            // `clip_rect_margin` (3 pt), which lets rows spill over the
            // column header line and the footer line. Keep them inside.
            ui.set_clip_rect(list_rect.intersect(ui.clip_rect()));
            self.drop_row = None;
            let out = scroll.show_rows(ui, ROW_H, n, |ui, range| {
                self.visible = range.clone();
                for i in range {
                    self.row_ui(ui, idx, i, n, active, hover, &layout, &columns, theme, stale_dim, &mut actions);
                }
            });
            self.scroll_offset = out.state.unclamped_offset().y;
            self.viewport_h = out.inner_rect.height();
        });
        self.autoscroll_after_rows(ui, &actions, theme);
        self.drop_ui(ui, outer, &painter, theme, &mut actions);

        actions
    }

    /// While items are dragged over the panel: shows where they would go (a
    /// folder row is marked by `row_ui`; the panel's own folder by a thick
    /// border) and, on release, reports the drop.
    fn drop_ui(&mut self, ui: &Ui, outer: Rect, painter: &egui::Painter, theme: &Theme, actions: &mut Vec<PanelAction>) {
        let ctx = ui.ctx();
        let target = Stroke::new(2.0_f32, theme.accent);
        self.drop_target = self.external_drop || self.tab_target;
        if self.drop_target {
            border(painter, outer, self.attached, target);
            return; // a drop onto the tab is the tab's
        }
        let Some(items) = dragged(ctx) else { return };
        let over = ctx.input(|i| i.pointer.latest_pos()).is_some_and(|p| outer.contains(p) && ui.clip_rect().contains(p));
        if !over {
            return;
        }
        let dst = self.drop_row.and_then(|i| self.drop_folder(i)).unwrap_or_else(|| self.listing.path.clone());
        let ok = items.can_drop(self.plugin, &dst, &self.sep);
        if ok && self.drop_row.is_none() {
            self.drop_target = true;
            border(painter, outer, self.attached, target);
        }
        ctx.set_cursor_icon(if ok { CursorIcon::Copy } else { CursorIcon::NoDrop });
        if ok && ctx.input(|i| i.pointer.any_released()) {
            egui::DragAndDrop::clear_payload(ctx);
            actions.push(PanelAction::Drop { dst, items });
        }
    }

    /// Starts, ends or advances middle-button autoscroll. Returns the scroll
    /// speed for this frame in points per second (positive = down).
    fn autoscroll_input(&mut self, ui: &Ui, list_rect: Rect) -> f32 {
        let (mid_pressed, mid_down, any_pressed, any_down, any_released, other_input, pos) = ui.input(|i| {
            (
                i.pointer.button_pressed(PointerButton::Middle),
                i.pointer.button_down(PointerButton::Middle),
                i.pointer.any_pressed(),
                i.pointer.any_down(),
                i.pointer.any_released(),
                i.events.iter().any(|e| {
                    matches!(e, egui::Event::MouseWheel { delta, .. } if *delta != egui::Vec2::ZERO)
                        || matches!(e, egui::Event::Key { pressed: true, .. })
                }),
                i.pointer.latest_pos(),
            )
        });
        if self.swallow_click && !any_down && !any_released {
            self.swallow_click = false;
        }
        match self.autoscroll {
            Some(a) if a.sticky => {
                if any_pressed || other_input {
                    self.autoscroll = None;
                    self.swallow_click = any_pressed;
                    return 0.0;
                }
            }
            Some(mut a) => {
                if let Some(p) = pos {
                    if !a.dragged && p.distance(a.origin) > AUTOSCROLL_DRAG {
                        a.dragged = true;
                        self.autoscroll = Some(a);
                    }
                }
                // Release is handled after the rows (a click on a folder
                // opens a tab instead).
                if !mid_down {
                    return 0.0;
                }
            }
            None => {
                if mid_pressed && !self.swallow_click {
                    if let Some(p) = pos.filter(|p| list_rect.contains(*p)) {
                        self.autoscroll = Some(Autoscroll { origin: p, sticky: false, dragged: false });
                    }
                }
                return 0.0;
            }
        }
        let Some(a) = self.autoscroll.filter(Autoscroll::scrolling) else { return 0.0 };
        let Some(p) = pos else { return 0.0 };
        let d = p.y - a.origin.y;
        let excess = (d.abs() - AUTOSCROLL_DEAD).max(0.0);
        // Slow and precise near the origin, fast further away.
        let speed = (excess * 6.0 + excess * excess * 0.08).min(20_000.0);
        ui.ctx().request_repaint();
        speed.copysign(d)
    }

    /// Ends a held autoscroll on release (a plain click turns it sticky) and
    /// draws the origin marker and the pointer while autoscrolling.
    fn autoscroll_after_rows(&mut self, ui: &Ui, actions: &[PanelAction], theme: &Theme) {
        let Some(mut a) = self.autoscroll else { return };
        if !a.sticky && !ui.input(|i| i.pointer.button_down(PointerButton::Middle)) {
            let opened_tab = actions.iter().any(|x| matches!(x, PanelAction::OpenInNewTab));
            if a.dragged || opened_tab {
                self.autoscroll = None;
                return;
            }
            a.sticky = true;
            self.autoscroll = Some(a);
        }
        if !a.scrolling() {
            return;
        }
        let d = ui.input(|i| i.pointer.latest_pos()).map_or(0.0, |p| p.y - a.origin.y);
        ui.ctx().set_cursor_icon(if d < -AUTOSCROLL_DEAD {
            CursorIcon::ResizeNorth
        } else if d > AUTOSCROLL_DEAD {
            CursorIcon::ResizeSouth
        } else {
            CursorIcon::ResizeVertical
        });
        let p = ui.ctx().layer_painter(LayerId::new(Order::Foreground, Id::unique(("xcmd-autoscroll", self.uid))));
        let c = a.origin;
        p.circle(c, 11.0, theme.panel, Stroke::new(1.0_f32, theme.muted));
        p.circle_filled(c, 1.5, theme.muted);
        triangle(&p, c - vec2(0.0, 5.5), false, theme.text);
        triangle(&p, c + vec2(0.0, 5.5), true, theme.text);
    }

    fn footer_text(&self, theme: &Theme) -> (String, Color32) {
        if let LoadState::Failed(msg) = &self.listing.state {
            return (format!("Error: {msg}"), theme.error);
        }
        let s = self.listing.stats();
        let mut parts = Vec::new();
        if !self.selected.is_empty() {
            let (dirs, files, bytes) = self.selection_stats();
            let mut what = vec![];
            if dirs > 0 {
                what.push(fmt::plural(dirs, "folder", "folders"));
            }
            if files > 0 {
                what.push(fmt::plural(files, "file", "files"));
                what.push(fmt::size(bytes));
            }
            parts.push(format!("Selected: {}", what.join(", ")));
        }
        parts.extend([fmt::plural(s.dirs, "folder", "folders"), fmt::plural(s.files, "file", "files")]);
        if s.files > 0 {
            parts.push(fmt::size(s.bytes));
        }
        if s.hidden > 0 {
            parts.push(format!("{} hidden", s.hidden));
        }
        if self.listing.state == LoadState::Cancelled {
            parts.push("reading cancelled, F5 to read again".to_owned());
        }
        if self.listing.is_loading() {
            parts.push(
                match self.listing.cached {
                    Some(true) => "showing cached copy, reading…",
                    Some(false) => "showing partial cached copy, reading…",
                    None => "reading…",
                }
                .to_owned(),
            );
        }
        (parts.join("  ·  "), theme.muted)
    }

    #[allow(clippy::too_many_arguments)]
    fn row_ui(
        &mut self,
        ui: &mut Ui,
        panel_idx: usize,
        i: usize,
        count: usize,
        active: bool,
        hover: bool,
        layout: &ColLayout,
        columns: &Columns,
        theme: &Theme,
        stale_dim: bool,
        actions: &mut Vec<PanelAction>,
    ) {
        // Collect what to draw (owned) so we can mutate `self` afterwards.
        let (name, is_dir, hidden, stale, cells, label) = match self.item(i) {
            Some(Item::Up) => (UP_NAME.to_owned(), true, false, false, Vec::new(), "Parent folder".to_owned()),
            Some(Item::Row(r)) => {
                let cells: Vec<String> = layout.cells.iter().map(|cell| cell_text(cell, r, columns, layout.show_ext)).collect();
                (
                    r.entry.name.clone(),
                    r.entry.is_dir(),
                    r.entry.hidden,
                    stale_dim && !r.fresh,
                    cells,
                    accessible_label(r, columns),
                )
            }
            None => return,
        };

        // Stable id per item, so focus stays on it while rows re-sort.
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::hover());
        let resp = ui.interact(rect, Id::unique(("xcmd-row", panel_idx, self.uid, &name)), ROW);
        let painter = ui.painter_at(rect);
        let is_cursor = i == self.cursor;
        if is_cursor {
            self.cursor_row_id = Some(resp.id);
        }

        let row_rect = rect.shrink2(vec2(4.0, 1.0));
        let marked = name != UP_NAME && self.selected.contains(&name);
        // The selection's bar, drawn after the cursor (see below).
        let mut selection_edge = None;
        if marked {
            // Adjacent selected rows form one band: a light tint, with a bar
            // along its left edge (drawn below, after the cursor), rounded only
            // at the run's ends. Where the run goes on, the band reaches past
            // this row, so the row's clip hides the seam between them.
            let is_marked = |j: usize| self.name_at(j).is_some_and(|n| self.selected.contains(n));
            let (prev, next) = (i > 0 && is_marked(i - 1), is_marked(i + 1));
            let mut block = row_rect;
            if prev {
                block.min.y = rect.top() - 2.0;
            }
            if next {
                block.max.y = rect.bottom() + 2.0;
            }
            let (top, bottom) = (if prev { 0.0 } else { 5.0 }, if next { 0.0 } else { 5.0 });
            let rounding = egui::epaint::CornerRadiusF32 { nw: top, ne: top, sw: bottom, se: bottom };
            // Lighter than the cursor's fill, which then stands out inside a run.
            painter.rect_filled(block, rounding, theme.accent.gamma_multiply(if theme.dark { 0.12 } else { 0.045 }));
            selection_edge = Some((block, top, bottom));
        }
        if is_cursor && active {
            // Fill plus an outline: the outline gives the 3:1 contrast a
            // keyboard focus indicator needs; the fill alone would not.
            let cursor_rect = row_rect.expand2(vec2(0.0, 1.0));
            painter.rect(cursor_rect, 5.0, theme.selection, Stroke::new(1.5_f32, theme.accent), egui::StrokeKind::Inside);
        } else if is_cursor {
            painter.rect_filled(row_rect, 5.0, theme.selection_inactive);
        } else if hover && resp.hovered() {
            painter.rect_filled(row_rect, 5.0, theme.hover);
        }
        // Dragging: the selection if this item is selected, else the item.
        if name != UP_NAME && !self.listing.path.is_empty() && resp.drag_started_by(PointerButton::Primary) {
            let items = if marked { self.targets() } else { vec![(name.clone(), is_dir)] };
            let payload = DragItems { uid: self.uid, plugin: self.plugin, dir: self.listing.path.clone(), items };
            egui::DragAndDrop::set_payload(ui.ctx(), payload);
        }
        // Something dragged over a folder it can go into: marked as the target.
        if let Some(d) = dragged(ui.ctx()) {
            let over = ui.input(|inp| inp.pointer.latest_pos()).is_some_and(|p| rect.contains(p) && ui.clip_rect().contains(p));
            if over && self.drop_folder(i).is_some_and(|dst| d.can_drop(self.plugin, &dst, &self.sep)) {
                self.drop_row = Some(i);
                painter.rect_filled(row_rect, 5.0, theme.accent.gamma_multiply(if theme.dark { 0.25 } else { 0.12 }));
                painter.rect_stroke(row_rect.shrink(1.0), 5.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
            }
        }
        // The selection's bar: a shape, so being selected is not shown by
        // colour only, and unlike the cursor's outline. Drawn over the cursor,
        // so a selected item under the cursor still shows it is selected.
        if let Some((block, top, bottom)) = selection_edge {
            // 4 px: clearly thicker than the cursor's 1.5 px outline it covers.
            // It reaches 1 px further out than that outline (and its
            // anti-aliased edge), with corners one larger so they stay
            // concentric with the cursor's 5 px ones. It is cut from a wider
            // rounded shape (a 4 px wide one could only be rounded by 2 px);
            // the cut starts well left of the bar, because clip rects snap to
            // whole pixels and must not trim its outer edge.
            let left = block.left() - 1.0;
            let shape = Rect::from_min_max(pos2(left, block.top()), pos2(left + 14.0, block.bottom()));
            let slice = Rect::from_min_max(pos2(left - 3.0, block.top() - 3.0), pos2(left + 5.0, block.bottom() + 3.0));
            let round = |r: f32| if r > 0.0 { r + 1.0 } else { 0.0 };
            ui.painter().with_clip_rect(slice.intersect(ui.clip_rect())).rect_filled(
                shape,
                egui::epaint::CornerRadiusF32 { nw: round(top), sw: round(bottom), ne: 0.0, se: 0.0 },
                theme.accent,
            );
        }

        let left = rect.left();
        let cy = rect.center().y;
        // Hidden and not-yet-confirmed rows are dimmed (still AA contrast);
        // hidden ones are also italic so the cue does not rely on colour.
        let dim = hidden || stale;
        // Selected: accent text, inside the outlined block drawn above.
        let text_color = if marked { theme.selected_text } else if dim { theme.muted } else { theme.text };
        let meta_color = if marked { theme.selected_text } else { theme.muted };
        let meta_font = FontId::proportional(12.5);

        for (c, cell) in layout.cells.iter().enumerate() {
            let (x0, x1) = (left + cell.x0, left + cell.x1);
            if cell.kind == ColumnType::Name {
                if is_dir {
                    folder_icon(&painter, pos2(x0 + 7.0, cy), theme.folder, theme.folder_edge);
                } else {
                    file_icon(&painter, pos2(x0 + 7.0, cy), theme.file_icon);
                }
                let text = cells.get(c).map_or(name.as_str(), String::as_str);
                let name_x = x0 + 22.0;
                let galley = layout_line_styled(ui, text, FontId::proportional(13.5), text_color, hidden, (x1 - name_x).max(10.0));
                painter.galley(pos2(name_x, cy - galley.size().y / 2.0), galley, text_color);
                continue;
            }
            let Some(text) = cells.get(c).filter(|t| !t.is_empty()) else { continue };
            let g = elide_end(ui, text, meta_font.clone(), meta_color, x1 - x0);
            let x = if cell.kind.right_aligned() { x1 - g.size().x } else { x0 };
            painter.galley(pos2(x, cy - g.size().y / 2.0), g, meta_color);
        }

        ui.ctx().accesskit_node_builder(resp.id, |b| {
            b.set_role(accesskit::Role::ListBoxOption);
            b.set_label(label);
            // The cursor is where the keyboard focus is; "selected" is the
            // multi-selection.
            b.set_selected(marked);
            b.set_position_in_set(i + 1);
            b.set_size_of_set(count);
            b.add_action(accesskit::Action::Click);
        });

        // A click that ended autoscroll, or the middle-click / release that
        // belongs to one, is not a row click.
        if self.swallow_click || self.autoscroll.is_some_and(|a| a.scrolling()) {
            return;
        }
        if resp.clicked() || resp.double_clicked() {
            let m = ui.input(|i| i.modifiers);
            if m.command {
                self.toggle_at(i); // Ctrl+click (".." can't be selected)
            } else if m.shift {
                self.extend_to(i); // Shift+click
            } else {
                self.cursor = i;
                self.anchor = None;
                self.pending_select = None;
            }
            actions.push(PanelAction::Focus);
        }
        if resp.double_clicked() {
            actions.push(PanelAction::Activate);
        }
        if resp.middle_clicked() && is_dir {
            self.cursor = i;
            self.pending_select = None;
            actions.push(PanelAction::Focus);
            actions.push(PanelAction::OpenInNewTab);
        }
    }
}

/// One laid-out column: which plugin column (or the built-in name column if
/// the plugin declares none), where, and how to treat it.
struct Cell {
    key: String,
    label: String,
    kind: ColumnType,
    /// Index into `Columns::defs` (None for the built-in name column).
    col: Option<usize>,
    sortable: bool,
    x0: f32,
    x1: f32,
}

/// Column x ranges, relative to the panel's left edge.
struct ColLayout {
    cells: Vec<Cell>,
    /// An Ext column is shown, so names are shown without their extension.
    show_ext: bool,
}

impl ColLayout {
    const PAD: f32 = 12.0;
    const GAP: f32 = 14.0;
    /// The name column never gets narrower than this; other columns are
    /// dropped (last declared first) to keep it.
    const NAME_MIN: f32 = 160.0;

    fn default_width(kind: ColumnType) -> f32 {
        match kind {
            ColumnType::Ext => 56.0,
            ColumnType::Size | ColumnType::Number => 72.0,
            ColumnType::DateTime => 118.0,
            ColumnType::Version => 96.0,
            ColumnType::Name | ColumnType::Text => 120.0,
        }
    }

    fn new(width: f32, columns: &Columns) -> Self {
        let defs = &columns.defs;
        let name_col = defs.iter().position(|c| c.kind == ColumnType::Name && c.visible);
        // Other visible columns, in declared order, with their widths.
        let mut others: Vec<(usize, f32)> = defs
            .iter()
            .enumerate()
            .filter(|(i, c)| c.visible && Some(*i) != name_col && c.kind != ColumnType::Name)
            .map(|(i, c)| (i, c.width.unwrap_or_else(|| Self::default_width(c.kind))))
            .collect();
        let needed = |others: &[(usize, f32)]| {
            2.0 * Self::PAD + Self::NAME_MIN + others.iter().map(|(_, w)| w + Self::GAP).sum::<f32>()
        };
        while !others.is_empty() && needed(&others) > width {
            others.pop();
        }
        let name_w = (width - needed(&others) + Self::NAME_MIN).max(60.0);

        // Lay out in declared order; the name column sits where the plugin put it
        // (first if the plugin declares no name column).
        let mut order: Vec<(Option<usize>, f32)> = others.iter().map(|&(i, w)| (Some(i), w)).collect();
        let name_pos = match name_col {
            Some(n) => order.iter().position(|(i, _)| i.is_some_and(|i| i > n)).unwrap_or(order.len()),
            None => 0,
        };
        order.insert(name_pos, (name_col, name_w));
        let mut x = Self::PAD;
        let mut cells = Vec::with_capacity(order.len());
        for (pos, (col, w)) in order.into_iter().enumerate() {
            let (key, label, kind, sortable) = match col {
                Some(i) if pos != name_pos => (defs[i].key.clone(), defs[i].label.clone(), defs[i].kind, defs[i].sortable),
                Some(i) => (defs[i].key.clone(), defs[i].label.clone(), ColumnType::Name, defs[i].sortable),
                None => ("name".to_owned(), "Name".to_owned(), ColumnType::Name, true),
            };
            cells.push(Cell { key, label, kind, col: if pos == name_pos { name_col } else { col }, sortable, x0: x, x1: x + w });
            x += w + Self::GAP;
        }
        let show_ext = cells.iter().any(|c| c.kind == ColumnType::Ext);
        ColLayout { cells, show_ext }
    }
}

/// The text of one cell, formatted by the column's type.
fn cell_text(cell: &Cell, row: &Row, columns: &Columns, show_ext: bool) -> String {
    let is_dir = row.entry.is_dir();
    match cell.kind {
        ColumnType::Name if show_ext => split_ext(&row.entry.name, is_dir).0.to_owned(),
        ColumnType::Name => row.entry.name.clone(),
        ColumnType::Ext => split_ext(&row.entry.name, is_dir).1.to_owned(),
        kind => cell.col.and_then(|c| columns.value(row, c)).map_or_else(String::new, |v| format_value(kind, v)),
    }
}

/// Plugins send raw values; the app formats them, the same for every plugin.
fn format_value(kind: ColumnType, v: &Value) -> String {
    match (kind, v) {
        (_, Value::Null) => String::new(),
        (ColumnType::Size, v) => v.as_i64().map(|b| fmt::size(b.max(0) as u64)).unwrap_or_default(),
        (ColumnType::DateTime, v) => fmt::time(v.as_i64()),
        (_, Value::Int(i)) => i.to_string(),
        (_, Value::Float(f)) => format!("{f}"),
        (_, Value::Text(t)) => t.clone(),
    }
}

fn layout_line(ui: &Ui, text: &str, font: FontId, color: Color32, max_width: f32) -> Arc<Galley> {
    layout_line_styled(ui, text, font, color, false, max_width)
}

fn layout_line_styled(ui: &Ui, text: &str, font: FontId, color: Color32, italics: bool, max_width: f32) -> Arc<Galley> {
    let format = TextFormat { font_id: font, color, italics, ..Default::default() };
    let mut job = LayoutJob::single_section(text.to_owned(), format);
    job.wrap = TextWrapping { max_width, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
    ui.fonts_mut(|f| f.layout_job(job))
}

/// What a screen reader says for a row, e.g.
/// "kernel32.dll, 812 KB, modified 2024-05-14 10:02, Version 10.0.22621.3958":
/// the full name, then every column that has a value (sizes and dates
/// without their label, as people say them).
fn accessible_label(row: &Row, columns: &Columns) -> String {
    let mut parts = vec![row.entry.name.clone()];
    if row.entry.is_dir() {
        parts.push("folder".to_owned());
    }
    if row.entry.hidden {
        parts.push("hidden".to_owned());
    }
    for (c, def) in columns.defs.iter().enumerate() {
        if def.kind.is_derived() {
            continue;
        }
        let Some(v) = columns.value(row, c) else { continue };
        let text = format_value(def.kind, v);
        if text.is_empty() {
            continue;
        }
        parts.push(match def.kind {
            ColumnType::Size => text,
            ColumnType::DateTime => format!("{} {text}", def.label.to_lowercase()),
            _ => format!("{} {text}", def.label),
        });
    }
    parts.join(", ")
}

fn ak_rect(r: Rect) -> accesskit::Rect {
    accesskit::Rect { x0: r.min.x.into(), y0: r.min.y.into(), x1: r.max.x.into(), y1: r.max.y.into() }
}

pub(crate) fn elide_end(ui: &Ui, text: &str, font: FontId, color: Color32, max_width: f32) -> Arc<Galley> {
    layout_line(ui, text, font, color, max_width)
}

/// Shortens a path from the left, by whole components: `…\dev\xcmd`.
pub(crate) fn elide_start(ui: &Ui, text: &str, font: FontId, color: Color32, max_width: f32, sep: &str) -> Arc<Galley> {
    let full = ui.fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font.clone(), color));
    if full.size().x <= max_width {
        return full;
    }
    let mut rest = text;
    while let Some(i) = rest.get(1..).and_then(|r| r.find(sep)).map(|i| i + 1) {
        rest = &rest[i..];
        let candidate = format!("…{rest}");
        let g = ui.fonts_mut(|f| f.layout_no_wrap(candidate, font.clone(), color));
        if g.size().x <= max_width {
            return g;
        }
    }
    layout_line(ui, text, font, color, max_width)
}

pub(crate) fn spinner(p: &Painter, c: Pos2, r: f32, color: Color32, time: f64) {
    const N: usize = 8;
    let base = (time * 1.4).fract() as f32 * std::f32::consts::TAU;
    for k in 0..N {
        let a = base + k as f32 * std::f32::consts::TAU / N as f32;
        let alpha = (k + 1) as f32 / N as f32;
        p.circle_filled(c + vec2(a.cos(), a.sin()) * r, 1.6, color.gamma_multiply(alpha));
    }
}

fn triangle(p: &Painter, c: Pos2, down: bool, color: Color32) {
    let (w, h) = (3.5, 2.5);
    let pts = if down {
        vec![c + vec2(-w, -h), c + vec2(w, -h), c + vec2(0.0, h)]
    } else {
        vec![c + vec2(-w, h), c + vec2(w, h), c + vec2(0.0, -h)]
    };
    p.add(Shape::convex_polygon(pts, color, Stroke::NONE));
}

pub fn folder_icon(p: &Painter, c: Pos2, color: Color32, edge: Option<Color32>) {
    let body = Rect::from_center_size(c + vec2(0.0, 1.0), vec2(14.0, 10.0));
    let tab = Rect::from_min_size(body.min - vec2(0.0, 2.0), vec2(6.0, 3.0));
    match edge {
        None => {
            p.rect_filled(tab, 1.0, color);
            p.rect_filled(body, 2.0, color);
        }
        Some(edge) => {
            let stroke = Stroke::new(1.0_f32, edge);
            p.rect(tab, 1.0, color, stroke, egui::StrokeKind::Middle);
            p.rect(body, 2.0, color, stroke, egui::StrokeKind::Middle);
            // Erase the body's top edge where the tab joins it, so the
            // outline traces one silhouette.
            let seam = Rect::from_min_max(
                pos2(tab.left() + 0.5, body.top() - 0.6),
                pos2(tab.right() - 0.5, body.top() + 0.6),
            );
            p.rect_filled(seam, 0.0, color);
        }
    }
}

pub fn file_icon(p: &Painter, c: Pos2, color: Color32) {
    let r = Rect::from_center_size(c, vec2(10.0, 13.0));
    p.rect_stroke(r, 2.0, Stroke::new(1.2_f32, color), egui::StrokeKind::Middle);
    p.hline(r.left() + 2.5..=r.right() - 2.5, r.top() + 4.5, Stroke::new(1.0_f32, color.gamma_multiply(0.7)));
    p.hline(r.left() + 2.5..=r.right() - 2.5, r.top() + 7.5, Stroke::new(1.0_f32, color.gamma_multiply(0.7)));
}

/// Rounding of the panel's corners.
const PANEL_ROUND: f32 = 8.0;

/// Points on a circular arc from `from` to `to` degrees (0 = right, 90 =
/// down, as on screen), for building outlines.
pub fn arc(center: Pos2, radius: f32, from: f32, to: f32) -> Vec<Pos2> {
    const STEPS: usize = 8;
    (0..=STEPS)
        .map(|k| {
            let a = (from + (to - from) * k as f32 / STEPS as f32).to_radians();
            center + vec2(a.cos(), a.sin()) * radius
        })
        .collect()
}

/// The panel's surface and border. `attached`: the current tab's left and
/// right edge, where the border stays open so the tab joins the panel; a
/// tab at the panel's left edge squares that corner.
fn outline(painter: &egui::Painter, outer: Rect, attached: Option<(f32, f32)>, fill: Color32, stroke: Stroke) {
    let r = PANEL_ROUND;
    let square = attached.is_some_and(|(x0, _)| x0 <= outer.left() + 0.5);
    let nw = if square { 0.0 } else { r };
    painter.rect_filled(outer, egui::epaint::CornerRadiusF32 { nw, ne: r, sw: r, se: r }, fill);
    // The stroke is drawn inside `outer` (egui centres strokes on the line),
    // so no part of it can be clipped by the surrounding area.
    border(painter, outer, attached, stroke);
}

/// The border of `outer` (stroked half its width inside), open under the
/// current tab (see `outline`).
fn border(painter: &egui::Painter, outer: Rect, attached: Option<(f32, f32)>, stroke: Stroke) {
    let r = PANEL_ROUND;
    let square = attached.is_some_and(|(x0, _)| x0 <= outer.left() + 0.5);
    let b = outer.shrink(stroke.width / 2.0);
    let Some((x0, x1)) = attached else {
        painter.rect_stroke(b, r, stroke, egui::StrokeKind::Middle);
        return;
    };
    // Clockwise from the tab's right edge round to its left edge.
    let mut points = vec![pos2((x1 - 0.5).min(b.right() - r), b.top())];
    points.extend(arc(pos2(b.right() - r, b.top() + r), r, 270.0, 360.0));
    points.extend(arc(pos2(b.right() - r, b.bottom() - r), r, 0.0, 90.0));
    points.extend(arc(pos2(b.left() + r, b.bottom() - r), r, 90.0, 180.0));
    if square {
        points.push(b.left_top());
    } else {
        points.extend(arc(pos2(b.left() + r, b.top() + r), r, 180.0, 270.0));
        points.push(pos2((x0 + 0.5).max(b.left() + r), b.top()));
    }
    painter.add(egui::Shape::line(points, stroke));
}

#[cfg(test)]
mod tests {
    use super::*;
    use xcmd_protocol::{ColumnDef, Entry, Kind};

    #[test]
    fn compact_rows_stay_aligned_when_scrolling_to_the_end() {
        let columns = Arc::new(Columns::new(vec![ColumnDef::new("name", "Name", ColumnType::Name)]));
        let mut listing = Listing::new(String::new(), None, Sort::default(), false, columns);
        listing.apply_items(
            (0..40)
                .map(|i| Entry {
                    name: format!("file{i:02}"),
                    kind: Kind::File,
                    hidden: false,
                    link: false,
                    values: Vec::new(),
                })
                .collect(),
        );
        listing.finish(None);
        listing.refresh_view();
        let mut panel = Panel::new(1, listing, "\\".to_owned());
        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 200.0))),
            ..Default::default()
        };

        let mut row_rects = None;
        let output = ctx.run_ui(input(), |ui| {
            panel.show(ui, 0, None, None, true, true, &Theme::light());
            let first = ctx.read_response(Id::unique(("xcmd-row", 0_usize, 1_u64, "file00"))).unwrap().rect;
            let second = ctx.read_response(Id::unique(("xcmd-row", 0_usize, 1_u64, "file01"))).unwrap().rect;
            row_rects = Some((first, second));
        });
        let (first, second) = row_rects.unwrap();
        assert_eq!(first.height(), 20.0);
        assert_eq!(second.top(), first.bottom());
        let outline = output.shapes.iter().find_map(|clipped| match &clipped.shape {
            Shape::Rect(rect) if rect.stroke.color == Theme::light().accent => Some(rect),
            _ => None,
        }).expect("cursor outline");
        assert_eq!(outline.rect, first.shrink2(vec2(4.0, 0.0)));
        assert_eq!(outline.fill, Theme::light().selection);
        assert_eq!(outline.stroke_kind, egui::StrokeKind::Inside);
        output.drop_without_applying_deltas();

        panel.move_cursor(Move::End);
        ctx.run_ui(input(), |ui| {
            panel.show(ui, 0, None, None, true, true, &Theme::light());
            let last = ctx.read_response(Id::unique(("xcmd-row", 0_usize, 1_u64, "file39"))).unwrap().rect;
            assert!(last.bottom() <= panel.last_rect.bottom() - FOOTER_H);
        })
        .drop_without_applying_deltas();
        assert!(panel.visible.contains(&39));
    }
}
