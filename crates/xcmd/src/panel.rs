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
use xcmd_core::columns::{can_hide, can_resize, MIN_WIDTH};
use xcmd_core::compare::{self, Content, Pair, Pairs, Side, State};
use xcmd_core::listing::{split_ext, Columns, Listing, LoadState, Row, Sort};
use xcmd_core::path;
use xcmd_core::edit::LineEdit;
use xcmd_core::search::{NameFilter, Query};
use xcmd_protocol::{ColumnType, Value};

use crate::crumbs::{self, Crumb, FolderMenu, PathEdit};
use crate::find_dlg::{FindResults, SearchSpec};
use crate::fmt;
use crate::palette::CommandId;
use crate::theme::Theme;

pub const ROW_H: f32 = 20.0;
const HEADER_H: f32 = 38.0;
const COLUMNS_H: f32 = 24.0;
const FOOTER_H: f32 = 26.0;
/// The message for a folder with nothing but hidden items.
const ONLY_HIDDEN: &str =
    if cfg!(target_os = "macos") { "Only hidden items (Cmd+Shift+. to show)" } else { "Only hidden items (Ctrl+H to show)" };
/// While a folder is loading, re-sort at most this often.
const REFRESH_EVERY: Duration = Duration::from_millis(100);
/// Clickable but never takes keyboard focus (keys are handled globally).
const CLICK: Sense = Sense::CLICK;
/// Rows can hold keyboard focus: the app keeps it on the cursor row so screen
/// readers announce the item under the cursor.
const ROW: Sense = Sense::CLICK.union(Sense::DRAG).union(Sense::FOCUSABLE);
pub const UP_NAME: &str = "..";
/// Compare mode: how much further right the columns start, for the markers
/// (the pair's state, then what comparing its contents found).
const GUTTER: f32 = 20.0;
/// The bar that scrolls the columns sideways, under the rows.
const H_BAR_H: f32 = 10.0;
/// How far ← / → scroll the columns.
const H_SCROLL_STEP: f32 = 60.0;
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
    /// A crumb of the path was clicked: show that folder (in `plugin`,
    /// which is another one for the folders above an archive), with the
    /// cursor on `select`.
    Crumb { plugin: usize, path: String, select: Option<String> },
    /// Ctrl+click or a middle click on a folder in the path (or in a
    /// separator's menu): it opens in a new tab, switched to with Shift.
    CrumbInNewTab { plugin: usize, path: String, switch: bool },
    /// The path edited in place: go there (resolved against the folder
    /// shown, if relative).
    OpenPath(String),
    /// Folder `dir` (in `plugin`)'s folders are needed: for the path
    /// being edited to suggest from, or the menu of a separator in it
    /// (see [`Panel::set_path_names`]).
    PathNames { plugin: usize, dir: String },
    /// The icon at the left of the path: open (or close) the drive menu,
    /// to show another place in this tab.
    Drives,
    /// Items dragged from a panel were dropped onto folder `dst` (this
    /// panel's folder, its parent, or a folder in it).
    Drop { dst: String, items: Arc<DragItems> },
    Activate,
    Command(CommandId),
    SystemContextMenu { name: String },
    /// Middle-click on a folder: open it in a new tab, in the background
    /// (like a browser), or switched to with Shift held.
    OpenInNewTab { switch: bool },
    /// Sort by the column with this key (again: reverse).
    Sort(String),
    /// Column `key` dragged to this width (`None`: back to the plugin's).
    ResizeColumn { key: String, width: Option<f32> },
    /// Show column `key` if hidden, hide it if shown.
    ToggleColumn(String),
    /// Column `key` dragged to just before column `before` (`None`: the end).
    MoveColumn { key: String, before: Option<String> },
    /// The plugin's own columns again.
    ResetColumns,
    /// Open the column settings (Settings, Panels).
    ColumnSettings,
    /// Show this column set (None: the plugin's default set).
    UseColumnSet(Option<String>),
    /// A click on the footer of a tab showing a search: change it (the
    /// Find files dialog).
    ChangeSearch,
    /// Search again, for a search whose items are no longer kept.
    SearchAgain,
    /// Start the tab's plugin again, which failed.
    RestartPlugin,
    /// The folder's error was copied (to say so).
    ErrorCopied,
}

/// Compare mode (Shift+F2): this tab is one side of the comparison, and
/// lists the pairs (both panels list the same ones, row for row).
pub struct CompareView {
    pub side: Side,
    pub pairs: Arc<Pairs>,
}

/// A place in a tab's history (Alt+← / Alt+→): a folder of a plugin, with
/// the item the cursor was on, or a search of it (`search`).
#[derive(Clone)]
pub struct Visit {
    pub plugin: usize,
    pub path: String,
    pub select: Option<String>,
    pub search: Option<Arc<SearchSpec>>,
}

impl Visit {
    /// The same place: the same folder, or the same search.
    pub fn same(&self, other: &Visit) -> bool {
        self.plugin == other.plugin && self.path == other.path && self.search.as_ref().map(|s| s.id) == other.search.as_ref().map(|s| s.id)
    }
}

/// What the column header's menu offers about column sets (the app fills
/// it in each frame).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColumnSetMenu {
    /// The plugin's named column sets, as menus list them.
    pub names: Vec<String>,
    /// The one the tab shows (None: the default set).
    pub shown: Option<String>,
}

/// How far from a row that went another is looked for, to hold on to.
const ROWS_AROUND: usize = 500;

/// A press on the column header that is being dragged.
enum ColDrag {
    /// On the gap beside column `key`: resizes it. `grow` is +1 when the
    /// column gets wider as the pointer moves right, -1 the other way.
    /// `from_set`: its width setting before (None: the plugin's), which
    /// Esc puts back.
    Resize { key: String, from_w: f32, from_set: Option<f32>, from_x: f32, max_w: f32, grow: f32 },
    /// On header `key`, grabbed `grab_dx` right of its left edge: moves it
    /// once dragged far enough (else it is a click).
    Move { key: String, from_x: f32, grab_dx: f32, moving: bool },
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
    pub fn can_drop(&self, plugin: usize, dst: &str, sep: &str, local_paths: bool) -> bool {
        plugin == self.plugin
            && (!dst.is_empty() || !local_paths)
            && dst != self.dir
            && !self.items.iter().any(|(n, d)| {
                let item = if self.dir.is_empty() && !local_paths { format!("{sep}{n}") } else { path::join(&self.dir, n, sep) };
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

#[derive(Clone, Copy, Debug, PartialEq)]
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

/// The search box, over the footer while open: what was typed, and in
/// Search mode the rows it matches. In Filter mode its text is the filter.
pub struct QuickSearch {
    pub edit: LineEdit,
    /// Filter mode: the list shows only what matches.
    pub filtering: bool,
    /// The regular expression isn't valid (yet): nothing is searched.
    invalid: bool,
    /// UI rows that match, ascending (Search mode).
    matches: Vec<usize>,
}

/// Keys that move the caret or delete in the search box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditKey {
    Left,
    Right,
    WordLeft,
    WordRight,
    Home,
    End,
    Delete,
    /// Ctrl+Backspace / Ctrl+Del: a word.
    DeleteWordLeft,
    DeleteWordRight,
}

/// Applies an editing key (`select`: Shift held); true if the text changed.
fn edit_key(e: &mut LineEdit, k: EditKey, select: bool) -> bool {
    match k {
        EditKey::Left => e.left(select),
        EditKey::Right => e.right(select),
        EditKey::WordLeft => e.word_left(select),
        EditKey::WordRight => e.word_right(select),
        EditKey::Home => e.home(select),
        EditKey::End => e.end(select),
        EditKey::Delete => return e.delete(),
        EditKey::DeleteWordLeft => return e.delete_word_left(),
        EditKey::DeleteWordRight => return e.delete_word_right(),
    }
    false
}

/// One tab: a folder view with its own cursor, sort order and scroll
/// position. Each side of the window holds one or more of these.
pub struct Panel {
    /// Stable id; plugin requests are routed back to the tab by it.
    pub uid: u64,
    /// Restored at start-up but not shown yet: read the folder on first view.
    pub needs_load: bool,
    /// What its folder was drawn as when the tab was saved, until it goes
    /// elsewhere: known before the folder, or its plugin, is.
    pub(crate) saved_icon: Option<crate::drives::PlaceIcon>,
    /// A folder entered (not read again) whose layout isn't known yet: if
    /// its `location` names an ordered one, it is shown as listed.
    pub entering: bool,
    /// Its plugin failed or is turned off and can be started: the list
    /// offers this button under its error ("Restart the plugin", "Enable
    /// the plugin"); the app sets it before each frame.
    pub restartable: Option<&'static str>,
    /// Index of the plugin providing this panel's content.
    pub plugin: usize,
    /// Persistent plugin identifier, including when that plugin is unavailable.
    pub plugin_key: String,
    root_name: String,
    /// How its plugin draws the items of a folder of each layout (by key),
    /// and of its top level (see `item_icon` in the protocol).
    layout_icons: Vec<(String, String)>,
    root_item_icon: Option<String>,
    /// At its plugin's top level: its places (path, name) and what each is
    /// drawn as, as in the drive menu; the app sets it before each frame.
    pub(crate) place_icons: Vec<(String, String, crate::drives::PlaceIcon)>,
    /// What the folder shown is drawn as, before its path, and what the
    /// folders in it are; the app sets them before each frame.
    pub(crate) location_icon: crate::drives::PlaceIcon,
    pub(crate) folders_icon: crate::drives::PlaceIcon,
    /// Widths that fit their values, of text columns given none (column
    /// index, width), and for which listing and columns they were measured.
    fits: Option<(FitKey, Vec<(usize, f32)>)>,
    local_paths: bool,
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
    /// How far the columns are scrolled sideways (when they are wider than
    /// the panel), and how far they can be (as of the last frame).
    h_offset: f32,
    h_max: f32,
    file_font: FontId,
    row_height: f32,
    last_refresh: Instant,
    /// Folders (and searches) shown before / after this one (Alt+← /
    /// Alt+→), with the item the cursor was on; the nearest last.
    pub back: Vec<Visit>,
    pub forward: Vec<Visit>,
    /// The next navigation moves through the history: not recorded in it.
    pub history_nav: bool,
    /// The current provider is mounted inside a file in another provider.
    pub mounted: bool,
    /// Archive name and its display path in the containing provider.
    pub mount_name: Option<String>,
    pub mount_path: Option<String>,
    /// The crumbs of the folders above the archive it shows (the app sets
    /// them with the mount); empty if not mounted.
    pub outer_crumbs: Vec<Crumb>,
    /// The path is being edited, in place of its crumbs.
    pub path_edit: Option<PathEdit>,
    /// The menu of a folder's folders open from the path.
    pub folder_menu: Option<FolderMenu>,
    /// A menu of the path's is open (a separator's, the `…`, a right-click
    /// one): the keyboard is its, not the list's.
    pub path_menu_open: bool,
    /// A click on a folder in the path, waiting out the double-click time:
    /// the crumb, when it was, where to go. A second click edits instead.
    crumb_click: Option<(usize, f64, PanelAction)>,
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
    /// Its surface and border are drawn by the app, joined to the quick
    /// view's beside it (see `joined_outline`).
    pub(crate) joined: bool,
    /// Its drive menu is open from the path's icon: the icon is drawn
    /// pressed.
    pub(crate) drives_open: bool,
    /// Where the path's icon is: the drive menu hangs from it.
    pub(crate) drives_button: Rect,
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
    /// The search box, while open.
    pub search: Option<QuickSearch>,
    /// The filter's text, while there is one: it stays when the box closes,
    /// and goes when the tab goes to another folder.
    pub filter: Option<String>,
    /// A column header (or the gap beside one) is being dragged.
    col_drag: Option<ColDrag>,
    /// The named column set the tab shows (None: its plugin's default
    /// set). Kept when the tab goes to a plugin without a set by that name,
    /// which then shows its default set.
    pub column_set: Option<String>,
    /// The column sets the header's menu offers.
    pub column_sets: ColumnSetMenu,
    /// The user's own commands the context menus offer.
    pub own_menu: OwnMenu,
    /// Changes when a header starts or stops being moved: the other
    /// headers' slides start afresh.
    col_gen: u64,
    /// The list shows what a search found below `listing.path`, instead of
    /// the folder's items. Going to a folder (this one too) ends it.
    pub results: Option<FindResults>,
    /// Its search ended since the app last looked (it may offer a plugin
    /// for the archives the search skipped).
    pub search_ended: bool,
    /// The next navigation shows this search (from the history), not the
    /// folder's items.
    pub next_search: Option<Arc<SearchSpec>>,
    /// In compare mode: its side, and the rows both panels list.
    pub compare: Option<CompareView>,
    /// Scroll the list to this offset in the next frame (compare mode
    /// keeps both lists at the same place).
    force_scroll: Option<f32>,
}

impl Panel {
    pub fn new(uid: u64, listing: Listing, sep: String) -> Self {
        Panel {
            uid,
            needs_load: false,
            saved_icon: None,
            entering: false,
            plugin: 0,
            plugin_key: crate::settings::LOCAL_KEY.into(),
            root_name: "Drives".into(),
            layout_icons: Vec::new(),
            root_item_icon: None,
            place_icons: Vec::new(),
            location_icon: crate::drives::PlaceIcon::Folder,
            folders_icon: crate::drives::PlaceIcon::Folder,
            fits: None,
            local_paths: true,
            listing,
            sep,
            sort: Sort::default(),
            cursor: 0,
            pending_select: None,
            list_req: None,
            restartable: None,
            details_requested: HashSet::new(),
            details_paused: false,
            visible: 0..0,
            cursor_row_id: None,
            scroll_to_cursor: false,
            scroll_offset: 0.0,
            viewport_h: 0.0,
            h_offset: 0.0,
            h_max: 0.0,
            file_font: FontId::proportional(crate::fonts::DEFAULT_FILE_SIZE),
            row_height: ROW_H,
            last_refresh: Instant::now(),
            back: Vec::new(),
            forward: Vec::new(),
            history_nav: false,
            mounted: false,
            mount_name: None,
            mount_path: None,
            outer_crumbs: Vec::new(),
            path_edit: None,
            folder_menu: None,
            path_menu_open: false,
            crumb_click: None,
            autoscroll: None,
            swallow_click: false,
            drop_row: None,
            last_rect: Rect::NOTHING,
            attached: None,
            joined: false,
            drives_open: false,
            drives_button: Rect::NOTHING,
            external_drop: false,
            drop_target: false,
            tab_target: false,
            selected: HashSet::new(),
            anchor: None,
            search: None,
            filter: None,
            col_drag: None,
            col_gen: 0,
            column_set: None,
            column_sets: ColumnSetMenu::default(),
            own_menu: OwnMenu::default(),
            results: None,
            search_ended: false,
            next_search: None,
            compare: None,
            force_scroll: None,
        }
    }

    /// Replaces the listing (navigation) and positions the cursor. The
    /// selection is kept only when it is the same folder again (refresh).
    /// The filter goes too when it is another folder; the same folder read
    /// again keeps it.
    pub fn reset(&mut self, mut listing: Listing, select: Option<String>) {
        if listing.path != self.listing.path {
            self.selected.clear();
            self.search = None;
            self.filter = None;
        }
        listing.set_filter(self.compiled_filter());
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
            || (self.mounted && self.listing.path == self.sep)
    }

    /// Compare mode lists ".." at the compared folders too: going up there
    /// ends compare mode.
    fn up_offset(&self) -> usize {
        if self.compare.is_some() { 1 } else { usize::from(self.has_up()) }
    }

    pub fn ui_len(&self) -> usize {
        match &self.compare {
            Some(c) => c.pairs.len() + 1,
            None => self.listing.len() + self.up_offset(),
        }
    }

    /// The item at UI row `i`. In compare mode, None also for a row whose
    /// item is only on the other side (a blank row here).
    pub fn item(&self, i: usize) -> Option<Item<'_>> {
        let up = self.up_offset();
        if i < up {
            return Some(Item::Up);
        }
        match &self.compare {
            Some(c) => c.pairs.get(i - up)?.on(c.side).and_then(|v| self.listing.get(v)).map(Item::Row),
            None => self.listing.get(i - up).map(Item::Row),
        }
    }

    /// Compare mode: the pair at UI row `i` (not "..").
    pub fn pair_at(&self, i: usize) -> Option<&Pair> {
        self.compare.as_ref()?.pairs.get(i.checked_sub(1)?)
    }

    /// The UI row of the item at view position `pos`.
    fn ui_row(&self, pos: usize) -> Option<usize> {
        match &self.compare {
            Some(c) => c.pairs.pair_of(c.side, pos).map(|p| p + 1),
            None => Some(pos + self.up_offset()),
        }
    }

    /// Compare mode puts the cursor of both panels on the same row.
    pub fn set_cursor_row(&mut self, i: usize) {
        let i = i.min(self.ui_len().saturating_sub(1));
        if i != self.cursor {
            self.cursor = i;
            self.anchor = None;
            self.pending_select = None;
            self.scroll_to_cursor = true;
        }
    }

    pub fn row_height(&self) -> f32 {
        self.row_height
    }

    /// Where the list is scrolled to.
    pub fn scroll_offset(&self) -> f32 {
        self.scroll_offset
    }

    /// Scrolls the list to `offset` in the next frame.
    pub fn scroll_to(&mut self, offset: f32) {
        self.force_scroll = Some(offset);
        self.scroll_offset = offset;
    }

    /// Shows only the items `text` lets through (None: all), as the filter
    /// box would; compare mode filters both panels the same way.
    pub fn set_filter_text(&mut self, text: Option<String>) {
        if self.filter != text {
            self.filter = text;
            self.apply_filter();
        }
    }

    pub fn cursor_name(&self) -> Option<String> {
        match self.item(self.cursor)? {
            Item::Up => Some(UP_NAME.to_owned()),
            Item::Row(r) => Some(r.entry.name.clone()),
        }
    }

    pub(crate) fn select_name(&mut self, name: &str) -> bool {
        let pos = if name == UP_NAME && self.up_offset() > 0 {
            Some(0)
        } else {
            self.listing.position_of(name).and_then(|p| self.ui_row(p))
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
    /// The read of its folder ended (`parent` as the plugin said): the
    /// items not read again go, and the cursor stays on its item when that
    /// is still there (else at its place).
    pub fn finish_listing(&mut self, parent: Option<String>) {
        let keep = if self.pending_select.is_none() && self.compare.is_none() { self.cursor_name() } else { None };
        self.listing.finish(parent);
        if let Some(name) = keep {
            self.select_name(&name);
        }
    }

    /// The folder was read again beside the list: `items` are all it holds
    /// now. The cursor's row stays where it is on the screen (if it is in
    /// view, else the first row in view does), and everything goes around
    /// it. False if nothing changed.
    pub fn replace_items(&mut self, items: Vec<xcmd_protocol::Entry>) -> bool {
        // Compare mode's rows are the pairs: the app keeps them in place.
        if self.compare.is_some() {
            if !self.listing.replace_items(items) {
                return false;
            }
            self.details_requested.clear();
            self.refresh();
            return true;
        }
        let name_at = |i: usize| match self.item(i) {
            Some(Item::Up) => Some(UP_NAME.to_owned()),
            Some(Item::Row(r)) => Some(r.entry.name.clone()),
            None => None,
        };
        // Rows that may still be there after: the cursor's, else those
        // below it, else those above (the nearest first).
        let around = |i: usize| (i..self.ui_len()).take(ROWS_AROUND).chain((0..i).rev().take(ROWS_AROUND)).filter_map(|i| Some((i, name_at(i)?))).collect::<Vec<_>>();
        let cursor = around(self.cursor);
        let fixed = if self.visible.contains(&self.cursor) || self.visible.is_empty() { cursor.clone() } else { around(self.visible.start) };
        let (scroll, scrolls) = (self.scroll_offset, self.scroll_to_cursor);
        if !self.listing.replace_items(items) {
            return false;
        }
        self.details_requested.clear();
        self.anchor = None;
        self.refresh();
        let row_of = |p: &Panel, name: &str| if name == UP_NAME { Some(0) } else { p.listing.position_of(name).and_then(|at| p.ui_row(at)) };
        if self.pending_select.is_none() {
            // Its item gone: on the one that took its place.
            if let Some(row) = cursor.iter().find_map(|(_, name)| row_of(self, name)) {
                self.cursor = row;
            }
        }
        // Not scrolled to the cursor by this, but by as much as the rows moved.
        self.scroll_to_cursor = scrolls;
        if let Some((from, to)) = fixed.iter().find_map(|(from, name)| Some((*from, row_of(self, name)?))) {
            if from != to {
                self.scroll_to((scroll + (to as f32 - from as f32) * self.row_height).max(0.0));
            }
        }
        true
    }

    pub fn refresh(&mut self) {
        // In compare mode the rows are the pairs, made again from the new
        // view by the app, which also keeps the cursor on its pair.
        let comparing = self.compare.is_some();
        let keep = if self.pending_select.is_none() && !comparing { self.cursor_name() } else { None };
        self.listing.refresh_view();
        self.last_refresh = Instant::now();
        if let (false, Some(name)) = (comparing, self.pending_select.clone()) {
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
        // What the filter hides is never acted on: it can't stay selected.
        if self.listing.filter().is_some() {
            let listing = &self.listing;
            self.selected.retain(|n| listing.row_by_name(n).is_none_or(|r| listing.filter_accepts(r)));
        }
        // Items keep arriving while the folder is read: the search may
        // find its first match now.
        if self.search.as_ref().is_some_and(|s| !s.filtering) {
            self.update_search();
        }
    }

    // ------------------------------------------------- search and filter --

    /// Opens the box in Search mode with the first text typed. With a
    /// filter on, it searches among the items the filter shows.
    pub fn start_search(&mut self, text: &str) {
        self.search = Some(QuickSearch { edit: LineEdit::default(), invalid: false, matches: Vec::new(), filtering: false });
        self.type_text(text);
    }

    /// Ctrl+F in the list: opens the box in Filter mode, with the filter's
    /// text to change.
    pub fn open_filter(&mut self) {
        let edit = LineEdit::new(self.filter.as_deref().unwrap_or(""));
        self.search = Some(QuickSearch { edit, invalid: false, matches: Vec::new(), filtering: true });
        self.after_edit();
    }

    /// Is the box open in Filter mode?
    pub fn filtering(&self) -> bool {
        self.search.as_ref().is_some_and(|s| s.filtering)
    }

    /// Search becomes Filter, with the same text, or Filter becomes Search
    /// and the filter goes: a click on the box's label; in the box, Ctrl+F
    /// to filter and Ctrl+S to search.
    pub fn toggle_filter_mode(&mut self) {
        let Some(s) = &mut self.search else { return };
        s.filtering = !s.filtering;
        if !s.filtering {
            self.filter = None;
            self.apply_filter();
        }
        self.after_edit();
    }

    /// The text changed (or the mode): search again, or filter again.
    fn after_edit(&mut self) {
        let Some(s) = &mut self.search else { return };
        if s.filtering {
            let text = s.edit.text().to_owned();
            s.invalid = NameFilter::error(&text).is_some();
            self.filter = (!text.is_empty()).then_some(text);
            self.apply_filter();
        } else {
            self.update_search();
        }
    }

    /// Edits the box's text. `f` returns its result and whether the text
    /// changed; if it did, the search (or filter) runs again. None if the
    /// box isn't open.
    fn edit_box<R>(&mut self, f: impl FnOnce(&mut LineEdit) -> (R, bool)) -> Option<R> {
        let s = self.search.as_mut()?;
        let (result, changed) = f(&mut s.edit);
        if changed {
            self.after_edit();
        }
        Some(result)
    }

    /// Text typed (or pasted) into the box.
    pub fn type_text(&mut self, text: &str) {
        self.edit_box(|e| {
            e.insert(text);
            ((), true)
        });
    }

    /// Deletes the selection or the character before the caret. An empty
    /// box stays open: closing it would let the next Backspace go up a
    /// folder.
    pub fn box_backspace(&mut self) {
        self.edit_box(|e| ((), e.backspace()));
    }

    /// ← → Home End Del…, with Shift (`select`) selecting.
    pub fn box_key(&mut self, k: EditKey, select: bool) {
        self.edit_box(|e| ((), edit_key(e, k, select)));
    }

    pub fn box_select_all(&mut self) {
        self.edit_box(|e| {
            e.select_all();
            ((), false)
        });
    }

    /// The selected text, for Ctrl+C.
    pub fn box_copy(&mut self) -> Option<String> {
        self.edit_box(|e| (e.selected_text().map(str::to_owned), false)).flatten()
    }

    /// Removes the selected text and returns it, for Ctrl+X.
    pub fn box_cut(&mut self) -> Option<String> {
        self.edit_box(|e| {
            let cut = e.cut();
            let changed = cut.is_some();
            (cut, changed)
        })
        .flatten()
    }

    /// Closes the box. A filter stays on (the footer shows it).
    pub fn close_search(&mut self) {
        self.search = None;
    }

    /// ↓ / ↑ while searching: the next (previous) match, wrapping around.
    pub fn search_step(&mut self, forward: bool) {
        let Some(s) = &self.search else { return };
        let next = if forward {
            s.matches.iter().find(|&&m| m > self.cursor).or(s.matches.first())
        } else {
            s.matches.iter().rev().find(|&&m| m < self.cursor).or(s.matches.last())
        };
        if let Some(&m) = next {
            self.put_cursor(m);
        }
    }

    /// Finds the matches again (Search mode). The cursor stays where it is
    /// if that still matches, else it goes to the first match.
    fn update_search(&mut self) {
        let Some(s) = &mut self.search else { return };
        // Text starting with `/` is a regular expression. A pattern matches
        // the start of a name too, as it is typed.
        let query = Query::parse(s.edit.text()).map(|q| q.map(Query::typing));
        s.invalid = query.is_err();
        let Some(query) = query.unwrap_or(None) else {
            // Nothing typed (all of it deleted), or a regular expression
            // that isn't valid yet: nothing matches, nothing moves.
            s.matches.clear();
            return;
        };
        let up = self.up_offset();
        // Compare mode: the names on either side.
        let matches: Vec<usize> = match &self.compare {
            Some(c) => query.find(c.pairs.items.iter().map(|p| (p.name.as_str(), p.is_dir))).into_iter().map(|p| p + 1).collect(),
            None => {
                let items = (0..self.listing.len()).filter_map(|i| self.listing.get(i)).map(|r| (r.entry.name.as_str(), r.entry.is_dir()));
                query.find(items).into_iter().map(|p| p + up).collect()
            }
        };
        if !matches.is_empty() && !matches.contains(&self.cursor) {
            // A regular expression finds the next match after the cursor,
            // as in `less`; plain text the first one.
            let next = if query.is_regex() { matches.iter().copied().find(|&m| m > self.cursor) } else { None };
            self.put_cursor(next.unwrap_or(matches[0]));
        }
        if let Some(s) = &mut self.search {
            s.matches = matches;
        }
    }

    fn put_cursor(&mut self, i: usize) {
        self.cursor = i;
        self.anchor = None;
        self.pending_select = None;
        self.scroll_to_cursor = true;
    }

    fn compiled_filter(&self) -> Option<NameFilter> {
        self.filter.as_deref().and_then(NameFilter::parse)
    }

    /// Removes the filter (and closes the box if it is filtering).
    pub fn clear_filter(&mut self) {
        if self.filtering() {
            self.search = None;
        }
        if self.filter.take().is_some() {
            self.apply_filter();
        }
    }

    /// Shows what the filter lets through now. The cursor stays on its item
    /// if that is still shown, else it goes to the first item.
    fn apply_filter(&mut self) {
        let keep = self.cursor_name();
        self.listing.set_filter(self.compiled_filter());
        self.refresh();
        let still_there = keep.is_some_and(|n| self.cursor_name().as_deref() == Some(n.as_str()));
        if !still_there {
            let first = self.up_offset().min(self.ui_len().saturating_sub(1));
            self.put_cursor(first);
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
    /// Insert also moves down. Returns the item if it is now selected.
    pub fn toggle_at_cursor(&mut self, advance: bool) -> Option<String> {
        self.anchor = None;
        let mut now = None;
        if let Some(name) = self.name_at(self.cursor).map(str::to_owned) {
            if !self.selected.remove(&name) {
                self.selected.insert(name.clone());
                now = Some(name);
            }
        }
        if advance {
            self.move_cursor(Move::Down);
        }
        now
    }

    /// Whether `name` is a folder of this listing.
    pub fn is_folder(&self, name: &str) -> bool {
        self.listing.row_by_name(name).is_some_and(|r| r.entry.is_dir())
    }

    /// The folders whose sizes to add up: the selected ones, or else every
    /// folder shown.
    pub fn folders_to_size(&self) -> Vec<String> {
        let picked = |r: &&Row| r.entry.is_dir() && (self.selected.is_empty() || self.selected.contains(&r.entry.name));
        (0..self.listing.len()).filter_map(|i| self.listing.get(i)).filter(picked).map(|r| r.entry.name.clone()).collect()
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

    /// The folder a drop onto row `i` goes to (None if it isn't a folder).
    fn drop_folder(&self, i: usize) -> Option<String> {
        match self.item(i)? {
            Item::Up => self.listing.parent.clone().filter(|p| !p.is_empty() || !self.local_paths),
            Item::Row(r) if r.entry.is_dir() && !self.is_drives() => {
                Some(self.child_path(&r.entry.name))
            }
            Item::Row(_) => None,
        }
    }

    /// What a command acts on: the selected items in list order, or else
    /// the item under the cursor. Each with whether it's a folder.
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

    /// Folders, files and bytes selected (as the footer shows them);
    /// folders count with their sizes, where added up.
    fn selection_stats(&self) -> SelectionStats {
        let columns = self.listing.columns();
        let size_col = columns.of_type(ColumnType::Size);
        let mut st = SelectionStats::default();
        for name in &self.selected {
            if let Some(r) = self.listing.row_by_name(name) {
                if r.entry.is_dir() {
                    st.dirs += 1;
                } else {
                    st.files += 1;
                }
                if let Some(v) = size_col.and_then(|c| columns.value(r, c)) {
                    st.bytes += v.as_i64().unwrap_or(0).max(0) as u64;
                    if r.entry.is_dir() {
                        st.sized_dirs = true;
                    }
                }
                if r.folder_size.as_ref().is_some_and(|f| f.cached.is_some()) {
                    st.approx = true;
                }
            }
        }
        st
    }

    /// Applies pending changes, throttled while loading or while lazy values
    /// of the sort column keep arriving. Returns when the next refresh is
    /// due, if one is waiting.
    pub fn tick(&mut self) -> Option<Duration> {
        let find = self.poll_find();
        match (find, self.tick_listing()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Takes what the search found since the last frame into the list.
    fn poll_find(&mut self) -> Option<Duration> {
        let r = self.results.as_mut()?;
        let (items, finished) = r.poll();
        // Asked now: the search is the panel's, which finishing borrows.
        let every = r.poll_every();
        if !items.is_empty() {
            self.listing.apply_items(items);
        }
        if finished {
            self.finish_listing(None);
            self.search_ended = true;
        }
        every
    }

    fn tick_listing(&mut self) -> Option<Duration> {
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

    /// ← / →: scrolls the columns sideways (`dir` -1 or 1), when they are
    /// wider than the panel.
    pub fn scroll_columns(&mut self, dir: f32) {
        self.h_offset = (self.h_offset + dir * H_SCROLL_STEP).clamp(0.0, self.h_max);
    }

    fn move_cursor_keep_anchor(&mut self, m: Move) {
        let n = self.ui_len();
        if n == 0 {
            return;
        }
        let page = ((self.viewport_h / self.row_height) as usize).saturating_sub(1).max(1);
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

    pub fn set_plugin_info(&mut self, info: &xcmd_protocol::PluginInfo) {
        self.root_name = root_name(info);
        self.layout_icons = info.layouts.iter().filter_map(|l| Some((l.key.clone(), l.icon.clone()?))).collect();
        self.root_item_icon = info.root_item_icon.clone();
        self.local_paths = info.local;
    }

    /// How the items here are drawn, if its plugin says (a database's
    /// tables, a table's columns).
    fn object_icon(&self) -> Option<ObjectIcon> {
        let name = if self.listing.path.is_empty() {
            self.root_item_icon.as_deref()
        } else {
            let layout = self.listing.layout.as_deref()?;
            self.layout_icons.iter().find(|(k, _)| k == layout).map(|(_, i)| i.as_str())
        };
        name.and_then(ObjectIcon::from_name)
    }

    /// What item `name` of the plugin's top level is drawn as, as in the
    /// drive menu; None elsewhere, and for places it hasn't told of.
    fn place_icon(&self, name: &str) -> Option<crate::drives::PlaceIcon> {
        if !self.listing.path.is_empty() || self.in_search() {
            return None;
        }
        let path = self.child_path(name);
        self.place_icons.iter().find(|(p, n, _)| *p == path || n == name).map(|(_, _, icon)| *icon)
            // A drive not told of yet is a drive.
            .or_else(|| self.is_drives().then_some(crate::drives::PlaceIcon::Drive))
    }

    /// Widths of text columns the plugin and the user gave none: as wide
    /// as their longest value (of the first 5,000 rows) and their name,
    /// within 40–320 points. Measured again when the rows or columns change.
    fn column_fits(&mut self, ui: &Ui, columns: &Arc<Columns>) -> Vec<(usize, f32)> {
        let key = (self.listing.generation(), Arc::as_ptr(columns) as usize);
        if let Some((k, fits)) = &self.fits {
            if *k == key {
                return fits.clone();
            }
        }
        let measure = |text: &str, font: &FontId| ui.fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE).size().x);
        let mut fits = Vec::new();
        for (i, def) in columns.defs.iter().enumerate() {
            if def.kind != ColumnType::Text || def.width.is_some() || !def.visible {
                continue;
            }
            let mut longest = String::new();
            let mut chars = 0;
            for r in 0..self.listing.len().min(5000) {
                let Some(row) = self.listing.get(r) else { break };
                if let Some(v) = columns.value(row, i) {
                    let text = format_value(def.kind, v);
                    let n = text.chars().count();
                    if n > chars {
                        chars = n;
                        longest = text;
                    }
                }
            }
            // Its name in the header, with room for the sort arrow.
            let label = measure(&def.label, &FontId::proportional(12.0)) + 16.0;
            let value = if longest.is_empty() { 0.0 } else { measure(&longest, &self.file_font) + 4.0 };
            fits.push((i, label.max(value).ceil().clamp(40.0, 320.0)));
        }
        self.fits = Some((key, fits.clone()));
        fits
    }

    /// It shows a plugin's top level (SFTP's saved connections, S3's
    /// profiles): entries of the plugin's list, not folders. (A local
    /// plugin's is its drives; an archive's top is `/`.)
    pub fn is_plugin_list(&self) -> bool {
        !self.local_paths && self.listing.path.is_empty()
    }

    pub fn is_drives(&self) -> bool {
        self.local_paths && self.listing.path.is_empty()
    }

    pub fn can_accept_drop(&self, items: &DragItems) -> bool {
        items.can_drop(self.plugin, &self.listing.path, &self.sep, self.local_paths)
    }

    pub fn child_path(&self, name: &str) -> String {
        if self.listing.path.is_empty() && !self.local_paths {
            format!("{}{name}", self.sep)
        } else {
            path::join(&self.listing.path, name, &self.sep)
        }
    }

    /// The tab's list shows what a search found (Find files), not a
    /// folder's items.
    pub fn in_search(&self) -> bool {
        self.results.is_some()
    }

    /// Showing a search: the folder searched.
    pub fn search_root(&self) -> Option<String> {
        self.results.as_ref().map(|r| r.spec.root.clone())
    }

    /// Where the tab is, for its history: its folder, or its search.
    pub fn visit(&self) -> Visit {
        Visit {
            plugin: self.plugin,
            path: self.listing.path.clone(),
            select: self.cursor_name(),
            search: self.results.as_ref().map(|r| r.spec.clone()),
        }
    }

    /// Short name for the tab: the folder's own name.
    /// (Showing a search: the folder searched, as with a filter on; the
    /// tab's funnel says it shows only some items.)
    pub fn tab_label(&self) -> String {
        let p = &self.listing.path;
        if p == &self.sep {
            if let Some(name) = &self.mount_name {
                return name.clone();
            }
        }
        if p.is_empty() {
            return self.root_name.clone();
        }
        let name = path::file_name(p, &self.sep);
        if name.is_empty() {
            p.clone()
        } else {
            name
        }
    }

    pub fn display_path(&self) -> String {
        if let Some(mount) = &self.mount_path {
            format!("{mount}:{}", self.listing.path)
        } else if self.listing.path.is_empty() {
            self.root_name.clone()
        } else {
            self.listing.path.clone()
        }
    }

    /// The path in the header, as crumbs: the top first, this folder last.
    pub fn crumbs(&self) -> Vec<Crumb> {
        let mount = self.mounted.then(|| (self.mount_name.as_deref().unwrap_or_default(), self.mount_path.as_deref().unwrap_or_default()));
        let mut all = self.outer_crumbs.clone();
        all.extend(crumbs::crumbs(&crumbs::Level {
            plugin: self.plugin,
            path: &self.listing.path,
            sep: &self.sep,
            local: self.local_paths,
            root_name: &self.root_name,
            mount,
        }));
        all
    }

    /// Ctrl+L, or a click on the path beyond its folders: the path is
    /// edited in place, all of it selected.
    pub fn edit_path(&mut self) {
        self.search = None;
        self.path_edit = Some(PathEdit::new(self.listing.path.clone()));
    }

    /// Folder `dir`'s folders (in `plugin`, as the app had them listed),
    /// for the path being edited to suggest from, or for the menu open
    /// from a separator.
    pub fn set_path_names(&mut self, plugin: usize, dir: String, mut names: Vec<String>) {
        if let Some(menu) = self.folder_menu.as_mut().filter(|m| m.plugin == plugin && m.dir == dir) {
            names.sort_by_key(|n| n.to_lowercase());
            menu.names = Some(names.clone());
            menu.resize = true;
        }
        if let Some(edit) = self.path_edit.as_mut().filter(|_| plugin == self.plugin) {
            edit.set_names(dir, names);
        }
    }

    /// The path in `area`, as plain text; each folder in it is a part that
    /// shows as one under the mouse, and a click goes there. A click
    /// beyond them (or on this folder) edits the path. Too long, it is
    /// shortened from the start, the `…` a menu of the folders left out.
    #[allow(clippy::too_many_arguments)]
    fn show_crumbs(&mut self, ui: &mut Ui, painter: &Painter, area: Rect, active: bool, hover: bool, theme: &Theme, actions: &mut Vec<PanelAction>) {
        let all = self.crumbs();
        let text = self.display_path();
        let color = if active { theme.text } else { theme.muted };
        let galley = elide_start(ui, &text, FontId::proportional(15.0), color, area.width());
        // How much of the start the `…` stands for (in bytes of `text`).
        let shown = galley.text().to_owned();
        let cut = if shown == text { 0 } else { text.len() - shown.strip_prefix('…').map_or(shown.len(), str::len) };
        let ellipsis = if cut > 0 { '…'.len_utf8() } else { 0 };
        let at = pos2(area.left(), area.center().y - galley.size().y / 2.0);

        // Beyond the folders: edit the path; the menu copies it.
        let bg = ui.interact(area, Id::unique(("xcmd-path", self.uid)), CLICK);
        // The menus that may be open from the path (each part's own).
        let mut menus = vec![egui::Popup::default_response_id(&bg)];
        if bg.clicked() {
            self.edit_path();
        }
        let mut edit = path_menu(&bg, &text);
        if cut > 0 {
            bg.on_hover_text(&text);
        }
        // A character's place in the galley, from a byte of what it shows.
        let x_of = |byte: usize| at.x + galley.pos_from_cursor(egui::text::CCursor::new(shown[..byte].chars().count())).min.x;
        let part_rect = |from: usize, to: usize| Rect::from_min_max(pos2(x_of(from) - 2.0, area.top() + 6.0), pos2(x_of(to) + 2.0, area.bottom() - 6.0));

        let n = all.len();
        let spans = crumbs::spans(&text, &all, &self.sep);
        let mut hidden = Vec::new();
        let mut parts = Vec::new();
        for (k, span) in spans.into_iter().enumerate() {
            let Some(span) = span else { continue };
            if span.start < cut {
                hidden.push(k);
            } else {
                parts.push((k, part_rect(span.start - cut + ellipsis, span.end - cut + ellipsis)));
            }
        }
        // Highlights first, the text over them.
        let mut responses = Vec::new();
        if cut > 0 {
            let rect = part_rect(0, ellipsis);
            let resp = ui.interact(rect, Id::unique(("xcmd-crumb-more", self.uid)), CLICK);
            menus.push(egui::Popup::default_response_id(&resp));
            if hover && resp.hovered() {
                theme.fill(painter, rect, 4.0, theme.hover);
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            ui.ctx().accesskit_node_builder(resp.id, |b| {
                b.set_role(accesskit::Role::Button);
                b.set_label("Folders above");
                b.set_bounds(ak_rect(rect));
                b.add_action(accesskit::Action::Click);
            });
            egui::Popup::menu(&resp).show(|ui| crate::menu_keys::keyboard(ui, |ui| {
                for &k in &hidden {
                    let resp = ui.button(&all[k].label);
                    match new_tab_click(&resp) {
                        Some(switch) => actions.push(PanelAction::CrumbInNewTab { plugin: all[k].plugin, path: all[k].path.clone(), switch }),
                        None if resp.clicked() => actions.push(crumb_action(&all, k)),
                        None => {}
                    }
                }
            }));
        }
        for &(k, rect) in &parts {
            let last = k + 1 == n;
            let resp = ui.interact(rect, Id::unique(("xcmd-crumb", self.uid, k)), CLICK);
            menus.push(egui::Popup::default_response_id(&resp));
            if hover && resp.hovered() && !last {
                theme.fill(painter, rect, 4.0, theme.hover);
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            responses.push((k, rect, resp));
        }
        // A separator: the menu of the folders in the folder before it.
        let mut separators = Vec::new();
        for (k, gap) in crumbs::separators(&crumbs::spans(&text, &all, &self.sep)) {
            if gap.start < cut {
                continue;
            }
            let rect = separator_rect(area, x_of(gap.start - cut + ellipsis), x_of(gap.end - cut + ellipsis));
            let resp = ui.interact(rect, Id::unique(("xcmd-crumb-sep", self.uid, k)), CLICK);
            menus.push(egui::Popup::default_response_id(&resp));
            if hover && resp.hovered() {
                theme.fill(painter, rect, 4.0, theme.hover);
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            separators.push((k, rect, resp));
        }
        painter.galley(at, galley.clone(), color);
        for (k, rect, resp) in separators {
            let dir = &all[k];
            ui.ctx().accesskit_node_builder(resp.id, |b| {
                b.set_role(accesskit::Role::Button);
                b.set_label(format!("Folders in {}", dir.label));
                b.set_bounds(ak_rect(rect));
                b.add_action(accesskit::Action::Click);
            });
            if resp.clicked() {
                self.folder_menu = Some(FolderMenu { plugin: dir.plugin, dir: dir.path.clone(), names: None, resize: false, picked: None });
                actions.push(PanelAction::PathNames { plugin: dir.plugin, dir: dir.path.clone() });
            }
            let on_path = all.get(k + 1).map(|next| next.name.clone());
            let resize = self.folder_menu.as_mut().filter(|m| m.plugin == dir.plugin && m.dir == dir.path).is_some_and(|m| std::mem::take(&mut m.resize));
            let mut menu = self.folder_menu.as_mut().filter(|m| m.plugin == dir.plugin && m.dir == dir.path);
            egui::Popup::menu(&resp).sizing_pass(resize).show(|ui| {
                let names = menu.as_ref().and_then(|m| m.names.clone());
                let names = names.as_ref();
                let labels: Vec<&str> = match names {
                    None => vec!["Reading…"],
                    Some(n) if n.is_empty() => vec!["No folders"],
                    Some(n) => n.iter().map(String::as_str).collect(),
                };
                folder_list_style(ui, &labels, 420.0);
                match names {
                    None => {
                        ui.add_enabled(false, egui::Button::new("Reading…"));
                    }
                    Some(names) if names.is_empty() => {
                        ui.add_enabled(false, egui::Button::new("No folders"));
                    }
                    Some(names) => {
                        // Measured again once read (above); its height may
                        // grow past what it had while reading.
                        // ↓ / ↑ pick, from the folder on the path; Enter goes.
                        let (down, up, enter) = ui.input_mut(|i| {
                            (
                                i.count_and_consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                                i.count_and_consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                            )
                        });
                        let menu = menu.as_mut().expect("names are the menu's");
                        let on = names.iter().position(|n| Some(n) == on_path.as_ref());
                        let mut picked = menu.picked.or(on);
                        let moved = down + up > 0;
                        let last = names.len() - 1;
                        for _ in 0..down {
                            picked = Some(picked.map_or(0, |k| (k + 1).min(last)));
                        }
                        for _ in 0..up {
                            picked = Some(picked.map_or(last, |k| k.saturating_sub(1)));
                        }
                        menu.picked = picked;
                        let go = |name: &str| xcmd_core::path::join(&dir.path, name, &dir.sep);
                        if enter {
                            if let Some(k) = picked {
                                actions.push(PanelAction::Crumb { plugin: dir.plugin, path: go(&names[k]), select: None });
                                ui.close();
                            }
                        }
                        egui::ScrollArea::vertical().max_height(420.0).min_scrolled_height(420.0).show(ui, |ui| {
                            for (k, name) in names.iter().enumerate() {
                                let resp = ui.add(egui::Button::selectable(picked == Some(k), name));
                                if picked == Some(k) {
                                    // The keyboard's focus too: egui moves it
                                    // on arrows, and it shows as a highlight
                                    // of its own if it is elsewhere.
                                    resp.request_focus();
                                    if moved {
                                        resp.scroll_to_me(None);
                                    }
                                }
                                match new_tab_click(&resp) {
                                    Some(switch) => actions.push(PanelAction::CrumbInNewTab { plugin: dir.plugin, path: go(name), switch }),
                                    None if resp.clicked() => actions.push(PanelAction::Crumb { plugin: dir.plugin, path: go(name), select: None }),
                                    None => {}
                                }
                            }
                        });
                    }
                }
            });
        }
        for (k, rect, resp) in responses {
            let last = k + 1 == n;
            let crumb = &all[k];
            ui.ctx().accesskit_node_builder(resp.id, |b| {
                b.set_role(if last { accesskit::Role::Label } else { accesskit::Role::Link });
                b.set_label(crumb.label.as_str());
                b.set_bounds(ak_rect(rect));
                if !last {
                    b.add_action(accesskit::Action::Click);
                }
            });
            if let Some(switch) = new_tab_click(&resp) {
                actions.push(PanelAction::CrumbInNewTab { plugin: crumb.plugin, path: crumb.path.clone(), switch });
            } else if resp.double_clicked() || (resp.clicked() && last) {
                // The path edited, the cursor where the click was.
                self.crumb_click = None;
                let at = resp.interact_pointer_pos().map_or(text.len(), |p| {
                    let index = galley.cursor_from_pos(p - at).index.0;
                    let byte = shown.char_indices().nth(index).map_or(shown.len(), |(b, _)| b);
                    byte.saturating_sub(ellipsis) + cut
                });
                let cursor = crumbs::edit_cursor(&text, &self.listing.path, at);
                self.search = None;
                self.path_edit = Some(PathEdit::at(self.listing.path.clone(), cursor));
            } else if resp.clicked() {
                // Gone to once it can't be a double-click.
                let now = ui.input(|i| i.time);
                self.crumb_click = Some((k, now, crumb_action(&all, k)));
            }
            edit |= path_menu(&resp, &crumb.display);
            if !last && hover {
                resp.on_hover_text(&crumb.display);
            }
        }
        self.path_menu_open = menus.iter().any(|&id| egui::Popup::is_id_open(ui.ctx(), id));
        if !self.path_menu_open {
            self.folder_menu = None;
        }
        if let Some((_, when, _)) = &self.crumb_click {
            let wait = ui.ctx().options(|o| o.input_options.max_double_click_delay);
            let left = when + wait - ui.input(|i| i.time);
            if left <= 0.0 {
                actions.extend(self.crumb_click.take().map(|(_, _, action)| action));
            } else {
                ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(left));
            }
        }
        if edit {
            self.edit_path();
        }
    }

    /// The path being edited, in `area`, with the folders it may go on
    /// with in a list under it.
    fn show_path_edit(&mut self, ui: &mut Ui, area: Rect, theme: &Theme, actions: &mut Vec<PanelAction>) {
        let id = Id::unique(("xcmd-path-edit", self.uid));
        let (sep, base) = (self.sep.clone(), self.listing.path.clone());
        let Some(edit) = &mut self.path_edit else { return };
        // The folder's folders: those shown, or asked of the app.
        if let Some(dir) = edit.wanted(&sep, &base) {
            if dir == self.listing.path && !self.listing.is_loading() {
                let names = self.listing.all_rows().filter(|r| r.entry.is_dir()).map(|r| r.entry.name.clone()).collect();
                edit.set_names(dir, names);
            } else {
                actions.push(PanelAction::PathNames { plugin: self.plugin, dir });
            }
        }
        let suggestions = edit.suggestions(&sep, &base);
        let shown = suggestions.len();
        // Keys for the field, before it sees them.
        let focused = ui.memory(|m| m.has_focus(id));
        let (up, down, tab, enter, esc) = if focused {
            ui.input_mut(|i| {
                let list = shown > 0;
                (
                    list && i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                    list && i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                    // Tab takes a suggestion; it doesn't leave the field.
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Tab) && list,
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
                )
            })
        } else {
            (false, false, false, false, false)
        };
        if esc {
            self.path_edit = None;
            return;
        }
        if down {
            edit.picked = Some(edit.picked.map_or(0, |k| (k + 1) % shown));
        }
        if up {
            edit.picked = Some(edit.picked.map_or(shown - 1, |k| (k + shown - 1) % shown));
        }
        let moved = up || down;
        if tab {
            let k = edit.picked.unwrap_or(0);
            edit.take(&sep, &suggestions[k]);
        }
        if enter {
            if let Some(k) = edit.picked.filter(|&k| k < shown) {
                edit.take(&sep, &suggestions[k]);
            }
            let text = crumbs::without_trailing_sep(edit.text.trim(), &sep);
            if !text.is_empty() {
                actions.push(PanelAction::OpenPath(text));
            }
            self.path_edit = None;
            return;
        }

        if edit.fresh || edit.to_end {
            let mut state = egui::TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
            let end = egui::text::CCursor::end_of_str(&edit.text);
            let range = match edit.cursor.take() {
                Some(at) if edit.fresh => egui::text::CCursorRange::one(egui::text::CCursor::new(at)),
                _ if edit.fresh => egui::text::CCursorRange::two(egui::text::CCursor::default(), end),
                _ => egui::text::CCursorRange::one(end),
            };
            state.cursor.set_char_range(Some(range));
            egui::TextEdit::store_state(ui.ctx(), id, state);
            ui.memory_mut(|m| m.request_focus(id));
            edit.fresh = false;
            edit.to_end = false;
        }
        // No box: the path stays where it was, with a cursor and selection.
        let field = egui::TextEdit::singleline(&mut edit.text)
            .id(id)
            .font(FontId::proportional(15.0))
            .text_color(theme.text)
            .frame(egui::Frame::NONE)
            .lock_focus(true)
            .margin(egui::Margin::ZERO)
            .align(Align2::LEFT_CENTER)
            .desired_width(area.width());
        let resp = ui.put(area.shrink2(vec2(0.0, 5.0)), field);
        ui.ctx().accesskit_node_builder(resp.id, |b| b.set_label("Path"));
        if resp.changed() {
            edit.typed();
        }

        // The suggestions, under the field.
        // Under the separator the name typed follows, as a separator's
        // menu shows: the same list.
        let list_id = Id::unique(("xcmd-path-suggestions", self.uid));
        let mut list_rect = None;
        let list = &suggestions[..shown];
        let remeasure = edit.shown != list;
        edit.shown = list.to_vec();
        if shown > 0 {
            let font = FontId::proportional(15.0);
            let x_of = |byte: usize| area.left() + layout_line(ui, &edit.text[..byte], font.clone(), theme.text, f32::INFINITY).size().x;
            let anchor = match crumbs::last_separator(&edit.text, &sep) {
                Some(gap) => separator_rect(area, x_of(gap.start), x_of(gap.end)),
                None => separator_rect(area, area.left(), area.left()),
            };
            let anchor = anchor.translate(vec2((area.right() - anchor.right()).min(0.0), 0.0));
            let popup = egui::Popup::new(list_id, ui.ctx().clone(), anchor, ui.layer_id())
                .kind(egui::PopupKind::Menu)
                .layout(egui::Layout::top_down_justified(egui::Align::Min))
                .style(egui::containers::menu::menu_style)
                .open(true)
                .sizing_pass(remeasure)
                .show(|ui| {
                    folder_list_style(ui, &list.iter().map(String::as_str).collect::<Vec<_>>(), 420.0);
                    // All of them, scrolled as a separator's menu is.
                    egui::ScrollArea::vertical().max_height(420.0).min_scrolled_height(420.0).show(ui, |ui| {
                        for (k, name) in list.iter().enumerate() {
                            let resp = ui.add(egui::Button::selectable(edit.picked == Some(k), name));
                            if moved && edit.picked == Some(k) {
                                resp.scroll_to_me(None);
                            }
                            if resp.clicked() {
                                edit.take(&sep, name);
                            }
                        }
                    });
                });
            list_rect = popup.map(|p| p.response.rect);
        }
        if resp.lost_focus() {
            // A press in the list takes the focus from the field: it goes
            // back. Anywhere else ends the editing.
            let in_list = ui.input(|i| i.pointer.press_origin()).is_some_and(|p| list_rect.is_some_and(|r| r.contains(p)));
            if in_list {
                ui.memory_mut(|m| m.request_focus(id));
            } else {
                self.path_edit = None;
            }
        } else if !focused && !ui.memory(|m| m.has_focus(id)) {
            // The focus went elsewhere (a dialog, the keyboard).
            self.path_edit = None;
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
        opening: bool,
        theme: &Theme,
    ) -> Vec<PanelAction> {
        let font = ui.style().text_styles.get(&crate::fonts::file_list_style()).cloned()
            .unwrap_or_else(|| FontId::proportional(crate::fonts::DEFAULT_FILE_SIZE));
        if self.file_font != font {
            self.scroll_to_cursor = true;
            self.file_font = font;
        }
        self.row_height = ROW_H.max(ui.fonts_mut(|fonts| fonts.row_height(&self.file_font)).ceil() + 2.0);
        let mut actions = Vec::new();
        let outer = ui.available_rect_before_wrap();
        self.last_rect = outer;
        self.attached = attached;
        ui.allocate_rect(outer, Sense::hover());
        let pressed_here = ui.rect_contains_pointer(outer) && ui.input(|i| i.pointer.any_pressed());
        if pressed_here {
            actions.push(PanelAction::Focus);
        }
        // Typing goes to the active panel only, and a click ends a search
        // (except in its own box).
        let footer_rect = Rect::from_min_max(pos2(outer.left(), outer.bottom() - FOOTER_H), outer.max);
        let in_box = ui.input(|i| i.pointer.interact_pos()).is_some_and(|p| search_field(footer_rect).contains(p));
        if !active || (pressed_here && !in_box) {
            self.search = None;
        }

        let painter = ui.painter().clone();
        // Stroke drawn inside `outer` (egui centers strokes on the edge), so
        // no part of the border can be clipped by the surrounding area.
        let border = if active { theme.border_active } else { theme.border };
        if !self.joined {
            outline(&painter, outer, attached, theme.panel, Stroke::new(1.0_f32, border));
        }

        // Header: path + status.
        let header = Rect::from_min_size(outer.min, vec2(outer.width(), HEADER_H));
        let status_w = 110.0;
        let path_area = Rect::from_min_max(
            pos2(header.left() + 1.0, header.top()),
            pos2((header.right() - status_w - 12.0).max(header.left() + 1.0), header.bottom()),
        );
        let path_painter = painter.with_clip_rect(path_area);
        // The icon is a button: the drive menu, to show another place in
        // this tab (Alt+F1 / Alt+F2).
        let icon_center = pos2(header.left() + 19.0, header.center().y);
        let icon_rect = Rect::from_center_size(icon_center, vec2(28.0, 28.0));
        self.drives_button = icon_rect;
        let icon_hovered = hover && ui.rect_contains_pointer(icon_rect);
        if self.drives_open || icon_hovered {
            theme.fill(&path_painter, icon_rect, 6.0, if self.drives_open { theme.selection } else { theme.hover });
        }
        crate::drives::place_icon(&path_painter, icon_center, theme, self.location_icon);
        let path_x = header.left() + 34.0;
        let crumbs_area = Rect::from_min_max(pos2(path_x, header.top()), pos2(path_area.right().max(path_x), header.bottom()));
        if !active {
            self.path_edit = None;
        }
        if self.path_edit.is_some() {
            self.path_menu_open = false;
            self.folder_menu = None;
            self.show_path_edit(ui, crumbs_area, theme, &mut actions);
        } else {
            self.show_crumbs(ui, &path_painter, crumbs_area, active, hover, theme, &mut actions);
        }
        // After the path's area, so the icon takes its clicks.
        let icon = ui.interact(icon_rect, Id::unique(("xcmd-path-drives", self.uid)), CLICK);
        let keys = if idx == 0 { "Alt+F1" } else { "Alt+F2" };
        let drives_open = self.drives_open;
        ui.ctx().accesskit_node_builder(icon.id, |b| {
            b.set_role(accesskit::Role::Button);
            b.set_label("Drives and places");
            b.set_keyboard_shortcut(keys);
            b.set_expanded(drives_open);
            b.set_bounds(ak_rect(icon_rect));
            b.add_action(accesskit::Action::Click);
        });
        if icon.clicked() {
            actions.push(PanelAction::Drives);
        }
        if hover && icon.hovered() && !drives_open {
            icon.on_hover_text(format!("Drives and places ({keys})"));
        }
        let status_pos = pos2(header.right() - 12.0, header.center().y);
        if opening {
            let text = painter.text(status_pos, Align2::RIGHT_CENTER, "Opening…", FontId::proportional(12.0), theme.muted);
            spinner(&painter, pos2(text.left() - 10.0, status_pos.y), 6.0, theme.accent, ui.input(|i| i.time));
            ui.ctx().request_repaint_after(crate::system::spinner_frame());
        } else if self.listing.is_loading() && self.results.is_some() {
            // Searching: the items found so far, as they come.
            let n = self.listing.len();
            let text = painter.text(status_pos, Align2::RIGHT_CENTER, fmt::plural(n, "item", "items"), FontId::proportional(12.0), theme.faint);
            spinner(&painter, pos2(text.left() - 10.0, status_pos.y), 6.0, theme.accent, ui.input(|i| i.time));
            ui.ctx().request_repaint_after(crate::system::spinner_frame());
        } else if self.listing.is_loading() {
            spinner(&painter, status_pos - vec2(6.0, 0.0), 6.0, theme.accent, ui.input(|i| i.time));
            ui.ctx().request_repaint_after(crate::system::spinner_frame());
        } else {
            let n = self.listing.len();
            painter.text(status_pos, Align2::RIGHT_CENTER, fmt::plural(n, "item", "items"), FontId::proportional(12.0), theme.faint);
        }

        // Column header: the plugin's columns, laid out to fit.
        let cols_rect = Rect::from_min_size(pos2(outer.left(), header.bottom()), vec2(outer.width(), COLUMNS_H));
        let columns = self.listing.columns().clone();
        // Compare mode: room at the left for the rows' markers.
        let gutter = if self.compare.is_some() { GUTTER } else { 0.0 };
        let avail = cols_rect.width() - gutter;
        let fits = self.column_fits(ui, &columns);
        let layout = ColLayout::new(avail, &columns, &fits);
        // Wider than the panel: scrolled sideways (the wheel with Shift, a
        // touchpad, ←/→, the bar under the rows).
        self.h_max = (layout.content_width() - avail).max(0.0);
        let over_list = hover && ui.rect_contains_pointer(Rect::from_min_max(cols_rect.min, pos2(outer.right(), outer.bottom() - FOOTER_H)));
        if over_list && self.h_max > 0.0 {
            let dx = ui.input(|i| i.smooth_scroll_delta.x);
            self.h_offset -= dx;
        }
        self.h_offset = self.h_offset.clamp(0.0, self.h_max);
        let dx = gutter - self.h_offset;
        let layout = if dx != 0.0 { layout.shifted(&vec![dx; layout.cells.len()]) } else { layout };
        let (offsets, floating) = self.column_header(ui, idx, cols_rect, &layout, &columns, hover, theme, &mut actions);
        // While a header is moved, its column's values move with it and the
        // other columns' values slide aside with theirs.
        let layout = layout.shifted(&offsets);
        painter.hline(outer.left() + 1.0..=outer.right() - 1.0, cols_rect.bottom(), Stroke::new(1.0_f32, theme.border));

        // Footer.
        let footer = Rect::from_min_max(pos2(outer.left(), outer.bottom() - FOOTER_H), outer.max);
        painter.hline(outer.left() + 1.0..=outer.right() - 1.0, footer.top(), Stroke::new(1.0_f32, theme.border));
        let (footer_text, footer_color) = self.footer_text(theme);
        let footer_galley = elide_end(ui, &footer_text, FontId::proportional(12.0), footer_color, footer.width() - 24.0);
        painter.galley(pos2(footer.left() + 12.0, footer.center().y - footer_galley.size().y / 2.0), footer_galley, footer_color);
        // With a filter on and the box closed (or searching), a click on
        // the footer opens the filter to change it.
        if let LoadState::Failed(message) = self.listing.state.clone() {
            // The error, cut to a line: whole on hover, copied from its menu.
            let resp = ui.interact(footer, Id::unique(("xcmd-footer-error", idx, self.uid)), CLICK);
            let resp = resp.on_hover_ui(|ui| {
                ui.set_max_width(560.0);
                ui.label(&message);
                ui.label(egui::RichText::new("Right-click to copy it").color(theme.muted).size(11.0));
            });
            resp.context_menu(|ui| {
                if ui.button("Copy error").clicked() {
                    ui.ctx().copy_text(message.clone());
                    actions.push(PanelAction::ErrorCopied);
                    ui.close();
                }
            });
        } else if self.filter.is_some() && !self.filtering() {
            let resp = ui.interact(footer, Id::unique(("xcmd-footer-filter", idx, self.uid)), CLICK);
            if hover && resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if resp.clicked() {
                actions.push(PanelAction::Focus);
                self.open_filter();
            }
            ui.ctx().accesskit_node_builder(resp.id, |b| {
                b.set_role(accesskit::Role::Button);
                b.set_label("Change the filter (Ctrl+F)");
                b.set_bounds(ak_rect(footer));
                b.add_action(accesskit::Action::Click);
            });
        } else if let Some(r) = &self.results {
            // Showing a search (and no filter): a click on the footer
            // opens the Find files dialog to change it. What couldn't be
            // read is listed on hover.
            let resp = ui.interact(footer, Id::unique(("xcmd-footer-search", idx, self.uid)), CLICK);
            if hover && resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            let unreadable = if r.stats.unreadable > 0 { r.unreadable() } else { Vec::new() };
            let resp = resp.on_hover_ui(|ui| {
                ui.label("Change the search (Alt+F7)");
                if !unreadable.is_empty() {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new("Couldn't be read:").color(theme.error));
                    for u in unreadable.iter().take(30) {
                        ui.label(format!("{}: {}", u.path, u.message));
                    }
                    if unreadable.len() > 30 {
                        ui.label(format!("and {} more", unreadable.len() - 30));
                    }
                }
            });
            if resp.clicked() {
                actions.push(PanelAction::Focus);
                actions.push(PanelAction::ChangeSearch);
            }
            ui.ctx().accesskit_node_builder(resp.id, |b| {
                b.set_role(accesskit::Role::Button);
                b.set_label("Change the search (Alt+F7)");
                b.set_bounds(ak_rect(footer));
                b.add_action(accesskit::Action::Click);
            });
        }
        if self.search.is_some() {
            self.search_ui(ui, idx, footer, hover, theme);
        }

        // Rows.
        let mut list_rect = Rect::from_min_max(pos2(outer.left() + 1.0, cols_rect.bottom() + 1.0), pos2(outer.right() - 1.0, footer.top() - 1.0));
        if self.h_max > 0.0 {
            let bar = Rect::from_min_max(pos2(list_rect.left(), list_rect.bottom() - H_BAR_H), list_rect.max);
            list_rect.max.y = bar.top();
            self.h_scrollbar(ui, idx, bar, avail, gutter, theme);
        }
        let list_bg = ui.interact(list_rect, Id::unique(("xcmd-list-background", idx, self.uid)), CLICK);
        if list_bg.secondary_clicked() {
            actions.push(PanelAction::Focus);
        }
        list_bg.context_menu(|ui| crate::menu_keys::keyboard(ui, |ui| list_context_menu(ui, &self.own_menu.empty, &mut actions)));
        let n = self.ui_len();
        // A search whose items are no longer kept: where the button that
        // runs it again goes (drawn over the list, after it).
        let mut search_again = None;
        let mut restart = None;
        // A folder that couldn't be read: its error, whole, under the
        // heading (where it is drawn, and the button that copies it).
        let mut error_box: Option<(Rect, String, Rect)> = None;
        // Compare mode lists the pairs: a message only when there are none.
        let nothing = match &self.compare {
            Some(c) => c.pairs.is_empty(),
            None => self.listing.is_empty(),
        };
        if nothing {
            let only_differences = self.compare.as_ref().is_some_and(|c| c.pairs.counts.same > 0);
            let msg = match &self.listing.state {
                _ if only_differences => "No differences",
                LoadState::Failed(_) if self.compare.is_some() && self.listing.missing => "Not on this side",
                _ if self.results.as_ref().is_some_and(|r| r.expired) => "The items this search found are no longer kept",
                _ if self.listing.stats().filtered > 0 && !self.listing.is_loading() => "Nothing matches the filter",
                _ if self.results.as_ref().is_some_and(FindResults::is_running) => "Searching…",
                _ if self.results.is_some() => "Nothing found",
                LoadState::Loading => "Loading…",
                LoadState::Complete if self.listing.stats().hidden > 0 => ONLY_HIDDEN,
                LoadState::Complete => "This folder is empty",
                LoadState::Cancelled => "Reading was cancelled (F5 to read again)",
                LoadState::Failed(_) => "Could not read this folder",
            };
            let y = list_rect.top() + self.row_height * (self.up_offset() as f32 + 2.5);
            painter.text(pos2(list_rect.center().x, y), Align2::CENTER_CENTER, msg, FontId::proportional(13.0), theme.faint);
            if self.results.as_ref().is_some_and(|r| r.expired) {
                search_again = Some(Rect::from_center_size(pos2(list_rect.center().x, y + 32.0), vec2(170.0, 28.0)));
            }
            // The error itself: wrapped at about 80 characters, as tall as
            // the list leaves room for (then it scrolls), selectable.
            let failed = match &self.listing.state {
                LoadState::Failed(m) if !(self.compare.is_some() && self.listing.missing) && !m.is_empty() => Some(m.clone()),
                _ => None,
            };
            let mut buttons_y = y + 32.0;
            if let Some(message) = failed {
                let width = (list_rect.width() - 32.0).clamp(80.0, 560.0);
                let font = FontId::proportional(13.0);
                let text_h = ui.fonts_mut(|f| f.layout(message.clone(), font.clone(), theme.text, width).size().y);
                let line_h = ui.fonts_mut(|f| f.row_height(&font));
                let top = y + 18.0;
                let room = (list_rect.bottom() - top - 28.0 - 28.0).max(line_h);
                let rect = Rect::from_min_size(pos2(list_rect.center().x - width / 2.0, top), vec2(width, text_h.min(room) + 2.0));
                buttons_y = rect.bottom() + 26.0;
                let copy_w = 110.0;
                let restart_w = 150.0;
                let both = self.restartable.is_some();
                let row_w = if both { restart_w + 8.0 + copy_w } else { copy_w };
                let left = list_rect.center().x - row_w / 2.0;
                let copy = Rect::from_min_size(pos2(left + row_w - copy_w, buttons_y - 14.0), vec2(copy_w, 28.0));
                if let Some(label) = self.restartable {
                    restart = Some((Rect::from_min_size(pos2(left, buttons_y - 14.0), vec2(restart_w, 28.0)), label));
                }
                error_box = Some((rect, message, copy));
            }
            if let Some(label) = self.restartable.filter(|_| restart.is_none() && matches!(self.listing.state, LoadState::Failed(_))) {
                restart = Some((Rect::from_center_size(pos2(list_rect.center().x, buttons_y), vec2(150.0, 28.0)), label));
            }
        }

        // Keyed by tab, so every tab keeps its own scroll position.
        let mut scroll = egui::ScrollArea::vertical().id_salt(("xcmd-panel-rows", self.uid)).auto_shrink([false, false]);
        let autoscroll_speed = self.autoscroll_input(ui, list_rect);
        let jumps = autoscroll_speed != 0.0 || self.force_scroll.is_some() || self.scroll_to_cursor;
        if autoscroll_speed != 0.0 {
            let dt = ui.input(|i| i.stable_dt).min(0.1);
            let vh = if self.viewport_h > 0.0 { self.viewport_h } else { list_rect.height() };
            let max = (n as f32 * self.row_height - vh).max(0.0);
            scroll = scroll.vertical_scroll_offset((self.scroll_offset + autoscroll_speed * dt).clamp(0.0, max));
        } else if let Some(off) = self.force_scroll.take() {
            // Compare mode: where the other list is.
            let vh = if self.viewport_h > 0.0 { self.viewport_h } else { list_rect.height() };
            let max = (n as f32 * self.row_height - vh).max(0.0);
            scroll = scroll.vertical_scroll_offset(off.clamp(0.0, max));
            self.scroll_to_cursor = false;
        } else if self.scroll_to_cursor {
            let vh = if self.viewport_h > 0.0 { self.viewport_h } else { list_rect.height() };
            let y = self.cursor as f32 * self.row_height;
            let mut off = self.scroll_offset;
            if y < off {
                off = y;
            } else if y + self.row_height > off + vh {
                off = y + self.row_height - vh;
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
            // No fade at the top and bottom edges (egui's hint that there is
            // more): the last row shown stays as readable as the others, and
            // the scroll bar already tells there is more.
            ui.spacing_mut().scroll.fade.strength = 0.0;
            // An offset set here is where the list goes, at once. egui still
            // has the last frame's length: past the end of that (going up
            // from a folder that scrolls a little to a longer one), it would
            // take it for overscroll and spring back. Nor does the list
            // coast on from there.
            if jumps {
                ui.spacing_mut().scroll.kinetic.rubber_band = false;
                ui.spacing_mut().scroll.kinetic.decay_time = 0.0;
            }
            self.drop_row = None;
            let out = scroll.show_rows(ui, self.row_height, n, |ui, range| {
                self.visible = range.clone();
                for i in range {
                    self.row_ui(ui, idx, i, n, active, hover, &layout, floating, &columns, theme, stale_dim, &mut actions);
                }
            });
            self.scroll_offset = out.state.unclamped_offset().y;
            self.viewport_h = out.inner_rect.height();
        });
        self.autoscroll_after_rows(ui, &actions, theme);
        self.drop_ui(ui, outer, &painter, theme, &mut actions);
        if let Some(at) = search_again {
            let button = egui::Button::new(egui::RichText::new("Search again (Ctrl+R)").color(theme.text))
                .fill(theme.raised)
                .stroke(Stroke::new(1.0_f32, theme.border))
                .corner_radius(5);
            if ui.put(at, button).clicked() {
                actions.push(PanelAction::Focus);
                actions.push(PanelAction::SearchAgain);
            }
        }
        if let Some((rect, message, copy)) = error_box {
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).id_salt(("xcmd-error", self.uid)));
            egui::ScrollArea::vertical().id_salt(("xcmd-error-scroll", self.uid)).max_height(rect.height()).auto_shrink([false, true]).show(
                &mut child,
                |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(&message).size(13.0).color(theme.text)).selectable(true).wrap());
                },
            );
            let button = egui::Button::new(egui::RichText::new("Copy error").color(theme.text))
                .fill(theme.raised)
                .stroke(Stroke::new(1.0_f32, theme.border))
                .corner_radius(5);
            if ui.put(copy, button).clicked() {
                ui.ctx().copy_text(message);
                actions.push(PanelAction::ErrorCopied);
            }
        }
        if let Some((at, label)) = restart {
            let button = egui::Button::new(egui::RichText::new(label).color(theme.text))
                .fill(theme.raised)
                .stroke(Stroke::new(1.0_f32, theme.border))
                .corner_radius(5);
            if ui.put(at, button).clicked() {
                actions.push(PanelAction::Focus);
                actions.push(PanelAction::RestartPlugin);
            }
        }

        actions
    }

    /// The bar under the rows that scrolls the columns sideways, when they
    /// are wider than the panel (`avail` wide, after the `gutter`): drag its
    /// thumb, or click beside it for a page.
    fn h_scrollbar(&mut self, ui: &mut Ui, idx: usize, bar: Rect, avail: f32, gutter: f32, theme: &Theme) {
        let track = Rect::from_min_max(pos2(bar.left() + gutter + 2.0, bar.top() + 2.0), pos2(bar.right() - 2.0, bar.bottom() - 2.0));
        let max = self.h_max;
        let content = avail + max;
        let thumb_w = (track.width() * avail / content).max(24.0).min(track.width());
        let travel = (track.width() - thumb_w).max(1.0);
        let thumb_x = |offset: f32| track.left() + travel * offset / max;
        let resp = ui.interact(bar, Id::unique(("xcmd-hbar", idx, self.uid)), Sense::click_and_drag());
        if resp.dragged() {
            self.h_offset += resp.drag_delta().x * max / travel;
        } else if resp.clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                let x = thumb_x(self.h_offset);
                if p.x < x {
                    self.h_offset -= avail;
                } else if p.x > x + thumb_w {
                    self.h_offset += avail;
                }
            }
        }
        self.h_offset = self.h_offset.clamp(0.0, max);
        let thumb = Rect::from_min_size(pos2(thumb_x(self.h_offset), track.top()), vec2(thumb_w, track.height()));
        let color = if resp.dragged() { theme.muted } else if resp.hovered() { theme.faint } else { theme.border };
        ui.painter().rect_filled(thumb, track.height() / 2.0, color);
        ui.ctx().accesskit_node_builder(resp.id, |b| {
            b.set_role(accesskit::Role::ScrollBar);
            b.set_label("Columns, scrolled sideways (← →)");
            b.set_bounds(ak_rect(bar));
        });
    }

    /// The column header. Click a header to sort by it; drag it sideways to
    /// move the column; drag the gap beside it to resize the column (the
    /// gap belongs to the column on its side away from the name column, as
    /// the name column takes the room the others leave), double-click the
    /// gap for the plugin's width again. Right-click: which columns to show.
    /// A column header is being moved or resized.
    pub fn column_dragging(&self) -> bool {
        self.col_drag.is_some()
    }

    /// Esc while a header is dragged: a moved one goes back to its place;
    /// a resized column gets back the width it had, through the action
    /// returned (its width changes as it is dragged).
    pub fn cancel_column_drag(&mut self) -> Option<PanelAction> {
        match self.col_drag.take()? {
            ColDrag::Move { moving, .. } => {
                if moving {
                    // New ids for the slides: the headers show in place at once.
                    self.col_gen += 1;
                }
                None
            }
            ColDrag::Resize { key, from_set, .. } => Some(PanelAction::ResizeColumn { key, width: from_set }),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn column_header(
        &mut self,
        ui: &mut Ui,
        idx: usize,
        cols_rect: Rect,
        layout: &ColLayout,
        columns: &Columns,
        hover: bool,
        theme: &Theme,
        actions: &mut Vec<PanelAction>,
    ) -> (Vec<f32>, Option<usize>) {
        let painter = ui.painter().clone();
        let ctx = ui.ctx().clone();
        let (pointer, pressed, down, double) = ui.input(|i| {
            (
                i.pointer.latest_pos(),
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
                i.pointer.button_double_clicked(PointerButton::Primary),
            )
        });
        // Nothing reacts while items, a tab or the splitter between the
        // panels are dragged across the header.
        let free = dragged(&ctx).is_none() && !crate::tabs::dragging(&ctx) && !crate::app::splitter_dragging(&ctx);
        let at = |v: f32| cols_rect.left() + v;
        let cells = &layout.cells;
        let name = cells.iter().position(|c| c.kind == ColumnType::Name).unwrap_or(0);
        let def_of = |c: &Cell| c.col.map(|i| &columns.defs[i]);

        // Right-click on the header, between the headers too.
        let bg = ui.interact(cols_rect, ui.scope_id().with(("xcmd-cols", idx)), CLICK);
        let sets = &self.column_sets;
        bg.context_menu(|ui| crate::menu_keys::keyboard(ui, |ui| column_menu(ui, columns, sets, actions)));

        // What each gap resizes, and where it is.
        let handles: Vec<(usize, Rect)> = (0..cells.len().saturating_sub(1))
            .filter_map(|g| {
                let c = if g < name { g } else { g + 1 };
                def_of(&cells[c]).filter(|d| can_resize(d))?;
                let r = Rect::from_x_y_ranges(at(cells[g].x1)..=at(cells[g + 1].x0), cols_rect.y_range());
                cols_rect.contains_rect(r).then_some((c, r))
            })
            .collect();
        let over = |r: &Rect| free && pointer.is_some_and(|p| r.contains(p)) && ui.rect_contains_pointer(*r);
        let over_handle = handles.iter().find(|(_, r)| over(r)).map(|&(c, _)| c);
        // Where a header can be pressed: its own width (the gaps beside it
        // are the resize handles'), out to the panel's edge for the first
        // and the last.
        // (Scrolled sideways, only the part within the header.)
        let hit = |c: usize| {
            let x0 = if c == 0 { cols_rect.left() } else { at(cells[c].x0) };
            let x1 = if c + 1 == cells.len() { cols_rect.right().max(at(cells[c].x1)) } else { at(cells[c].x1) };
            Rect::from_x_y_ranges(x0..=x1, cols_rect.y_range()).intersect(cols_rect)
        };
        // A moved header follows the pointer (within the header row) and the
        // others slide aside to make room, as tabs do. It lands on the place
        // whose middle is nearest its own: for the header `key`, grabbed
        // `grab_dx` right of its left edge, with the pointer at `x`, which
        // header it is (`from`), its left edge now, and its new position.
        let widths: Vec<f32> = cells.iter().map(|c| c.x1 - c.x0).collect();
        let plan = |key: &str, grab_dx: f32, x: f32| {
            let from = cells.iter().position(|c| c.key == key)?;
            let w = widths[from];
            let base = cells.first().map_or(0.0, |c| c.x0);
            let end = cells.last().map_or(base, |c| c.x1);
            let left = (x - cols_rect.left() - grab_dx).clamp(base, (end - w).max(base));
            let to = crate::tabs::drop_index_gap(&widths, Some(from), w, left + w / 2.0 - base, ColLayout::GAP);
            Some((from, left, to))
        };
        // Position `to` among the other headers: before which one.
        let before = |from: usize, to: usize| {
            cells.iter().enumerate().filter(|&(i, _)| i != from).nth(to).map(|(_, c)| c.key.clone())
        };

        // A released drag: a moved header goes where it was dropped.
        let mut moved = false;
        if !down {
            if let Some(ColDrag::Move { key, grab_dx, moving: true, .. }) = self.col_drag.take() {
                moved = true;
                // New ids for the slides: the new order shows as it is.
                self.col_gen += 1;
                if let Some((from, _, to)) = pointer.and_then(|p| plan(&key, grab_dx, p.x)) {
                    actions.push(PanelAction::MoveColumn { key, before: before(from, to) });
                }
            }
            self.col_drag = None;
        }
        if double {
            if let Some(c) = over_handle {
                actions.push(PanelAction::ResizeColumn { key: cells[c].key.clone(), width: None });
                self.col_drag = None;
            }
        }
        if pressed && free && !double {
            if let (Some(c), Some(p)) = (over_handle, pointer) {
                let from_w = cells[c].x1 - cells[c].x0;
                let room = (cells[name].x1 - cells[name].x0 - ColLayout::NAME_MIN).max(0.0);
                let grow = if c < name { 1.0 } else { -1.0 };
                let from_set = def_of(&cells[c]).and_then(|d| d.width);
                self.col_drag =
                    Some(ColDrag::Resize { key: cells[c].key.clone(), from_w, from_set, from_x: p.x, max_w: from_w + room, grow });
            } else if let Some(p) = pointer {
                if let Some(c) = (0..cells.len()).find(|&c| over(&hit(c))) {
                    let grab_dx = p.x - at(cells[c].x0);
                    self.col_drag = Some(ColDrag::Move { key: cells[c].key.clone(), from_x: p.x, grab_dx, moving: false });
                }
            }
        }
        match (&mut self.col_drag, pointer) {
            (Some(ColDrag::Resize { key, from_w, from_x, max_w, grow, .. }), Some(p)) => {
                let w = (*from_w + (p.x - *from_x) * *grow).clamp(MIN_WIDTH, max_w.max(MIN_WIDTH));
                let now = cells.iter().find(|c| c.key == *key).map(|c| c.x1 - c.x0);
                if now.is_some_and(|now| (now - w).abs() >= 0.5) {
                    actions.push(PanelAction::ResizeColumn { key: key.clone(), width: Some(w.round()) });
                }
            }
            (Some(ColDrag::Move { from_x, moving, .. }), Some(p)) if !*moving && (p.x - *from_x).abs() > AUTOSCROLL_DRAG => {
                *moving = true;
                // The slides start from where the headers are.
                self.col_gen += 1;
            }
            _ => {}
        }
        // Nothing drawn in the header goes past the panel's border.
        let header_painter = painter.with_clip_rect(cols_rect.shrink2(vec2(1.0, 0.0)).intersect(painter.clip_rect()));
        let resizing = matches!(self.col_drag, Some(ColDrag::Resize { .. }));
        // The header being moved: which one, where its left edge is now, and
        // how far each of the others is moved aside.
        let moving = match &self.col_drag {
            Some(ColDrag::Move { key, grab_dx, moving: true, .. }) => pointer.and_then(|p| plan(key, *grab_dx, p.x)),
            _ => None,
        };
        let shift = match moving {
            Some((from, _, to)) => crate::tabs::shifts_gap(&widths, Some(from), Some(to), widths[from], ColLayout::GAP),
            None => vec![0.0; cells.len()],
        };

        // A header's label (shortened with "…" to fit, with room for the sort
        // arrow), between `x0` and `x1` in the layout.
        let label = |cell: &Cell, x0: f32, x1: f32| {
            let sorted = cell.sortable && self.sort.column == cell.key;
            let color = if sorted { theme.text } else { theme.muted };
            let right = cell.kind.right_aligned();
            let arrow = if sorted { 13.0 } else { 0.0 };
            let galley = elide_end(ui, &cell.label, FontId::proportional(12.0), color, (x1 - x0 - arrow).max(8.0));
            let size = galley.size();
            let left = if right { at(x1) - size.x } else { at(x0) };
            let text_rect = Rect::from_min_size(pos2(left, cols_rect.center().y - size.y / 2.0), size);
            header_painter.galley(text_rect.min, galley, color);
            if sorted {
                let tx = if right { text_rect.left() - 9.0 } else { text_rect.right() + 6.0 };
                triangle(&header_painter, pos2(tx, cols_rect.center().y), self.sort.descending, theme.muted);
            }
        };
        let highlight = |x0: f32, x1: f32| Rect::from_x_y_ranges(at(x0) - 4.0..=at(x1) + 4.0, cols_rect.y_range()).shrink2(vec2(0.0, 2.0));
        // How far each header is drawn from its place (the rows follow).
        let mut offsets = vec![0.0; cells.len()];
        if let Some((from, left, _)) = moving {
            offsets[from] = left - cells[from].x0;
        }

        for (c, cell) in cells.iter().enumerate() {
            let r = hit(c);
            let resp = ui.interact(r, ui.scope_id().with(("xcmd-col", idx, c)), CLICK);
            // A name cut short (a narrow column): the whole of it when hovered.
            let arrow = if cell.sortable && self.sort.column == cell.key { 13.0 } else { 0.0 };
            let full_w = ui.fonts_mut(|f| f.layout_no_wrap(cell.label.clone(), FontId::proportional(12.0), theme.text).size().x);
            let resp = if full_w > (cell.x1 - cell.x0 - arrow).max(8.0) + 0.5 && moving.is_none() && self.col_drag.is_none() {
                resp.on_hover_text(&cell.label)
            } else {
                resp
            };
            let floating = moving.is_some_and(|(from, _, _)| from == c);
            if !floating {
                let dx = if moving.is_some() {
                    ctx.animate_value_with_time(
                        Id::unique(("xcmd-col-shift", self.uid, self.col_gen, c)),
                        shift[c],
                        crate::system::motion(crate::tabs::SLIDE_TIME),
                    )
                } else {
                    0.0
                };
                offsets[c] = dx;
                let (x0, x1) = (cell.x0 + dx, cell.x1 + dx);
                if free && hover && resp.hovered() && cell.sortable && self.col_drag.is_none() && over_handle.is_none() {
                    header_painter.rect_filled(highlight(x0, x1), 4.0, theme.hover);
                }
                label(cell, x0, x1);
            }
            if resp.clicked() && !moved {
                actions.push(PanelAction::Focus);
                if cell.sortable {
                    actions.push(PanelAction::Sort(cell.key.clone()));
                }
            }
            resp.context_menu(|ui| crate::menu_keys::keyboard(ui, |ui| column_menu(ui, columns, &self.column_sets, actions)));
            let sorted = cell.sortable && self.sort.column == cell.key;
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
        // The moved header, on top, under the pointer: drawn as when hovered
        // (as a dragged tab is drawn like a tab).
        if let Some((from, left, _)) = moving {
            let cell = &cells[from];
            let (x0, x1) = (left, left + widths[from]);
            let rect = highlight(x0, x1);
            header_painter.rect_filled(rect, 4.0, theme.panel);
            header_painter.rect_filled(rect, 4.0, theme.hover);
            label(cell, x0, x1);
        }

        // The gap under the pointer, or being dragged, shows as a line.
        let shown = match &self.col_drag {
            Some(ColDrag::Resize { key, .. }) => cells.iter().position(|c| c.key == *key),
            _ => over_handle.filter(|_| self.col_drag.is_none()),
        };
        if let Some((_, r)) = shown.and_then(|c| handles.iter().find(|(h, _)| *h == c)) {
            let color = if resizing { theme.border_active } else { theme.border };
            header_painter.vline(r.center().x, r.top() + 4.0..=r.bottom() - 4.0, Stroke::new(2.0_f32, color));
        }
        if resizing || (over_handle.is_some() && self.col_drag.is_none()) {
            ctx.set_cursor_icon(CursorIcon::ResizeHorizontal);
        }
        if self.col_drag.is_some() {
            ctx.request_repaint();
        }
        (offsets, moving.map(|(from, _, _)| from))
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
        let ok = items.can_drop(self.plugin, &dst, &self.sep, self.local_paths);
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
                    // Not under a menu or dialog over the list.
                    if let Some(p) = pos.filter(|p| list_rect.contains(*p) && ui.rect_contains_pointer(list_rect)) {
                        self.autoscroll = Some(Autoscroll { origin: p, sticky: false, dragged: false });
                    }
                }
                return 0.0;
            }
        }
        let Some(a) = self.autoscroll.filter(Autoscroll::scrolling) else { return 0.0 };
        let Some(p) = pos else { return 0.0 };
        // Slow and precise near the origin, fast further away.
        let speed = |d: f32| {
            let excess = (d.abs() - AUTOSCROLL_DEAD).max(0.0);
            (excess * 6.0 + excess * excess * 0.08).min(20_000.0).copysign(d)
        };
        // Sideways too, when the columns are wider than the panel.
        if self.h_max > 0.0 {
            let dt = ui.input(|i| i.stable_dt).min(0.1);
            self.h_offset = (self.h_offset + speed(p.x - a.origin.x) * dt).clamp(0.0, self.h_max);
        }
        ui.ctx().request_repaint();
        speed(p.y - a.origin.y)
    }

    /// Ends a held autoscroll on release (a plain click turns it sticky) and
    /// draws the origin marker and the pointer while autoscrolling.
    fn autoscroll_after_rows(&mut self, ui: &Ui, actions: &[PanelAction], theme: &Theme) {
        let Some(mut a) = self.autoscroll else { return };
        if !a.sticky && !ui.input(|i| i.pointer.button_down(PointerButton::Middle)) {
            let opened_tab = actions.iter().any(|x| matches!(x, PanelAction::OpenInNewTab { .. }));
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
        let sideways = self.h_max > 0.0;
        let d = ui.input(|i| i.pointer.latest_pos()).map_or(egui::Vec2::ZERO, |p| p - a.origin);
        let d = if sideways { d } else { vec2(0.0, d.y) };
        let still = d.x.abs() <= AUTOSCROLL_DEAD && d.y.abs() <= AUTOSCROLL_DEAD;
        ui.ctx().set_cursor_icon(if still {
            if sideways { CursorIcon::AllScroll } else { CursorIcon::ResizeVertical }
        } else if d.y.abs() >= d.x.abs() {
            if d.y < 0.0 { CursorIcon::ResizeNorth } else { CursorIcon::ResizeSouth }
        } else if d.x < 0.0 {
            CursorIcon::ResizeWest
        } else {
            CursorIcon::ResizeEast
        });
        let p = ui.ctx().layer_painter(LayerId::new(Order::Foreground, Id::unique(("xcmd-autoscroll", self.uid))));
        autoscroll_marker(&p, a.origin, sideways, theme);
    }

    /// The quick search box, over the footer: the text typed, a caret, and
    /// how many items match.
    fn search_ui(&mut self, ui: &Ui, idx: usize, footer: Rect, hover: bool, theme: &Theme) {
        let Some(search) = &self.search else { return };
        let field = search_field(footer);
        let stats = self.listing.stats();
        let (shown, total) = (stats.dirs + stats.files, stats.dirs + stats.files + stats.filtered);
        let text = search.edit.text();
        let (status, bad) = if text == "/" {
            ("Type a regular expression".to_owned(), false)
        } else if search.invalid {
            ("Not a valid pattern yet".to_owned(), true)
        } else if search.filtering {
            match shown {
                _ if text.is_empty() => ("Type to filter".to_owned(), false),
                0 => ("Nothing matches".to_owned(), true),
                n => (format!("{n} of {total} shown"), false),
            }
        } else {
            match search.matches.len() {
                _ if text.is_empty() => ("Type to search".to_owned(), false),
                0 => ("No match".to_owned(), true),
                1 => ("1 match".to_owned(), false),
                n => (format!("{n} matches"), false),
            }
        };
        let filtering = search.filtering;
        let small = FontId::proportional(12.0);
        // The mode, as a label to click: Search or Filter.
        let mode = if filtering { "Filter" } else { "Search" };
        let mode_rect = Rect::from_min_max(
            pos2(field.left() + 3.0, field.top() + 3.0),
            pos2(field.left() + 3.0 + text_width(ui, "Search", &small).max(text_width(ui, "Filter", &small)) + 12.0, field.bottom() - 3.0),
        );
        let text_x = mode_rect.right() + 8.0;
        let max_w = (field.right() - 8.0 - text_width(ui, &status, &small) - 12.0 - text_x).max(10.0);

        // The mouse: places the caret, selects by dragging, a double-click
        // selects everything; a click on the mode label switches the mode.
        let resp = ui.interact(field, Id::unique(("xcmd-quick-search-field", idx, self.uid)), Sense::click_and_drag());
        let mode_resp = ui.interact(mode_rect, Id::unique(("xcmd-quick-search-mode", idx, self.uid)), CLICK);
        if let Some(s) = &mut self.search {
            field_mouse(ui, &resp, &mut s.edit, text_x, max_w);
        }
        if mode_resp.clicked() {
            self.toggle_filter_mode();
        }
        let Some(search) = &self.search else { return };

        let painter = ui.painter();
        painter.rect(field, 5.0, theme.raised, Stroke::new(1.5_f32, theme.accent), egui::StrokeKind::Inside);
        let status_color = if bad { theme.error } else { theme.muted };
        painter.text(pos2(field.right() - 8.0, field.center().y), Align2::RIGHT_CENTER, &status, small.clone(), status_color);
        let mode_fill = if search.filtering {
            theme.tint(theme.accent, if theme.dark { 0.3 } else { 0.14 })
        } else if hover && mode_resp.hovered() {
            theme.hover
        } else {
            Color32::TRANSPARENT
        };
        painter.rect_filled(mode_rect, 4.0, mode_fill);
        let mode_color = if search.filtering { theme.text } else { theme.muted };
        painter.text(mode_rect.center(), Align2::CENTER_CENTER, mode, small, mode_color);
        let text_color = if bad { theme.error } else { theme.text };
        draw_line_edit(ui, painter, &search.edit, text_x, max_w, field, text_color, true, theme);
        let spoken = format!("{mode}: {}, {}", search.edit.text(), status.to_lowercase());
        ui.ctx().accesskit_node_builder(Id::unique(("xcmd-quick-search", idx)), |b| {
            b.set_role(accesskit::Role::Status);
            b.set_live(accesskit::Live::Polite);
            b.set_bounds(ak_rect(field));
            b.set_label(spoken);
        });
        ui.ctx().accesskit_node_builder(mode_resp.id, |b| {
            b.set_role(accesskit::Role::Button);
            b.set_label(if filtering { "Filter mode: switch to search (Ctrl+F)" } else { "Search mode: switch to filter (Ctrl+F)" });
            b.set_bounds(ak_rect(mode_rect));
            b.add_action(accesskit::Action::Click);
        });
    }

    fn footer_text(&self, theme: &Theme) -> (String, Color32) {
        if self.compare.is_some() && self.listing.missing {
            return (format!("Not on this side: {}", self.display_path()), theme.muted);
        }
        if let LoadState::Failed(msg) = &self.listing.state {
            return (format!("Error: {msg}"), theme.error);
        }
        let s = self.listing.stats();
        let mut parts = Vec::new();
        // A search shown: what was searched for, and how far it got; a
        // click changes it (unless a filter is on, which a click changes).
        if let Some(r) = &self.results {
            let click = if self.filter.is_none() { " (click to change)" } else { "" };
            parts.push(format!("{}{click}", r.footer_text()));
        }
        if !self.selected.is_empty() {
            let st = self.selection_stats();
            let mut what = vec![];
            if st.dirs > 0 {
                what.push(fmt::plural(st.dirs, "folder", "folders"));
            }
            if st.files > 0 {
                what.push(fmt::plural(st.files, "file", "files"));
            }
            if st.files > 0 || st.sized_dirs {
                // "≈": a size from the folder size cache is in it.
                let about = if st.approx { "≈" } else { "" };
                what.push(format!("{about}{}", fmt::size(st.bytes)));
            }
            parts.push(format!("Selected: {}", what.join(", ")));
        }
        if let (Some(text), Some(_)) = (&self.filter, self.listing.filter()) {
            let shown = s.dirs + s.files;
            parts.push(format!("Filter “{text}”: {shown} of {} shown (click to change)", shown + s.filtered));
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
        // (A search says how far it got itself.)
        if self.listing.is_loading() && self.results.is_none() {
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
        floating: Option<usize>,
        columns: &Columns,
        theme: &Theme,
        stale_dim: bool,
        actions: &mut Vec<PanelAction>,
    ) {
        // Compare mode: the pair this row is, and this panel's side of it.
        let pair = self.pair_at(i).cloned();
        let side = self.compare.as_ref().map_or(Side::Left, |c| c.side);
        // Collect what to draw (owned) so we can mutate `self` afterwards.
        let (name, is_dir, link, hidden, stale, cells, label, cached) = match self.item(i) {
            Some(Item::Up) => (UP_NAME.to_owned(), true, false, false, false, Vec::new(), "Parent folder".to_owned(), None),
            Some(Item::Row(r)) => {
                let cells: Vec<String> = layout.cells.iter().map(|cell| cell_text(cell, r, columns, layout.show_ext)).collect();
                let label = accessible_label(r, columns);
                (
                    r.entry.name.clone(),
                    r.entry.is_dir(),
                    r.entry.link,
                    r.entry.hidden,
                    stale_dim && !r.fresh,
                    cells,
                    match &pair {
                        Some(p) => compare_label(label, p, side),
                        None => label,
                    },
                    // A folder size from the folder size cache.
                    r.folder_size.as_ref().and_then(|f| f.cached).filter(|_| r.entry.is_dir()),
                )
            }
            // The item is only on the other side: a blank row here.
            None => {
                if let Some(p) = &pair {
                    self.blank_row_ui(ui, panel_idx, i, count, active, hover, p, theme, actions);
                }
                return;
            }
        };

        // Stable id per item, so focus stays on it while rows re-sort.
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), self.row_height), Sense::hover());
        let resp = ui.interact(rect, Id::unique(("xcmd-row", panel_idx, self.uid, &name)), ROW);
        let painter = ui.painter_at(rect);
        let is_cursor = i == self.cursor;
        if is_cursor {
            self.cursor_row_id = Some(resp.id);
        }

        let row_rect = rect.shrink2(vec2(4.0, 1.0));
        let marked = name != UP_NAME && self.selected.contains(&name);
        // Compare mode: deleted items are tinted on the left, new ones on
        // the right (the gutter's marker says it without color). Adjacent
        // rows of the same tint make one band, as in a file comparison.
        if let Some(color) = self.row_tint(i, theme) {
            let same = |j: usize| self.row_tint(j, theme) == Some(color);
            let (block, rounding) = run_block(rect, row_rect, i > 0 && same(i - 1), same(i + 1));
            painter.rect_filled(block, rounding, color);
        }
        // The selection's bar, drawn after the cursor (see below).
        let mut selection_edge = None;
        if marked {
            // Adjacent selected rows form one band: a light tint, with a bar
            // along its left edge (drawn below, after the cursor), rounded only
            // at the run's ends. Where the run goes on, the band reaches past
            // this row, so the row's clip hides the seam between them.
            let is_marked = |j: usize| self.name_at(j).is_some_and(|n| self.selected.contains(n));
            let (prev, next) = (i > 0 && is_marked(i - 1), is_marked(i + 1));
            let (block, rounding) = run_block(rect, row_rect, prev, next);
            let (top, bottom) = (rounding.nw, rounding.sw);
            // Lighter than the cursor's fill, which then stands out inside a run.
            painter.rect_filled(block, rounding, theme.tint(theme.accent, if theme.dark { 0.12 } else { 0.045 }));
            selection_edge = Some((block, top, bottom));
        }
        if is_cursor && active {
            // Fill plus an outline: the outline gives the 3:1 contrast a
            // keyboard focus indicator needs; the fill alone would not.
            let cursor_rect = row_rect.expand2(vec2(0.0, 1.0));
            // Under High Contrast: the outline only, 2 px, as text keeps
            // its color.
            if theme.high_contrast.is_some() {
                painter.rect_stroke(cursor_rect, 5.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Inside);
            } else {
                // 2 px in a more-contrast variant.
                let width = if theme.more_contrast { 2.0_f32 } else { 1.5 };
                painter.rect(cursor_rect, 5.0, theme.selection, Stroke::new(width, theme.accent), egui::StrokeKind::Inside);
            }
        } else if is_cursor {
            theme.fill(&painter, row_rect, 5.0, theme.selection_inactive);
        } else if hover && resp.hovered() {
            painter.rect_filled(row_rect, 5.0, theme.hover);
        }
        // Dragging: the selection if this item is selected, else the item.
        if name != UP_NAME && !self.is_drives() && resp.drag_started_by(PointerButton::Primary) {
            let items = if marked { self.targets() } else { vec![(name.clone(), is_dir)] };
            let payload = DragItems { uid: self.uid, plugin: self.plugin, dir: self.listing.path.clone(), items };
            egui::DragAndDrop::set_payload(ui.ctx(), payload);
        }
        // Something dragged over a folder it can go into: marked as the target.
        if let Some(d) = dragged(ui.ctx()) {
            let over = ui.input(|inp| inp.pointer.latest_pos()).is_some_and(|p| rect.contains(p) && ui.clip_rect().contains(p));
            if over && self.drop_folder(i).is_some_and(|dst| d.can_drop(self.plugin, &dst, &self.sep, self.local_paths)) {
                self.drop_row = Some(i);
                painter.rect_filled(row_rect, 5.0, theme.tint(theme.accent, if theme.dark { 0.25 } else { 0.12 }));
                painter.rect_stroke(row_rect.shrink(1.0), 5.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
            }
        }
        // The selection's bar: a shape, so being selected is not shown by
        // color only, and unlike the cursor's outline. Drawn over the cursor,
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
        // hidden ones are also italic so the cue does not rely on color.
        let dim = hidden || stale;
        // Selected: accent text, inside the outlined block drawn above.
        let text_color = if marked { theme.selected_text } else if dim { theme.muted } else { theme.text };
        let meta_color = if marked { theme.selected_text } else { theme.muted };
        let mut meta_font = self.file_font.clone();
        meta_font.size -= 1.0;
        // Compare mode: the cells that differ are highlighted, and the newer
        // time is drawn in the text color (the other in the usual muted one).
        let (size_col, time_col) = (compare::size_column(columns), compare::time_column(columns));
        let (size_differs, time_differs) = pair.as_ref().map_or((false, false), |p| (p.size_differs, p.time_differs));
        let newer_here = pair.as_ref().is_some_and(|p| p.newer == Some(side));
        if size_differs || time_differs {
            // Contents found the same: only the time differs, which matters
            // less (a copy that didn't keep it), so its cell is lighter.
            let same_contents = pair.as_ref().is_some_and(|p| p.content == Content::Same);
            let strength = match (same_contents, theme.dark) {
                (false, true) => 0.24,
                (false, false) => 0.14,
                (true, true) => 0.10,
                (true, false) => 0.06,
            };
            let tint = theme.tint(theme.changed, strength);
            for cell in &layout.cells {
                let differs = cell.col.is_some() && ((size_differs && cell.col == size_col) || (time_differs && cell.col == time_col));
                if differs {
                    let r = Rect::from_min_max(pos2(left + cell.x0 - 4.0, row_rect.top() + 1.0), pos2(left + cell.x1 + 4.0, row_rect.bottom() - 1.0));
                    painter.rect_filled(r, 3.0, tint);
                }
            }
        }
        if let Some(p) = &pair {
            gutter_marker(&painter, rect, p, theme);
        }

        // Where the name was cut short (…), if it was: the full name shows
        // on hover there.
        let name_cut: std::cell::Cell<Option<Rect>> = std::cell::Cell::new(None);
        // Where a cached folder size is drawn: its age shows on hover there.
        let cached_cell: std::cell::Cell<Option<Rect>> = std::cell::Cell::new(None);
        // Other values cut short (…): each whole on hover over it.
        let cut_cells: std::cell::RefCell<Vec<(Rect, String)>> = std::cell::RefCell::new(Vec::new());
        let sep = self.sep.clone();
        let object = self.object_icon();
        let place = self.place_icon(&name).or(is_dir.then_some(self.folders_icon));
        let draw_cell = |painter: &Painter, c: usize, cell: &Cell| {
            let (x0, x1) = (left + cell.x0, left + cell.x1);
            if cell.kind == ColumnType::Name {
                // ".." is the folder above, whatever this one holds.
                match (object.filter(|_| name != UP_NAME), place) {
                    (Some(icon), _) => object_icon(painter, pos2(x0 + 7.0, cy), theme, icon),
                    (None, Some(icon)) => crate::drives::place_icon(painter, pos2(x0 + 7.0, cy), theme, icon),
                    (None, None) => item_icon(painter, pos2(x0 + 7.0, cy), theme, &name, is_dir),
                }
                if link {
                    link_badge(painter, pos2(x0 + 7.0, cy), theme);
                }
                let text = cells.get(c).map_or(name.as_str(), String::as_str);
                let name_x = x0 + 22.0;
                let (galley, cut) = elide_name(ui, text, self.file_font.clone(), text_color, hidden, (x1 - name_x).max(10.0), &sep);
                if cut {
                    name_cut.set(Some(Rect::from_min_max(pos2(name_x, rect.top()), pos2(x1, rect.bottom()))));
                }
                painter.galley(pos2(name_x, cy - galley.size().y / 2.0), galley, text_color);
                return;
            }
            let Some(text) = cells.get(c).filter(|t| !t.is_empty()) else { return };
            let strong = newer_here && !marked && cell.col.is_some() && cell.col == time_col;
            let color = if strong { theme.text } else { meta_color };
            // A cached folder size: dimmed, and italic (not by color only).
            let cached_size = cached.is_some() && cell.kind == ColumnType::Size;
            let color = if cached_size && !marked && theme.high_contrast.is_none() { color.gamma_multiply(0.75) } else { color };
            if cached_size {
                cached_cell.set(Some(Rect::from_min_max(pos2(x0, rect.top()), pos2(x1, rect.bottom()))));
            }
            let g = layout_line_styled(ui, text, meta_font.clone(), color, cached_size, x1 - x0);
            if g.elided {
                cut_cells.borrow_mut().push((Rect::from_min_max(pos2(x0, rect.top()), pos2(x1, rect.bottom())), text.clone()));
            }
            let x = if cell.kind.right_aligned() { x1 - g.size().x } else { x0 };
            painter.galley(pos2(x, cy - g.size().y / 2.0), g, color);
        };
        for (c, cell) in layout.cells.iter().enumerate() {
            if Some(c) != floating {
                draw_cell(&painter, c, cell);
            }
        }
        // The column being moved: on top, see-through, so the values under
        // it stay readable.
        if let Some(c) = floating.filter(|&c| c < layout.cells.len()) {
            let mut faded = painter.clone();
            faded.set_opacity(0.55);
            draw_cell(&faded, c, &layout.cells[c]);
        }
        // Each under its own cell, not under the row's start.
        let resp = match name_cut.get() {
            Some(cut) if resp.hover_pos().is_some_and(|p| cut.contains(p)) => hover_text_at(resp, cut, name.clone()),
            _ => resp,
        };
        let hovered_cut = resp.hover_pos().and_then(|p| cut_cells.borrow().iter().find(|(r, _)| r.contains(p)).cloned());
        let resp = match hovered_cut {
            Some((cell, text)) => hover_text_at(resp, cell, text),
            None => resp,
        };
        let resp = match (cached, cached_cell.get()) {
            (Some(at), Some(cell)) if resp.hover_pos().is_some_and(|p| cell.contains(p)) => {
                hover_text_at(resp, cell, format!("Calculated {}; Space calculates it again", ago(at)))
            }
            _ => resp,
        };
        // Compare mode: why the contents couldn't be compared.
        let resp = match pair.as_ref().map(|p| &p.content) {
            Some(Content::Failed(why)) => resp.on_hover_text(format!("Contents not compared: {why}")),
            _ => resp,
        };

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
        if name != UP_NAME {
            let system_menu = resp.secondary_clicked() && ui.input(|input| input.modifiers.shift)
                && cfg!(windows) && self.local_paths && !self.listing.path.is_empty()
                && !self.results.as_ref().is_some_and(|results| results.archive_of(&name).is_some());
            if resp.secondary_clicked() {
                if !marked {
                    self.selected.clear();
                }
                self.cursor = i;
                self.anchor = None;
                self.pending_select = None;
                actions.push(PanelAction::Focus);
                if system_menu {
                    egui::Popup::close_all(ui.ctx());
                    actions.push(PanelAction::SystemContextMenu { name: name.clone() });
                }
            }
            if !system_menu {
                resp.context_menu(|ui| crate::menu_keys::keyboard(ui, |ui| item_context_menu(ui, is_dir, &self.own_menu.items, actions)));
            }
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
            let switch = ui.input(|i| i.modifiers.shift);
            actions.push(PanelAction::OpenInNewTab { switch });
        }
    }
}

fn context_command(ui: &mut Ui, actions: &mut Vec<PanelAction>, label: &str, command: CommandId) {
    if ui.button(label).clicked() {
        actions.push(PanelAction::Command(command));
        ui.close();
    }
}

/// The user's own commands in a context menu.
#[derive(Clone, Default)]
pub struct OwnMenu {
    pub items: Vec<(CommandId, String)>,
    /// In the list's empty area.
    pub empty: Vec<(CommandId, String)>,
}

/// A group of the user's own commands; more than a few are in a submenu.
fn own_commands_menu(ui: &mut Ui, own: &[(CommandId, String)], actions: &mut Vec<PanelAction>) {
    const FEW: usize = 5;
    if own.is_empty() {
        return;
    }
    ui.separator();
    let list = |ui: &mut Ui, actions: &mut Vec<PanelAction>| {
        for (command, name) in own {
            context_command(ui, actions, name, *command);
        }
    };
    if own.len() > FEW {
        ui.menu_button("Commands", |ui| list(ui, actions));
    } else {
        list(ui, actions);
    }
}

fn item_context_menu(ui: &mut Ui, is_dir: bool, own: &[(CommandId, String)], actions: &mut Vec<PanelAction>) {
    ui.set_min_width(190.0);
    context_command(ui, actions, "Open", CommandId::Open);
    if is_dir {
        context_command(ui, actions, "Open in new tab", CommandId::OpenInNewTab);
    } else {
        context_command(ui, actions, "View", CommandId::View);
        context_command(ui, actions, "Edit", CommandId::Edit);
    }
    ui.separator();
    context_command(ui, actions, "Copy to other panel…", CommandId::Copy);
    context_command(ui, actions, "Move to other panel…", CommandId::Move);
    context_command(ui, actions, "Copy to clipboard", CommandId::CopyToClipboard);
    context_command(ui, actions, "Cut to clipboard", CommandId::CutToClipboard);
    context_command(ui, actions, "Create symbolic link…", CommandId::SymbolicLink);
    ui.separator();
    context_command(ui, actions, "Rename…", CommandId::Rename);
    context_command(ui, actions, "Delete…", CommandId::Delete);
    own_commands_menu(ui, own, actions);
    if !own.is_empty() {
        ui.separator();
    }
    context_command(ui, actions, "Properties…", CommandId::Properties);
}

fn list_context_menu(ui: &mut Ui, own: &[(CommandId, String)], actions: &mut Vec<PanelAction>) {
    ui.set_min_width(190.0);
    context_command(ui, actions, "New folder…", CommandId::NewFolder);
    context_command(ui, actions, "Paste", CommandId::Paste);
    context_command(ui, actions, "Refresh", CommandId::Refresh);
    ui.separator();
    context_command(ui, actions, "Select all", CommandId::SelectAll);
    own_commands_menu(ui, own, actions);
}

impl Panel {
    /// Compare mode: the tint of row `i` on this side, if it has one.
    fn row_tint(&self, i: usize, theme: &Theme) -> Option<Color32> {
        let p = self.pair_at(i)?;
        let side = self.compare.as_ref()?.side;
        // A blank row here (the item is only on the other side) is hatched.
        self.item(i)?;
        let color = match p.state {
            State::Deleted if side == Side::Left => theme.removed,
            State::New if side == Side::Right => theme.added,
            State::Collision => theme.changed,
            _ => return None,
        };
        let strength = match (p.provisional, theme.dark) {
            (true, true) => 0.07,
            (true, false) => 0.04,
            (false, true) => 0.16,
            (false, false) => 0.09,
        };
        Some(theme.tint(color, strength))
    }

    /// Compare mode: whether row `i` is blank here (its item is only on the
    /// other side).
    fn is_blank_row(&self, i: usize) -> bool {
        self.pair_at(i).is_some() && self.item(i).is_none()
    }

    /// Compare mode: a row whose item is only on the other side. Blank and
    /// hatched; it takes the cursor and clicks like any row (Enter on a
    /// folder's blank row enters it on both sides).
    #[allow(clippy::too_many_arguments)]
    fn blank_row_ui(
        &mut self,
        ui: &mut Ui,
        panel_idx: usize,
        i: usize,
        count: usize,
        active: bool,
        hover: bool,
        pair: &Pair,
        theme: &Theme,
        actions: &mut Vec<PanelAction>,
    ) {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), self.row_height), Sense::hover());
        let resp = ui.interact(rect, Id::unique(("xcmd-blank-row", panel_idx, self.uid, &pair.name, pair.is_dir)), ROW);
        let painter = ui.painter_at(rect);
        let row_rect = rect.shrink2(vec2(4.0, 1.0));
        // Adjacent blank rows make one hatched area, as in a file comparison.
        let (block, _) = run_block(rect, row_rect, i > 0 && self.is_blank_row(i - 1), self.is_blank_row(i + 1));
        hatch(&painter, block, theme.border);
        let is_cursor = i == self.cursor;
        if is_cursor {
            self.cursor_row_id = Some(resp.id);
        }
        if is_cursor && active {
            let cursor_rect = row_rect.expand2(vec2(0.0, 1.0));
            painter.rect_stroke(cursor_rect, 5.0, Stroke::new(1.5_f32, theme.accent), egui::StrokeKind::Inside);
        } else if is_cursor {
            theme.fill(&painter, row_rect, 5.0, theme.selection_inactive);
        } else if hover && resp.hovered() {
            painter.rect_filled(row_rect, 5.0, theme.hover);
        }
        gutter_marker(&painter, rect, pair, theme);
        let what = if pair.is_dir { "folder" } else { "item" };
        let label = match pair.state {
            State::New => format!("{}, {what} only in the right folder, new", pair.name),
            State::Deleted => format!("{}, {what} only in the left folder, deleted", pair.name),
            _ => format!("{}, {what} only on the other side", pair.name),
        };
        ui.ctx().accesskit_node_builder(resp.id, |b| {
            b.set_role(accesskit::Role::ListBoxOption);
            b.set_label(label);
            b.set_position_in_set(i + 1);
            b.set_size_of_set(count);
            b.add_action(accesskit::Action::Click);
        });
        if self.swallow_click || self.autoscroll.is_some_and(|a| a.scrolling()) {
            return;
        }
        if resp.clicked() || resp.double_clicked() {
            self.cursor = i;
            self.anchor = None;
            self.pending_select = None;
            actions.push(PanelAction::Focus);
        }
        if resp.double_clicked() {
            actions.push(PanelAction::Activate);
        }
    }
}

/// Compare mode: the pair's marker (− + ~ !) at the row's left edge, so its
/// state shows without relying on color.
fn gutter_marker(painter: &Painter, rect: Rect, pair: &Pair, theme: &Theme) {
    let y = rect.center().y;
    let marker = pair.state.marker();
    if !marker.is_empty() {
        let color = match pair.state {
            _ if pair.provisional => theme.faint,
            State::New => theme.added,
            State::Deleted => theme.removed,
            _ => theme.changed,
        };
        painter.text(pos2(rect.left() + 9.0, y), Align2::CENTER_CENTER, marker, FontId::proportional(12.5), color);
    }
    // What comparing the contents found: ≡ ≠ … ?
    let content = pair.content.marker();
    if !content.is_empty() {
        let color = match pair.content {
            Content::Differ(_) => theme.changed,
            Content::Failed(_) => theme.error,
            Content::Comparing => theme.faint,
            _ => theme.muted,
        };
        painter.text(pos2(rect.left() + GUTTER - 2.0, y), Align2::CENTER_CENTER, content, FontId::proportional(12.5), color);
    }
}

/// The part of row `rect` (inset to `row_rect`) that a run of
/// like rows covers, and its rounding: where the run goes on above or below,
/// it reaches past the row (the row's clip hides the seam), unrounded.
fn run_block(rect: Rect, row_rect: Rect, prev: bool, next: bool) -> (Rect, egui::epaint::CornerRadiusF32) {
    let mut block = row_rect;
    if prev {
        block.min.y = rect.top() - 2.0;
    }
    if next {
        block.max.y = rect.bottom() + 2.0;
    }
    let (top, bottom) = (if prev { 0.0 } else { 5.0 }, if next { 0.0 } else { 5.0 });
    (block, egui::epaint::CornerRadiusF32 { nw: top, ne: top, sw: bottom, se: bottom })
}

/// Diagonal lines across a blank row (an item only on the other side),
/// lined up with those of the rows above and below, so a run of blank rows
/// makes one hatched area.
fn hatch(painter: &Painter, r: Rect, color: Color32) {
    const STEP: f32 = 8.0;
    let painter = painter.with_clip_rect(r.intersect(painter.clip_rect()));
    let stroke = Stroke::new(1.0_f32, color);
    let h = r.height();
    // Lines where x + y is a multiple of STEP, whatever the row.
    let mut x = ((r.left() - h + r.bottom()) / STEP).floor() * STEP - r.bottom();
    while x < r.right() {
        painter.line_segment([pos2(x, r.bottom()), pos2(x + h, r.top())], stroke);
        x += STEP;
    }
}

/// What a screen reader says for a row in compare mode: the item, then how
/// it compares ("changed: size, modified, newer here").
fn compare_label(label: String, pair: &Pair, side: Side) -> String {
    let label = state_label(label, pair, side);
    match pair.content.describe(pair.is_dir) {
        Some(content) => format!("{label}; {content}"),
        None => label,
    }
}

fn state_label(label: String, pair: &Pair, side: Side) -> String {
    match pair.state {
        State::Same => format!("{label}, same"),
        State::Changed => {
            let mut what = Vec::new();
            if pair.size_differs {
                what.push("size");
            }
            if pair.time_differs {
                what.push("modified");
            }
            let newer = match pair.newer {
                Some(s) if s == side => ", newer here",
                Some(_) => ", older here",
                None => "",
            };
            if what.is_empty() {
                format!("{label}, changed{newer}") // by its contents
            } else {
                format!("{label}, changed: {}{newer}", what.join(" and "))
            }
        }
        _ if pair.provisional => format!("{label}, only on this side so far"),
        state => format!("{label}, {}", state.describe()),
    }
}

/// The header's right-click menu: every column, ticked when shown (the name
/// column can't be hidden); the column sets, if there are named ones, the
/// one shown picked; and the column settings.
fn column_menu(ui: &mut Ui, columns: &Columns, sets: &ColumnSetMenu, actions: &mut Vec<PanelAction>) {
    ui.set_min_width(190.0);
    for def in &columns.defs {
        let label = if def.label.is_empty() { def.key.as_str() } else { def.label.as_str() };
        let mut on = def.visible;
        if can_hide(def) {
            if ui.checkbox(&mut on, label).changed() {
                actions.push(PanelAction::ToggleColumn(def.key.clone()));
            }
        } else {
            ui.add_enabled(false, egui::Checkbox::new(&mut on, label));
        }
    }
    // Picking a column set, once there is more than the default one;
    // making, renaming and deleting them is in the column settings.
    if !sets.names.is_empty() {
        ui.separator();
        ui.label(egui::RichText::new("Column set").small().weak());
        let all = std::iter::once(None).chain(sets.names.iter().map(Some));
        for name in all {
            let shown = sets.shown.as_ref() == name;
            if ui.radio(shown, name.map_or("Default", String::as_str)).clicked() && !shown {
                actions.push(PanelAction::UseColumnSet(name.cloned()));
                ui.close();
            }
        }
    }
    ui.separator();
    if ui.button("Column settings…").clicked() {
        actions.push(PanelAction::ColumnSettings);
        ui.close();
    }
    if ui.button("Reset columns").clicked() {
        actions.push(PanelAction::ResetColumns);
        ui.close();
    }
}

/// One laid-out column: which plugin column (or the built-in name column if
/// the plugin declares none), where, and how to treat it.
#[derive(Clone)]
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
    /// The same columns, each drawn `offsets[i]` from its place (missing
    /// offsets: in place).
    fn shifted(&self, offsets: &[f32]) -> ColLayout {
        let cells = self
            .cells
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let dx = offsets.get(i).copied().unwrap_or(0.0);
                Cell { x0: c.x0 + dx, x1: c.x1 + dx, ..c.clone() }
            })
            .collect();
        ColLayout { cells, show_ext: self.show_ext }
    }

    const PAD: f32 = 12.0;
    const GAP: f32 = 14.0;
    /// The name column never gets narrower than this; past it, the columns
    /// are wider than the panel, which scrolls them sideways.
    const NAME_MIN: f32 = 100.0;

    fn default_width(kind: ColumnType) -> f32 {
        match kind {
            ColumnType::Ext => 56.0,
            ColumnType::Size | ColumnType::Number => 72.0,
            ColumnType::DateTime => 118.0,
            ColumnType::Version => 96.0,
            ColumnType::Name | ColumnType::Text => 120.0,
        }
    }

    /// `fits`: widths of text columns that have none, fitting their values.
    fn new(width: f32, columns: &Columns, fits: &[(usize, f32)]) -> Self {
        let defs = &columns.defs;
        let name_col = defs.iter().position(|c| c.kind == ColumnType::Name && c.visible);
        // Other visible columns, in declared order, with their widths.
        let others: Vec<(usize, f32)> = defs
            .iter()
            .enumerate()
            .filter(|(i, c)| c.visible && Some(*i) != name_col && c.kind != ColumnType::Name)
            .map(|(i, c)| {
                let fit = fits.iter().find(|(f, _)| *f == i).map(|&(_, w)| w);
                (i, c.width.or(fit).unwrap_or_else(|| Self::default_width(c.kind)))
            })
            .collect();
        let needed = 2.0 * Self::PAD + Self::NAME_MIN + others.iter().map(|(_, w)| w + Self::GAP).sum::<f32>();
        // The room the others leave, but no less than its minimum: then
        // the columns are wider than `width` (see `content_width`).
        let name_w = (width - needed + Self::NAME_MIN).max(Self::NAME_MIN);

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

    /// How wide the columns are, with the padding at both ends.
    fn content_width(&self) -> f32 {
        self.cells.last().map_or(0.0, |c| c.x1) + Self::PAD
    }
}

/// What is selected, as the footer says it.
#[derive(Default)]
struct SelectionStats {
    dirs: usize,
    files: usize,
    bytes: u64,
    /// A selected folder has a size (added up, or cached).
    sized_dirs: bool,
    /// A size from the folder size cache is in `bytes`.
    approx: bool,
}

/// How long ago `at` was, e.g. "5 minutes ago".
pub(crate) fn ago(at: std::time::SystemTime) -> String {
    let secs = at.elapsed().map_or(0, |d| d.as_secs()) as usize;
    match secs {
        0..=59 => "less than a minute ago".to_owned(),
        60..=3599 => format!("{} ago", fmt::plural(secs / 60, "minute", "minutes")),
        3600..=86_399 => format!("{} ago", fmt::plural(secs / 3600, "hour", "hours")),
        _ => format!("{} ago", fmt::plural(secs / 86_400, "day", "days")),
    }
}

/// The text of one cell, formatted by the column's type.
fn cell_text(cell: &Cell, row: &Row, columns: &Columns, show_ext: bool) -> String {
    let is_dir = row.entry.is_dir();
    match cell.kind {
        ColumnType::Name if show_ext => split_ext(&row.entry.name, is_dir).0.to_owned(),
        ColumnType::Name => row.entry.name.clone(),
        ColumnType::Ext => split_ext(&row.entry.name, is_dir).1.to_owned(),
        kind => {
            let text = cell.col.and_then(|c| columns.value(row, c)).map_or_else(String::new, |v| format_value(kind, v));
            match &row.folder_size {
                // Still being added up: so far, and more to come.
                Some(f) if kind == ColumnType::Size && is_dir && !f.complete => format!("{text}…"),
                _ => text,
            }
        }
    }
}

/// Plugins send raw values; the app formats them, the same for every plugin.
pub(crate) fn format_value(kind: ColumnType, v: &Value) -> String {
    match (kind, v) {
        (_, Value::Null) => String::new(),
        (ColumnType::Size, v) => v.as_i64().map(|b| fmt::size(b.max(0) as u64)).unwrap_or_default(),
        (ColumnType::DateTime, v) => fmt::time(v.as_i64()),
        (_, Value::Int(i)) => i.to_string(),
        (_, Value::Float(f)) => format!("{f}"),
        (_, Value::Text(t)) => t.clone(),
    }
}

/// `resp`'s hover text, under `part` of it (a cell of a row) instead of
/// under the whole of it, as `on_hover_text` puts it.
pub(crate) fn hover_text_at(resp: egui::Response, part: Rect, text: impl Into<egui::WidgetText>) -> egui::Response {
    let mut tip = egui::Tooltip::for_enabled(&resp);
    tip.popup = tip.popup.anchor(part);
    tip.show(|ui| ui.label(text));
    resp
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
    let adding_up = row.entry.is_dir() && row.folder_size.as_ref().is_some_and(|f| !f.complete);
    if row.entry.is_dir() {
        parts.push("folder".to_owned());
    }
    if row.entry.link {
        parts.push("link".to_owned());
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
        let cached = row.entry.is_dir() && def.kind == ColumnType::Size;
        let cached = row.folder_size.as_ref().and_then(|f| f.cached).filter(|_| cached);
        parts.push(match def.kind {
            ColumnType::Size if adding_up => format!("{text} so far"),
            ColumnType::Size if cached.is_some() => format!("about {text}, calculated {}", cached.map(ago).unwrap_or_default()),
            ColumnType::Size => text,
            ColumnType::DateTime => format!("{} {text}", def.label.to_lowercase()),
            _ => format!("{} {text}", def.label),
        });
    }
    if adding_up && row.folder_size.as_ref().is_some_and(|f| f.bytes.is_null()) {
        parts.push("calculating size".to_owned());
    }
    parts.join(", ")
}

fn ak_rect(r: Rect) -> accesskit::Rect {
    accesskit::Rect { x0: r.min.x.into(), y0: r.min.y.into(), x1: r.max.x.into(), y1: r.max.y.into() }
}

pub(crate) fn elide_end(ui: &Ui, text: &str, font: FontId, color: Color32, max_width: f32) -> Arc<Galley> {
    layout_line(ui, text, font, color, max_width)
}

/// Text size of the search box (and of the Find files dialog's fields).
pub(crate) const FIELD_FONT: f32 = 13.5;

/// Where the quick search box is drawn, over the footer.
fn search_field(footer: Rect) -> Rect {
    footer.shrink2(vec2(6.0, 3.0))
}

fn text_width(ui: &Ui, text: &str, font: &FontId) -> f32 {
    ui.fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE)).size().x
}

/// How far a field's text is scrolled left, so the caret stays in view.
fn scroll_shift(ui: &Ui, edit: &LineEdit, max_w: f32) -> f32 {
    (text_width(ui, edit.before_caret(), &FontId::proportional(FIELD_FONT)) + 2.0 - max_w).max(0.0)
}

/// The caret position (a byte offset) nearest to `x` points from the start
/// of `text`.
fn caret_at(ui: &Ui, text: &str, x: f32) -> usize {
    let font = FontId::proportional(FIELD_FONT);
    let bounds = text.char_indices().map(|(i, _)| i).chain([text.len()]);
    bounds.min_by(|&a, &b| {
        let (da, db) = ((text_width(ui, &text[..a], &font) - x).abs(), (text_width(ui, &text[..b], &font) - x).abs());
        da.total_cmp(&db)
    })
    .unwrap_or(0)
}

/// The mouse in a field whose text starts at `text_x`: a press puts the
/// caret there (with Shift it selects up to there), dragging selects, a
/// double-click selects all. A right-click in the selection keeps it, and
/// one anywhere opens the text's menu.
pub(crate) fn field_mouse(ui: &Ui, resp: &egui::Response, edit: &mut LineEdit, text_x: f32, max_w: f32) {
    if resp.double_clicked() {
        edit.select_all();
        return;
    }
    if resp.secondary_clicked() {
        return crate::edit_menu::open(ui.ctx(), resp.id, edit.selection().is_some());
    }
    let Some(pos) = resp.interact_pointer_pos() else { return };
    let at = caret_at(ui, edit.text(), pos.x - text_x + scroll_shift(ui, edit, max_w));
    let (pressed, right, shift) = ui.input(|i| (i.pointer.any_pressed(), i.pointer.button_down(egui::PointerButton::Secondary), i.modifiers.shift));
    if right {
        if pressed && !edit.selection().is_some_and(|(from, to)| (from..=to).contains(&at)) {
            edit.set_caret(at, false);
        }
    } else if pressed {
        edit.set_caret(at, shift);
    } else if resp.dragged() {
        edit.set_caret(at, true);
    }
}

/// The text of a field we draw ourselves, from `x`, at most `max_w` wide,
/// with the selection and caret if `with_caret`. Text too long for the
/// field scrolls so the caret stays in view.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_line_edit(ui: &Ui, painter: &Painter, edit: &LineEdit, x: f32, max_w: f32, field: Rect, color: Color32, with_caret: bool, theme: &Theme) {
    let font = FontId::proportional(FIELD_FONT);
    let galley = ui.fonts_mut(|f| f.layout_no_wrap(edit.text().to_owned(), font.clone(), color));
    let caret_x = text_width(ui, edit.before_caret(), &font);
    let shift = scroll_shift(ui, edit, max_w);
    let clip = Rect::from_min_max(pos2(x - 1.0, field.top()), pos2(x + max_w + 2.0, field.bottom()));
    let p = painter.with_clip_rect(clip.intersect(painter.clip_rect()));
    let x0 = x - shift;
    if let (true, Some((a, b))) = (with_caret, edit.selection()) {
        let (xa, xb) = (text_width(ui, &edit.text()[..a], &font), text_width(ui, &edit.text()[..b], &font));
        let h = 16.0_f32.min(field.height() - 4.0);
        let band = Rect::from_min_max(pos2(x0 + xa, field.center().y - h / 2.0), pos2(x0 + xb, field.center().y + h / 2.0));
        theme.text_band(&p, band, 2.0, theme.strong_fill(theme.accent.gamma_multiply(if theme.dark { 0.45 } else { 0.25 })));
    }
    p.galley(pos2(x0, field.center().y - galley.size().y / 2.0), galley, color);
    // Blinking as the system says; anything that moves it starts it on.
    if with_caret && crate::caret::visible(ui.ctx(), (field.min.x as i32, field.min.y as i32, edit.text(), edit.caret())) {
        caret(&p, x0 + caret_x, field, theme);
    }
}

/// The text cursor of a field we draw ourselves.
fn caret(painter: &Painter, x: f32, field: Rect, theme: &Theme) {
    let h = 15.0_f32.min(field.height() - 8.0);
    painter.vline(x, field.center().y - h / 2.0..=field.center().y + h / 2.0, Stroke::new(1.5_f32, theme.accent));
}

/// Shortens text from the left, keeping as much of its end as fits after
/// the …, as [`elide_end`] keeps as much of its start: `…ev\xcmd`.
pub(crate) fn elide_start(ui: &Ui, text: &str, font: FontId, color: Color32, max_width: f32) -> Arc<Galley> {
    elide_start_styled(ui, text, font, color, false, max_width)
}

/// The name of a plugin's top level: its list, or a local one's drives.
pub fn root_name(info: &xcmd_protocol::PluginInfo) -> String {
    info.root_name.clone().unwrap_or_else(|| if info.local { "Drives".into() } else { info.name.clone() })
}

/// Going to crumb `k` of `all`: the cursor on the one after it.
fn crumb_action(all: &[Crumb], k: usize) -> PanelAction {
    let c = &all[k];
    PanelAction::Crumb { plugin: c.plugin, path: c.path.clone(), select: all.get(k + 1).map(|next| next.name.clone()) }
}

/// Where a separator in the path is, for its clicks and the menu under
/// it, from its text's left and right: at least 8 points wide.
fn separator_rect(area: Rect, from: f32, to: f32) -> Rect {
    let mid = (from + to) / 2.0;
    let half = ((to - from) / 2.0).max(4.0);
    Rect::from_min_max(pos2(mid - half, area.top() + 6.0), pos2(mid + half, area.bottom() - 6.0))
}

/// A list of `names` (a separator's menu of folders, the suggestions):
/// as wide as the longest, up to a most, longer ones cut short.
fn folder_list_style(ui: &mut Ui, names: &[&str], max_height: f32) {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let spacing = ui.spacing().clone();
    let widest = names
        .iter()
        .map(|n| ui.fonts_mut(|f| f.layout_no_wrap((*n).to_owned(), font.clone(), Color32::WHITE).size().x))
        .fold(0.0, f32::max);
    let row = spacing.interact_size.y.max(font.size) + spacing.item_spacing.y;
    let scroll = if names.len() as f32 * row > max_height { spacing.scroll.allocated_width() } else { 0.0 };
    ui.set_width((widest + 2.0 * spacing.button_padding.x + scroll).min(480.0));
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
}

/// A click on a folder that opens it in a new tab (Ctrl+click, or a
/// middle click, as in the list): whether to switch to it (Shift).
fn new_tab_click(resp: &egui::Response) -> Option<bool> {
    let (command, shift) = resp.ctx.input(|i| (i.modifiers.command, i.modifiers.shift));
    ((resp.clicked() && command) || resp.middle_clicked()).then_some(shift)
}

/// The path's menu (a right-click on it, or on one of its crumbs): copy
/// `path` (the crumb's), or edit the path. True if editing was chosen.
fn path_menu(resp: &egui::Response, path: &str) -> bool {
    let mut edit = false;
    egui::Popup::context_menu(resp).show(|ui| crate::menu_keys::keyboard(ui, |ui| {
        ui.set_min_width(150.0);
        if ui.button("Copy path").clicked() {
            ui.ctx().copy_text(path.to_owned());
        }
        if ui.button("Edit path").clicked() {
            edit = true;
        }
    }));
    edit
}

/// [`elide_start`], in italics if `italics`.
fn elide_start_styled(ui: &Ui, text: &str, font: FontId, color: Color32, italics: bool, max_width: f32) -> Arc<Galley> {
    let line = |s: &str| layout_line_styled(ui, s, font.clone(), color, italics, f32::INFINITY);
    let full = line(text);
    if full.size().x <= max_width {
        return full;
    }
    // Where the part kept may start: after the first character, at most
    // at the last. The longest that fits (the earliest start), found by
    // halving; with not even one character, the last one anyway.
    let starts: Vec<usize> = text.char_indices().map(|(i, _)| i).skip(1).collect();
    let fits = |i: usize| line(&format!("…{}", &text[i..])).size().x <= max_width;
    let (mut lo, mut hi) = (0, starts.len().saturating_sub(1));
    while lo < hi {
        let mid = (lo + hi) / 2;
        if fits(starts[mid]) { hi = mid } else { lo = mid + 1 }
    }
    match starts.get(lo) {
        Some(&i) => line(&format!("…{}", &text[i..])),
        None => layout_line_styled(ui, text, font.clone(), color, italics, max_width),
    }
}

/// An item's name in `max_width`: one with a path in it (search results:
/// `src\deep\y.rs`) shortened from the start, keeping its end, as paths
/// are; any other cut short at its end. With whether it was
/// shortened (then the full name is for a tooltip).
pub(crate) fn elide_name(ui: &Ui, name: &str, font: FontId, color: Color32, italics: bool, max_width: f32, sep: &str) -> (Arc<Galley>, bool) {
    let g = if !sep.is_empty() && name.contains(sep) {
        elide_start_styled(ui, name, font, color, italics, max_width)
    } else {
        layout_line_styled(ui, name, font, color, italics, max_width)
    };
    let cut = g.elided || g.text() != name;
    (g, cut)
}

/// A spinner: eight dots going round, or holding still when animations
/// are off.
pub(crate) fn spinner(p: &Painter, c: Pos2, r: f32, color: Color32, time: f64) {
    const N: usize = 8;
    let time = if crate::system::reduce_motion() { 0.0 } else { time };
    let base = (time * 1.4).fract() as f32 * std::f32::consts::TAU;
    for k in 0..N {
        let a = base + k as f32 * std::f32::consts::TAU / N as f32;
        let alpha = (k + 1) as f32 / N as f32;
        p.circle_filled(c + vec2(a.cos(), a.sin()) * r, 1.6, color.gamma_multiply(alpha));
    }
}

/// The sort order indicator of a column header (also the Find files dialog's
/// dropdowns).
/// Where middle-button autoscroll started (in the panels, the viewer and
/// file comparison alike): a disc with a dot and arrows up and down, and
/// left and right too when it also scrolls `sideways`.
pub(crate) fn autoscroll_marker(p: &Painter, origin: Pos2, sideways: bool, theme: &Theme) {
    let fg = theme.muted;
    p.circle(origin, 11.0, theme.panel, Stroke::new(1.0_f32, fg));
    let arrow = |dir: egui::Vec2| {
        let tip = origin + dir * 8.0;
        let side = vec2(-dir.y, dir.x) * 3.0;
        p.add(Shape::convex_polygon(vec![tip, tip - dir * 3.5 + side, tip - dir * 3.5 - side], fg, Stroke::NONE));
    };
    arrow(vec2(0.0, -1.0));
    arrow(vec2(0.0, 1.0));
    if sideways {
        arrow(vec2(-1.0, 0.0));
        arrow(vec2(1.0, 0.0));
    }
    p.circle_filled(origin, 1.5, fg);
}

pub(crate) fn triangle(p: &Painter, c: Pos2, down: bool, color: Color32) {
    let (w, h) = (3.5, 2.5);
    let pts = if down {
        vec![c + vec2(-w, -h), c + vec2(w, -h), c + vec2(0.0, h)]
    } else {
        vec![c + vec2(-w, h), c + vec2(w, h), c + vec2(0.0, -h)]
    };
    p.add(Shape::convex_polygon(pts, color, Stroke::NONE));
}

pub fn folder_icon(p: &Painter, c: Pos2, color: Color32, edge: Option<Color32>) {
    folder_shape(p, Rect::from_center_size(c + vec2(0.0, 1.0), vec2(14.0, 10.0)), color, edge);
}

/// A folder whose front is `body`; its tab stands 2 above it.
pub(crate) fn folder_shape(p: &Painter, body: Rect, color: Color32, edge: Option<Color32>) {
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

/// What column fits were measured for: a listing's generation, and its
/// columns (by address).
type FitKey = (u64, usize);

/// A database object, as SQL Server Management Studio draws it, or a phone
/// in the same style (see
/// `item_icon` in the protocol).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ObjectIcon {
    Server, Database, Table, View, Procedure, Function, Synonym, Type, Schema, User, Column, Key, Index, Constraint, Trigger, Phone,
}

impl ObjectIcon {
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        use xcmd_protocol::item_icon as i;
        use ObjectIcon::*;
        Some(match name {
            i::SERVER => Server,
            i::DATABASE => Database,
            i::TABLE => Table,
            i::VIEW => View,
            i::PROCEDURE => Procedure,
            i::FUNCTION => Function,
            i::SYNONYM => Synonym,
            i::TYPE => Type,
            i::SCHEMA => Schema,
            i::USER => User,
            i::COLUMN => Column,
            i::KEY => Key,
            i::INDEX => Index,
            i::CONSTRAINT => Constraint,
            i::TRIGGER => Trigger,
            i::PHONE => Phone,
            _ => return None,
        })
    }
}

impl ObjectIcon {
    /// Its name in the protocol.
    pub(crate) fn name(self) -> &'static str {
        use xcmd_protocol::item_icon as i;
        use ObjectIcon::*;
        match self {
            Server => i::SERVER,
            Database => i::DATABASE,
            Table => i::TABLE,
            View => i::VIEW,
            Procedure => i::PROCEDURE,
            Function => i::FUNCTION,
            Synonym => i::SYNONYM,
            Type => i::TYPE,
            Schema => i::SCHEMA,
            User => i::USER,
            Column => i::COLUMN,
            Key => i::KEY,
            Index => i::INDEX,
            Constraint => i::CONSTRAINT,
            Trigger => i::TRIGGER,
            Phone => i::PHONE,
        }
    }

    /// Its picture, drawn as SQL Server Management Studio draws it, in the
    /// colors of Visual Studio's image library.
    fn svg(self) -> &'static str {
        use ObjectIcon::*;
        match self {
            Server => include_str!("../../../assets/sql-icons/server.svg"),
            Database => include_str!("../../../assets/sql-icons/database.svg"),
            Table => include_str!("../../../assets/sql-icons/table.svg"),
            View => include_str!("../../../assets/sql-icons/view.svg"),
            Procedure => include_str!("../../../assets/sql-icons/procedure.svg"),
            Function => include_str!("../../../assets/sql-icons/function.svg"),
            Synonym => include_str!("../../../assets/sql-icons/synonym.svg"),
            Type => include_str!("../../../assets/sql-icons/type.svg"),
            Schema => include_str!("../../../assets/sql-icons/schema.svg"),
            User => include_str!("../../../assets/sql-icons/user.svg"),
            Column => include_str!("../../../assets/sql-icons/column.svg"),
            Key => include_str!("../../../assets/sql-icons/key.svg"),
            Index => include_str!("../../../assets/sql-icons/index.svg"),
            Constraint => include_str!("../../../assets/sql-icons/constraint.svg"),
            Trigger => include_str!("../../../assets/sql-icons/trigger.svg"),
            Phone => include_str!("../../../assets/sql-icons/phone.svg"),
        }
    }
}

/// Object icons drawn so far, by icon, size in pixels and dark theme.
#[derive(Clone, Default)]
struct ObjectIcons(std::collections::HashMap<(ObjectIcon, u32, bool), Option<egui::TextureHandle>>);

/// The side of an object icon, in points.
const OBJECT_ICON: f32 = 16.0;

/// `icon` drawn `side` pixels square; on a dark theme with its outline and
/// background colors swapped as Visual Studio swaps them.
fn object_image(icon: ObjectIcon, side: u32, dark: bool) -> Option<egui::ColorImage> {
    let mut svg = icon.svg().to_owned();
    if dark {
        for (light, dark) in [("#424242", "#C8C8C8"), ("#F6F6F6", "#2D2D30"), ("#00539C", "#3794FF"), ("#652D90", "#B180D7")] {
            svg = svg.replace(light, dark);
        }
    }
    let tree = resvg::usvg::Tree::from_str(&svg, &resvg::usvg::Options::default(), &resvg::usvg::Resolvers::default()).ok()?;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(side, side)?;
    let scale = side as f32 / tree.size().width().max(tree.size().height());
    resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    Some(egui::ColorImage::from_rgba_premultiplied([side as usize, side as usize], pixmap.data()))
}

/// Draws `icon` centered on `c`, `OBJECT_ICON` points square.
pub(crate) fn object_icon(p: &Painter, c: Pos2, theme: &Theme, icon: ObjectIcon) {
    let ctx = p.ctx();
    let side = (OBJECT_ICON * ctx.pixels_per_point()).round().max(1.0) as u32;
    let key = (icon, side, theme.dark);
    let id = Id::unique("object-icons");
    let texture = ctx.data_mut(|d| d.get_temp::<ObjectIcons>(id).and_then(|icons| icons.0.get(&key).cloned()));
    let texture = texture.unwrap_or_else(|| {
        let texture = object_image(icon, side, theme.dark)
            .map(|image| ctx.load_texture(format!("object-icon-{icon:?}-{side}-{}", theme.dark), image, egui::TextureOptions::LINEAR));
        ctx.data_mut(|d| d.get_temp_mut_or_default::<ObjectIcons>(id).0.insert(key, texture.clone()));
        texture
    });
    if let Some(texture) = texture {
        let rect = Rect::from_center_size(c, vec2(OBJECT_ICON, OBJECT_ICON));
        p.image(texture.id(), rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
    }
}

pub(crate) fn item_icon(p: &Painter, c: Pos2, theme: &Theme, name: &str, is_dir: bool) {
    if is_dir {
        folder_icon(p, c, theme.folder, theme.folder_edge);
    } else if crate::containers::opens_name(name.rsplit(['/', '\\']).next().unwrap_or(name)) {
        zip_icon(p, c, theme.accent);
    } else if let Some(icon) = file_type_icon(name) {
        type_icon(p, c, theme, icon, file_type_color(name, theme));
    } else {
        file_icon(p, c, theme.file_icon);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileTypeIcon {
    Archive, Text, Word, Pdf, Spreadsheet, Excel, Presentation, Image, VectorImage, Audio, Video,
    Code, Rust, C, Cpp, Python, Data, Settings, Terminal, Application, Database,
}

fn file_type_icon(name: &str) -> Option<FileTypeIcon> {
    use FileTypeIcon::*;
    let (_, ext) = split_ext(name, false);
    let ext = ext.to_ascii_lowercase();
    match ext.as_str() {
        "7z" | "bz2" | "gz" | "iso" | "vhdx" | "rar" | "tar" | "tbz" | "tbz2" | "tgz" | "txz" | "tzst" | "xz" | "zst" => Some(Archive),
        "doc" | "docx" => Some(Word),
        "epub" | "md" | "odt" | "rtf" | "txt" => Some(Text),
        "pdf" => Some(Pdf),
        "xls" | "xlsx" => Some(Excel),
        "csv" | "ods" => Some(Spreadsheet),
        "odp" | "ppt" | "pptx" => Some(Presentation),
        "avif" | "bmp" | "gif" | "ico" | "jpeg" | "jpg" | "png" | "tif" | "tiff" | "webp" => Some(Image),
        "svg" => Some(VectorImage),
        "aac" | "flac" | "m4a" | "mp3" | "ogg" | "opus" | "wav" => Some(Audio),
        "avi" | "m4v" | "mkv" | "mov" | "mp4" | "webm" => Some(Video),
        "rs" => Some(Rust),
        "c" | "h" => Some(C),
        "cc" | "cpp" | "hpp" => Some(Cpp),
        "py" => Some(Python),
        "cs" | "css" | "go" | "html" | "java" | "js" | "jsx" | "kt" |
        "php" | "rb" | "smithy" | "swift" | "ts" | "tsx" => Some(Code),
        "json" | "xml" | "yaml" | "yml" => Some(Data),
        "ini" | "lock" | "toml" => Some(Settings),
        "bat" | "cmd" | "ps1" | "sh" => Some(Terminal),
        "com" | "dll" | "exe" | "msi" => Some(Application),
        "db" | "sqlite" | "sqlite3" | "sql" => Some(Database),
        _ => None,
    }
}

fn file_type_color(name: &str, theme: &Theme) -> Color32 {
    let (_, ext) = split_ext(name, false);
    let color = match ext.to_ascii_lowercase().as_str() {
        "doc" | "docx" => (43, 87, 154),
        "xls" | "xlsx" => (33, 115, 70),
        "ppt" | "pptx" => (196, 62, 28),
        "pdf" => (204, 42, 42),
        "odt" => (46, 118, 167), "ods" => (60, 139, 86), "odp" => (205, 112, 38),
        "txt" => (104, 119, 132), "md" => (65, 110, 169), "rtf" => (86, 139, 140), "epub" => (153, 94, 146),
        "csv" => (65, 142, 113),
        "png" => (144, 82, 176), "jpg" | "jpeg" => (48, 132, 113), "gif" => (191, 83, 132),
        "svg" => (201, 140, 27), "webp" => (39, 139, 161), "bmp" => (91, 123, 170),
        "ico" => (103, 105, 179), "avif" => (169, 91, 137), "tif" | "tiff" => (110, 138, 72),
        "mp3" => (176, 76, 148), "wav" => (73, 125, 186), "flac" => (118, 100, 177),
        "ogg" | "opus" => (170, 105, 67), "aac" | "m4a" => (181, 79, 111),
        "mp4" | "m4v" => (196, 90, 77), "mkv" => (124, 91, 173), "mov" => (61, 127, 176),
        "avi" => (100, 145, 86), "webm" => (78, 141, 130),
        "rs" => (183, 83, 35), "c" | "h" => (77, 120, 170), "cc" | "cpp" | "hpp" => (0, 89, 156),
        "cs" => (126, 67, 161), "py" => (55, 116, 167), "js" | "jsx" => (183, 143, 24),
        "ts" | "tsx" => (49, 120, 198), "go" => (0, 144, 169), "java" => (191, 88, 52),
        "html" => (209, 99, 43), "css" => (51, 117, 190), "kt" => (151, 91, 186),
        "php" => (109, 111, 176), "rb" => (190, 53, 53), "swift" => (225, 107, 46),
        "smithy" => (172, 111, 43),
        "json" => (172, 137, 39), "xml" => (204, 116, 43), "yaml" | "yml" => (175, 76, 89),
        "toml" => (150, 100, 75), "ini" => (104, 126, 146), "lock" => (147, 120, 65),
        "sh" | "bat" | "cmd" => (91, 143, 86), "ps1" => (54, 105, 173),
        "exe" | "com" | "msi" => (83, 111, 177), "dll" => (123, 104, 164),
        "db" | "sqlite" | "sqlite3" | "sql" => (49, 127, 158),
        "7z" => (125, 91, 153), "rar" => (159, 99, 151), "tar" => (165, 118, 69),
        "gz" | "tgz" => (180, 119, 55), "xz" | "txz" => (91, 130, 157), "bz2" | "tbz" | "tbz2" => (133, 134, 72),
        "zst" | "tzst" => (78, 120, 120), "iso" | "vhdx" => (96, 110, 150),
        _ => return theme.file_icon,
    };
    icon_contrast_color(Color32::from_rgb(color.0, color.1, color.2), theme)
}

fn icon_contrast_color(color: Color32, theme: &Theme) -> Color32 {
    use std::{cell::RefCell, collections::HashMap};
    use crate::theme::{contrast, fix_contrast, over};

    type Cache = Option<([Color32; 4], HashMap<Color32, Color32>)>;
    // Contrast adjustment is expensive; reuse it while the theme surfaces are unchanged.
    thread_local! {
        static CACHE: RefCell<Cache> = const { RefCell::new(None) };
    }
    // Under High Contrast: the text color, as every icon.
    if theme.high_contrast.is_some() {
        return theme.file_icon;
    }
    let surfaces = [theme.panel, over(theme.selection, theme.panel), over(theme.selection_inactive, theme.panel), theme.file_icon];
    CACHE.with_borrow_mut(|cache| {
        let (cached_surfaces, colors) = cache.get_or_insert_with(|| (surfaces, HashMap::new()));
        if *cached_surfaces != surfaces {
            *cached_surfaces = surfaces;
            colors.clear();
        }
        *colors.entry(color).or_insert_with(|| {
            let mut adjusted = color;
            for _ in 0..2 {
                for &surface in &surfaces[..3] {
                    adjusted = fix_contrast(adjusted, surface, 3.1);
                }
            }
            if surfaces[..3].iter().all(|&surface| contrast(adjusted, surface) >= 3.0) {
                adjusted
            } else {
                theme.file_icon
            }
        })
    })
}

fn type_icon(p: &Painter, c: Pos2, theme: &Theme, icon: FileTypeIcon, color: Color32) {
    use FileTypeIcon::*;
    let ink = Stroke::new(1.3, theme.file_icon);
    let accent = Stroke::new(1.3, color);
    let line = |points: &[(f32, f32)], stroke| {
        p.add(Shape::line(points.iter().map(|&(x, y)| c + vec2(x, y)).collect(), stroke));
    };
    let box_at = |size| Rect::from_center_size(c, size);
    match icon {
        Archive => zip_icon(p, c, color),
        Text | Word | Pdf => {
            line(&[(-5.0, -6.5), (2.0, -6.5), (5.0, -3.5), (5.0, 6.5), (-5.0, 6.5), (-5.0, -6.5)], ink);
            line(&[(2.0, -6.5), (2.0, -3.5), (5.0, -3.5)], ink);
            if icon == Word {
                line(&[(-3.0, -1.5), (-2.0, 3.5), (-0.5, 0.0), (1.0, 3.5), (2.5, -1.5)], accent);
            } else if icon == Pdf {
                line(&[(-3.0, 3.5), (-1.0, 1.0), (0.5, -2.0), (1.5, 1.0), (3.0, 3.5), (-3.0, 3.5)], accent);
            } else {
                for y in [-1.0, 1.5, 4.0] {
                    p.line_segment([c + vec2(-3.0, y), c + vec2(2.5, y)], accent);
                }
            }
        }
        Spreadsheet | Excel => {
            p.rect_stroke(box_at(vec2(12.0, 13.0)), 1.0, ink, egui::StrokeKind::Middle);
            if icon == Excel {
                p.line_segment([c + vec2(0.0, -6.0), c + vec2(0.0, 6.0)], accent);
                for y in [-2.0, 2.0] {
                    p.line_segment([c + vec2(0.0, y), c + vec2(5.5, y)], accent);
                }
                p.line_segment([c + vec2(-5.0, -3.0), c + vec2(-1.0, 3.0)], accent);
                p.line_segment([c + vec2(-1.0, -3.0), c + vec2(-5.0, 3.0)], accent);
            } else {
                for x in [-2.0, 2.0] {
                    p.line_segment([c + vec2(x, -6.0), c + vec2(x, 6.0)], accent);
                }
                for y in [-2.0, 2.0] {
                    p.line_segment([c + vec2(-5.5, y), c + vec2(5.5, y)], accent);
                }
            }
        }
        Presentation => {
            p.rect_stroke(Rect::from_center_size(c + vec2(0.0, -1.5), vec2(13.0, 9.0)), 1.0, ink, egui::StrokeKind::Middle);
            line(&[(-3.5, 1.0), (-1.0, -2.0), (1.0, -0.5), (3.5, -4.0)], accent);
            line(&[(0.0, 3.0), (0.0, 5.5), (-3.0, 6.5)], ink);
            p.line_segment([c + vec2(0.0, 5.5), c + vec2(3.0, 6.5)], ink);
        }
        Image => {
            p.rect_stroke(box_at(vec2(13.0, 11.0)), 1.5, ink, egui::StrokeKind::Middle);
            p.circle_filled(c + vec2(3.0, -2.5), 1.2, color);
            line(&[(-5.5, 4.5), (-2.0, 0.0), (0.0, 2.0), (1.5, 0.5), (5.5, 4.5)], accent);
        }
        VectorImage => {
            line(&[(-5.0, 4.0), (-3.0, -3.0), (3.0, -3.0), (5.0, 4.0)], accent);
            for (x, y) in [(-5.0, 4.0), (-3.0, -3.0), (3.0, -3.0), (5.0, 4.0)] {
                p.circle_stroke(c + vec2(x, y), 1.5, ink);
            }
        }
        Audio => {
            line(&[(-1.5, 3.5), (-1.5, -4.5), (4.0, -6.0), (4.0, 1.5)], ink);
            p.line_segment([c + vec2(-1.5, -2.0), c + vec2(4.0, -3.5)], accent);
            p.circle_filled(c + vec2(-3.0, 4.0), 2.0, color);
            p.circle_filled(c + vec2(2.5, 2.0), 2.0, color);
        }
        Video => {
            p.rect_stroke(box_at(vec2(13.0, 11.0)), 1.5, ink, egui::StrokeKind::Middle);
            p.add(Shape::convex_polygon(
                vec![c + vec2(-2.0, -3.5), c + vec2(4.0, 0.0), c + vec2(-2.0, 3.5)],
                color, Stroke::NONE,
            ));
        }
        Code => {
            line(&[(-3.0, -4.0), (-6.0, 0.0), (-3.0, 4.0)], ink);
            line(&[(3.0, -4.0), (6.0, 0.0), (3.0, 4.0)], ink);
            p.line_segment([c + vec2(1.5, -6.0), c + vec2(-1.5, 6.0)], accent);
        }
        Rust => {
            let points = (0..24).map(|i| {
                let angle = i as f32 * std::f32::consts::TAU / 24.0;
                let radius = if i % 3 == 0 { 6.5 } else { 5.2 };
                c + vec2(angle.cos(), angle.sin()) * radius
            }).collect();
            p.add(Shape::closed_line(points, accent));
            line(&[(-2.0, 3.0), (-2.0, -3.0), (1.0, -3.0), (2.0, -2.0), (2.0, -0.5), (-2.0, -0.5)], ink);
            p.line_segment([c + vec2(0.0, -0.5), c + vec2(2.5, 3.0)], ink);
        }
        C | Cpp => {
            line(&[(-3.0, -6.0), (3.0, -6.0), (6.0, 0.0), (3.0, 6.0), (-3.0, 6.0), (-6.0, 0.0), (-3.0, -6.0)], accent);
            line(&[(0.0, -3.0), (-2.0, -3.0), (-3.5, -1.5), (-3.5, 1.5), (-2.0, 3.0), (0.0, 3.0)], ink);
            if icon == Cpp {
                for x in [1.5, 4.0] {
                    p.line_segment([c + vec2(x - 0.8, 0.0), c + vec2(x + 0.8, 0.0)], ink);
                    p.line_segment([c + vec2(x, -0.8), c + vec2(x, 0.8)], ink);
                }
            }
        }
        Python => {
            let yellow = Stroke::new(1.8, icon_contrast_color(Color32::from_rgb(210, 164, 40), theme));
            let blue = Stroke::new(1.8, color);
            line(&[(4.0, -4.5), (1.5, -5.5), (-2.5, -5.5), (-3.5, -4.0), (-3.5, -1.0), (2.0, -1.0), (3.5, 0.0)], blue);
            line(&[(-4.0, 4.5), (-1.5, 5.5), (2.5, 5.5), (3.5, 4.0), (3.5, 1.0), (-2.0, 1.0), (-3.5, 0.0)], yellow);
        }
        Data => {
            line(&[(-3.5, -6.0), (-5.0, -6.0), (-5.0, -2.0), (-6.5, 0.0), (-5.0, 2.0), (-5.0, 6.0), (-3.5, 6.0)], ink);
            line(&[(3.5, -6.0), (5.0, -6.0), (5.0, -2.0), (6.5, 0.0), (5.0, 2.0), (5.0, 6.0), (3.5, 6.0)], ink);
            for y in [-3.0, 0.0, 3.0] {
                p.circle_filled(c + vec2(0.0, y), 1.0, color);
            }
        }
        Settings => {
            p.circle_stroke(c, 4.1, accent);
            p.circle_stroke(c, 1.5, ink);
            for i in 0..8 {
                let angle = i as f32 * std::f32::consts::TAU / 8.0;
                let direction = vec2(angle.cos(), angle.sin());
                p.line_segment([c + direction * 4.2, c + direction * 6.3], accent);
            }
        }
        Terminal => {
            p.rect_stroke(box_at(vec2(13.0, 11.0)), 1.5, ink, egui::StrokeKind::Middle);
            line(&[(-4.0, -2.5), (-1.0, 0.0), (-4.0, 2.5)], accent);
            p.line_segment([c + vec2(0.5, 3.0), c + vec2(4.5, 3.0)], accent);
        }
        Application => {
            p.rect_stroke(box_at(vec2(13.0, 11.0)), 1.5, ink, egui::StrokeKind::Middle);
            p.line_segment([c + vec2(-6.0, -2.5), c + vec2(6.0, -2.5)], ink);
            p.add(Shape::convex_polygon(
                vec![c + vec2(-1.5, -1.0), c + vec2(3.0, 1.5), c + vec2(-1.5, 4.0)],
                color, Stroke::NONE,
            ));
        }
        Database => {
            p.add(Shape::ellipse_stroke(c + vec2(0.0, -4.0), vec2(5.5, 2.5), ink));
            p.line_segment([c + vec2(-5.5, -4.0), c + vec2(-5.5, 4.0)], ink);
            p.line_segment([c + vec2(5.5, -4.0), c + vec2(5.5, 4.0)], ink);
            line(&[(-5.5, 0.0), (-4.0, 1.5), (0.0, 2.0), (4.0, 1.5), (5.5, 0.0)], accent);
            line(&[(-5.5, 4.0), (-4.0, 5.5), (0.0, 6.0), (4.0, 5.5), (5.5, 4.0)], ink);
        }
    }
}

/// The side of a link's badge, in points.
const LINK_BADGE: f32 = 8.0;

/// Marks the icon centered on `c` as a link's (symbolic, or a junction): an
/// arrow on a tile over its bottom left corner, as file managers show them.
/// The tile has the panel's color, so the arrow is as clear on any icon and
/// on a selected row.
fn link_badge(p: &Painter, c: Pos2, theme: &Theme) {
    let c = c + vec2(-3.5, 3.5);
    p.rect(
        Rect::from_center_size(c, vec2(LINK_BADGE, LINK_BADGE)),
        1.5,
        theme.panel,
        Stroke::new(1.0_f32, theme.muted),
        egui::StrokeKind::Inside,
    );
    let arrow = Stroke::new(1.2_f32, theme.text);
    let tip = c + vec2(1.7, -1.7);
    p.line_segment([c + vec2(-1.7, 1.7), tip], arrow);
    p.add(Shape::line(vec![tip + vec2(-2.6, 0.0), tip, tip + vec2(0.0, 2.6)], arrow));
}

fn file_icon(p: &Painter, c: Pos2, color: Color32) {
    let r = Rect::from_center_size(c, vec2(10.0, 13.0));
    p.rect_stroke(r, 2.0, Stroke::new(1.2_f32, color), egui::StrokeKind::Middle);
    p.hline(r.left() + 2.5..=r.right() - 2.5, r.top() + 4.5, Stroke::new(1.0_f32, color.gamma_multiply(0.7)));
    p.hline(r.left() + 2.5..=r.right() - 2.5, r.top() + 7.5, Stroke::new(1.0_f32, color.gamma_multiply(0.7)));
}

pub(crate) fn zip_icon(p: &Painter, c: Pos2, color: Color32) {
    let r = Rect::from_center_size(c, vec2(10.0, 13.0));
    p.rect_stroke(r, 2.0, Stroke::new(1.2_f32, color), egui::StrokeKind::Middle);
    p.add(Shape::line(
        vec![
            c + vec2(-1.0, -4.5),
            c + vec2(1.0, -3.0),
            c + vec2(-1.0, -1.5),
            c + vec2(1.0, 0.0),
            c + vec2(-1.0, 1.5),
        ],
        Stroke::new(1.0_f32, color),
    ));
    p.rect_filled(Rect::from_center_size(c + vec2(0.0, 3.5), vec2(2.5, 2.5)), 0.5, color);
}

/// Rounding of the panel's corners.
pub(crate) const PANEL_ROUND: f32 = 8.0;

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
pub(crate) fn outline(painter: &egui::Painter, outer: Rect, attached: Option<(f32, f32)>, fill: Color32, stroke: Stroke) {
    painter.extend(outline_shapes(outer, attached, fill, stroke));
}

/// The shapes `outline` draws.
fn outline_shapes(outer: Rect, attached: Option<(f32, f32)>, fill: Color32, stroke: Stroke) -> Vec<egui::Shape> {
    let r = PANEL_ROUND;
    let square = attached.is_some_and(|(x0, _)| x0 <= outer.left() + 0.5);
    let nw = if square { 0.0 } else { r };
    let corners = egui::epaint::CornerRadiusF32 { nw, ne: r, sw: r, se: r };
    // The stroke is drawn inside `outer` (egui centers strokes on the line),
    // so no part of it can be clipped by the surrounding area.
    vec![egui::Shape::Rect(egui::epaint::RectShape::filled(outer, corners, fill)), border_shape(outer, attached, stroke)]
}

/// Both sides as one panel (a list and the quick view beside it, or the
/// two lists of compare mode): a surface and a border round both, open
/// under the current tab of each list (`attached`, left to right), and a
/// line between them in the gap `gap` (where the splitter is), with the line
/// above their footers carried across it. `strip`: the height of a bar
/// across both at the bottom (compare mode's), below a line of its own.
pub(crate) fn joined_outline(outer: Rect, attached: &[(f32, f32)], gap: std::ops::RangeInclusive<f32>, strip: f32, theme: &Theme) -> egui::Shape {
    let mut shapes = open_outline(outer, attached, theme);
    let line = Stroke::new(1.0_f32, theme.border);
    let x = (gap.start() + gap.end()) / 2.0;
    let panels_bottom = outer.bottom() - strip;
    shapes.push(egui::Shape::vline(x, outer.top() + 1.0..=panels_bottom - 1.0, line));
    shapes.push(egui::Shape::hline(gap.start() - 1.0..=gap.end() + 1.0, panels_bottom - FOOTER_H, line));
    if strip > 0.0 {
        shapes.push(egui::Shape::hline(outer.left() + 1.0..=outer.right() - 1.0, panels_bottom, line));
    }
    egui::Shape::Vec(shapes)
}

/// One panel across both sides whose content draws its own lines (files
/// compared in the panels): the surface and the border, open under the
/// tabs `attached` (left to right).
pub(crate) fn joined_surface(outer: Rect, attached: &[(f32, f32)], theme: &Theme) -> egui::Shape {
    egui::Shape::Vec(open_outline(outer, attached, theme))
}

/// A surface and an active border open under each of the tabs `attached`.
fn open_outline(outer: Rect, attached: &[(f32, f32)], theme: &Theme) -> Vec<egui::Shape> {
    let stroke = Stroke::new(1.0_f32, theme.border_active);
    let r = PANEL_ROUND;
    let square = attached.first().is_some_and(|(x0, _)| *x0 <= outer.left() + 0.5);
    let nw = if square { 0.0 } else { r };
    let corners = egui::epaint::CornerRadiusF32 { nw, ne: r, sw: r, se: r };
    let mut shapes = vec![egui::Shape::Rect(egui::epaint::RectShape::filled(outer, corners, theme.panel))];
    match attached {
        [] => shapes.push(border_shape(outer, None, stroke)),
        [.., last] => {
            // Round from the last tab to the first (as `border`), then the
            // top border between the tabs.
            let first = attached[0];
            shapes.push(border_shape(outer, Some((first.0, last.1)), stroke));
            let y = outer.top() + stroke.width / 2.0;
            for w in attached.windows(2) {
                if w[1].0 > w[0].1 {
                    shapes.push(egui::Shape::hline(w[0].1 - 0.5..=w[1].0 + 0.5, y, stroke));
                }
            }
        }
    }
    shapes
}

/// The border of `outer` (stroked half its width inside), open under the
/// current tab (see `outline`).
fn border(painter: &egui::Painter, outer: Rect, attached: Option<(f32, f32)>, stroke: Stroke) {
    painter.add(border_shape(outer, attached, stroke));
}

fn border_shape(outer: Rect, attached: Option<(f32, f32)>, stroke: Stroke) -> egui::Shape {
    let r = PANEL_ROUND;
    let square = attached.is_some_and(|(x0, _)| x0 <= outer.left() + 0.5);
    let b = outer.shrink(stroke.width / 2.0);
    let Some((x0, x1)) = attached else {
        return egui::Shape::Rect(egui::epaint::RectShape::stroke(b, r, stroke, egui::StrokeKind::Middle));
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
    egui::Shape::line(points, stroke)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cells_tip_shows_under_the_cell_not_the_rows_start() {
        let ctx = egui::Context::default();
        let row = Rect::from_min_size(pos2(10.0, 50.0), vec2(600.0, 20.0));
        let cell = Rect::from_min_max(pos2(400.0, 50.0), pos2(520.0, 70.0));
        let mut id = None;
        for i in 0..12 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 400.0))),
                time: Some(i as f64 * 0.2),
                // Moved there once, then resting (as tips wait for).
                events: if i == 0 { vec![egui::Event::PointerMoved(pos2(450.0, 60.0))] } else { vec![] },
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                let resp = ui.interact(row, egui::Id::unique("row"), Sense::click());
                id = Some(resp.id);
                hover_text_at(resp, cell, "(NEXT VALUE FOR [dbo].[seqAspNetRoleClaims])");
            })
            .drop_without_applying_deltas();
        }
        let tip = ctx.memory(|m| m.area_rect(egui::Tooltip::tooltip_id(id.unwrap(), 0))).expect("a tip shown");
        assert!((tip.left() - cell.left()).abs() < 2.0, "{tip:?}: from the cell's left edge");
        assert!(tip.top() >= cell.bottom(), "{tip:?}: below it");
    }

    #[test]
    fn a_value_too_wide_for_its_column_is_known_as_cut() {
        // (So the row shows it whole on hover.)
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            let font = FontId::proportional(12.0);
            assert!(layout_line(ui, "Default schema of a user", font.clone(), Color32::WHITE, 30.0).elided);
            assert!(!layout_line(ui, "dbo", font.clone(), Color32::WHITE, 300.0).elided);
            // As the grid cuts its cells, and a cut galley still holds the
            // whole text: only `elided` tells.
            let g = elide_end(ui, "0x1F8B0800000000000400EDBD07601C", font, Color32::WHITE, 40.0);
            assert!(g.elided);
            assert_eq!(g.text(), "0x1F8B0800000000000400EDBD07601C");
        })
        .drop_without_applying_deltas();
    }

    #[test]
    fn every_object_icon_draws_in_light_and_dark_themes() {
        use ObjectIcon::*;
        for icon in [Server, Database, Table, View, Procedure, Function, Synonym, Type, Schema, User, Column, Key, Index, Constraint, Trigger, Phone] {
            assert_eq!(ObjectIcon::from_name(icon.name()), Some(icon));
            for dark in [false, true] {
                let image = object_image(icon, 32, dark).unwrap_or_else(|| panic!("{icon:?} doesn't draw"));
                let drawn = image.pixels().iter().filter(|p| p.a() > 0).count();
                assert!(drawn > 60, "{icon:?} (dark {dark}): {drawn} pixels");
            }
        }
    }

    #[test]
    fn text_columns_without_a_width_take_the_width_that_fits_them() {
        let columns = Columns::new(vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef::new("type", "Type", ColumnType::Text),
        ]);
        let width = |l: &ColLayout| l.cells.iter().find(|c| c.kind == ColumnType::Text).map(|c| c.x1 - c.x0).unwrap();
        let fitted = ColLayout::new(800.0, &columns, &[(1, 52.0)]);
        assert_eq!(width(&fitted), 52.0);
        let unfitted = ColLayout::new(800.0, &columns, &[]);
        assert!(width(&unfitted) > 52.0);
    }

    #[test]
    fn narrow_panels_scroll_columns_instead_of_dropping_them() {
        let columns = Columns::new(vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef::new("ext", "Ext", ColumnType::Ext),
            ColumnDef::new("size", "Size", ColumnType::Size),
            ColumnDef::new("modified", "Modified", ColumnType::DateTime),
        ]);
        let name_w = |l: &ColLayout| l.cells.iter().find(|c| c.kind == ColumnType::Name).map(|c| c.x1 - c.x0).unwrap();
        // Room enough: Name takes what the others leave; nothing to scroll.
        let wide = ColLayout::new(800.0, &columns, &[]);
        assert_eq!(wide.cells.len(), 4);
        assert!(name_w(&wide) > ColLayout::NAME_MIN);
        assert!((wide.content_width() - 800.0).abs() < 0.5);
        // Too narrow: every column stays, Name at its minimum, wider than the panel.
        let narrow = ColLayout::new(250.0, &columns, &[]);
        assert_eq!(narrow.cells.len(), 4, "no column is dropped");
        assert_eq!(name_w(&narrow), ColLayout::NAME_MIN);
        assert!(narrow.content_width() > 250.0);
        assert!(narrow.show_ext);
    }
    use xcmd_protocol::{ColumnDef, Entry, Kind};

    fn panel_with(names: &[&str]) -> Panel {
        let columns = Arc::new(Columns::new(vec![ColumnDef::new("name", "Name", ColumnType::Name)]));
        let mut listing = Listing::new("/x".to_owned(), None, Sort::default(), false, columns);
        let entry = |n: &str| Entry { name: n.to_owned(), kind: Kind::File, hidden: false, link: false, values: Vec::new() };
        listing.apply_items(names.iter().map(|n| entry(n)).collect());
        listing.finish(Some("/".to_owned()));
        listing.refresh_view();
        Panel::new(1, listing, "/".to_owned())
    }

    /// Items that come and go by themselves go around what is in view.
    #[test]
    fn rows_stay_in_place_when_the_folder_changes() {
        let entry = |n: String| Entry { name: n, kind: Kind::File, hidden: false, link: false, values: Vec::new() };
        let all = |skip: &[usize], more: &[&str]| -> Vec<Entry> {
            (0..100).filter(|i| !skip.contains(i)).map(|i| entry(format!("m{i:02}"))).chain(more.iter().map(|n| entry(n.to_string()))).collect()
        };
        let names: Vec<String> = (0..100).map(|i| format!("m{i:02}")).collect();
        // The cursor at item 40 (row 41, after ".."), rows 30 to 50 in view.
        let panel = |cursor: &str| {
            let mut p = panel_with(&names.iter().map(String::as_str).collect::<Vec<_>>());
            p.row_height = 20.0;
            p.viewport_h = 400.0;
            p.select_name(cursor);
            (p.scroll_offset, p.visible, p.scroll_to_cursor) = (605.0, 30..51, false);
            p
        };
        let state = |p: &Panel| (p.cursor_name().unwrap(), p.scroll_offset, p.scroll_to_cursor);

        let mut p = panel("m40");
        assert!(!p.replace_items(all(&[], &[])));
        assert_eq!(state(&p), ("m40".into(), 605.0, false));
        // Two added above, one gone above, some below.
        assert!(p.replace_items(all(&[3, 60, 61], &["a1", "a2", "z"])));
        assert_eq!(state(&p), ("m40".into(), 625.0, false));
        // The cursor's item gone: on the next one, in its place.
        let mut p = panel("m40");
        assert!(p.replace_items(all(&[40], &["a1"])));
        assert_eq!((state(&p).0, p.cursor), ("m41".into(), 42));
        // The last items gone, the cursor's too: on the one before.
        let mut p = panel("m99");
        assert!(p.replace_items(all(&[98, 99], &[])));
        assert_eq!(state(&p), ("m97".into(), 605.0, false));
        // The cursor out of view: the first row in view stays, and nothing
        // scrolls to the cursor.
        let mut p = panel("m02");
        assert!(p.replace_items(all(&[10, 11, 12], &[])));
        assert_eq!(state(&p), ("m02".into(), 545.0, false));
        // On "..": it stays at the top.
        let mut p = panel(UP_NAME);
        (p.scroll_offset, p.visible) = (0.0, 0..20);
        assert!(p.replace_items(all(&[], &["a1"])));
        assert_eq!(state(&p), (UP_NAME.into(), 0.0, false));
    }

    /// Going up from a folder that scrolls only a little to a much longer
    /// one: at once at the folder left, and staying there.
    #[test]
    fn going_up_from_a_folder_that_scrolls_goes_straight_to_its_row() {
        let listing = |prefix: &str, n: usize| {
            let names: Vec<String> = (0..n).map(|i| format!("{prefix}{i:03}")).collect();
            panel_with(&names.iter().map(String::as_str).collect::<Vec<_>>()).listing
        };
        // Too few items to scroll, a few too many, and many.
        for (n, scrolled) in [(5, false), (40, false), (40, true), (300, true)] {
            let mut panel = panel_with(&[]);
            panel.reset(listing("in", n), None);
            let ctx = egui::Context::default();
            let mut time = 0.0;
            let mut frame = |panel: &mut Panel| {
                time += 1.0 / 60.0;
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(700.0, 500.0))),
                    time: Some(time), ..Default::default()
                };
                ctx.run_ui(input, |ui| {
                    panel.show(ui, 0, None, None, true, true, false, &Theme::light());
                }).drop_without_applying_deltas();
                panel.scroll_offset
            };
            frame(&mut panel);
            if scrolled {
                panel.move_cursor(Move::End);
            }
            frame(&mut panel);
            panel.reset(listing("up", 200), Some("up150".into()));
            let row = panel.cursor;
            let offsets: Vec<f32> = (0..30).map(|_| frame(&mut panel)).collect();
            // The cursor's row is the last one in view (whole pixels).
            let expected = (row + 1) as f32 * panel.row_height - panel.viewport_h;
            assert!(offsets.iter().all(|o| (o - expected).abs() < 1.0), "from {n} items: {offsets:?}, not {expected}");
        }
    }

    #[test]
    fn a_folders_error_is_shown_whole_and_can_be_copied() {
        let mut panel = panel_with(&[]);
        let message = format!("Can't reach OMEN: invalid peer certificate: UnknownIssuer. {}", "More detail. ".repeat(40));
        panel.listing.fail(message.clone());
        let ctx = egui::Context::default();
        let input = |size: egui::Vec2, time, events| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            time: Some(time), events, ..Default::default()
        };
        let output = ctx.run_ui(input(vec2(700.0, 500.0), 0.0, vec![]), |ui| {
            panel.show(ui, 1, None, None, true, true, false, &Theme::light());
        });
        // The whole of it, wrapped over lines, and its button.
        let texts: Vec<String> = output.shapes.iter().filter_map(|s| match &s.shape {
            Shape::Text(t) => Some(t.galley.text().to_owned()),
            _ => None,
        }).collect();
        output.drop_without_applying_deltas();
        let shown = texts.iter().find(|t| t.starts_with("Can't reach OMEN")).expect("the message");
        assert_eq!(shown, &message, "whole, not cut");
        assert!(texts.iter().any(|t| t == "Copy error"));
        // Its button copies it.
        let at = {
            let out = ctx.run_ui(input(vec2(700.0, 500.0), 0.1, vec![]), |ui| {
                panel.show(ui, 1, None, None, true, true, false, &Theme::light());
            });
            let rect = out.shapes.iter().find_map(|s| match &s.shape {
                Shape::Text(t) if t.galley.text() == "Copy error" => Some(Rect::from_min_size(t.pos, t.galley.size())),
                _ => None,
            });
            out.drop_without_applying_deltas();
            rect.unwrap().center()
        };
        let click = |pressed| egui::Event::PointerButton { pos: at, button: PointerButton::Primary, pressed, modifiers: Default::default() };
        let mut actions = Vec::new();
        let mut copied = false;
        for (i, events) in [vec![egui::Event::PointerMoved(at)], vec![click(true)], vec![click(false)]].into_iter().enumerate() {
            let out = ctx.run_ui(input(vec2(700.0, 500.0), 0.2 + i as f64 * 0.05, events), |ui| {
                actions.extend(panel.show(ui, 1, None, None, true, true, false, &Theme::light()));
            });
            copied |= out.platform_output.commands.iter().any(|c| matches!(c, egui::OutputCommand::CopyText(t) if *t == message));
            out.drop_without_applying_deltas();
        }
        assert!(copied, "copied to the clipboard");
        assert!(actions.iter().any(|a| matches!(a, PanelAction::ErrorCopied)));
        // A panel too small for it: no panic.
        ctx.run_ui(input(vec2(120.0, 90.0), 1.0, vec![]), |ui| {
            panel.show(ui, 1, None, None, true, true, false, &Theme::light());
        }).drop_without_applying_deltas();
    }

    #[test]
    fn shift_right_click_uses_system_menu_only_for_local_items_when_supported() {
        for (local, kind) in [(true, Kind::File), (true, Kind::Dir), (false, Kind::File)] {
            let mut panel = panel_with(&["a", "b"]);
            panel.listing.apply_items(vec![Entry {
                name: "b".into(), kind, hidden: false, link: false, values: Vec::new(),
            }]);
            panel.listing.refresh_view();
            panel.local_paths = local;
            let ctx = egui::Context::default();
            let shift = egui::Modifiers { shift: true, ..Default::default() };
            let input = |time, events| egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(500.0, 400.0))),
                time: Some(time), events, ..Default::default()
            };
            ctx.run_ui(input(0.0, vec![]), |ui| {
                panel.show(ui, 1, None, None, true, true, false, &Theme::light());
            }).drop_without_applying_deltas();
            let pos = ctx.read_response(Id::unique(("xcmd-row", 1usize, panel.uid, "b"))).unwrap().rect.center();
            let press = |pressed| egui::Event::PointerButton {
                pos, button: PointerButton::Secondary, pressed, modifiers: shift,
            };
            let mut actions = Vec::new();
            for (step, events) in [
                vec![egui::Event::ModifiersChanged(shift), egui::Event::PointerMoved(pos)],
                vec![press(true)],
                vec![press(false)],
            ].into_iter().enumerate() {
                ctx.run_ui(input(1.0 + step as f64 * 0.05, events), |ui| {
                    actions.extend(panel.show(ui, 1, None, None, true, true, false, &Theme::light()));
                }).drop_without_applying_deltas();
            }
            assert_eq!(panel.cursor_name().as_deref(), Some("b"));
            assert_eq!(
                actions.iter().any(|action| matches!(action, PanelAction::SystemContextMenu { name } if name == "b")),
                cfg!(windows) && local,
            );
            let output = ctx.run_ui(input(1.3, vec![]), |ui| {
                panel.show(ui, 1, None, None, true, true, false, &Theme::light());
            });
            let has_menu = output.shapes.iter().any(|shape| matches!(
                &shape.shape, Shape::Text(text) if text.galley.text() == "Copy to other panel…"
            ));
            output.drop_without_applying_deltas();
            assert_eq!(has_menu, !(cfg!(windows) && local));
        }
    }

    #[test]
    fn an_item_gone_when_the_folder_is_read_again_moves_no_cursor_past_the_list() {
        let mut p = panel_with(&["a", "b", "c"]);
        // Read again (Ctrl+R), with the cursor on the last item; "a" was
        // deleted meanwhile.
        let cached = p.listing.to_cached();
        let columns = p.listing.columns().clone();
        p.reset(Listing::new("/x".into(), Some(cached), Sort::default(), false, columns), None);
        assert!(p.select_name("c"));
        let entry = |n: &str| Entry { name: n.to_owned(), kind: Kind::File, hidden: false, link: false, values: Vec::new() };
        p.listing.apply_items(vec![entry("b"), entry("c")]);
        p.refresh();
        p.finish_listing(Some("/".into()));
        p.refresh();
        assert_eq!(p.cursor_name().as_deref(), Some("c"), "on the same item");
        // The item under the cursor gone: the cursor stays in the list.
        let cached = p.listing.to_cached();
        let columns = p.listing.columns().clone();
        p.reset(Listing::new("/x".into(), Some(cached), Sort::default(), false, columns), None);
        assert!(p.select_name("c"));
        p.listing.apply_items(vec![entry("b")]);
        p.finish_listing(Some("/".into()));
        p.refresh();
        assert_eq!(p.cursor_name().as_deref(), Some("b"));
    }

    #[test]
    fn the_list_and_the_quick_view_are_drawn_as_one_panel() {
        let theme = Theme::light();
        let outer = Rect::from_min_max(pos2(0.0, 30.0), pos2(800.0, 600.0));
        let egui::Shape::Vec(shapes) = joined_outline(outer, &[(10.0, 120.0)], 398.0..=402.0, 0.0, &theme) else { panic!() };
        // One surface round both, with a line between them where the
        // splitter is, from top to bottom.
        assert!(matches!(&shapes[0], egui::Shape::Rect(r) if r.rect == outer && r.fill == theme.panel));
        let between = shapes.iter().any(|s| match s {
            egui::Shape::LineSegment { points, .. } => points[0].x == 400.0 && points[1].x == 400.0 && points[0].y <= 31.0 && points[1].y >= 599.0,
            _ => false,
        });
        assert!(between, "{shapes:?}");
        // Compare mode: open under both lists' tabs, the top border between them.
        let egui::Shape::Vec(shapes) = joined_outline(outer, &[(10.0, 120.0), (410.0, 500.0)], 398.0..=402.0, 28.0, &theme) else { panic!() };
        let between = shapes.iter().any(|s| match s {
            egui::Shape::LineSegment { points, .. } => points[0].x == 119.5 && points[1].x == 410.5 && points[0].y == outer.top() + 0.5,
            _ => false,
        });
        assert!(between, "{shapes:?}");
        // With compare mode's bar at the bottom: a line above it, and the
        // line between the panels ends there.
        let above_bar = |s: &egui::Shape| matches!(s, egui::Shape::LineSegment { points, .. } if points[0].y == 572.0 && points[1].y == 572.0 && points[0].x == 1.0);
        assert!(shapes.iter().any(above_bar), "{shapes:?}");
        assert!(shapes.iter().any(|s| matches!(s, egui::Shape::LineSegment { points, .. } if points[0].x == 400.0 && points[1].y == 571.0)));
    }

    #[test]
    fn the_top_level_shows_its_places_icons() {
        use crate::drives::PlaceIcon;
        let mut panel = panel_with(&[]);
        let mut info = xcmd_plugin_local::info();
        panel.set_plugin_info(&info);
        panel.sep = "\\".into();
        panel.listing.path = String::new();
        panel.place_icons = vec![("E:\\".into(), "E:\\".into(), PlaceIcon::Removable), ("/a%40b".into(), "a@b".into(), PlaceIcon::Profile)];
        assert_eq!(panel.place_icon("E:\\"), Some(PlaceIcon::Removable));
        assert_eq!(panel.place_icon("F:\\"), Some(PlaceIcon::Drive), "just plugged in");
        // A plugin's list, by path or name.
        info.local = false;
        panel.set_plugin_info(&info);
        panel.sep = "/".into();
        assert_eq!(panel.place_icon("a%40b"), Some(PlaceIcon::Profile));
        assert_eq!(panel.place_icon("a@b"), Some(PlaceIcon::Profile));
        assert_eq!(panel.place_icon("new"), None);
        // Below the top: folders and files.
        panel.listing.path = "/x".into();
        assert_eq!(panel.place_icon("a@b"), None);
    }

    #[test]
    fn the_path_starts_with_the_icon_of_its_folder() {
        let mut panel = panel_with(&[]);
        let mut info = xcmd_plugin_local::info();
        info.local = false;
        panel.set_plugin_info(&info);
        panel.location_icon = crate::drives::PlaceIcon::Top(crate::tabs::RootIcon::Terminal);
        let ctx = egui::Context::default();
        let theme = Theme::light();
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(500.0, 400.0))),
                ..Default::default()
            },
            |ui| { panel.show(ui, 0, None, None, true, true, false, &theme); },
        );
        let center = pos2(panel.last_rect.left() + 19.0, panel.last_rect.top() + HEADER_H / 2.0);
        let icon_drawn = output.shapes.iter().any(|shape| matches!(
            &shape.shape,
            Shape::Rect(rect) if rect.rect == Rect::from_center_size(center, vec2(14.0, 11.0))
                && rect.stroke.color == theme.file_icon
        ));
        let path_after_icon = output.shapes.iter().any(|shape| matches!(
            &shape.shape,
            Shape::Text(text) if text.galley.text() == "/x" && text.pos.x > center.x + 7.0
        ));
        output.drop_without_applying_deltas();
        assert!(icon_drawn);
        assert!(path_after_icon);
    }

    #[test]
    fn clicks_on_the_path_go_to_a_folder_above_or_edit_it() {
        // The icon is the drive menu's button: each click opens (or closes) it.
        // "root twice": a double-click on the folder edits the path instead.
        for target in ["icon", "root", "root twice", "current", "blank", "status"] {
            let mut panel = panel_with(&[]);
            let ctx = egui::Context::default();
            let input = |time, events| egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(500.0, 400.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            ctx.run_ui(input(0.0, vec![]), |ui| {
                panel.show(ui, 1, None, None, true, true, false, &Theme::light());
            }).drop_without_applying_deltas();
            let rect = panel.last_rect;
            // "/x", as plain text after the icon: its parts `/` and `x`.
            let slash = ctx.fonts_mut(|f| f.layout_no_wrap("/".into(), FontId::proportional(15.0), Color32::WHITE).size().x);
            let x = match target {
                "icon" => rect.left() + 19.0,
                "root" | "root twice" => rect.left() + 34.0 + slash / 2.0,
                "current" => rect.left() + 34.0 + slash + 3.0,
                "blank" => rect.left() + 250.0,
                _ => rect.right() - 20.0,
            };
            let pos = pos2(x, rect.top() + HEADER_H / 2.0);
            let button = |pressed| egui::Event::PointerButton {
                pos, button: PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
            };
            let mut crumb = None;
            let mut drives = 0;
            let mut steps = vec![vec![egui::Event::PointerMoved(pos)], vec![button(true)], vec![button(false)]];
            if target == "root twice" {
                steps.extend([vec![button(true)], vec![button(false)]]);
            }
            // Then past the double-click time.
            steps.push(vec![]);
            let n = steps.len();
            for (step, events) in steps.into_iter().enumerate() {
                let mut actions = Vec::new();
                let time = if step + 1 == n { 2.0 } else { 1.0 + step as f64 * 0.05 };
                ctx.run_ui(input(time, events), |ui| {
                    actions = panel.show(ui, 1, None, None, true, true, false, &Theme::light());
                }).drop_without_applying_deltas();
                for action in actions {
                    match action {
                        PanelAction::Crumb { plugin, path, select } => crumb = Some((plugin, path, select)),
                        PanelAction::Drives => drives += 1,
                        _ => {}
                    }
                }
            }
            let expected = (target == "root").then(|| (0, "/".to_owned(), Some("x".to_owned())));
            assert_eq!(crumb, expected, "{target}");
            assert_eq!(drives, usize::from(target == "icon"), "{target}");
            assert_eq!(panel.path_edit.is_some(), matches!(target, "current" | "blank" | "root twice"), "{target}");
            if target == "root twice" {
                // A cursor where the click was (at the `/`), nothing selected.
                let state = egui::TextEdit::load_state(&ctx, Id::unique(("xcmd-path-edit", panel.uid))).expect("the field shown");
                let range = state.cursor.char_range().expect("a cursor");
                assert_eq!(range.primary, range.secondary);
                assert!(range.primary.index.0 <= 1, "{:?}", range.primary);
            }
        }
    }

    #[test]
    fn ctrl_or_middle_click_on_a_folder_in_the_path_opens_a_new_tab() {
        let ctrl = egui::Modifiers { ctrl: true, command: true, ..Default::default() };
        let shift = egui::Modifiers { shift: true, ..Default::default() };
        for (button, modifiers, switch) in [(PointerButton::Primary, ctrl, false), (PointerButton::Middle, shift, true), (PointerButton::Middle, egui::Modifiers::NONE, false)] {
            let mut panel = panel_with(&[]);
            let ctx = egui::Context::default();
            let input = |time, events| egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(500.0, 400.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            ctx.run_ui(input(0.0, vec![]), |ui| {
                panel.show(ui, 1, None, None, true, true, false, &Theme::light());
            }).drop_without_applying_deltas();
            // "/x": its top `/`.
            let slash = ctx.fonts_mut(|f| f.layout_no_wrap("/".into(), FontId::proportional(15.0), Color32::WHITE).size().x);
            let pos = pos2(panel.last_rect.left() + 34.0 + slash / 2.0, panel.last_rect.top() + HEADER_H / 2.0);
            let press = |pressed| egui::Event::PointerButton { pos, button, pressed, modifiers };
            let mut actions = Vec::new();
            for (step, events) in [vec![egui::Event::ModifiersChanged(modifiers), egui::Event::PointerMoved(pos)], vec![press(true)], vec![press(false)]].into_iter().enumerate() {
                ctx.run_ui(input(1.0 + step as f64 * 0.05, events), |ui| {
                    actions.extend(panel.show(ui, 1, None, None, true, true, false, &Theme::light()));
                }).drop_without_applying_deltas();
            }
            assert!(
                actions.iter().any(|a| matches!(a, PanelAction::CrumbInNewTab { plugin: 0, path, switch: s } if path == "/" && *s == switch)),
                "{button:?} {modifiers:?}"
            );
            assert!(!actions.iter().any(|a| matches!(a, PanelAction::Crumb { .. })), "not also here");
        }
    }

    #[test]
    fn a_click_on_a_separator_lists_the_folders_before_it() {
        let columns = Arc::new(Columns::new(vec![ColumnDef::new("name", "Name", ColumnType::Name)]));
        let mut listing = Listing::new("/a/b".to_owned(), None, Sort::default(), false, columns);
        listing.finish(Some("/a".to_owned()));
        listing.refresh_view();
        let mut panel = Panel::new(1, listing, "/".to_owned());
        let ctx = egui::Context::default();
        let input = |time, events| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(500.0, 400.0))),
            time: Some(time),
            events,
            ..Default::default()
        };
        let frame = |panel: &mut Panel, time, events| {
            let mut actions = Vec::new();
            ctx.run_ui(input(time, events), |ui| {
                actions = panel.show(ui, 0, None, None, true, true, false, &Theme::light());
            }).drop_without_applying_deltas();
            actions
        };
        frame(&mut panel, 0.0, vec![]);
        let width = |s: &str| ctx.fonts_mut(|f| f.layout_no_wrap(s.into(), FontId::proportional(15.0), Color32::WHITE).size().x);
        // "/a/b": the `/` after `a`.
        let left = panel.last_rect.left();
        let pos = pos2(left + 34.0 + width("/a") + width("/") / 2.0, panel.last_rect.top() + HEADER_H / 2.0);
        let button = |pressed| egui::Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        let mut actions = Vec::new();
        for (step, events) in [vec![egui::Event::PointerMoved(pos)], vec![button(true)], vec![button(false)]].into_iter().enumerate() {
            actions.extend(frame(&mut panel, 1.0 + step as f64 * 0.05, events));
        }
        assert!(actions.iter().any(|a| matches!(a, PanelAction::PathNames { plugin: 0, dir } if dir == "/a")), "{}", actions.len());
        assert!(!actions.iter().any(|a| matches!(a, PanelAction::Crumb { .. })), "not a folder's click");
        assert!(panel.path_edit.is_none());
        // Its folders, once listed, sorted; another folder's are not its.
        panel.set_path_names(0, "/elsewhere".into(), vec!["x".into()]);
        assert_eq!(panel.folder_menu.as_ref().unwrap().names, None);
        panel.set_path_names(0, "/a".into(), vec!["c".into(), "B".into()]);
        assert_eq!(panel.folder_menu.as_ref().unwrap().names.as_deref(), Some(&["B".to_owned(), "c".to_owned()][..]));

        // Listed after the menu showed "Reading…": all of them show, not
        // only as many as fit in its size then.
        let names: Vec<String> = (0..12).map(|i| format!("folder{i:02}")).collect();
        panel.set_path_names(0, "/a".into(), names.clone());
        let mut shapes = Vec::new();
        for step in 0..4 {
            let mut output = ctx.run_ui(input(2.0 + step as f64 * 0.05, vec![egui::Event::PointerMoved(pos2(400.0, 300.0))]), |ui| {
                panel.show(ui, 0, None, None, true, true, false, &Theme::light());
            });
            output.textures_delta.clear();
            shapes = std::mem::take(&mut output.shapes);
        }
        for name in &names {
            let shown = shapes.iter().any(|c| match &c.shape {
                Shape::Text(t) if t.galley.text() == name => c.clip_rect.contains_rect(c.shape.visual_bounding_rect()),
                _ => false,
            });
            assert!(shown, "{name} not in view");
        }

        // As wide as its names: measured again when they come.
        let menu_id = Id::unique(("xcmd-crumb-sep", panel.uid, 1)).with("popup");
        let clock = std::cell::Cell::new(3.0);
        let menu_width = |panel: &mut Panel, names: Vec<String>| {
            panel.set_path_names(0, "/a".into(), names);
            for _ in 0..3 {
                clock.set(clock.get() + 0.05);
                let mut output = ctx.run_ui(input(clock.get(), vec![]), |ui| {
                    panel.show(ui, 0, None, None, true, true, false, &Theme::light());
                });
                output.textures_delta.clear();
            }
            ctx.memory(|m| m.area_rect(menu_id)).expect("the menu open").width()
        };
        let long = "a folder with a rather long name, longer than the rest".to_owned();
        let narrow = menu_width(&mut panel, vec!["b".into(), "c".into()]);
        let wide = menu_width(&mut panel, vec!["b".into(), long.clone()]);
        let button_font = egui::TextStyle::Button.resolve(&ctx.global_style());
        let button_width = |s: &str| ctx.fonts_mut(|f| f.layout_no_wrap(s.into(), button_font.clone(), Color32::WHITE).size().x);
        assert!(narrow < button_width("Reading…"), "{narrow}");
        assert!(wide > button_width(&long), "{wide}");
        assert_eq!(menu_width(&mut panel, vec!["b".into(), "c".into()]), narrow, "narrow again");
    }

    #[test]
    fn the_path_edited_in_place_suggests_the_folders_and_opens_on_enter() {
        let columns = Arc::new(Columns::new(vec![ColumnDef::new("name", "Name", ColumnType::Name)]));
        let mut listing = Listing::new("/x".to_owned(), None, Sort::default(), false, columns);
        let entry = |n: &str, kind| Entry { name: n.to_owned(), kind, hidden: false, link: false, values: Vec::new() };
        listing.apply_items(vec![entry("alpha", Kind::Dir), entry("beta", Kind::Dir), entry("afile", Kind::File)]);
        listing.finish(Some("/".to_owned()));
        listing.refresh_view();
        let mut panel = Panel::new(1, listing, "/".to_owned());
        let ctx = egui::Context::default();
        let key = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
        let frame = |panel: &mut Panel, events: Vec<egui::Event>| {
            let mut actions = Vec::new();
            ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(500.0, 400.0))), events, ..Default::default() }, |ui| {
                actions = panel.show(ui, 0, None, None, true, true, false, &Theme::light());
            }).drop_without_applying_deltas();
            actions
        };
        // Editing keeps the path where it was: no box, no margin.
        let text_x = |panel: &mut Panel| {
            let mut output = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(500.0, 400.0))), ..Default::default() }, |ui| {
                panel.show(ui, 0, None, None, true, true, false, &Theme::light());
            });
            output.textures_delta.clear();
            output.shapes.iter().find_map(|c| match &c.shape {
                Shape::Text(t) if t.galley.text() == "/x" => Some(t.pos.x),
                _ => None,
            })
        };
        let plain = text_x(&mut panel).expect("the path shown");
        panel.edit_path();
        let edited = text_x(&mut panel).expect("the path edited");
        assert!((plain - edited).abs() < 0.5, "{plain} → {edited}");
        // All of it selected: typing replaces it.
        frame(&mut panel, vec![egui::Event::Text("/x/a".into())]);
        assert_eq!(panel.path_edit.as_ref().unwrap().text, "/x/a");
        let actions = frame(&mut panel, vec![]);
        assert!(!actions.iter().any(|a| matches!(a, PanelAction::PathNames { .. })), "the folder shown: its own folders");
        assert_eq!(panel.path_edit.as_ref().unwrap().suggestions("/", "/x"), ["alpha"]);
        // Under the `/` after `/x`, where a click on it shows its menu
        // (once measured).
        frame(&mut panel, vec![]);
        let width = |s: &str| ctx.fonts_mut(|f| f.layout_no_wrap(s.into(), FontId::proportional(15.0), Color32::WHITE).size().x);
        let list = ctx.memory(|m| m.area_rect(Id::unique(("xcmd-path-suggestions", panel.uid)))).expect("the suggestions shown");
        let left = panel.last_rect.left() + 34.0;
        let sep = separator_rect(Rect::from_min_max(pos2(left, 0.0), pos2(left + 100.0, HEADER_H)), left + width("/x"), left + width("/x/"));
        assert!((list.left() - sep.left()).abs() < 1.0, "{} {}", list.left(), sep.left());
        frame(&mut panel, vec![key(egui::Key::Tab)]);
        assert_eq!(panel.path_edit.as_ref().unwrap().text, "/x/alpha/");
        // Another folder: asked of the app.
        let actions = frame(&mut panel, vec![egui::Event::Text("b".into())]);
        assert!(actions.iter().any(|a| matches!(a, PanelAction::PathNames { dir, .. } if dir == "/x/alpha")));
        let actions = frame(&mut panel, vec![]);
        assert!(!actions.iter().any(|a| matches!(a, PanelAction::PathNames { .. })), "asked once");
        // Many: all of them, the list scrolled to the one picked.
        let many: Vec<String> = (0..15).map(|i| format!("b{i:02}")).collect();
        panel.set_path_names(0, "/x/alpha".into(), many.clone());
        frame(&mut panel, vec![]);
        assert_eq!(panel.path_edit.as_ref().unwrap().suggestions("/", "/x").len(), 15);
        for _ in 0..14 {
            frame(&mut panel, vec![key(egui::Key::ArrowDown)]);
        }
        assert_eq!(panel.path_edit.as_ref().unwrap().picked, Some(13));
        let mut output = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(500.0, 400.0))), ..Default::default() }, |ui| {
            panel.show(ui, 0, None, None, true, true, false, &Theme::light());
        });
        output.textures_delta.clear();
        let in_view = output.shapes.iter().any(|c| matches!(&c.shape, Shape::Text(t) if t.galley.text() == "b13" && c.clip_rect.contains_rect(c.shape.visual_bounding_rect())));
        assert!(in_view, "the picked one scrolled to");
        panel.path_edit.as_mut().unwrap().picked = None;
        let actions = frame(&mut panel, vec![key(egui::Key::Enter)]);
        assert!(actions.iter().any(|a| matches!(a, PanelAction::OpenPath(p) if p == "/x/alpha/b")));
        assert!(panel.path_edit.is_none());
        // Esc: the crumbs again, nowhere gone.
        panel.edit_path();
        frame(&mut panel, vec![]);
        let actions = frame(&mut panel, vec![key(egui::Key::Escape)]);
        assert!(panel.path_edit.is_none());
        assert!(!actions.iter().any(|a| matches!(a, PanelAction::OpenPath(_))));
    }

    #[test]
    fn remote_empty_root_accepts_drops_without_allowing_self_drops() {
        let nested = DragItems { uid: 1, plugin: 1, dir: "/server".into(), items: vec![("folder".into(), true)] };
        assert!(nested.can_drop(1, "", "/", false));
        assert!(!nested.can_drop(1, "", "/", true));
        let root = DragItems { uid: 1, plugin: 1, dir: String::new(), items: vec![("server".into(), true)] };
        assert!(!root.can_drop(1, "/server", "/", false));
        assert!(!root.can_drop(1, "/server/nested", "/", false));
        assert!(root.can_drop(1, "/other", "/", false));
    }

    #[test]
    fn zip_files_have_distinct_icons_even_with_separate_extension_column() {
        let columns = Arc::new(Columns::new(vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef::new("ext", "Ext", ColumnType::Ext),
        ]));
        let mut listing = Listing::new("/x".to_owned(), None, Sort::default(), true, columns);
        listing.apply_items(
            [
                (".zip", Kind::File, true),
                ("archive.ZIP", Kind::File, false),
                ("archive.zip.bak", Kind::File, false),
                ("folder.zip", Kind::Dir, false),
                ("notes.txt", Kind::File, false),
            ]
            .into_iter()
            .map(|(name, kind, hidden)| Entry {
                name: name.into(),
                kind,
                hidden,
                link: false,
                values: Vec::new(),
            })
            .collect(),
        );
        listing.finish(None);
        listing.refresh_view();
        let mut panel = Panel::new(1, listing, "/".to_owned());
        let ctx = egui::Context::default();
        let theme = Theme::light();
        let mut rows = Vec::new();
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(500.0, 400.0))),
                ..Default::default()
            },
            |ui| {
                panel.show(ui, 0, None, None, true, true, false, &theme);
                for name in [".zip", "archive.ZIP", "archive.zip.bak", "folder.zip", "notes.txt"] {
                    let rect = ctx.read_response(Id::unique(("xcmd-row", 0_usize, 1_u64, name))).unwrap().rect;
                    rows.push((name, rect));
                }
            },
        );
        for (name, row) in rows {
            let has_zip_icon = output.shapes.iter().any(|clipped| match &clipped.shape {
                Shape::Rect(rect) => {
                    rect.stroke.color == theme.accent
                        && rect.rect.size() == vec2(10.0, 13.0)
                        && row.contains(rect.rect.center())
                }
                _ => false,
            });
            // (".zip" has no name before its extension: a hidden file, not an archive.)
            assert_eq!(has_zip_icon, name == "archive.ZIP", "{name}");
        }
        output.drop_without_applying_deltas();
    }

    #[test]
    fn links_have_a_badge_on_their_icon_and_are_read_out() {
        let columns = Arc::new(Columns::new(vec![ColumnDef::new("name", "Name", ColumnType::Name)]));
        let items = [("docs", Kind::Dir, false), ("docs link", Kind::Dir, true), ("a.zip", Kind::File, false), ("b.zip", Kind::File, true), ("notes", Kind::File, true)];
        let mut listing = Listing::new("/x".to_owned(), None, Sort::default(), true, columns.clone());
        listing.apply_items(
            items.iter().map(|&(name, kind, link)| Entry { name: name.into(), kind, hidden: false, link, values: Vec::new() }).collect(),
        );
        listing.finish(None);
        listing.refresh_view();
        for (name, _, link) in items {
            let label = accessible_label(listing.row_by_name(name).unwrap(), &columns);
            assert_eq!(label.split(", ").any(|part| part == "link"), link, "{label}");
        }
        let mut panel = Panel::new(1, listing, "/".to_owned());
        let ctx = egui::Context::default();
        for theme in [Theme::light(), Theme::dark()] {
            let mut rows = Vec::new();
            let screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(500.0, 400.0)));
            let output = ctx.run_ui(egui::RawInput { screen_rect, ..Default::default() }, |ui| {
                panel.show(ui, 0, None, None, true, true, false, &theme);
                rows = items.map(|(name, _, link)| (name, link, ctx.read_response(Id::unique(("xcmd-row", 0_usize, 1_u64, name))).unwrap().rect)).to_vec();
            });
            for (name, link, row) in rows {
                let badges = output.shapes.iter().filter(|clipped| match &clipped.shape {
                    Shape::Rect(r) => r.rect.size() == vec2(LINK_BADGE, LINK_BADGE) && r.fill == theme.panel && row.contains_rect(r.rect),
                    _ => false,
                });
                assert_eq!(badges.count(), usize::from(link), "{name}");
            }
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn file_type_icons_recognize_extensions_in_names_and_paths() {
        use FileTypeIcon::*;
        for (name, expected) in [
            ("photo.JPG", Some(Image)),
            ("src.d\\main.rs", Some(Rust)),
            ("/src.d/main.smithy", Some(Code)),
            ("report.pdf", Some(Pdf)),
            ("song.mp3", Some(Audio)),
            ("archive.tar.gz", Some(Archive)),
            (".config.toml", Some(Settings)),
            ("drawing.svg", Some(VectorImage)),
            ("sheet.xlsx", Some(Excel)),
            ("letter.DOCX", Some(Word)),
            ("main.CPP", Some(Cpp)),
            ("program.c", Some(C)),
            ("script.py", Some(Python)),
            ("clip.mp4", Some(Video)),
            ("/folder.txt/.pdf", None),
            ("README", None),
            ("report.pdf.bak", None),
            ("report.", None),
        ] {
            assert_eq!(file_type_icon(name), expected, "{name}");
        }
    }

    #[test]
    fn file_type_colors_distinguish_formats_and_remain_readable() {
        use crate::theme::{contrast, over, ThemeId};

        for id in ThemeId::ALL {
            let theme = id.palette();
            let surfaces = [theme.panel, over(theme.selection, theme.panel), over(theme.selection_inactive, theme.panel)];
            for name in [
                "letter.docx", "table.xlsx", "slides.pptx", "photo.png", "photo.jpg", "song.mp3", "song.wav",
                "main.rs", "main.cpp", "script.py", "script.js", "script.ts", "config.toml", "data.json",
            ] {
                let color = file_type_color(name, &theme);
                for surface in surfaces {
                    assert!(contrast(color, surface) >= 3.0, "{id:?} {name}: {color:?} on {surface:?}");
                }
            }
            for (a, b) in [("photo.png", "photo.jpg"), ("song.mp3", "song.wav"), ("script.js", "script.ts"), ("letter.docx", "table.xlsx")] {
                assert_ne!(file_type_color(a, &theme), file_type_color(b, &theme), "{id:?}: {a}, {b}");
            }
            let word = file_type_color("letter.docx", &theme);
            let excel = file_type_color("table.xlsx", &theme);
            assert!(word.b() > word.r() && word.b() > word.g(), "{id:?}: Word should be blue");
            assert!(excel.g() > excel.r() && excel.g() > excel.b(), "{id:?}: Excel should be green");
            assert_eq!(file_type_color("LETTER.DOCX", &theme), file_type_color("letter.docx", &theme));
        }
    }

    #[test]
    fn familiar_formats_have_distinct_shapes_not_just_colors() {
        let theme = Theme::light();
        let ctx = egui::Context::default();
        for (first, second) in [
            (FileTypeIcon::Word, FileTypeIcon::Text),
            (FileTypeIcon::Excel, FileTypeIcon::Spreadsheet),
            (FileTypeIcon::Rust, FileTypeIcon::Code),
            (FileTypeIcon::Cpp, FileTypeIcon::C),
            (FileTypeIcon::Python, FileTypeIcon::Code),
        ] {
            let render = |icon| {
                let output = ctx.run_ui(Default::default(), |ui| {
                    type_icon(ui.painter(), pos2(100.0, 100.0), &theme, icon, theme.file_icon);
                });
                let shapes: Vec<_> = output.shapes.iter().map(|clipped| clipped.shape.clone()).collect();
                output.drop_without_applying_deltas();
                shapes
            };
            assert_ne!(render(first), render(second), "{first:?} and {second:?}");
        }
    }

    #[test]
    fn file_type_icons_are_graphical_and_visibly_distinct() {
        for theme in [Theme::light(), Theme::dark()] {
            let ctx = egui::Context::default();
            let mut icons = Vec::new();
            for name in [
                "archive.rar", "notes.txt", "report.pdf", "sheet.xlsx", "slides.pptx", "photo.jpg", "photo.png", "drawing.svg",
                "song.mp3", "song.wav", "clip.mp4", "main.rs", "script.js", "script.ts", "data.json", "settings.toml",
                "script.sh", "app.exe", "data.db", "unknown.xyz",
            ] {
                let output = ctx.run_ui(Default::default(), |ui| {
                    item_icon(ui.painter(), pos2(100.0, 100.0), &theme, name, false);
                });
                let shapes: Vec<_> = output.shapes.iter().map(|clipped| clipped.shape.clone()).collect();
                output.drop_without_applying_deltas();
                assert!(!shapes.iter().any(|shape| matches!(shape, Shape::Text(_))), "{name}");
                assert!(icons.iter().all(|other| other != &shapes), "{name} has a duplicate icon");
                icons.push(shapes);
            }
        }
    }

    #[test]
    fn file_type_icons_are_drawn_with_separate_extension_column() {
        let columns = Arc::new(Columns::new(vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef::new("ext", "Ext", ColumnType::Ext),
        ]));
        let mut listing = Listing::new("/x".to_owned(), None, Sort::default(), true, columns);
        listing.apply_items(
            [("photo.JPG", Kind::File), ("report.pdf", Kind::File), ("folder.pdf", Kind::Dir), ("unknown.xyz", Kind::File)]
                .into_iter()
                .map(|(name, kind)| Entry { name: name.into(), kind, hidden: false, link: false, values: Vec::new() })
                .collect(),
        );
        listing.finish(None);
        listing.refresh_view();
        let mut panel = Panel::new(1, listing, "/".to_owned());
        let ctx = egui::Context::default();
        let mut rows = Vec::new();
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(500.0, 400.0))),
                ..Default::default()
            },
            |ui| {
                panel.show(ui, 0, None, None, true, true, false, &Theme::light());
                for name in ["photo.JPG", "report.pdf", "folder.pdf", "unknown.xyz"] {
                    rows.push((name, ctx.read_response(Id::unique(("xcmd-row", 0_usize, 1_u64, name))).unwrap().rect));
                }
            },
        );
        let results: Vec<_> = rows.into_iter().map(|(name, row)| {
            let has_image_sun = output.shapes.iter().any(|clipped| match &clipped.shape {
                Shape::Circle(circle) => row.contains(circle.center) && circle.center.x < row.left() + 25.0 && circle.radius == 1.2,
                _ => false,
            });
            (name, has_image_sun)
        }).collect();
        output.drop_without_applying_deltas();
        for (name, has_image_sun) in results {
            assert_eq!(has_image_sun, name == "photo.JPG", "{name}");
        }
    }

    #[test]
    fn quick_search_moves_the_cursor_to_matches() {
        // UI rows: 0 "..", 1 annual report.pdf, 2 notes.txt, 3 report-07.pdf, 4 Žltý.txt.
        let mut p = panel_with(&["annual report.pdf", "notes.txt", "report-07.pdf", "Žltý.txt"]);
        p.start_search("r");
        assert_eq!(p.cursor_name().as_deref(), Some("report-07.pdf"), "the name starts with it");
        p.type_text("ep");
        assert_eq!(p.cursor_name().as_deref(), Some("report-07.pdf"), "still a match: stays");
        p.box_backspace();
        p.box_backspace();
        p.box_backspace();
        p.box_backspace();
        assert!(p.search.as_ref().is_some_and(|s| s.edit.is_empty()), "empty, but still open: Backspace never goes up");
        assert_eq!(p.cursor_name().as_deref(), Some("report-07.pdf"), "and the cursor stays");
        p.close_search();

        p.start_search("nual");
        assert_eq!(p.search.as_ref().map(|s| s.matches.len()), Some(0), "only the start of a name counts");
        assert_eq!(p.cursor_name().as_deref(), Some("report-07.pdf"));
        p.close_search();

        // "?" matches every name; the cursor (on report-07.pdf) already matches.
        p.start_search("?");
        assert_eq!(p.cursor, 3);
        p.search_step(true);
        assert_eq!(p.cursor_name().as_deref(), Some("Žltý.txt"));
        p.search_step(true);
        assert_eq!(p.cursor_name().as_deref(), Some("annual report.pdf"), "wraps around");
        p.search_step(false);
        assert_eq!(p.cursor_name().as_deref(), Some("Žltý.txt"), "and back");
        p.close_search();

        p.move_cursor(Move::Home);
        p.start_search("zl");
        assert_eq!(p.cursor_name().as_deref(), Some("Žltý.txt"), "diacritics ignored");
        p.type_text("xx");
        assert_eq!(p.cursor_name().as_deref(), Some("Žltý.txt"), "no match: the cursor stays");
        assert_eq!(p.search.as_ref().map(|s| s.matches.len()), Some(0));
        p.close_search();

        // Typing in the middle.
        p.start_search("rt");
        p.box_key(EditKey::Left, false);
        p.type_text("epor");
        assert_eq!(p.search.as_ref().map(|s| s.edit.text().to_owned()).as_deref(), Some("report"));
        assert_eq!(p.cursor_name().as_deref(), Some("report-07.pdf"));
        p.close_search();
        // Wildcards.
        p.start_search("?otes");
        assert_eq!(p.cursor_name().as_deref(), Some("notes.txt"));
        p.box_key(EditKey::Home, false);
        p.box_key(EditKey::Delete, false);
        p.box_key(EditKey::Delete, false);
        p.type_text("*");
        assert_eq!(p.search.as_ref().map(|s| s.edit.text().to_owned()).as_deref(), Some("*tes"));
        assert_eq!(p.cursor_name().as_deref(), Some("notes.txt"));

        // Selecting and replacing.
        p.box_select_all();
        assert_eq!(p.box_copy().as_deref(), Some("*tes"));
        p.type_text("ž");
        assert_eq!(p.cursor_name().as_deref(), Some("Žltý.txt"));
        p.box_key(EditKey::Home, true);
        assert_eq!(p.box_cut().as_deref(), Some("ž"));
        assert!(p.search.as_ref().is_some_and(|s| s.edit.is_empty() && s.matches.is_empty()));
    }

    #[test]
    fn regex_search_finds_the_next_match_after_the_cursor() {
        // UI rows: 0 "..", 1 a1.txt, 2 b2.txt, 3 c3.txt, 4 notes.
        let mut p = panel_with(&["a1.txt", "b2.txt", "c3.txt", "notes"]);
        p.move_cursor(Move::Down);
        p.move_cursor(Move::Down); // on b2.txt
        p.start_search("/");
        assert!(p.search.as_ref().is_some_and(|s| s.edit.text() == "/" && s.matches.is_empty()));
        assert_eq!(p.cursor_name().as_deref(), Some("b2.txt"), "nothing to search for yet");
        p.type_text(r"\d\.txt$");
        assert_eq!(p.cursor_name().as_deref(), Some("b2.txt"), "the cursor matches: stays");
        p.box_select_all();
        p.type_text("/^[ac]");
        assert_eq!(p.cursor_name().as_deref(), Some("c3.txt"), "the next one after the cursor, like less");
        p.type_text("(");
        assert!(p.search.as_ref().is_some_and(|s| s.invalid && s.matches.is_empty()), "not valid yet");
        assert_eq!(p.cursor_name().as_deref(), Some("c3.txt"));
        p.box_backspace();
        // Ctrl+F: the filter gets it as a regular expression.
        p.toggle_filter_mode();
        assert_eq!(p.filter.as_deref(), Some("/^[ac]"));
        assert_eq!(p.listing.len(), 2);
        p.clear_filter();

        // Deleting the slash makes it plain text again.
        p.start_search(r"/\d");
        p.box_key(EditKey::Home, false);
        p.box_key(EditKey::Delete, false);
        assert!(p.search.as_ref().is_some_and(|s| s.edit.text() == r"\d" && s.matches.is_empty()), "plain: no name has a backslash");
    }

    #[test]
    fn filter_hides_items_and_deselects_them() {
        let mut p = panel_with(&["a.jpg", "b.png", "c.txt"]);
        p.select_all(true);
        p.open_filter();
        assert!(p.filtering());
        p.type_text("*.jpg;*.png");
        assert_eq!(p.listing.len(), 2);
        assert!(!p.selected.contains("c.txt"), "what the filter hides is deselected");
        assert_eq!(p.targets().len(), 2);
        // Closing the box keeps the filter; Ctrl+F opens it again with its text.
        p.close_search();
        assert_eq!((p.filter.as_deref(), p.listing.len()), (Some("*.jpg;*.png"), 2));
        p.open_filter();
        assert_eq!(p.search.as_ref().map(|s| s.edit.text().to_owned()).as_deref(), Some("*.jpg;*.png"));
        p.box_select_all();
        p.box_backspace();
        assert!(p.filter.is_none() && p.filtering(), "emptied: no filter, the box stays");
        assert_eq!(p.listing.len(), 3);
        p.clear_filter();
        assert!(p.search.is_none(), "clearing the filter closes the box");

        // Ctrl+F while searching: Filter mode, same text; and back.
        p.start_search("b");
        p.toggle_filter_mode();
        assert!(p.filtering());
        assert_eq!(p.listing.len(), 1);
        assert_eq!(p.cursor_name().as_deref(), Some("b.png"));
        p.toggle_filter_mode();
        assert!(!p.filtering() && p.filter.is_none(), "back to searching: the filter goes");
        assert_eq!(p.listing.len(), 3);
        assert_eq!(p.cursor_name().as_deref(), Some("b.png"), "and the search still finds it");
        p.toggle_filter_mode();
        // Another folder: no filter there.
        let other = Listing::new("/y".to_owned(), None, Sort::default(), false, p.listing.columns().clone());
        p.reset(other, None);
        assert!(p.filter.is_none() && p.listing.filter().is_none());
    }

    #[test]
    fn larger_file_fonts_resize_rows_paging_and_scroll_targets() {
        let names: Vec<_> = (0..40).map(|i| format!("file{i:02}")).collect();
        let mut panel = panel_with(&names.iter().map(String::as_str).collect::<Vec<_>>());
        let ctx = egui::Context::default();
        let font = FontId::monospace(32.0);
        crate::fonts::apply_file_list(&ctx, &font);
        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 400.0))),
            ..Default::default()
        };
        let mut row_height = 0.0;
        let output = ctx.run_ui(input(), |ui| {
            panel.show(ui, 0, None, None, true, true, false, &Theme::light());
            let first = ctx.read_response(Id::unique(("xcmd-row", 0_usize, 1_u64, "file00"))).unwrap().rect;
            let second = ctx.read_response(Id::unique(("xcmd-row", 0_usize, 1_u64, "file01"))).unwrap().rect;
            assert_eq!(first.bottom(), second.top());
            row_height = first.height();
        });
        assert!(row_height > ROW_H);
        let name = output.shapes.iter().find_map(|s| match &s.shape {
            Shape::Text(t) if t.galley.text() == "file00" => Some(t),
            _ => None,
        }).unwrap();
        assert_eq!(name.galley.job.sections[0].format.font_id, font);
        assert!(name.galley.size().y <= row_height - 2.0, "text must fit without clipping");
        output.drop_without_applying_deltas();
        panel.move_cursor(Move::PageDown);
        assert_eq!(panel.cursor, ((panel.viewport_h / row_height) as usize).saturating_sub(1).max(1));
        panel.move_cursor(Move::End);
        ctx.run_ui(input(), |ui| {
            panel.show(ui, 0, None, None, true, true, false, &Theme::light());
            let last = ctx.read_response(Id::unique(("xcmd-row", 0_usize, 1_u64, "file39"))).unwrap().rect;
            assert!(last.bottom() <= panel.last_rect.bottom() - FOOTER_H);
        }).drop_without_applying_deltas();
        assert!(panel.visible.contains(&40));
    }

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
            panel.show(ui, 0, None, None, true, true, false, &Theme::light());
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
            panel.show(ui, 0, None, None, true, true, false, &Theme::light());
            let last = ctx.read_response(Id::unique(("xcmd-row", 0_usize, 1_u64, "file39"))).unwrap().rect;
            assert!(last.bottom() <= panel.last_rect.bottom() - FOOTER_H);
        })
        .drop_without_applying_deltas();
        assert!(panel.visible.contains(&39));
    }
}
