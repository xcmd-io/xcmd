//! Application state: two sides (left/right), each with one or more tabs;
//! plugins, a shared directory cache and the command palette.

use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, pos2, vec2, CursorIcon, Key, Margin, Modifiers, Rect, Sense, Stroke, UiBuilder};
use xcmd_core::cache::DirCache;
use xcmd_core::columns::{can_hide, ColumnPrefs, ColumnSets};
use xcmd_core::host::{HostEvent, PluginHost, Waker};
use xcmd_core::listing::{split_ext, Columns, FolderSize, Listing, LoadState, Row, Sort};
use xcmd_core::find::Criteria;
use xcmd_core::path;
use xcmd_core::view::source::{ByteSource, LocalFile, PluginFile};
use xcmd_core::select::Pattern;
use xcmd_core::size_cache::SizeCache;
use xcmd_protocol::{code, op, ColumnDef, Entry, NameRules, Request, Response, SubSizes, Value};

use crate::fmt;
use crate::palette::{CommandId, DynCommand, Outcome, Palette};
use crate::tabs::{tab_bar, TabAction, TabInfo};
use crate::panel::{ColumnSetMenu, DragItems, EditKey, Item, Move, Panel, PanelAction};
use crate::placement::{Restorer, WindowGeometry};
use crate::op_dlg::{Destination, Op, OpAction, OpDialog, Question, Several, Stage, TRANSFER_WIDTH, TRASH};
use crate::dialog::{DialogWindow, WindowEnv};
use crate::find_dlg::{DialogAction, FindDialog, FindResults, KeptSearch, SearchSpec};
use crate::owner;
use crate::prompt::{folder_preview, Prompt, PromptOutcome, PromptText};
use crate::remote_edit::{Edits, Kind as EditKind, Opening, Outcome as EditOutcome};
use crate::settings_dlg::{ColumnsAction, ColumnsView, PluginView, Section, SettingsAction, SettingsView, SettingsWindow};
use crate::settings::{Bookmark, SavedTab, Settings, DEFAULT_SPLIT, MAX_SPLIT, MAX_ZOOM, MIN_SPLIT, MIN_ZOOM};
use crate::status::{Popup, StatusAction, StatusBar, StatusView, TaskId, TaskInfo};
use crate::theme::{Theme, ThemeChoice, ThemeId, ThemeMode, ThemeSource};
use crate::theme_editor::{EditorAction, ThemeEditor};
use crate::viewer::{self, Look, Viewer, ViewerWindow};

mod compare_mode;
mod folder_sizes;
mod multi_rename;
mod properties;
mod pack;
mod extract;

use multi_rename::OpenMultiRename;
use properties::{OpenProperties, UndoProps};

/// Listing cache limits: number of folders and estimated memory of their
/// rows (roughly 150–250 bytes per item, so ~600k items).
const CACHE_DIRS: usize = 400;
const CACHE_BYTES: usize = 128 * 1024 * 1024;
const LOCAL: usize = 0;
const S3: usize = 1;
const SFTP: usize = 3;
/// The Bookmarks location: a place the app lists itself, with no plugin
/// behind it (the bookmarks, each going to its folder in its plugin).
const BOOKMARKS: usize = 4;
const UNKNOWN: usize = 2;

/// Cache key: (plugin index, path in that plugin's path space).
type CacheKey = (usize, String);
/// Max names per `details` request.
const DETAILS_BATCH: usize = 64;
/// Max `details` requests in flight per panel while fetching a lazy sort
/// column for rows off screen (keeps the plugin free for other requests).
const SORT_DETAILS_IN_FLIGHT: usize = 2;

/// How many folders each tab's history (Alt+← / Alt+→) goes back.
const HISTORY: usize = 100;

/// What the Bookmarks location is, as a plugin would say in `hello`: a
/// root named Bookmarks with the bookmark icon, a folder per bookmark, and
/// where it is.
fn bookmarks_info() -> xcmd_protocol::PluginInfo {
    xcmd_protocol::PluginInfo {
        props: Vec::new(),
        root_columns: Vec::new(),
        name: "Bookmarks".into(),
        version: None,
        protocol: 1,
        sep: "/".into(),
        home: String::new(),
        root_name: Some("Bookmarks".into()),
        root_icon: Some(crate::tabs::BOOKMARK_ICON.into()),
        columns: vec![
            ColumnDef::new("name", "Name", xcmd_protocol::ColumnType::Name),
            ColumnDef::new("where", "Where", xcmd_protocol::ColumnType::Text),
        ],
        ops: Vec::new(),
        names: NameRules::basic("/"),
        local: false,
        container: None,
    }
}

/// The Bookmarks location in the bookmarks' order: as listed, sorted by no
/// column. So it is shown on arrival, and again when a bookmark is moved
/// (Alt+↑ / Alt+↓); a click on a header sorts it by that column.
fn bookmark_order() -> Sort {
    Sort::as_listed()
}

/// A click on column `key`'s header (or Sort by …): the tab's next sort.
/// The same column again flips its direction; in a list the user orders
/// (`orderable`: Bookmarks, SFTP's saved connections) the name column goes
/// A to Z, Z to A, then back to the user's own order.
fn next_sort(sort: &Sort, key: &str, orderable: bool) -> Sort {
    if orderable && key == "name" && sort.column == "name" && sort.descending {
        return bookmark_order();
    }
    sort.toggled(key)
}

/// The names the Bookmarks location shows: each bookmark's, made unique
/// (a second "src" is "src (2)"), since a name is a row's identity.
fn bookmark_names(bookmarks: &[Bookmark]) -> Vec<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    bookmarks
        .iter()
        .map(|b| {
            let n = seen.entry(b.name.clone()).or_insert(0);
            *n += 1;
            if *n == 1 { b.name.clone() } else { format!("{} ({n})", b.name) }
        })
        .collect()
}

/// How many closed tabs "Reopen closed tab" remembers.
const CLOSED_TABS: usize = 20;
/// Panels never get narrower than this by dragging the splitter (unless the
/// window itself is too narrow).
const MIN_PANEL_W: f32 = 160.0;
/// The panels keep at least this height above the terminal; dragging the
/// terminal's splitter higher gives the terminal the whole window.
const MIN_PANELS_H: f32 = 160.0;
/// The terminal's capture, pop-out and close buttons, at its top right.
const TERMINAL_BUTTON: f32 = 26.0;
const TERMINAL_BUTTONS_W: f32 = 4.0 * TERMINAL_BUTTON + 3.0 * 4.0 + 8.0;

/// What a terminal button asks for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TerminalAction {
    CaptureMouse,
    CaptureKeyboard,
    PopOut,
    Close,
}

/// A terminal popped out into a window of its own: it has its own shell,
/// which no longer follows the panels (their tabs and folders).
struct TerminalWindow {
    win: DialogWindow,
    shell: crate::terminal::LocalTerminal,
    /// The plugin whose shell it is (None: the local one): it goes with
    /// that plugin's instance.
    plugin: Option<usize>,
}

/// A splitter's input this frame, worked out from exactly its rectangle:
/// egui also gives a widget presses a few points beside it, which would
/// let the grab area spill over what is next to it. (A widget claiming the
/// rectangle is added on top, after what it lies over; see `update`.)
struct Split {
    over: bool,
    pressed: bool,
    dragging: bool,
    double: bool,
    pointer: Option<egui::Pos2>,
}

fn splitter_input(ui: &egui::Ui, rect: Rect, key: &'static str, blocked: bool) -> Split {
    let (pointer, pressed, down, double) = ui.input(|i| {
        (
            i.pointer.latest_pos(),
            i.pointer.primary_pressed(),
            i.pointer.primary_down(),
            i.pointer.button_double_clicked(egui::PointerButton::Primary),
        )
    });
    let id = egui::Id::unique(key);
    let was_dragging = ui.ctx().data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
    // With the button held since a press elsewhere (a scrollbar, a selection
    // being dragged…), it isn't pointed at: no hover, no grab.
    let busy = down && !pressed && !was_dragging;
    let over = !blocked && !busy && pointer.is_some_and(|p| rect.contains(p)) && ui.rect_contains_pointer(rect);
    let mut dragging = down && was_dragging;
    let pressed = pressed && over;
    if pressed {
        dragging = true;
    }
    ui.ctx().data_mut(|d| d.insert_temp(id, dragging));
    Split { over, pressed, dragging, double: double && over, pointer }
}

/// The terminal's buttons, at the top right of its frame `rect`, right to
/// left. They use the quick view's button size and spacing.
fn terminal_buttons(ui: &mut egui::Ui, rect: Rect, buttons: &[TerminalAction], capture: (bool, bool), theme: &Theme) -> Option<TerminalAction> {
    // Centered on the top row (the only one of the one-line terminal).
    let cy = rect.top() + crate::terminal::line_height(ui) / 2.0;
    let mut x = rect.right() - 4.0;
    let mut action = None;
    for &act in buttons {
        let r = Rect::from_min_size(pos2(x - TERMINAL_BUTTON, cy - 12.0), vec2(TERMINAL_BUTTON, 24.0));
        x -= TERMINAL_BUTTON + 4.0;
        let label = match act {
            TerminalAction::CaptureMouse => "Capture mouse",
            TerminalAction::CaptureKeyboard => "Capture keyboard (hold Ctrl+` to toggle)",
            TerminalAction::Close => "Close the terminal (Ctrl+`)",
            TerminalAction::PopOut => "Open in a window",
        };
        let resp = ui.interact(r, ui.scope_id().with(("xcmd-terminal-button", label)), Sense::click());
        let selected = match act {
            TerminalAction::CaptureMouse => capture.0,
            TerminalAction::CaptureKeyboard => capture.1,
            _ => false,
        };
        if selected {
            theme.fill(ui.painter(), r, 5.0, theme.selection);
            ui.painter().rect_stroke(r, 5.0, Stroke::new(1.0, theme.border_active), egui::StrokeKind::Inside);
        } else if resp.hovered() {
            ui.painter().rect_filled(r, 5.0, theme.hover);
        }
        let color = if selected { theme.text } else { theme.muted };
        let c = r.center();
        let stroke = Stroke::new(1.3, color);
        match act {
            TerminalAction::CaptureMouse => {
                let body = Rect::from_center_size(c, vec2(9.0, 14.0));
                ui.painter().rect_stroke(body, 4.0, stroke, egui::StrokeKind::Inside);
                ui.painter().line_segment([c - vec2(0.0, 6.5), c - vec2(0.0, 1.0)], stroke);
                ui.painter().line_segment([c - vec2(4.0, 1.0), c + vec2(4.0, -1.0)], stroke);
            }
            TerminalAction::CaptureKeyboard => {
                ui.painter().rect_stroke(Rect::from_center_size(c, vec2(16.0, 11.0)), 2.0, stroke, egui::StrokeKind::Inside);
                for y in [-2.5, 0.0] {
                    for x in [-5.0, -2.0, 1.0, 4.0] {
                        ui.painter().line_segment([c + vec2(x, y), c + vec2(x + 1.0, y)], stroke);
                    }
                }
                ui.painter().line_segment([c + vec2(-3.0, 3.0), c + vec2(3.0, 3.0)], stroke);
            }
            TerminalAction::Close => crate::viewer::cross(ui.painter(), r.center(), theme.muted),
            TerminalAction::PopOut => crate::viewer::pop_out_icon(ui.painter(), r.center(), theme.muted),
        }
        ui.ctx().accesskit_node_builder(resp.id, |b| {
            b.set_role(egui::accesskit::Role::Button);
            b.set_label(label);
            if matches!(act, TerminalAction::CaptureMouse | TerminalAction::CaptureKeyboard) {
                b.set_toggled(if selected { egui::accesskit::Toggled::True } else { egui::accesskit::Toggled::False });
            }
            b.add_action(egui::accesskit::Action::Click);
        });
        if resp.clicked() {
            action = Some(act);
        }
        resp.on_hover_text(label);
    }
    action
}

/// Requests in flight, routed back to the tab (by its uid) that made them.
enum Pending {
    List(u64),
    /// Details for (tab, directory path, names asked for).
    Details(u64, String, Vec<String>),
    /// `mkdir` from tab `uid` in folder `dir`, with the name as typed.
    Mkdir { uid: u64, dir: String, typed: String },
    /// `rename` of `old` in folder `dir`, from tab `uid`.
    Rename { uid: u64, dir: String, old: String },
    /// `delete`, `copy` or `move` of items of folder `dir`, from tab `uid`
    /// (its dialog has the details).
    Op { uid: u64, dir: String },
    /// `roots` of plugin number n, for the drive menu.
    Roots(usize),
    /// `root_action` of `plugin` (New connection…), for `side`: from the
    /// drive menu (`open`), what it makes is shown there (in a new tab);
    /// from F7 in the plugin's list, the list is read again with the cursor
    /// on it.
    RootAction { plugin: usize, side: usize, new_tab: bool, at_end: bool, open: bool },
    /// `reorder` of the plugin's list on `side`, after Alt+↑ / Alt+↓ moved
    /// entry `name`: read again then, with the cursor on it.
    Reorder { side: usize, name: String },
    /// `size` of folders `names` of folder `dir`, for tab `uid`.
    Size { uid: u64, dir: String, names: Vec<String> },
    /// Multi-rename window `mr`: a `rename` for step `step` (one at a
    /// time), and the item it sent.
    MrStep { mr: u64, step: usize, items: Vec<Entry> },
    /// Multi-rename window `mr`: its `renames` request, or its archive rewrite.
    MrBatch { mr: u64 },
    /// Multi-rename window `mr`: lazy values of `names` (columns `keys`).
    MrDetails { mr: u64, names: Vec<String>, keys: Vec<String> },
    /// Multi-rename window `mr`, undoing: the folder's items, as read so far.
    MrList { mr: u64, items: Vec<Entry> },
    /// Properties window `win`: the items' values.
    PropsGet { win: u64 },
    /// Properties window `win`: what is in the selected folders.
    PropsSize { win: u64 },
    /// Properties window `win`: its change (`set_props`).
    PropsSet { win: u64 },
    /// Properties window `win`: users or groups for owner field `key`.
    PropsPrincipals { win: u64, key: String },
    /// Properties window `win`: `set_mtime` of `name` to `secs`.
    PropsMtime { win: u64, name: String, secs: i64 },
    /// Ctrl+Z: putting back a change in folder `dir`.
    PropsUndo { dir: String },
}

/// What the open prompt dialog asks for.
enum PromptFor {
    /// The name of a new folder in folder `dir` of tab `uid`.
    NewFolder { uid: u64, dir: String },
    /// A new name for item `old` in folder `dir`.
    Rename { uid: u64, dir: String, old: String },
    /// A pattern to select (or deselect) items of tab `uid` showing `dir`.
    Select { uid: u64, dir: String, select: bool },
    /// The name of a file in folder `dir` of tab `uid` to edit, created
    /// empty if there is none (Shift+F4).
    NewFile { uid: u64, dir: String },
    /// The name of a new column set of plugin `key`, a copy of set `from`,
    /// or a new name for its set `rename`. For tab `tab`, which then shows a
    /// new set; with no tab, for the Columns setting.
    ColumnSet { tab: Option<u64>, key: String, rename: Option<String>, from: Option<String> },
    /// Yes to removing the bookmarks of these rows of the Bookmarks location.
    RemoveBookmarks { names: Vec<String> },
    /// Yes to deleting column set `name` of plugin `key`.
    DeleteColumnSet { key: String, name: String },
    /// Yes to restarting to update with work still running.
    RestartToUpdate,
}

impl PromptFor {
    /// The tab it is for, if any.
    fn uid(&self) -> Option<u64> {
        match self {
            PromptFor::NewFolder { uid, .. } | PromptFor::Rename { uid, .. } | PromptFor::Select { uid, .. }
            | PromptFor::NewFile { uid, .. } => Some(*uid),
            PromptFor::ColumnSet { tab, .. } => *tab,
            PromptFor::RemoveBookmarks { .. } | PromptFor::DeleteColumnSet { .. } | PromptFor::RestartToUpdate => None,
        }
    }
}

/// The question before deleting one of your themes, as Delete asks about a
/// file (see `op_dlg`).
struct ThemeDeletion {
    path: std::path::PathBuf,
    /// To the trash (else for good).
    trash: bool,
    win: DialogWindow,
    /// Give the action button the keyboard next frame.
    focus: bool,
    /// One of its buttons has the keyboard.
    has_focus: bool,
}

/// A file being added to an archive, to edit it once there (Shift+F4).
struct NewFile {
    plugin: usize,
    file: String,
    dir: String,
    name: String,
    display: String,
    /// The empty local file it is made from.
    empty: std::path::PathBuf,
}

/// A dialog asking for a name (New folder, Rename), shown in a window of
/// its own. Dialogs are not modal: the panels keep working, and several can
/// be open at once.
/// A bookmark form, in a window of its own.
struct OpenBookmarkForm {
    form: crate::bookmark_dlg::BookmarkForm,
    win: DialogWindow,
}

struct OpenPrompt {
    what: PromptFor,
    plugin: usize,
    sep: String,
    prompt: Prompt,
    /// The request it sent, while that runs.
    req: Option<u64>,
    win: DialogWindow,
}

/// The Find files dialog of a tab, in a window of its own.
struct OpenFind {
    /// The tab's plugin when it opened (the folder searched is one of its).
    plugin: usize,
    form: FindDialog,
    win: DialogWindow,
}

/// Where a search's items are kept among the folders' listings (no
/// folder's path starts with a NUL).
fn search_key(spec: &SearchSpec) -> CacheKey {
    search_key_of(spec.plugin, spec.id)
}

fn search_key_of(plugin: usize, id: u64) -> CacheKey {
    (plugin, format!("\0find:{id}"))
}

/// Keeps search `spec`'s items (`listing`) with the folders' listings, and
/// what else is kept of it (`kept`); forgets what is kept of searches whose
/// items the cache has let go of since.
fn keep_search(cache: &mut DirCache<CacheKey>, kept_searches: &mut HashMap<u64, (usize, KeptSearch)>, spec: &SearchSpec, listing: Listing, kept: KeptSearch) {
    cache.put(search_key(spec), listing.into_cached());
    kept_searches.insert(spec.id, (spec.plugin, kept));
    kept_searches.retain(|&id, (plugin, _)| cache.contains(&search_key_of(*plugin, id)));
}

/// The dialog of a Delete, Copy or Move of one item or several:
/// confirmation, then progress.
struct OpenOp {
    /// Tab it was started from, folder and items.
    uid: u64,
    plugin: usize,
    destination_plugin: usize,
    cross_cancel: Option<Arc<AtomicBool>>,
    cross_move_source: Option<Arc<PluginHost>>,
    cross_move_copied: bool,
    sep: String,
    dir: String,
    names: Vec<String>,
    /// Those of `names` that are folders (a folder can't go into itself).
    folders: Vec<String>,
    dlg: OpDialog,
    win: DialogWindow,
    /// The request, once started.
    req: Option<u64>,
    started: Instant,
    /// Copy, Move: the names the finished items have at the destination.
    arrived: Vec<String>,
    /// The items by the folder they are in: one, unless they were found by
    /// Find files (`names` are then paths relative to `dir`). The request
    /// is sent for each in turn.
    groups: Vec<OpGroup>,
    /// The group being worked on.
    group: usize,
    /// While a group's request is made: `dir`, `names` and `folders` of the
    /// whole operation (they are the group's meanwhile), and the folder it
    /// goes to (the group's own while its items keep their folders).
    whole: Option<(String, Vec<String>, Vec<String>, Option<String>)>,
    /// Search results keeping their folders: the group whose folder at the
    /// destination is asked for (with the request) or made (None).
    group_folder: Option<(usize, Option<u64>)>,
}

/// The items of an operation that are in one folder.
struct OpGroup {
    /// The folder.
    dir: String,
    /// It relative to the operation's folder (`""`: that folder itself).
    sub: String,
    /// The items' names in it.
    names: Vec<String>,
    /// Those of them that are folders.
    folders: Vec<String>,
}

/// `names` of folder `dir` (`folders` of them folders), by the folder they
/// are in: a name with a separator (an item Find files found) is in a
/// folder below `dir`. In the order of `names`.
fn op_groups(dir: &str, names: &[String], folders: &[String], sep: &str) -> Vec<OpGroup> {
    let mut groups: Vec<OpGroup> = Vec::new();
    for name in names {
        let (sub, base) = match name.rfind(sep) {
            Some(i) => (&name[..i], &name[i + sep.len()..]),
            None => ("", name.as_str()),
        };
        let folder = folders.contains(name);
        let k = match groups.iter().position(|g| g.sub == sub) {
            Some(k) => k,
            None => {
                let gdir = if sub.is_empty() { dir.to_owned() } else { path::join(dir, sub, sep) };
                groups.push(OpGroup { dir: gdir, sub: sub.to_owned(), names: Vec::new(), folders: Vec::new() });
                groups.len() - 1
            }
        };
        groups[k].names.push(base.to_owned());
        if folder {
            groups[k].folders.push(base.to_owned());
        }
    }
    groups
}

impl OpenOp {
    /// `dir`, `names` and `folders` become the current group's, for making
    /// its request. `into`: the destination's separator, if the items keep
    /// their folders: they go to the group's folder there.
    fn enter_group(&mut self, into: Option<&str>) {
        let Some(g) = self.groups.get(self.group) else { return };
        if self.groups.len() == 1 && g.sub.is_empty() {
            return; // all in one folder: as they are
        }
        let (dir, names, folders) = (g.dir.clone(), g.names.clone(), g.folders.clone());
        let to = match (into, &mut self.dlg.dest) {
            (Some(dest_sep), Some(dest)) if !g.sub.is_empty() => {
                let sub = g.sub.split(self.sep.as_str()).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(dest_sep);
                let there = path::join(dest.dir.trim(), &sub, dest_sep);
                Some(std::mem::replace(&mut dest.dir, there))
            }
            _ => None,
        };
        let dir = std::mem::replace(&mut self.dir, dir);
        let names = std::mem::replace(&mut self.names, names);
        let folders = std::mem::replace(&mut self.folders, folders);
        self.whole = Some((dir, names, folders, to));
    }

    fn leave_group(&mut self) {
        if let Some((dir, names, folders, to)) = self.whole.take() {
            (self.dir, self.names, self.folders) = (dir, names, folders);
            if let (Some(to), Some(dest)) = (to, &mut self.dlg.dest) {
                dest.dir = to;
            }
        }
    }

    /// Search results keeping their folders, the current group's in a
    /// folder below the searched one: they go to that folder at the
    /// destination.
    fn keeps_folders(&self) -> bool {
        self.dlg.keep_folders == Some(true) && !self.sub().is_empty()
    }

    /// The current group's folder relative to the operation's (`""`: the same).
    fn sub(&self) -> &str {
        self.groups.get(self.group).map_or("", |g| g.sub.as_str())
    }
}

/// One side of the window: its tabs and which one is shown.
struct Side {
    tabs: Vec<Panel>,
    current: usize,
    /// (new tab, tab it was opened from), by uid: set when a new tab is
    /// opened and switched to, cleared when another tab is chosen. Closing
    /// that new tab then goes back to where you were, as in browsers.
    opener: Option<(u64, u64)>,
}

/// The quick view (Shift+F3): a viewer in place of one side's file list,
/// showing the file under the cursor of the other side.
struct Pane {
    side: usize,
    viewer: Viewer,
}

#[derive(Clone)]
struct MountParent {
    plugin: usize,
    dir: String,
    name: String,
    display: String,
    depth: usize,
    revision: Option<String>,
    command: Option<ContainerCommand>,
}

#[derive(Clone)]
struct ContainerCommand {
    program: std::ffi::OsString,
    args: Vec<std::ffi::OsString>,
    env: Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>,
    dir: Option<std::path::PathBuf>,
}

impl ContainerCommand {
    fn capture(command: &Command) -> Self {
        Self {
            program: command.get_program().to_owned(),
            args: command.get_args().map(|arg| arg.to_owned()).collect(),
            env: command.get_envs().map(|(key, value)| (key.to_owned(), value.map(|value| value.to_owned()))).collect(),
            dir: command.get_current_dir().map(std::path::Path::to_owned),
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args);
        for (key, value) in &self.env {
            if let Some(value) = value { command.env(key, value); } else { command.env_remove(key); }
        }
        if let Some(dir) = &self.dir { command.current_dir(dir); }
        command
    }
}

struct MountResult {
    uid: u64,
    parent: MountParent,
    provider: String,
    cancelled: Arc<AtomicBool>,
    result: std::io::Result<PluginHost>,
}

struct Mounting {
    cancelled: Arc<AtomicBool>,
    name: String,
    cursor: Option<String>,
    started: Instant,
}

struct ArchiveEditResult {
    id: u64,
    root_mount: usize,
    chain: Vec<(usize, Arc<PluginHost>)>,
    name: Option<String>,
    items: Vec<(String, Option<String>)>,
    destination: Option<String>,
    result: Result<(Vec<PluginHost>, String), crate::container_writeback::Failure>,
}

#[cfg(test)]
struct ContainerProvider {
    key: &'static str,
}

#[cfg(test)]
const CONTAINER_PROVIDERS: &[ContainerProvider] = &[
    ContainerProvider { key: "zip" },
];
const MAX_MOUNT_DEPTH: usize = 8;
/// How thick a splitter's line is, while it is pointed at or dragged:
/// the whole gap between the panels.
const SPLITTER_LINE: f32 = 4.0;
/// How long a splitter is pointed at before its line shows (as VS Code's
/// sashes do); while dragged, at once.
const SPLITTER_HOVER_DELAY: f64 = 0.3;

/// Whether the splitter `key` shows its line (in the active border's
/// color): while it is dragged, or once it has been pointed at (`over`)
/// for [`SPLITTER_HOVER_DELAY`]. The cursor changes at once regardless.
fn splitter_lit(ctx: &egui::Context, key: &'static str, over: bool, dragging: bool) -> bool {
    let id = egui::Id::unique((key, "since"));
    if !over {
        ctx.data_mut(|d| d.remove::<f64>(id));
        return dragging;
    }
    let now = ctx.input(|i| i.time);
    let since = ctx.data_mut(|d| *d.get_temp_mut_or_insert_with(id, || now));
    let waited = now - since;
    if waited < SPLITTER_HOVER_DELAY {
        ctx.request_repaint_after(Duration::from_secs_f64(SPLITTER_HOVER_DELAY - waited));
    }
    dragging || waited >= SPLITTER_HOVER_DELAY
}

fn splitter_drag_id() -> egui::Id {
    egui::Id::unique("xcmd-splitter-drag")
}

/// The splitter between the panels is being dragged (known before the
/// panels are drawn).
pub(crate) fn splitter_dragging(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp::<bool>(splitter_drag_id())).unwrap_or(false)
}

/// A plugin's columns (`declared`, from its `hello`) with the user's
/// settings for the plugin with this id applied: those of column set `set`,
/// or of its default set if it has no set by that name.
fn plugin_columns(settings: &Settings, key: &str, declared: Vec<ColumnDef>, set: Option<&str>) -> Columns {
    match settings.columns.get(key) {
        Some(sets) => Columns::with_prefs(declared, sets.prefs(set)),
        None => Columns::new(declared),
    }
}

/// Whether `path` is the top level of a plugin that declares columns of its
/// own for it (its drives, connections): those, with the top level's
/// settings, are shown there, whatever column set the tab picked.
fn is_top_level(info: &xcmd_protocol::PluginInfo, path: &str) -> bool {
    path.is_empty() && !info.root_columns.is_empty()
}

/// The columns a tab of plugin `key` (described by `info`) shows at `path`,
/// in column set `set`: the top level's own, or its folders'.
fn columns_at(settings: &Settings, key: &str, info: &xcmd_protocol::PluginInfo, path: &str, set: Option<&str>) -> Columns {
    let declared = info.columns_of(path).to_vec();
    match settings.columns.get(key) {
        Some(sets) => Columns::with_prefs(declared, sets.prefs_at(set, is_top_level(info, path))),
        None => Columns::new(declared),
    }
}

#[cfg(test)]
fn container_provider(name: &str) -> Option<&'static ContainerProvider> {
    xcmd_plugin_zip::plugin_info().container.as_ref()
        .is_some_and(|rules| rules.matches_name(name))
        .then_some(&CONTAINER_PROVIDERS[0])
}

/// Ctrl+← / Ctrl+→ on item `name` of search results (named with its
/// folder below `root`, the folder searched: `src\app.rs`; an item inside
/// an archive: the archive's name; `full`: its path). Towards the other
/// panel: the item's own folder, at the item. Towards this panel (`here`):
/// the folder searched, at the folder the item is in.
fn found_item_place(root: &str, name: &str, full: &str, sep: &str, here: bool) -> (String, String) {
    if here {
        let top = name.split(sep).next().unwrap_or(name);
        return (root.to_owned(), top.to_owned());
    }
    let folder = path::parent(full, sep).unwrap_or_else(|| root.to_owned());
    (folder, path::file_name(full, sep))
}

pub(crate) fn is_zip_file(name: &str) -> bool {
    static RULES: std::sync::OnceLock<xcmd_protocol::ContainerRules> = std::sync::OnceLock::new();
    RULES.get_or_init(|| xcmd_plugin_zip::plugin_info().container.expect("ZIP container rules")).matches_name(name)
}

fn is_searchable_archive(name: &str) -> bool {
    is_zip_file(name) || name.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty() && ["tar", "gz", "tgz", "xz", "txz", "7z", "rar"].iter().any(|candidate| candidate.eq_ignore_ascii_case(ext))
    })
}

impl Side {
    fn cur(&self) -> &Panel {
        &self.tabs[self.current]
    }
    fn cur_mut(&mut self) -> &mut Panel {
        &mut self.tabs[self.current]
    }
}

pub struct XcmdApp {
    hosts: Vec<Option<Arc<PluginHost>>>,
    plugin_errors: Vec<Option<String>>,
    columns: Vec<Arc<Columns>>,
    plugin_keys: Vec<String>,
    mount_parents: Vec<Option<MountParent>>,
    mount_tx: Sender<MountResult>,
    mount_rx: Receiver<MountResult>,
    transfer_tx: Sender<Response>,
    transfer_rx: Receiver<Response>,
    archive_edit_tx: Sender<ArchiveEditResult>,
    archive_edit_rx: Receiver<ArchiveEditResult>,
    archive_edits: HashMap<u64, (usize, String, Vec<usize>)>,
    archive_cancel: HashMap<u64, Arc<AtomicBool>>,
    mounting: HashMap<u64, Mounting>,
    /// Where to go in an archive being opened (by tab uid): its folder (as
    /// names from the archive's root) and the item to put the cursor on.
    /// For an item Find files found inside the archive.
    mount_targets: HashMap<u64, (Vec<String>, String)>,
    waker: Waker,
    cache: DirCache<CacheKey>,
    /// Folder sizes added up before (see `app/folder_sizes.rs`).
    size_cache: SizeCache,
    sides: [Side; 2],
    /// Side with the keyboard focus (0 = left).
    active: usize,
    next_uid: u64,
    /// Recently closed tabs: (side, path), newest last.
    closed_tabs: Vec<(usize, SavedTab, usize)>,
    pending: HashMap<u64, Pending>,
    request_plugins: HashMap<u64, usize>,
    plugin_forms: Vec<crate::plugin_form::PluginForm>,
    /// When each request in `pending` was sent (for the tasks list).
    started: HashMap<u64, Instant>,
    palette: Palette,
    /// Open dialogs (New folder…), each in its own window.
    prompts: Vec<OpenPrompt>,
    /// The bookmark forms open (Add bookmark…, Edit bookmark).
    bookmark_forms: Vec<OpenBookmarkForm>,
    /// What each plugin offers to do from its node (New connection…), as
    /// its last `roots` said: F7 in its list does the first.
    root_actions: HashMap<usize, Vec<xcmd_protocol::RootAction>>,
    /// Find files dialogs, at most one per tab.
    finds: Vec<OpenFind>,
    /// Multi-rename windows (Ctrl+M), and the number of the last one.
    multi_renames: Vec<OpenMultiRename>,
    /// Properties windows (Alt+Enter).
    properties: Vec<OpenProperties>,
    next_properties: u64,
    /// Properties windows to open on a tab (Change attributes…) once their
    /// values say which tabs there are.
    pending_tab: HashMap<u64, Vec<String>>,
    /// The last property change, for Ctrl+Z.
    props_undo: Option<UndoProps>,
    /// Ctrl+Z's requests still running.
    props_undo_left: usize,
    next_multi_rename: u64,
    /// The batches of the rename log, newest first, once read (None:
    /// read again when needed).
    multi_rename_log: Option<Vec<xcmd_core::rename::log::LoggedBatch>>,
    /// What is kept of searches put away (in tabs' histories) besides
    /// their items, which the cache keeps (see `search_key`), by id.
    kept_searches: HashMap<u64, (usize, KeptSearch)>,
    /// Numbers searches (see `SearchSpec::id`).
    next_search: u64,
    /// Open Delete dialogs (and the deletions they run).
    ops: Vec<OpenOp>,
    /// Pack (Alt+F5) starts with the compression and names to skip used
    /// last.
    pack_level: crate::op_dlg::Level,
    pack_skip: String,
    /// Copy and Move of search results keep their folders (as chosen
    /// last).
    transfer_keep_folders: bool,
    /// The kind of archive Pack made last (its extension).
    pack_format: String,
    /// The kinds the plugins make, once asked; and the answer on its way.
    pack_formats: Option<Vec<crate::op_dlg::PackFormat>>,
    pack_formats_rx: Option<Receiver<Vec<crate::op_dlg::PackFormat>>>,
    /// Extract's choices of last time (this session).
    extract_own_folder: bool,
    extract_existing: crate::extract::Existing,
    /// The Settings window, while open (there is at most one).
    settings_win: Option<SettingsWindow>,
    /// The plugin (id) and column set the Columns setting shows, once one
    /// was picked there or "Column settings…" was chosen in a tab (else the
    /// active tab's).
    settings_columns: Option<(String, Option<String>)>,
    /// It shows the plugin's top level's columns (if it has its own)
    /// instead of the set; with no plugin picked, as the active tab is.
    settings_top: bool,
    next_prompt: u64,
    /// The last pattern used to select items (offered again).
    last_pattern: String,
    /// Native handle of the main window, for owning dialog windows.
    main_window: Option<isize>,
    icon: Arc<egui::IconData>,
    /// Bring this dialog window to the front (its request was refused).
    focus_viewport: Option<egui::ViewportId>,
    /// The current drag already left the window (and was handed to the
    /// system, where it can be).
    dragged_out: bool,
    /// A drag out of xcmd that the system goes on with (macOS): the plugin
    /// and folder the items came from, and how many there are.
    drag_out_pending: Option<(usize, String, usize)>,
    status: StatusBar,
    show_hidden: bool,
    /// Palette for the theme in effect (follows the OS in System mode).
    theme: Theme,
    dark_theme: ThemeChoice,
    light_theme: ThemeChoice,
    /// The dark and light palettes as shown: the chosen ones (or a
    /// preview), in their more-contrast variants when that's on.
    shown: (Theme, Theme),
    custom_themes: Vec<ThemeChoice>,
    theme_preview: Option<ThemeChoice>,
    theme_error: Option<String>,
    /// The themes folder's themes, as last read.
    themes_dir: crate::themes_dir::ThemesDir,
    /// The theme editor, while it is open.
    theme_editor: Option<ThemeEditor>,
    /// The question before deleting a theme, while it is asked.
    theme_deletion: Option<ThemeDeletion>,
    fonts: crate::fonts::SystemFonts,
    file_font: egui::FontId,
    /// The family highlighted in Settings' font menu, and its preview font.
    font_preview: Option<(String, egui::FontId)>,
    font_error: Option<String>,
    settings: Settings,
    updater: crate::updater::Updater,
    /// What the update's helper said after the restart, until shown.
    update_result: Option<String>,
    /// The update failed: why, the backups' folder if any, and its window.
    update_failure: Option<(String, Option<std::path::PathBuf>, DialogWindow)>,
    toast: Option<(String, Instant)>,
    /// The toast stays longer (Updated to …).
    toast_long: bool,
    /// Latest message for screen readers (exposed as a polite live region).
    announcement: String,
    restorer: Restorer,
    /// Hover highlights are shown only while the mouse is in use: keyboard
    /// navigation hides them, moving or clicking the mouse brings them back.
    mouse_mode: bool,
    /// Ctrl+wheel movement not yet turned into a zoom step (smooth wheels
    /// and touchpads send many small deltas).
    zoom_wheel: f32,
    /// Settings changed at this time and are not saved yet (debounced).
    settings_dirty: Option<Instant>,
    /// Opens files with their default apps.
    opener: crate::os_open::Opener,
    /// Files of plugins whose paths aren't local, copied here to be edited
    /// (F4) or opened (Enter), and written back when saved.
    edits: Edits,
    /// Archive edits writing such a copy back: request id → the copy's id.
    edit_saves: HashMap<u64, u64>,
    /// Archive edits adding a file to edit (Shift+F4), by request id.
    new_files: HashMap<u64, NewFile>,
    /// Items cut to the clipboard came from this folder (plugin, path): it
    /// is read again when xcmd gets the focus back, since they may have
    /// been pasted (moved) in Explorer meanwhile.
    cut_from: Option<(usize, String)>,
    /// The window had the focus last frame.
    was_focused: bool,
    /// The drive menu: the icon at the left of a panel's path (or Alt+F1 /
    /// Alt+F2) for its current tab, ▾ after a tab strip's "+" for a new tab.
    drives: crate::drives::DriveMenu,
    /// Where each side's ▾ was drawn last: the menu opens under it.
    drive_buttons: [Rect; 2],
    /// The last key pressed was an Alt shortcut (Alt+., Alt+←…): the text
    /// Windows makes of it (a ".") is not typing.
    after_alt_key: bool,
    /// The quick view, while open.
    pane: Option<Pane>,
    /// The quick view has the keyboard (Tab switches between it and the list).
    viewer_focus: bool,
    /// Viewer windows (F3), each showing one file.
    viewers: Vec<ViewerWindow>,
    /// Two files compared in the panels (Shift+F3 in compare mode): each
    /// where its panel's list was, until it closes.
    diff: Option<viewer::PanelComparison>,
    /// The panels its files come from: their current tabs are joined to it
    /// (both, unless both files are from one panel).
    diff_tabs: [bool; 2],
    terminal: Option<crate::terminal::LocalTerminal>,
    plugin_terminals: HashMap<(usize, String), crate::terminal::LocalTerminal>,
    terminal_contexts: HashMap<u64, (String, Option<String>)>,
    plugin_terminal_errors: HashMap<(usize, String), String>,
    terminal_expanded: bool,
    terminal_focus: bool,
    terminal_command: String,
    terminal_panel: Option<(u64, String)>,
    terminal_start_error: Option<String>,
    /// Terminals popped out into windows of their own.
    terminal_windows: Vec<TerminalWindow>,
    /// Numbers their windows (each window needs its own id).
    next_terminal_window: u64,
    /// Compare mode (Shift+F2), while on.
    compare: Option<compare_mode::Compare>,
    /// Compare mode itself is moving its tabs (other navigation ends it).
    compare_nav: bool,
    /// A folder compare mode showed as missing, being created for a copy.
    compare_creating: Option<compare_mode::Creating>,
}

/// Finds the local plugin: the standalone executable next to xcmd if
/// present, otherwise xcmd itself in plugin mode.
fn local_plugin_command() -> Option<Command> {
    // Override for plugin development, e.g. XCMD_LOCAL_PLUGIN="python3 plugin.py"
    // (split on whitespace, so paths with spaces are not supported here).
    if let Ok(spec) = std::env::var("XCMD_LOCAL_PLUGIN") {
        let mut parts = spec.split_whitespace();
        if let Some(program) = parts.next() {
            let mut cmd = Command::new(program);
            cmd.args(parts);
            return Some(cmd);
        }
    }
    if let Some(command) = standalone_plugin_command("local") { return Some(command); }
    let exe = std::env::current_exe().ok()?;
    let mut cmd = Command::new(exe);
    cmd.args(["--plugin", "local"]);
    Some(cmd)
}

fn standalone_plugin_command(id: &str) -> Option<Command> {
    if let Some(spec) = std::env::var_os(format!("XCMD_{}_PLUGIN", id.to_ascii_uppercase())) {
        return Some(Command::new(spec));
    }
    let exe = std::env::current_exe().ok()?;
    let plugin = exe.parent()?.join(format!("xcmd-plugin-{id}{}", std::env::consts::EXE_SUFFIX));
    plugin.is_file().then(|| Command::new(plugin))
}

impl XcmdApp {
    pub fn new(cc: &eframe::CreationContext<'_>, settings: Settings, restorer: Restorer) -> Self {
        let ctx = cc.egui_ctx.clone();
        let waker: Waker = Arc::new(move || ctx.request_repaint());
        let (local, local_error) = match local_plugin_command() {
            Some(cmd) => match PluginHost::spawn(cmd, waker.clone()) {
                Ok(h) => (Some(h), None),
                Err(e) => (None, Some(format!("Could not start the local file system plugin: {e}"))),
            },
            None => (None, Some("Local files plugin not found".to_owned())),
        };
        let spawn = |id: &str| match standalone_plugin_command(id) {
            Some(cmd) => match PluginHost::spawn(cmd, waker.clone()) {
                Ok(h) => (Some(h), None),
                Err(e) => (None, Some(format!("Could not start the {id} plugin: {e}"))),
            },
            None => (None, None),
        };
        // Not the ones turned off in Settings → Plugins.
        let off = |id: &str| settings.disabled_plugins.iter().any(|k| k == id);
        let (s3, s3_error) = if off("s3") { (None, None) } else { spawn("s3") };
        let (sftp, sftp_error) = if off("sftp") { (None, None) } else { spawn("sftp") };
        let mut app = Self::with_hosts(&cc.egui_ctx, settings, restorer, [local, s3, None, sftp], [local_error, s3_error, None, sftp_error]);
        app.updater = crate::updater::Updater::new();
        app
    }

    fn with_hosts<const N: usize>(
        ctx: &egui::Context,
        settings: Settings,
        restorer: Restorer,
        hosts: [Option<PluginHost>; N],
        plugin_errors: [Option<String>; N],
    ) -> Self {
        let mut hosts: Vec<_> = hosts.into_iter().collect();
        let mut plugin_errors: Vec<_> = plugin_errors.into_iter().collect();
        crate::containers::set_disabled(&settings.disabled_plugins);
        hosts.resize_with(5, || None);
        plugin_errors.resize_with(5, || None);
        let mut fonts = crate::fonts::install(ctx);
        let mut font_error = None;
        let file_font = fonts.file_list_font(ctx, &settings.file_font_family, settings.file_font_size)
            .unwrap_or_else(|error| {
                eprintln!("xcmd: {error}; using the default file-list font");
                font_error = Some(error);
                egui::FontId::proportional(crate::fonts::DEFAULT_FILE_SIZE)
            });
        // Your themes are in the themes folder, named in the settings by
        // their file names.
        let mut theme_errors = Vec::new();
        let [dark_theme, light_theme] = [
            (settings.dark_theme, settings.dark_theme_file.as_deref().map(crate::themes_dir::resolve)),
            (settings.light_theme, settings.light_theme_file.as_deref().map(crate::themes_dir::resolve)),
        ].map(|(id, path)| ThemeChoice::configured(id, path.as_deref()).unwrap_or_else(|error| {
            eprintln!("xcmd: cannot load theme: {error}");
            theme_errors.push(error);
            ThemeChoice::builtin(id)
        }));
        let theme_error = (!theme_errors.is_empty()).then(|| format!("Cannot load theme: {}", theme_errors.join("; ")));
        let custom_themes = [&dark_theme, &light_theme].into_iter()
            .filter(|choice| matches!(choice.source, ThemeSource::File(_))).cloned().collect();
        // The system's contrast theme and animation setting, before the
        // first style is made.
        crate::system::refresh();
        let more = crate::theme::more_contrast(settings.more_contrast);
        let shown = (dark_theme.palette.contrasted(more), light_theme.palette.contrasted(more));
        Theme::install(ctx, settings.theme, &shown.0, &shown.1);
        crate::fonts::apply_file_list(ctx, &file_font);
        ctx.set_zoom_factor(settings.zoom);
        let theme = Theme::current(ctx, &shown.0, &shown.1);
        let home = hosts[LOCAL].as_ref().map(|h| h.info.home.clone()).unwrap_or_default();
        let plugin_keys = ["local", "s3", "unknown", "sftp", "bookmarks"];
        // The plugin's own description; the Bookmarks location's is the app's.
        let info_of = |i: usize| hosts[i].as_ref().map(|h| h.info.clone()).or_else(|| (i == BOOKMARKS).then(bookmarks_info));
        let columns: Vec<Arc<Columns>> = (0..plugin_keys.len()).map(|i| {
            let declared = info_of(i).map(|info| info.columns).unwrap_or_default();
            Arc::new(plugin_columns(&settings, plugin_keys[i], declared, None))
        }).collect();

        // Restore the saved tabs (or one tab at home per side).
        let mut next_uid = 1;
        let mut sides = [0, 1].map(|side| {
            let mut saved = settings.tabs[side].clone();
            if saved.is_empty() {
                saved.push(SavedTab::new(home.clone(), Sort::default()));
            }
            let tabs = saved
                .into_iter()
                .map(|SavedTab { path, sort, plugin, column_set }| {
                    let plugin_index = plugin_keys.iter().position(|key| *key == plugin).unwrap_or(UNKNOWN);
                    let info = info_of(plugin_index);
                    let error = plugin_errors[plugin_index].clone().or_else(|| {
                        info.is_none().then(|| {
                            if settings.disabled_plugins.contains(&plugin) {
                                format!("The {plugin} plugin is disabled in Settings → Plugins")
                            } else {
                                format!("{plugin} plugin is not available")
                            }
                        })
                    });
                    let listing = match &error {
                        Some(m) => Listing::failed(path, m.clone()),
                        None => {
                            let columns = match &info {
                                Some(info) => columns_at(&settings, &plugin, info, &path, column_set.as_deref()),
                                None => plugin_columns(&settings, &plugin, Vec::new(), column_set.as_deref()),
                            };
                            Listing::new(path, None, sort.clone(), settings.show_hidden, Arc::new(columns))
                        }
                    };
                    next_uid += 1;
                    let sep = info.as_ref().map(|i| i.sep.clone())
                        .unwrap_or_else(|| if plugin_index != LOCAL && plugin_index != UNKNOWN { "/".into() } else { std::path::MAIN_SEPARATOR.to_string() });
                    let mut p = Panel::new(next_uid, listing, sep.clone());
                    p.plugin = plugin_index;
                    p.plugin_key = plugin;
                    if let Some(info) = &info { p.set_plugin_info(info); }
                    p.sort = sort;
                    p.column_set = column_set;
                    p.needs_load = error.is_none();
                    p
                })
                .collect::<Vec<_>>();
            let current = settings.current_tab[side].min(tabs.len() - 1);
            Side { tabs, current, opener: None }
        });
        let active = settings.active_panel.min(1);
        let (mount_tx, mount_rx) = mpsc::channel();
        let (transfer_tx, transfer_rx) = mpsc::channel();
        let (archive_edit_tx, archive_edit_rx) = mpsc::channel();
        let context = ctx.clone();
        let waker: Waker = Arc::new(move || context.request_repaint());
        // Only the tabs on screen are read now; the rest when first shown.
        let start: Vec<(usize, String)> = sides
            .iter_mut()
            .enumerate()
            .map(|(i, s)| {
                s.cur_mut().needs_load = false;
                (i, s.cur().listing.path.clone())
            })
            .collect();

        let mut app = XcmdApp {
            hosts: hosts.into_iter().map(|host| host.map(Arc::new)).collect(),
            plugin_errors: plugin_errors.into(),
            columns: columns.into(),
            plugin_keys: plugin_keys.map(String::from).into(),
            mount_parents: vec![None; 5],
            mount_tx,
            mount_rx,
            transfer_tx,
            transfer_rx,
            archive_edit_tx,
            archive_edit_rx,
            archive_edits: HashMap::new(),
            archive_cancel: HashMap::new(),
            mounting: HashMap::new(),
            mount_targets: HashMap::new(),
            edits: Edits::new(waker.clone()),
            edit_saves: HashMap::new(),
            new_files: HashMap::new(),
            waker,
            cache: DirCache::new(CACHE_DIRS, CACHE_BYTES),
            size_cache: SizeCache::default(),
            sides,
            active,
            next_uid: next_uid + 1,
            closed_tabs: Vec::new(),
            pending: HashMap::new(),
            request_plugins: HashMap::new(),
            plugin_forms: Vec::new(),
            started: HashMap::new(),
            palette: Palette::new(),
            prompts: Vec::new(),
            bookmark_forms: Vec::new(),
            root_actions: HashMap::new(),
            finds: Vec::new(),
            multi_renames: Vec::new(),
            properties: Vec::new(),
            next_properties: 0,
            pending_tab: HashMap::new(),
            props_undo: None,
            props_undo_left: 0,
            next_multi_rename: 0,
            multi_rename_log: None,
            kept_searches: HashMap::new(),
            next_search: 0,
            ops: Vec::new(),
            pack_level: crate::op_dlg::Level::Normal,
            pack_skip: String::new(),
            transfer_keep_folders: false,
            pack_format: "zip".into(),
            pack_formats: None,
            pack_formats_rx: None,
            extract_own_folder: true,
            extract_existing: crate::extract::Existing::Skip,
            settings_win: None,
            settings_columns: None,
            settings_top: false,
            next_prompt: 0,
            main_window: None,
            focus_viewport: None,
            dragged_out: false,
            drag_out_pending: None,
            last_pattern: "*.*".to_owned(),
            icon: Arc::new(crate::app_icon()),
            status: StatusBar::new(),
            show_hidden: settings.show_hidden,
            theme,
            dark_theme,
            light_theme,
            shown,
            custom_themes,
            theme_preview: None,
            theme_error,
            themes_dir: Default::default(),
            theme_editor: None,
            theme_deletion: None,
            fonts,
            file_font,
            font_preview: None,
            font_error,
            settings,
            updater: crate::updater::Updater::disabled(),
            update_result: None,
            update_failure: None,
            toast_long: false,
            toast: None,
            announcement: String::new(),
            restorer,
            mouse_mode: true,
            zoom_wheel: 0.0,
            settings_dirty: None,
            opener: crate::os_open::Opener::new(ctx.clone()),
            after_alt_key: false,
            drives: Default::default(),
            cut_from: None,
            was_focused: true,
            drive_buttons: [Rect::NOTHING; 2],
            pane: None,
            viewer_focus: false,
            viewers: Vec::new(),
            diff: None,
            diff_tabs: [true, true],
            terminal: None,
            plugin_terminals: HashMap::new(),
            terminal_contexts: HashMap::new(),
            plugin_terminal_errors: HashMap::new(),
            terminal_expanded: false,
            terminal_focus: false,
            terminal_command: String::new(),
            terminal_panel: None,
            terminal_start_error: None,
            terminal_windows: Vec::new(),
            next_terminal_window: 0,
            compare: None,
            compare_nav: false,
            compare_creating: None,
        };
        for (side, path) in start {
            app.navigate(side, path, None);
        }
        if let Some(error) = app.theme_error.clone() {
            app.toast(error);
        }
        if let Some(error) = app.font_error.clone() {
            app.toast(error);
        }
        app
    }

    fn panel(&self, side: usize) -> &Panel {
        self.sides[side].cur()
    }

    pub fn report_update(&mut self, message: String) {
        self.update_result = Some(message);
    }

    fn panel_mut(&mut self, side: usize) -> &mut Panel {
        self.sides[side].cur_mut()
    }

    /// The tab with this uid, wherever it is.
    fn tab_by_uid(&mut self, uid: u64) -> Option<&mut Panel> {
        self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()).find(|p| p.uid == uid)
    }

    /// True if the tab is the one shown on the active side.
    fn is_focused_tab(&self, uid: u64) -> bool {
        self.panel(self.active).uid == uid
    }

    fn mark_settings_dirty(&mut self) {
        self.settings_dirty.get_or_insert_with(Instant::now);
    }

    /// The column sets of `plugin`, if any were set up.
    fn column_sets(&self, plugin: usize) -> Option<&ColumnSets> {
        self.settings.columns.get(self.plugin_keys.get(plugin)?)
    }

    /// The name of the column set the panel on `side` shows (None: its
    /// plugin's default set).
    fn shown_column_set(&self, side: usize) -> Option<String> {
        let p = self.panel(side);
        self.column_sets(p.plugin)?.resolve(p.column_set.as_deref()).map(str::to_owned)
    }

    /// Changes the column sets of plugin `key` (by id: it needn't be
    /// running in a tab), which every plugin with its id shares (all open
    /// ZIP archives, say), and shows the result in every tab. `edit` gets
    /// the sets and the plugin's folder columns, and says whether it
    /// changed anything.
    fn edit_plugin_column_sets(&mut self, key: &str, edit: impl FnOnce(&mut ColumnSets, &[ColumnDef]) -> bool) -> bool {
        self.edit_plugin_column_sets_at(key, false, edit)
    }

    /// The same; `top`: with the columns of its top level, if it declares
    /// its own (whose settings are `ColumnSets::top`).
    fn edit_plugin_column_sets_at(&mut self, key: &str, top: bool, edit: impl FnOnce(&mut ColumnSets, &[ColumnDef]) -> bool) -> bool {
        let declared = if top { self.declared_top_columns(key) } else { self.declared_columns(key) };
        let Some(declared) = declared else { return false };
        let mut sets = self.settings.columns.get(key).cloned().unwrap_or_default();
        if !edit(&mut sets, &declared) {
            return false;
        }
        if sets.is_empty() {
            self.settings.columns.remove(key);
        } else {
            self.settings.columns.insert(key.to_owned(), sets);
        }
        self.refresh_columns(key);
        self.mark_settings_dirty();
        true
    }

    /// The columns plugin `key` declares for its folders (see
    /// [`Self::plugin_info_by_key`]).
    fn declared_columns(&self, key: &str) -> Option<Vec<ColumnDef>> {
        Some(self.plugin_info_by_key(key)?.columns.clone())
    }

    /// The columns it declares for its top level, if it has its own.
    fn declared_top_columns(&self, key: &str) -> Option<Vec<ColumnDef>> {
        Some(self.plugin_info_by_key(key)?.root_columns.clone()).filter(|c| !c.is_empty())
    }

    /// The panel on `side` is at its plugin's top level, which has columns
    /// of its own (with settings of their own, and no column sets).
    fn at_top_level(&self, side: usize) -> bool {
        let p = self.panel(side);
        self.hosts.get(p.plugin).and_then(Option::as_ref).is_some_and(|h| is_top_level(&h.info, &p.listing.path))
    }

    /// Plugin `key`'s description: as a plugin with that id that is running
    /// answered `hello`, or, for ZIP, as its built-in description says (no
    /// archive needs to be open). None if neither.
    fn plugin_info_by_key(&self, key: &str) -> Option<std::borrow::Cow<'_, xcmd_protocol::PluginInfo>> {
        use std::borrow::Cow;
        let running = (0..self.hosts.len().min(self.plugin_keys.len()))
            .find_map(|j| if self.plugin_keys[j] == key { self.hosts[j].as_ref() } else { None });
        match running {
            Some(host) => Some(Cow::Borrowed(&host.info)),
            None if key == "zip" => Some(Cow::Owned(xcmd_plugin_zip::plugin_info())),
            None if key == "bookmarks" => Some(Cow::Owned(bookmarks_info())),
            None => None,
        }
    }

    /// A plugin's name, by id.
    /// A plugin's icon, as the drive menu shows it (an archive plugin's:
    /// an archive).
    fn plugin_icon(&self, key: &str) -> crate::tabs::RootIcon {
        let running = (0..self.hosts.len().min(self.plugin_keys.len()))
            .find_map(|j| if self.plugin_keys[j] == key { self.hosts[j].as_ref() } else { None });
        match (running, key) {
            (_, "zip" | "tar" | "gz" | "xz" | "7z" | "rar") => crate::tabs::RootIcon::Archive,
            (_, "bookmarks") => crate::tabs::RootIcon::Bookmark,
            (Some(host), _) => crate::tabs::RootIcon::from_name(host.info.root_icon.as_deref()),
            (None, "s3") => crate::tabs::RootIcon::Bucket,
            (None, "sftp") => crate::tabs::RootIcon::Terminal,
            (None, _) => crate::tabs::RootIcon::Drive,
        }
    }

    fn plugin_name(&self, key: &str) -> String {
        let running = (0..self.hosts.len().min(self.plugin_keys.len()))
            .find_map(|j| if self.plugin_keys[j] == key { self.hosts[j].as_ref() } else { None });
        match (running, key) {
            (Some(host), _) => host.info.name.clone(),
            (None, "local") => "Local files".into(),
            (None, "s3") => "Amazon S3".into(),
            (None, "sftp") => "SFTP".into(),
            (None, "zip") => xcmd_plugin_zip::plugin_info().name,
            (None, "bookmarks") => "Bookmarks".into(),
            (None, other) => other.to_owned(),
        }
    }

    /// The plugin (id) and column set (None: the default set) the Columns
    /// setting shows: as picked there, else the active tab's.
    fn settings_columns_target(&self) -> (String, Option<String>) {
        match &self.settings_columns {
            Some((key, set)) => {
                let set = set.clone().filter(|n| self.settings.columns.get(key).is_some_and(|s| s.resolve(Some(n.as_str())).is_some()));
                (key.clone(), set)
            }
            None => {
                let p = self.panel(self.active);
                let key = if p.plugin == UNKNOWN { "local".to_owned() } else { self.plugin_keys[p.plugin].clone() };
                (key, self.shown_column_set(self.active))
            }
        }
    }

    /// The Columns setting shows the top level's columns of its plugin.
    fn settings_columns_on_top(&self) -> bool {
        match &self.settings_columns {
            Some((key, _)) => self.settings_top && self.declared_top_columns(key).is_some(),
            None => self.at_top_level(self.active),
        }
    }

    /// Every plugin the Columns setting offers: Local, S3, SFTP and ZIP,
    /// then others with column settings saved; each with its name and why
    /// its columns aren't known, if they aren't. A plugin that isn't
    /// installed is left out, unless it has column settings saved or the
    /// setting shows it.
    fn column_plugins(&self) -> Vec<(String, String, Option<String>, crate::tabs::RootIcon)> {
        let shown = self.settings_columns_target().0;
        let mut keys: Vec<String> = ["local", "s3", "sftp", "zip"].map(String::from).into();
        for key in self.plugin_keys.iter().chain(self.settings.columns.keys()) {
            if key != "unknown" && !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        keys.into_iter()
            .map(|key| {
                let why = self.declared_columns(&key).is_none().then(|| {
                    let index = (0..self.plugin_keys.len()).find(|&j| self.plugin_keys[j] == key);
                    match index.and_then(|j| self.plugin_errors.get(j).cloned().flatten()) {
                        Some(_) => "didn't start".to_owned(),
                        None => "isn't installed".to_owned(),
                    }
                });
                (key.clone(), self.plugin_name(&key), why, self.plugin_icon(&key))
            })
            .filter(|(key, _, why, _)| {
                why.as_deref() != Some("isn't installed") || self.settings.columns.contains_key(key) || *key == shown
            })
            .collect()
    }

    /// Starts plugin `plugin` (Local files, S3 or SFTP) again after it
    /// failed to start or stopped: as at startup; then its tabs are read
    /// again (the others when first shown), and the drive menu asks it for
    /// its places when next opened.
    fn restart_plugin(&mut self, plugin: usize) {
        if !matches!(plugin, LOCAL | S3 | SFTP) || self.hosts[plugin].is_some() {
            return;
        }
        if self.settings.disabled_plugins.contains(&self.plugin_keys[plugin]) {
            return;
        }
        let key = self.plugin_keys[plugin].clone();
        let name = self.plugin_name(&key);
        let command = if plugin == LOCAL { local_plugin_command() } else { standalone_plugin_command(&key) };
        let Some(command) = command else {
            let message = format!("The {name} plugin isn't installed");
            self.plugin_errors[plugin] = Some(message.clone());
            return self.toast(message);
        };
        let host = match PluginHost::spawn(command, self.waker.clone()) {
            Ok(host) => host,
            Err(e) => {
                let message = format!("Could not start the {name} plugin: {e}");
                self.plugin_errors[plugin] = Some(message.clone());
                return self.toast(message);
            }
        };
        let info = host.info.clone();
        self.columns[plugin] = Arc::new(plugin_columns(&self.settings, &key, info.columns.clone(), None));
        self.hosts[plugin] = Some(Arc::new(host));
        self.plugin_errors[plugin] = None;
        let mut shown = Vec::new();
        for (si, side) in self.sides.iter_mut().enumerate() {
            let current = side.current;
            for (ti, p) in side.tabs.iter_mut().enumerate() {
                if p.plugin != plugin {
                    continue;
                }
                p.set_plugin_info(&info);
                p.sep = info.sep.clone();
                if ti == current {
                    shown.push((si, ti, p.listing.path.clone(), p.cursor_name()));
                } else {
                    p.needs_load = true;
                }
            }
        }
        for (si, ti, path, cursor) in shown {
            self.navigate_tab(si, ti, path, cursor);
        }
        self.toast(format!("The {name} plugin started again"));
    }

    /// The status bar's update button, when there is something to do about
    /// an update (see `status::UpdateState`).
    fn update_badge(&self) -> Option<crate::status::UpdateBadge> {
        use crate::status::{UpdateBadge, UpdateState};
        let u = &self.updater;
        if !u.enabled() {
            return None;
        }
        // Restart chosen: so until the window is gone (the download is
        // handed over, so it no longer counts as downloaded).
        let state = if u.installing {
            UpdateState::Restarting
        } else if let Some(d) = u.download_task() {
            if d.verifying {
                UpdateState::Verifying
            } else {
                UpdateState::Downloading(d.total.map(|total| d.received as f32 / total.max(1) as f32))
            }
        } else if u.downloaded() {
            UpdateState::Ready
        } else if let Some(why) = &u.failure {
            UpdateState::Failed(why.clone())
        } else if u.available() && !u.checking() {
            UpdateState::Available
        } else {
            return None;
        };
        Some(UpdateBadge { state, version: u.release_version().unwrap_or_else(|| "the update".into()) })
    }

    /// Restart (to update): installs the downloaded update and restarts, after
    /// asking when work would be cut short (a copy, a search, an edit
    /// being saved back…).
    fn ask_restart_to_update(&mut self, ctx: &egui::Context) {
        if !self.updater.downloaded() {
            return self.toast("No update has been downloaded yet");
        }
        let running: Vec<String> = self
            .tasks()
            .into_iter()
            .filter(|t| !matches!(t.id, TaskId::List(_) | TaskId::Details(_) | TaskId::Update))
            .map(|t| t.title)
            .collect();
        let editing = self.theme_editor.is_some();
        if running.is_empty() && !editing {
            return self.updater.restart_and_close(ctx);
        }
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::RestartToUpdate)) {
            return;
        }
        let mut what: Vec<String> = running;
        if editing {
            what.push("The theme editor is open".into());
        }
        let note = format!("{}. Restarting now stops it; tabs and windows come back.", what.join(", "));
        let version = self.updater.release_version().unwrap_or_else(|| "the update".into());
        let prompt = Prompt::new(
            PromptText {
                title: "Restart to update".into(),
                context_label: "Installs",
                context: format!("Cross Commander {version}"),
                context_is_dir: false,
                label: "",
                action: "Restart",
                busy_action: "Restarting…",
            },
            String::new(),
        )
        .confirm("Restart xcmd now, with work still running?".to_owned(), None, note);
        self.open_prompt_for(ctx, PromptFor::RestartToUpdate, UNKNOWN, "/".into(), prompt);
    }

    /// Turns plugin `key` on or off (Settings → Plugins), at once: SFTP's or
    /// S3's program is started or stopped (its tabs read again, or saying
    /// it is off); an archive plugin's archives are opened again, or not.
    /// Local files is always on.
    fn set_plugin_enabled(&mut self, key: &str, on: bool) {
        if key == "local" {
            return;
        }
        let off = &mut self.settings.disabled_plugins;
        let was_on = !off.iter().any(|k| k == key);
        if on == was_on {
            return;
        }
        if on {
            off.retain(|k| k != key);
        } else {
            off.push(key.to_owned());
        }
        self.settings.save();
        crate::containers::set_disabled(&self.settings.disabled_plugins);
        crate::containers::inspect_again();
        let name = self.plugin_name(key);
        let Some(plugin) = [S3, SFTP].into_iter().find(|&p| self.plugin_keys[p] == key) else {
            return self.toast(format!("{name} {}", if on { "enabled" } else { "disabled" }));
        };
        if on {
            self.plugin_errors[plugin] = None;
            self.restart_plugin(plugin);
            return;
        }
        // Off: stopped as if it had exited, its tabs saying so.
        if let Some(host) = self.hosts[plugin].take() {
            let message = format!("The {name} plugin is disabled in Settings → Plugins");
            self.plugin_terminals.retain(|(owner, _), _| *owner != plugin);
            self.terminal_windows.retain(|w| w.plugin != Some(plugin));
            self.plugin_terminal_errors.retain(|(owner, _), _| *owner != plugin);
            self.plugin_forms.retain(|f| !Arc::ptr_eq(&f.host, &host));
            let ids: Vec<_> = self.request_plugins.iter()
                .filter_map(|(&id, &p)| (p == plugin && self.pending.contains_key(&id)).then_some(id))
                .collect();
            for id in ids {
                self.handle_response(Response::Error { id, message: message.clone(), code: None });
            }
            for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()).filter(|p| p.plugin == plugin) {
                p.listing = Listing::failed(p.listing.path.clone(), message.clone());
                p.needs_load = false;
            }
        }
        self.plugin_errors[plugin] = None;
        self.drives.forget(plugin);
        self.toast(format!("{name} disabled"));
    }

    /// Applies a change made in the Columns setting.
    fn settings_columns_action(&mut self, ctx: &egui::Context, action: ColumnsAction) {
        let (key, set) = self.settings_columns_target();
        let top = self.settings_columns_on_top();
        match action {
            ColumnsAction::Plugin(key) => {
                self.settings_columns = Some((key, None));
                self.settings_top = false;
            }
            ColumnsAction::Set(set) => {
                self.settings_columns = Some((key, set));
                self.settings_top = false;
            }
            ColumnsAction::Top => {
                self.settings_columns = Some((key, set));
                self.settings_top = true;
            }
            ColumnsAction::RenameSet | ColumnsAction::DeleteSet if top => {
                self.toast("The top level has no column sets");
            }
            ColumnsAction::Toggle(col) => {
                let mut done = None;
                self.edit_plugin_column_sets_at(&key, top, |sets, declared| {
                    let prefs = sets.prefs_at_mut(set.as_deref(), top);
                    let Some(now) = prefs.resolve(declared).into_iter().find(|e| e.key == col) else { return false };
                    let label = declared.iter().find(|d| d.key == col).map_or(col.clone(), |d| d.label.clone());
                    let changed = prefs.set_visible(declared, &col, !now.visible);
                    if changed {
                        done = Some((label, !now.visible));
                    }
                    changed
                });
                if let Some((label, shown)) = done {
                    self.toast(format!("{label} column {}", if shown { "shown" } else { "hidden" }));
                }
            }
            ColumnsAction::Move(col, delta) => {
                let mut at = None;
                self.edit_plugin_column_sets_at(&key, top, |sets, declared| {
                    let prefs = sets.prefs_at_mut(set.as_deref(), top);
                    let changed = prefs.move_by(declared, &col, delta);
                    let order = prefs.resolve(declared);
                    let label = declared.iter().find(|d| d.key == col).map_or(col.clone(), |d| d.label.clone());
                    at = order.iter().position(|e| e.key == col).map(|i| (label, i + 1, order.len()));
                    changed
                });
                // Which column moved, and where it is now (also when it
                // can't go further).
                if let Some((label, i, n)) = at {
                    self.announce(format!("{label} column, {i} of {n}"));
                }
            }
            ColumnsAction::Reset => {
                let changed = self.edit_plugin_column_sets_at(&key, top, |sets, _| {
                    let prefs = sets.prefs_at_mut(set.as_deref(), top);
                    let had = !prefs.is_empty();
                    *prefs = ColumnPrefs::default();
                    had
                });
                self.toast(if changed { "Columns reset" } else { "The columns are already the plugin's own" });
            }
            ColumnsAction::NewSet => self.ask_settings_column_set_name(ctx, false),
            ColumnsAction::RenameSet => self.ask_settings_column_set_name(ctx, true),
            ColumnsAction::DeleteSet => match set {
                Some(name) => self.ask_delete_column_set(ctx, key, name),
                None => self.toast("The default column set can't be deleted"),
            },
        }
    }

    /// Shows the column settings as they are now in every tab of a plugin
    /// with id `key`, each with its own column set.
    fn refresh_columns(&mut self, key: &str) {
        // As the plugin declares them (the Bookmarks location: as the app does).
        let Some(info) = self.plugin_info_by_key(key).map(std::borrow::Cow::into_owned) else { return };
        for j in 0..self.hosts.len() {
            if self.plugin_keys[j] != key {
                continue;
            }
            if self.hosts[j].is_some() || j == BOOKMARKS {
                self.columns[j] = Arc::new(plugin_columns(&self.settings, key, info.columns.clone(), None));
            }
        }
        for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
            if self.plugin_keys.get(p.plugin).map(String::as_str) != Some(key) {
                continue;
            }
            if matches!(self.hosts.get(p.plugin), Some(Some(_))) || p.plugin == BOOKMARKS {
                // A folder's columns, or the top level's.
                let columns = columns_at(&self.settings, key, &info, &p.listing.path, p.column_set.as_deref());
                p.listing.set_columns(Arc::new(columns));
            }
        }
    }

    /// Changes the columns of the set the panel on `side` shows (at the
    /// top level, the top level's); every tab showing it shows the change.
    fn edit_columns(&mut self, side: usize, edit: impl FnOnce(&mut ColumnPrefs, &[ColumnDef]) -> bool) -> bool {
        let top = self.at_top_level(side);
        let p = self.panel(side);
        let (key, set) = (self.plugin_keys[p.plugin].clone(), p.column_set.clone());
        self.edit_plugin_column_sets_at(&key, top, |sets, declared| edit(sets.prefs_at_mut(set.as_deref(), top), declared))
    }

    /// Shows column set `name` (None: the plugin's default set) in the panel
    /// on `side`.
    fn use_column_set(&mut self, side: usize, name: Option<String>) {
        let plugin = self.panel(side).plugin;
        let name = name.filter(|n| self.column_sets(plugin).is_some_and(|sets| sets.resolve(Some(n.as_str())).is_some()));
        let label = name.clone().unwrap_or_else(|| "Default".into());
        self.panel_mut(side).column_set = name;
        let key = self.plugin_keys[plugin].clone();
        self.refresh_columns(&key);
        self.toast(format!("Column set: {label}"));
    }

    /// Asks for the name of a new column set for the panel on `side`, or a
    /// new name for the set it shows (`rename`).
    fn ask_column_set_name(&mut self, ctx: &egui::Context, side: usize, rename: bool) {
        if self.at_top_level(side) {
            return self.toast("The top level has no column sets");
        }
        let old = self.shown_column_set(side);
        if rename && old.is_none() {
            return self.toast("The default column set can't be renamed");
        }
        let uid = self.panel(side).uid;
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::ColumnSet { tab: Some(u), .. } if *u == uid)) {
            return;
        }
        let p = self.panel(side);
        let (title, label, action, busy, text) = match &old {
            Some(old) if rename => ("Rename column set", "New name", "Rename", "Renaming…", old.clone()),
            _ => ("New column set", "Name", "Create", "Creating…", String::new()),
        };
        let prompt = Prompt::new(
            PromptText {
                title: format!("{title} in {}", p.tab_label()),
                context_label: "For the tab showing",
                context: p.display_path(),
                context_is_dir: true,
                label,
                action,
                busy_action: busy,
            },
            text,
        );
        let key = self.plugin_keys[p.plugin].clone();
        let from = p.column_set.clone();
        let rename = if rename { old } else { None };
        self.open_prompt(ctx, PromptFor::ColumnSet { tab: Some(uid), key, rename, from }, prompt);
    }

    /// Asks for the name of a new column set of the plugin the Columns
    /// setting shows (a copy of the set it shows), or a new name for that
    /// set (`rename`).
    fn ask_settings_column_set_name(&mut self, ctx: &egui::Context, rename: bool) {
        let (key, set) = self.settings_columns_target();
        if rename && set.is_none() {
            return self.toast("The default column set can't be renamed");
        }
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::ColumnSet { tab: None, .. })) {
            return;
        }
        let name = self.plugin_name(&key);
        let (title, label, action, busy, text) = match &set {
            Some(old) if rename => ("Rename column set", "New name", "Rename", "Renaming…", old.clone()),
            _ => ("New column set", "Name", "Create", "Creating…", String::new()),
        };
        let prompt = Prompt::new(
            PromptText {
                title: format!("{title} of {name}"),
                context_label: "Column sets of",
                context: name,
                context_is_dir: false,
                label,
                action,
                busy_action: busy,
            },
            text,
        )
        // A plugin: its icon, as in the Plugin menu.
        .plugin_context(self.plugin_icon(&key));
        let plugin = (0..self.hosts.len().min(self.plugin_keys.len())).find(|&j| self.plugin_keys[j] == key).unwrap_or(UNKNOWN);
        // A new set: a copy of the one shown; with the top level's columns
        // shown (which aren't a set), of the default set.
        let from = if self.settings_columns_on_top() { None } else { set.clone() };
        let what = PromptFor::ColumnSet { tab: None, key, rename: if rename { set } else { None }, from };
        self.open_prompt_for(ctx, what, plugin, "/".into(), prompt);
    }

    /// Creates column set `name` for tab `uid` (a copy of the set it shows,
    /// which it then shows), or renames set `rename` to `name`; as the name
    /// prompt does (tests use it for short).
    #[cfg(test)]
    fn name_column_set(&mut self, uid: u64, rename: Option<String>, name: String) {
        let Some((side, tab)) = self.tab_index(uid) else { return };
        let p = &self.sides[side].tabs[tab];
        let key = self.plugin_keys[p.plugin].clone();
        let from = p.column_set.clone();
        self.name_plugin_column_set(Some(uid), &key, rename, from, name);
    }

    /// Creates column set `name` of plugin `key`, a copy of its set `from`,
    /// or renames its set `rename` to `name`. A new set is shown by tab
    /// `tab`; with no tab, by the Columns setting.
    fn name_plugin_column_set(&mut self, tab: Option<u64>, key: &str, rename: Option<String>, from: Option<String>, name: String) {
        let mut result = Err(String::new());
        self.edit_plugin_column_sets(key, |sets, _| {
            result = match &rename {
                None => sets.create(&name, from.as_deref()),
                Some(old) => sets.rename(old, &name),
            };
            result.is_ok()
        });
        let name = match result {
            Ok(name) => name,
            Err(e) => return self.toast(e),
        };
        match &rename {
            None => match tab {
                Some(uid) => {
                    if let Some((side, t)) = self.tab_index(uid) {
                        self.sides[side].tabs[t].column_set = Some(name.clone());
                    }
                }
                None => {
                    self.settings_columns = Some((key.to_owned(), Some(name.clone())));
                    self.settings_top = false;
                }
            },
            // Every tab showing it keeps showing it.
            Some(old) => {
                self.rename_tabs_column_set(key, old, Some(name.as_str()));
                if let Some((k, Some(set))) = &mut self.settings_columns {
                    if k.as_str() == key && set.as_str() == old.as_str() {
                        *set = name.clone();
                    }
                }
            }
        }
        self.refresh_columns(key);
        self.toast(match rename {
            None => format!("Column set “{name}” created"),
            Some(_) => format!("Column set renamed to “{name}”"),
        });
    }

    /// Tabs of plugins with id `key` showing column set `old` show `new`
    /// instead (None: the default set); closed tabs too.
    fn rename_tabs_column_set(&mut self, key: &str, old: &str, new: Option<&str>) {
        for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
            if self.plugin_keys.get(p.plugin).map(String::as_str) == Some(key) && p.column_set.as_deref() == Some(old) {
                p.column_set = new.map(str::to_owned);
            }
        }
        for (_, tab, plugin) in &mut self.closed_tabs {
            if self.plugin_keys.get(*plugin).map(String::as_str) == Some(key) && tab.column_set.as_deref() == Some(old) {
                tab.column_set = new.map(str::to_owned);
            }
        }
    }

    /// Asks before deleting the column set the panel on `side` shows; tabs
    /// showing it then show the default set.
    fn delete_column_set(&mut self, ctx: &egui::Context, side: usize) {
        if self.at_top_level(side) {
            return self.toast("The top level has no column sets");
        }
        let Some(name) = self.shown_column_set(side) else {
            return self.toast("The default column set can't be deleted");
        };
        let key = self.plugin_keys[self.panel(side).plugin].clone();
        self.ask_delete_column_set(ctx, key, name);
    }

    /// Asks, as the Delete dialog does, before deleting column set `name`
    /// of plugin `key` (see `delete_plugin_column_set`).
    fn ask_delete_column_set(&mut self, ctx: &egui::Context, key: String, name: String) {
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::DeleteColumnSet { key: k, name: n } if *k == key && *n == name)) {
            return;
        }
        let plugin_name = self.plugin_name(&key);
        let prompt = Prompt::new(
            PromptText {
                title: format!("Delete column set {name}"),
                context_label: "Column set of",
                // The plugin first, by its icon; then its set.
                context: format!("{plugin_name} — {name}"),
                context_is_dir: false,
                label: "",
                action: "Delete",
                busy_action: "Deleting…",
            },
            String::new(),
        )
        .plugin_context(self.plugin_icon(&key))
        .confirm(
            "Delete this column set?".to_owned(),
            None,
            "Tabs showing it will show the default set. This can't be undone.".to_owned(),
        );
        self.open_prompt_for(ctx, PromptFor::DeleteColumnSet { key, name }, UNKNOWN, "/".into(), prompt);
    }

    /// Deletes column set `name` of plugin `key`; tabs showing it show the
    /// default set.
    fn delete_plugin_column_set(&mut self, key: &str, name: &str) {
        if self.edit_plugin_column_sets(key, |sets, _| sets.delete(name)) {
            self.rename_tabs_column_set(key, name, None);
            if let Some((k, set)) = &mut self.settings_columns {
                if k.as_str() == key && set.as_deref() == Some(name) {
                    *set = None;
                }
            }
            self.refresh_columns(key);
            self.toast(format!("Column set “{name}” deleted"));
        }
    }

    /// What the column header's menu offers about column sets.
    fn update_column_set_menus(&mut self) {
        for side in 0..2 {
            // The top level's columns have no sets: none offered there.
            if self.at_top_level(side) {
                self.panel_mut(side).column_sets = ColumnSetMenu::default();
                continue;
            }
            let plugin = self.panel(side).plugin;
            let names = self.column_sets(plugin).map_or_else(Vec::new, |sets| sets.names().into_iter().map(str::to_owned).collect());
            let shown = self.shown_column_set(side);
            self.panel_mut(side).column_sets = ColumnSetMenu { names, shown };
        }
    }

    /// Shows column `key` of the panel's plugin if hidden, hides it if shown.
    fn toggle_column(&mut self, side: usize, key: &str) {
        let Some(def) = self.panel(side).listing.columns().defs.iter().find(|d| d.key == key).cloned() else { return };
        if !can_hide(&def) {
            self.toast(format!("The {} column is always shown", def.label));
            return;
        }
        let show = !def.visible;
        if self.edit_columns(side, |p, d| p.set_visible(d, key, show)) {
            self.toast(format!("{} column {}", def.label, if show { "shown" } else { "hidden" }));
        }
    }

    /// The plugin's own columns again, in the set the panel shows.
    fn reset_columns(&mut self, side: usize) {
        let changed = self.edit_columns(side, |p, _| {
            let had = !p.is_empty();
            *p = ColumnPrefs::default();
            had
        });
        self.toast(if changed { "Columns reset" } else { "The columns are already the plugin's own" });
    }

    fn toast(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        self.announce(msg.clone());
        self.toast = Some((msg, Instant::now()));
        self.toast_long = false;
    }

    /// A toast that stays longer than the usual few seconds.
    fn long_toast(&mut self, msg: impl Into<String>) {
        self.toast(msg);
        self.toast_long = true;
    }

    /// After the restart: an update that went in is said in the status bar
    /// (with the version now running); one that failed, in a dialog, with
    /// the backups' folder if there is one.
    fn show_update_result(&mut self, ctx: &egui::Context, theme: &Theme) {
        if let Some(message) = self.update_result.take() {
            if message.starts_with("Update installed successfully") {
                self.long_toast(format!("Updated to {}", crate::settings_dlg::version()));
            } else {
                let why = message.strip_prefix("Update failed: ").unwrap_or(&message).to_owned();
                let backups = why
                    .rsplit_once("Backups remain in ")
                    .map(|(_, dir)| std::path::PathBuf::from(dir.trim().trim_end_matches('.')))
                    .filter(|dir| dir.is_dir());
                let win = self.new_window(ctx, "Update failed".to_owned());
                self.update_failure = Some((why, backups, win));
            }
        }
        let Some((why, backups, win)) = &mut self.update_failure else { return };
        let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
        let mut show = None;
        let shown = win.show(ctx, &env, |ui, own_window| {
            ui.spacing_mut().item_spacing = vec2(8.0, 0.0);
            crate::dialog::heading(ui, theme, "The update couldn't be installed");
            ui.add(egui::Label::new(egui::RichText::new(why.as_str()).size(13.0).color(theme.text)).wrap().selectable(true));
            if let Some(dir) = backups.as_ref() {
                ui.add_space(12.0);
                crate::dialog::caption(ui, theme, "Your previous files are in");
                crate::dialog::context_box(ui, theme, &dir.display().to_string(), true);
                ui.add_space(6.0);
                if crate::dialog::plain_button(ui, theme, "Show", true, 28.0).clicked() {
                    show = Some(dir.clone());
                }
            }
            ui.add_space(16.0);
            crate::dialog::footer(ui, theme, own_window, &[crate::dialog::Button::primary("OK")])[0].clicked()
        });
        let done = shown.close_requested || shown.inner.unwrap_or(false);
        if let Some(dir) = show {
            self.show_local(ctx, &dir, None);
        }
        if done {
            self.update_failure = None;
        }
    }

    /// Tells screen-reader users about something they cannot see change.
    fn announce(&mut self, msg: impl Into<String>) {
        self.announcement = msg.into();
    }

    // ------------------------------------------------------- navigation --

    /// Shows `path` in the current tab of side `idx`.
    fn navigate(&mut self, idx: usize, path: String, select: Option<String>) {
        let tab = self.sides[idx].current;
        self.navigate_tab(idx, tab, path, select);
    }

    /// Shows `path` in tab `tab` of side `idx`: cached contents immediately,
    /// then a fresh read merged in as it streams.
    fn navigate_tab(&mut self, idx: usize, tab: usize, path: String, select: Option<String>) {
        self.navigate_full(idx, tab, path, None, select);
    }

    /// What the user typed in "Go to path": the plugin normalizes it, and
    /// resolves it against the current folder if it is relative.
    fn navigate_input(&mut self, idx: usize, input: String) {
        let tab = self.sides[idx].current;
        let base = self.panel(idx).listing.path.clone();
        let base = (!base.is_empty() || !self.panel(idx).is_drives()).then_some(base);
        self.navigate_full(idx, tab, input, base, None);
    }

    /// The plugin answers a `list` with a `location` first: the normalized
    /// path, which replaces `path` everywhere (see `handle_response`).
    fn navigate_full(&mut self, idx: usize, tab: usize, path: String, base: Option<String>, select: Option<String>) {
        let plugin = self.sides[idx].tabs[tab].plugin;
        self.navigate_plugin(idx, tab, plugin, path, base, select);
    }

    fn navigate_plugin(&mut self, idx: usize, tab: usize, plugin: usize, path: String, base: Option<String>, select: Option<String>) {
        // Going anywhere else in a compared tab ends compare mode (reading
        // its folder again doesn't).
        if !self.compare_nav && self.compared(self.sides[idx].tabs[tab].uid) {
            let p = &self.sides[idx].tabs[tab];
            if p.plugin != plugin || p.listing.path != path || base.is_some() || p.results.is_some() || p.next_search.is_some() {
                self.end_compare();
            }
        }
        let host = self.hosts[plugin].clone();
        let Some(info) = self.plugin_info(plugin) else {
            self.sides[idx].tabs[tab].history_nav = false;
            self.sides[idx].tabs[tab].next_search = None;
            self.toast(format!("{} plugin is not available", self.plugin_keys[plugin]));
            return;
        };
        // The Bookmarks location is one place, whose rows the app makes.
        let path = if plugin == BOOKMARKS { String::new() } else { path };
        let bookmark_items = (plugin == BOOKMARKS).then(|| self.bookmark_entries());
        // A plugin's list (SFTP's saved connections): its actions are
        // learnt, for F7 there.
        let at_list = path.is_empty() && !info.local && plugin != BOOKMARKS;
        // A list the user puts in order (Alt+↑ / Alt+↓).
        let orderable = plugin == BOOKMARKS || (at_list && info.supports(op::REORDER));
        let [s0, s1] = &mut self.sides;
        let (side, other_side) = if idx == 0 { (s0, s1) } else { (s1, s0) };
        let other = other_side.cur();
        let panel = &mut side.tabs[tab];
        if let Some(mount) = self.mounting.remove(&panel.uid) {
            mount.cancelled.store(true, Ordering::Release);
        }
        panel.needs_load = false;
        let old_plugin = panel.plugin;
        // A search to show (from the history), instead of the folder's items.
        let to_search = panel.next_search.take();
        // (Leaving a search for its folder, or showing a search, is going
        // somewhere else too.)
        let changed = old_plugin != plugin || panel.listing.path != path || panel.results.is_some() || to_search.is_some();
        // A list the user orders (Bookmarks, SFTP's saved connections)
        // opens in that order; elsewhere, as listed means nothing much (by
        // name, as a new tab).
        if orderable && (old_plugin != plugin || panel.listing.path != path) {
            panel.sort = bookmark_order();
        } else if !orderable && panel.sort.column == xcmd_core::listing::AS_LISTED {
            panel.sort = Sort::default();
        }

        // History: leaving a folder (or a search) for another one (not a
        // refresh, and not a step back or forward, which moves the entries
        // itself).
        if !std::mem::take(&mut panel.history_nav) && changed {
            let here = panel.visit();
            panel.back.push(here);
            if panel.back.len() > HISTORY {
                panel.back.remove(0);
            }
            panel.forward.clear();
        }

        if let Some(old) = panel.list_req.take() {
            self.pending.remove(&old);
            if let Some(old_host) = &self.hosts[old_plugin] { old_host.cancel(old); }
        }
        // Folder sizes are added up for the folder shown, not for the next.
        if changed {
            let uid = panel.uid;
            self.pending.retain(|&id, p| match p {
                Pending::Size { uid: u, .. } if *u == uid => {
                    if let Some(old_host) = &self.hosts[old_plugin] { old_host.cancel(id); }
                    false
                }
                Pending::Details(u, ..) if *u == uid && old_plugin != plugin => {
                    if let Some(old_host) = &self.hosts[old_plugin] { old_host.cancel(id); }
                    false
                }
                _ => true,
            });
        }

        // The tab's column set; if the plugin has none by its name, its
        // default set (the name stays, for when the tab is back in a
        // plugin that has it).
        let columns =
            Arc::new(columns_at(&self.settings, &self.plugin_keys[plugin], &info, &path, panel.column_set.as_deref()));
        // Rows move between panel and cache instead of being copied.
        let placeholder = Listing::new(path.clone(), None, panel.sort.clone(), self.show_hidden, columns.clone());
        let old = std::mem::replace(&mut panel.listing, placeholder);
        // Going anywhere, this folder too (read again), ends showing a
        // search. Its items are kept, as a folder's are, for its place in
        // the history; they are never any folder's items.
        let old_results = panel.results.take();
        let was_results = old_results.is_some();
        let worth_keeping = !was_results && (old.row_count() > 0 || old.state == LoadState::Complete);
        let refresh = !was_results && to_search.is_none() && old_plugin == plugin && old.path == path;
        let other_folder = old_plugin != plugin || old.path != path;
        let cached = if refresh {
            // Refresh: start from our own rows.
            worth_keeping.then(|| old.into_cached())
        } else {
            let target = (plugin, path.clone());
            let cached = if to_search.is_some() {
                None
            } else if other.plugin == plugin && other.listing.path == path && !other.in_search() {
                Some(other.listing.to_cached()) // only copy: the other panel shows it
            } else {
                self.cache.take(&target)
            };
            // Remember what we had (complete or partial) for next time.
            match old_results {
                Some(r) if !r.expired => {
                    let spec = r.spec.clone();
                    let (kept, items) = r.put_away();
                    let mut old = old;
                    old.apply_items(items);
                    keep_search(&mut self.cache, &mut self.kept_searches, &spec, old, kept);
                }
                Some(_) => {} // nothing was kept of it
                None if worth_keeping && old_plugin != BOOKMARKS => self.cache.put((old_plugin, old.path.clone()), old.into_cached()),
                None => {}
            }
            cached
        };
        // Another folder: the selection (by name), search and filter were
        // this folder's. (`reset` can't tell: the placeholder listing above
        // already has the new path.)
        if other_folder {
            panel.selected.clear();
            panel.search = None;
            panel.filter = None;
        }
        panel.plugin = plugin;
        panel.plugin_key = self.plugin_keys[plugin].clone();
        panel.set_plugin_info(&info);
        panel.sep = info.sep.clone();
        panel.mounted = self.mount_parents[plugin].is_some();
        panel.mount_name = self.mount_parents[plugin].as_ref().map(|parent| parent.name.clone());
        panel.mount_path = self.mount_parents[plugin].as_ref().map(|parent| parent.display.clone());
        if let Some(spec) = to_search {
            // A search from the history: its items as they were kept, or,
            // no longer kept, none (the tab offers to search again).
            let kept = self.cache.take(&search_key(&spec)).zip(self.kept_searches.remove(&spec.id));
            let (listing, results) = match kept {
                Some((rows, (_, kept))) => (
                    Listing::kept(path.clone(), rows, panel.sort.clone(), self.show_hidden, columns),
                    FindResults::kept(spec, kept, panel.sep.clone()),
                ),
                None => {
                    let mut listing = Listing::new(path.clone(), None, panel.sort.clone(), self.show_hidden, columns);
                    listing.finish(None);
                    (listing, FindResults::expired(spec, panel.sep.clone()))
                }
            };
            panel.reset(listing, select);
            panel.results = Some(results);
            self.mark_settings_dirty();
            return;
        }
        let mut listing = Listing::new(path.clone(), cached, panel.sort.clone(), self.show_hidden, columns);
        // The Bookmarks location: its rows, at once, before the panel shows
        // it (rows dropped later would leave its view pointing past them).
        if let Some(items) = bookmark_items {
            listing.apply_items(items);
            listing.finish(None);
        }
        panel.reset(listing, select);

        let Some(host) = host else {
            // The Bookmarks location: nothing to read (its rows are in).
            self.mark_settings_dirty();
            return;
        };
        let id = host.next_id();
        match host.send(&Request::List { id, path, base }) {
            Ok(()) => {
                panel.list_req = Some(id);
                self.pending.insert(id, Pending::List(panel.uid));
                self.request_plugins.insert(id, plugin);
                self.started.insert(id, Instant::now());
            }
            Err(e) => panel.listing.fail(format!("Plugin is not responding: {e}")),
        }
        self.mark_settings_dirty();
        if at_list {
            self.learn_root_actions(plugin);
        }
    }

    // ------------------------------------------------------------- tabs --

    /// Opens a new tab on `side` right after the current one.
    /// A tab for `path`, next to the current one (Ctrl+T, a folder opened in
    /// a new tab), or after the last one (`at_end`: the "+" button).
    fn new_tab(&mut self, side: usize, path: String, switch_to: bool) {
        self.new_tab_at(side, path, None, switch_to, false);
    }

    /// `sort`: the new tab's sort order; `None` = the current tab's.
    fn new_tab_at(&mut self, side: usize, path: String, sort: Option<Sort>, switch_to: bool, at_end: bool) {
        let plugin = self.panel(side).plugin;
        self.new_tab_for_plugin(side, plugin, path, sort, switch_to, at_end);
    }

    fn new_tab_for_plugin(&mut self, side: usize, plugin: usize, path: String, sort: Option<Sort>, switch_to: bool, at_end: bool) {
        // It shows the current tab's column set.
        let set = self.panel(side).column_set.clone();
        self.new_tab_with_set(side, plugin, path, sort, set, switch_to, at_end);
    }

    /// A new tab showing column set `set` (None: the plugin's default set).
    #[allow(clippy::too_many_arguments)]
    fn new_tab_with_set(
        &mut self,
        side: usize,
        plugin: usize,
        path: String,
        sort: Option<Sort>,
        set: Option<String>,
        switch_to: bool,
        at_end: bool,
    ) {
        let Some(info) = self.plugin_info(plugin) else {
            self.toast(format!("{} plugin is not available", self.plugin_keys[plugin]));
            return;
        };
        let s = &mut self.sides[side];
        let sep = info.sep.clone();
        let sort = sort.unwrap_or_else(|| {
            if s.cur().plugin == plugin {
                s.cur().sort.clone()
            } else if plugin == BOOKMARKS {
                bookmark_order()
            } else {
                Sort::default()
            }
        });
        self.next_uid += 1;
        let columns = columns_at(&self.settings, &self.plugin_keys[plugin], &info, &path, set.as_deref());
        let listing = Listing::new(path.clone(), None, sort.clone(), self.show_hidden, Arc::new(columns));
        let mut tab = Panel::new(self.next_uid, listing, sep);
        tab.column_set = set;
        tab.plugin = plugin;
        tab.plugin_key = self.plugin_keys[plugin].clone();
        tab.set_plugin_info(&info);
        tab.mounted = self.mount_parents[plugin].is_some();
        tab.mount_name = self.mount_parents[plugin].as_ref().map(|parent| parent.name.clone());
        tab.mount_path = self.mount_parents[plugin].as_ref().map(|parent| parent.display.clone());
        tab.sort = sort;
        let at = if at_end { s.tabs.len() } else { s.current + 1 };
        let (new_uid, from_uid) = (tab.uid, s.cur().uid);
        s.tabs.insert(at, tab);
        if switch_to {
            s.current = at;
            s.opener = Some((new_uid, from_uid));
        }
        self.navigate_tab(side, at, path, None);
        self.announce(format!("New tab, {} of {}", at + 1, self.sides[side].tabs.len()));
    }

    fn select_plugin_place(&mut self, side: usize, plugin: usize, path: String, new_tab: bool) {
        let current = self.panel(side);
        if new_tab {
            self.new_tab_for_plugin(side, plugin, path, None, true, false);
        } else if current.plugin == plugin {
            self.navigate(side, path, None);
        } else if plugin == BOOKMARKS || current.plugin == BOOKMARKS {
            // To or from the Bookmarks location (which reads nothing): the
            // tab goes there, its history with it.
            let tab = self.sides[side].current;
            self.navigate_plugin(side, tab, plugin, path, None, None);
        } else {
            let uid = current.uid;
            let busy = self.ops.iter().any(|o| o.uid == uid)
                || self.prompts.iter().any(|o| o.what.uid() == Some(uid));
            if busy {
                self.new_tab_for_plugin(side, plugin, path, None, true, false);
                return;
            }
            let Some(host) = &self.hosts[plugin] else {
                self.toast(format!("{} plugin is not available", self.plugin_keys[plugin]));
                return;
            };
            let sep = host.info.sep.clone();
            let old_plugin = current.plugin;
            let set = current.column_set.clone();
            let ids: Vec<_> = self.pending.iter().filter_map(|(&id, p)| match p {
                Pending::List(u) | Pending::Details(u, ..) if *u == uid => Some(id),
                Pending::Size { uid: u, .. } if *u == uid => Some(id),
                _ => None,
            }).collect();
            for id in ids {
                if let Some(host) = &self.hosts[old_plugin] {
                    host.cancel(id);
                }
                self.pending.remove(&id);
            }
            self.next_uid += 1;
            let sort = Sort::default();
            let columns = columns_at(&self.settings, &self.plugin_keys[plugin], &host.info, &path, set.as_deref());
            let listing = Listing::new(path.clone(), None, sort, self.show_hidden, Arc::new(columns));
            let mut replacement = Panel::new(self.next_uid, listing, sep);
            replacement.column_set = set;
            replacement.plugin = plugin;
            replacement.plugin_key = self.plugin_keys[plugin].clone();
            replacement.set_plugin_info(&host.info);
            replacement.mounted = self.mount_parents[plugin].is_some();
            replacement.mount_name = self.mount_parents[plugin].as_ref().map(|parent| parent.name.clone());
            replacement.mount_path = self.mount_parents[plugin].as_ref().map(|parent| parent.display.clone());
            let mut old = std::mem::replace(self.panel_mut(side), replacement);
            // The tab's history goes on: what it had, and the place it
            // leaves (Alt+← goes back there, in the old plugin).
            let mut back = std::mem::take(&mut old.back);
            back.push(old.visit());
            if back.len() > HISTORY {
                back.remove(0);
            }
            self.panel_mut(side).back = back;
            if !old.in_search() && (old.listing.row_count() > 0 || old.listing.state == LoadState::Complete) {
                self.cache.put((old.plugin, old.listing.path.clone()), old.listing.into_cached());
            }
            self.sides[side].opener = None;
            self.navigate(side, path, None);
        }
    }

    fn close_tab(&mut self, side: usize, tab: usize) {
        if self.sides[side].tabs.len() == 1 {
            self.toast("The last tab can't be closed");
            return;
        }
        let closed = self.sides[side].tabs.remove(tab);
        self.terminal_contexts.remove(&closed.uid);
        if let Some(mount) = self.mounting.remove(&closed.uid) {
            mount.cancelled.store(true, Ordering::Release);
        }
        if let Some(id) = closed.list_req {
            if let Some(host) = &self.hosts[closed.plugin] {
                host.cancel(id);
            }
        }
        self.pending.retain(|id, p| match p {
            Pending::List(u) | Pending::Details(u, ..) => *u != closed.uid,
            Pending::Size { uid, .. } if *uid == closed.uid => {
                if let Some(host) = &self.hosts[closed.plugin] {
                    host.cancel(*id);
                }
                false
            }
            Pending::Size { .. } => true,
            // Still applied to other tabs showing the folder.
            Pending::Mkdir { .. } | Pending::Rename { .. } | Pending::Op { .. } | Pending::Roots(_) => true,
            // A drive menu action: the side's, not the tab's (its form may still be open).
            Pending::RootAction { .. } | Pending::Reorder { .. } => true,
            // The windows' own.
            Pending::MrStep { .. } | Pending::MrBatch { .. } | Pending::MrDetails { .. } | Pending::MrList { .. } => true,
            Pending::PropsGet { .. } | Pending::PropsSize { .. } | Pending::PropsSet { .. } | Pending::PropsPrincipals { .. }
            | Pending::PropsMtime { .. } | Pending::PropsUndo { .. } => true,
        });
        let path = closed.listing.path.clone();
        if !closed.in_search() && (closed.listing.row_count() > 0 || closed.listing.state == LoadState::Complete) {
            self.cache.put((closed.plugin, path.clone()), closed.listing.into_cached());
        }
        let saved = SavedTab::new(path, closed.sort.clone()).with_plugin(&closed.plugin_key).with_column_set(closed.column_set.as_deref());
        self.closed_tabs.push((side, saved, closed.plugin));
        if self.closed_tabs.len() > CLOSED_TABS {
            self.closed_tabs.remove(0);
        }
        let s = &mut self.sides[side];
        let was_current = tab == s.current;
        let back_to = match s.opener.take() {
            Some((new, from)) if was_current && new == closed.uid => s.tabs.iter().position(|t| t.uid == from),
            // Closing some other tab keeps the link.
            o if !was_current => {
                s.opener = o;
                None
            }
            _ => None,
        };
        if let Some(i) = back_to {
            // Closed a tab just opened (Ctrl+T, Ctrl+W): back to the one it came from.
            s.current = i;
        } else if tab < s.current || s.current >= s.tabs.len() {
            // Like browsers: closing the current tab shows the one to its right.
            s.current = s.current.saturating_sub(1);
        }
        let label = s.cur().tab_label();
        self.activate_tab(side, self.sides[side].current);
        self.announce(format!("Tab closed, now {label}"));
        self.mark_settings_dirty();
    }

    fn reopen_tab(&mut self) {
        match self.closed_tabs.pop() {
            Some((side, tab, plugin)) => {
                self.active = side;
                // With the sort order it had when it was closed.
                if self.hosts[plugin].is_none() {
                    let name = tab.plugin.clone();
                    self.closed_tabs.push((side, tab, plugin));
                    self.toast(format!("{name} plugin is not available"));
                    return;
                }
                self.new_tab_with_set(side, plugin, tab.path, Some(tab.sort), tab.column_set, true, false);
            }
            None => self.toast("No closed tabs to reopen"),
        }
    }

    /// Moves a tab within its side (`to_side == side`) or to the other side;
    /// `to` is its position afterwards. The tab keeps its folder, sort,
    /// selection and scroll position. Within a side the current tab stays
    /// current; a tab moved to the other side becomes current there.
    fn move_tab(&mut self, side: usize, from: usize, to_side: usize, to: usize) {
        if from >= self.sides[side].tabs.len() {
            return;
        }
        if to_side == side {
            let s = &mut self.sides[side];
            let to = to.min(s.tabs.len() - 1);
            if to == from {
                return;
            }
            let cur_uid = s.cur().uid;
            let tab = s.tabs.remove(from);
            s.tabs.insert(to, tab);
            s.current = s.tabs.iter().position(|t| t.uid == cur_uid).unwrap_or(0);
            let n = s.tabs.len();
            self.announce(format!("Tab moved, {} of {n}", to + 1));
        } else {
            // A panel's only tab stays (it would leave the panel empty).
            if self.sides[side].tabs.len() == 1 {
                return;
            }
            let s = &mut self.sides[side];
            let cur_uid = s.cur().uid;
            let tab = s.tabs.remove(from);
            let uid = tab.uid;
            if s.opener.is_some_and(|(new, old)| new == uid || old == uid) {
                s.opener = None;
            }
            // Moving the current tab away shows the one to its right, as
            // closing it would.
            s.current = match s.tabs.iter().position(|t| t.uid == cur_uid) {
                Some(i) => i,
                None => from.min(s.tabs.len() - 1),
            };
            let d = &mut self.sides[to_side];
            let to = to.min(d.tabs.len());
            d.tabs.insert(to, tab);
            d.current = to;
            d.opener = None;
            self.active = to_side;
            // Either tab may not have been read yet (restored in the background).
            let c = self.sides[side].current;
            self.activate_tab(side, c);
            self.activate_tab(to_side, to);
            let n = self.sides[to_side].tabs.len();
            let name = if to_side == 0 { "left" } else { "right" };
            self.announce(format!("Tab moved to the {name} panel, {} of {n}", to + 1));
        }
        self.mark_settings_dirty();
    }

    fn activate_tab(&mut self, side: usize, tab: usize) {
        let s = &mut self.sides[side];
        if tab >= s.tabs.len() {
            return;
        }
        let changed = s.current != tab;
        s.current = tab;
        if changed {
            s.opener = None;
            // However the tab was chosen (click, Ctrl+Tab, Ctrl+1…9, screen reader).
            let n = s.tabs.len();
            let label = s.cur().tab_label();
            self.announce(format!("Tab {} of {n}, {label}", tab + 1));
        }
        let s = &mut self.sides[side];
        if s.cur().needs_load {
            let path = s.cur().listing.path.clone();
            self.navigate_tab(side, tab, path, None);
        }
        self.mark_settings_dirty();
    }

    /// Ctrl+Up / middle-click: the folder under the cursor in a new tab.
    fn open_in_new_tab(&mut self, side: usize, switch_to: bool) {
        if self.panel(side).plugin == BOOKMARKS {
            return self.open_bookmark_row(side, Some(switch_to));
        }
        let p = self.panel(side);
        if matches!(p.item(p.cursor), Some(Item::Up)) && p.listing.path == p.sep {
            if let Some(parent) = self.mount_parents[p.plugin].clone() {
                self.new_tab_for_plugin(side, parent.plugin, parent.dir, None, switch_to, false);
                return;
            }
        }
        let target = match p.item(p.cursor) {
            Some(Item::Up) => p.listing.parent.clone().or_else(|| path::parent(&p.listing.path, &p.sep)),
            Some(Item::Row(r)) if r.entry.is_dir() => Some(p.child_path(&r.entry.name)),
            _ => None,
        };
        match target {
            Some(path) => self.new_tab(side, path, switch_to),
            None => self.toast("Select a folder to open it in a new tab"),
        }
    }

    fn open_at_cursor(&mut self, idx: usize) {
        if self.panel(idx).plugin == BOOKMARKS {
            return self.open_bookmark_row(idx, None);
        }
        if self.compare_open(idx) {
            return;
        }
        if let Some(name) = self.panel(idx).cursor_name().filter(|n| self.found_in_archive(idx, n)) {
            return self.open_in_archive(idx, &name);
        }
        let p = self.panel(idx);
        let target = match p.item(p.cursor) {
            Some(Item::Up) => None,
            Some(Item::Row(r)) if r.entry.is_dir() => Some(p.child_path(&r.entry.name)),
            Some(Item::Row(r)) => {
                let (name, dir) = (r.entry.name.clone(), p.listing.path.clone());
                let file = path::join(&dir, &name, &p.sep);
                return self.open_file(file, dir, name);
            }
            None => return,
        };
        match target {
            None => self.go_up(idx),
            Some(path) => self.navigate(idx, path, None),
        }
    }

    fn open_container_at_cursor(&mut self, idx: usize) {
        let panel = self.panel(idx);
        let row = match panel.item(panel.cursor) {
            Some(Item::Row(row)) if !row.entry.is_dir() => row,
            _ => return self.open_at_cursor(idx),
        };
        let name = row.entry.name.clone();
        let dir = panel.listing.path.clone();
        let cursor = panel.cursor_name();
        self.open_container(idx, dir, name, cursor);
    }

    /// Opens file `name` of folder `dir` (the folder side `idx`'s tab is
    /// in, or going to) with the container provider for it, as Enter on it
    /// does. `cursor`: where the cursor goes back to if that fails.
    fn open_container(&mut self, idx: usize, dir: String, name: String, cursor: Option<String>) {
        let panel = self.panel(idx);
        let file = path::join(&dir, &name, &panel.sep);
        let uid = panel.uid;
        let plugin = panel.plugin;
        let display = path::join(&panel.display_path(), &name, &panel.sep);
        let Some(source_host) = self.hosts[plugin].clone() else {
            return self.toast("Source plugin is not available");
        };
        if !source_host.info.local && !source_host.info.supports(op::READ) {
            return self.toast("This plugin cannot read files for container browsing");
        }
        let depth = self.mount_parents[plugin].as_ref().map_or(1, |parent| parent.depth + 1);
        if depth > MAX_MOUNT_DEPTH {
            return self.toast("Archive nesting limit reached");
        }
        if let Some(old) = self.mounting.remove(&uid) {
            old.cancelled.store(true, Ordering::Release);
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.mounting.insert(uid, Mounting { cancelled: cancelled.clone(), name: name.clone(), cursor, started: Instant::now() });
        let parent = MountParent { plugin, dir, name: name.clone(), display, depth, revision: None, command: None };
        let tx = self.mount_tx.clone();
        let waker = self.waker.clone();
        let worker_cancelled = cancelled.clone();
        let worker_name = name.clone();
        let spawned = thread::Builder::new().name("xcmd-container-detect".into()).spawn(move || {
            let mut parent = parent;
            let mut provider = String::new();
            let result = (|| {
                let local_version = if source_host.info.local {
                    Some(xcmd_core::mount::LocalVersion::of(std::path::Path::new(&file))?)
                } else {
                    None
                };
                let mut source: Box<dyn ByteSource> = if source_host.info.local {
                    Box::new(LocalFile::open(std::path::Path::new(&file))?)
                } else {
                    let source = PluginFile::open(source_host.clone(), file.clone(), worker_cancelled.clone())?;
                    parent.revision = Some(source.revision().to_owned());
                    Box::new(source)
                };
                let mut prefix = vec![0; source.len().min(xcmd_protocol::MAX_CONTAINER_PROBE_BYTES as u64) as usize];
                let count = source.read_at(0, &mut prefix)?;
                prefix.truncate(count);
                let (key, command) = crate::containers::find(&worker_name, &prefix, &worker_cancelled)?;
                provider = key;
                parent.command = Some(ContainerCommand::capture(&command));
                if worker_cancelled.load(Ordering::Acquire) {
                    return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Mount cancelled"));
                }
                if let Some(version) = local_version {
                    parent.revision = Some("local".into());
                    PluginHost::spawn_with_local(command, std::path::Path::new(&file), version, &worker_cancelled, waker.clone())
                } else {
                    let source = PluginFile::open(source_host, file, worker_cancelled.clone())?;
                    if parent.revision.as_deref() != Some(source.revision()) {
                        return Err(std::io::Error::other("File changed during container detection"));
                    }
                    PluginHost::spawn_with_ranges(command, source, worker_cancelled.clone(), waker.clone())
                }
            })();
            let _ = tx.send(MountResult { uid, parent, provider, cancelled: worker_cancelled, result });
            waker();
        });
        if let Err(error) = spawned {
            self.mounting.remove(&uid);
            return self.toast(format!("Cannot start container detection: {error}"));
        }
        self.announce(format!("Opening {name}"));
    }

    #[cfg(test)]
    fn enter_container_with_command(&mut self, idx: usize, file: String, dir: String, name: String, provider: &'static ContainerProvider, command: Command) {
        let panel = self.panel(idx);
        let uid = panel.uid;
        let plugin = panel.plugin;
        let cursor = panel.cursor_name();
        let display = path::join(&panel.display_path(), &name, &panel.sep);
        let Some(source_host) = self.hosts[plugin].clone() else {
            return self.toast("Source plugin is not available");
        };
        if !source_host.info.local && !source_host.info.supports(op::READ) {
            return self.toast("This plugin cannot read files for archive browsing");
        }
        let depth = self.mount_parents[plugin].as_ref().map_or(1, |parent| parent.depth + 1);
        if depth > MAX_MOUNT_DEPTH {
            return self.toast("Archive nesting limit reached");
        }
        if let Some(old) = self.mounting.remove(&uid) {
            old.cancelled.store(true, Ordering::Release);
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.mount_targets.remove(&uid);
        self.mounting.insert(uid, Mounting { cancelled: cancelled.clone(), name: name.clone(), cursor, started: Instant::now() });
        let parent = MountParent { plugin, dir, name: name.clone(), display, depth, revision: None, command: Some(ContainerCommand::capture(&command)) };
        let tx = self.mount_tx.clone();
        let waker = self.waker.clone();
        let worker_cancelled = cancelled.clone();
        let spawned = thread::Builder::new().name("xcmd-container-mount".into()).spawn(move || {
            let mut parent = parent;
            let result = (|| {
                if source_host.info.local {
                    let path = std::path::Path::new(&file);
                    let version = xcmd_core::mount::LocalVersion::of(path)?;
                    parent.revision = Some("local".into());
                    if worker_cancelled.load(Ordering::Acquire) {
                        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Mount cancelled"));
                    }
                    PluginHost::spawn_with_local(command, path, version, &worker_cancelled, waker.clone())
                } else {
                    let source = PluginFile::open(source_host, file, worker_cancelled.clone())?;
                    parent.revision = Some(source.revision().to_owned());
                    if worker_cancelled.load(Ordering::Acquire) {
                        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Mount cancelled"));
                    }
                    PluginHost::spawn_with_ranges(command, source, worker_cancelled.clone(), waker.clone())
                }
            })();
            let _ = tx.send(MountResult { uid, parent, provider: provider.key.into(), cancelled: worker_cancelled, result });
            waker();
        });
        if let Err(error) = spawned {
            self.mounting.remove(&uid);
            return self.toast(format!("Cannot start archive mount: {error}"));
        }
        self.announce(format!("Opening {name}"));
    }

    fn cancel_mount(&mut self, uid: u64) -> bool {
        let Some(mount) = self.mounting.remove(&uid) else { return false };
        mount.cancelled.store(true, Ordering::Release);
        self.toast(format!("Opening {} cancelled", mount.name));
        true
    }

    fn cancel_moved_mounts(&mut self) -> bool {
        let moved: Vec<_> = self.sides.iter().flat_map(|side| side.tabs.iter())
            .filter_map(|panel| self.mounting.get(&panel.uid)
                .filter(|mount| mount.cursor != panel.cursor_name())
                .map(|_| panel.uid))
            .collect();
        let changed = !moved.is_empty();
        for uid in moved {
            self.cancel_mount(uid);
        }
        changed
    }

    fn finish_mounts(&mut self) -> bool {
        let mut changed = false;
        while let Ok(mount) = self.mount_rx.try_recv() {
            if !self.mounting.get(&mount.uid).is_some_and(|pending| Arc::ptr_eq(&pending.cancelled, &mount.cancelled)) {
                continue;
            }
            self.mounting.remove(&mount.uid);
            let target = self.mount_targets.remove(&mount.uid);
            changed = true;
            if mount.cancelled.load(Ordering::Acquire) {
                continue;
            }
            let Some((side, tab)) = self.tab_index(mount.uid) else { continue };
            if self.sides[side].tabs[tab].plugin != mount.parent.plugin
                || self.sides[side].tabs[tab].listing.path != mount.parent.dir
            {
                continue;
            }
            match mount.result {
                Ok(host) => {
                    let plugin = self.hosts.len();
                    let root = host.info.home.clone();
                    let name = mount.parent.name.clone();
                    self.columns.push(Arc::new(plugin_columns(&self.settings, &mount.provider, host.info.columns.clone(), None)));
                    self.hosts.push(Some(Arc::new(host)));
                    self.plugin_errors.push(None);
                    self.plugin_keys.push(mount.provider);
                    self.mount_parents.push(Some(mount.parent));
                    // Opened for an item found in it: at the item.
                    let (path, select) = match target {
                        Some((folders, item)) => {
                            let sep = self.hosts[plugin].as_ref().map_or_else(|| "/".to_owned(), |h| h.info.sep.clone());
                            (folders.iter().fold(root, |dir, name| path::join(&dir, name, &sep)), Some(item))
                        }
                        None => (root, None),
                    };
                    self.navigate_plugin(side, tab, plugin, path, None, select);
                    let suffix = if self.archive_root(plugin).is_some() { "" } else { " read-only" };
                    self.toast(format!("{name} opened{suffix}"));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => self.toast(format!("Cannot open archive: {error}")),
            }
        }
        changed
    }

    fn finish_mounts_after_input(&mut self, ctx: &egui::Context) {
        let interacting = ctx.input(|input| {
            input.pointer.any_down() && input.pointer.interact_pos().is_some_and(|position| {
                self.sides.iter().any(|side| {
                    let panel = side.cur();
                    self.mounting.contains_key(&panel.uid) && panel.last_rect.contains(position)
                })
            })
        });
        if !interacting && self.finish_mounts() {
            ctx.request_repaint();
        }
    }

    /// Opens a file with its default app. A file of a plugin whose paths
    /// aren't local is opened from a copy (see `remote_edit`).
    fn open_file(&mut self, file: String, dir: String, name: String) {
        if !self.plugin_is_local() {
            return self.open_copy_of(self.active, file, dir, name, Opening::DefaultApp);
        }
        self.opener.open(self.main_window, file, dir, name.clone());
        self.announce(format!("Opening {name}"));
    }

    /// F4: the file under the cursor in the editor chosen in Settings. A
    /// file of a plugin whose paths aren't local is edited in a copy, which
    /// is written back each time it is saved (see `remote_edit`).
    fn edit_command(&mut self) {
        if self.refuse_archive_items(self.active) {
            return;
        }
        let a = self.active;
        let p = self.panel(a);
        let (name, dir) = match p.item(p.cursor) {
            Some(Item::Row(r)) if !r.entry.is_dir() => (r.entry.name.clone(), p.listing.path.clone()),
            Some(Item::Row(_)) => return self.toast("Folders can't be edited; put the cursor on a file (F4)"),
            _ => return self.toast("Put the cursor on a file to edit it (F4)"),
        };
        let file = path::join(&dir, &name, &p.sep);
        if self.plugin_is_local() {
            return self.launch_editor(std::path::Path::new(&file), &name);
        }
        self.open_copy_of(a, file, dir, name, Opening::Editor);
    }

    fn launch_editor(&mut self, file: &std::path::Path, name: &str) {
        match crate::remote_edit::launch_editor(&self.settings.editor, file) {
            Ok(()) => self.announce(format!("Editing {name}")),
            Err(error) => self.toast(format!("Error: could not edit “{name}”: {error}. Choose the editor in Settings (Ctrl+,)")),
        }
    }

    /// Opens `file` of side `side`'s plugin (whose paths aren't local) from
    /// a copy: downloaded first, or the copy there is already, edits and all.
    fn open_copy_of(&mut self, side: usize, file: String, dir: String, name: String, opening: Opening) {
        let p = self.panel(side);
        let (plugin, display) = (p.plugin, path::join(&p.display_path(), &name, &p.sep));
        self.open_plugin_copy(plugin, file, dir, name, display, opening, false);
    }

    /// Kinds of plugin files that can be written back: with the plugin's
    /// conditional write, into the archive, or not at all.
    fn edit_kind(&self, plugin: usize) -> EditKind {
        if self.mount_parents.get(plugin).is_some_and(Option::is_some) {
            if self.archive_root(plugin).is_some() { EditKind::Archive } else { EditKind::ReadOnly }
        } else if self.hosts[plugin].as_ref().is_some_and(|host| host.info.supports(op::WRITE)) {
            EditKind::Write
        } else {
            EditKind::ReadOnly
        }
    }

    /// Opens `file` of `plugin` from a copy, as `open_copy_of`. With
    /// `create`, the plugin creates it empty first if it isn't there.
    #[allow(clippy::too_many_arguments)]
    fn open_plugin_copy(&mut self, plugin: usize, file: String, dir: String, name: String, display: String, opening: Opening, create: bool) {
        if let Some(id) = self.edits.find(plugin, &file) {
            let again = self.edits.open_again(id, opening);
            return self.apply_edit_outcomes(again.into_iter().collect());
        }
        let Some(host) = self.hosts[plugin].clone() else {
            return self.toast("The plugin of this panel is not running");
        };
        if !host.info.supports(op::READ) {
            return self.toast(format!("Files from here can't be opened ({name})"));
        }
        let kind = self.edit_kind(plugin);
        match self.edits.start(host, plugin, dir, file, name.clone(), display, kind, opening, create) {
            Ok(()) => self.announce(format!("Downloading {name}")),
            Err(error) => self.toast(format!("Error: could not open “{name}”: {error}")),
        }
    }

    /// Shift+F4: asks for the name of a file to edit in the active panel's
    /// folder, which is created empty if there is none, as in Total
    /// Commander.
    fn start_edit_new(&mut self, ctx: &egui::Context) {
        let p = self.panel(self.active);
        let (uid, plugin, dir) = (p.uid, p.plugin, p.listing.path.clone());
        if p.is_drives() {
            return self.toast("Open a drive to create a file on it");
        }
        let local = self.plugin_is_local();
        let can_read = self.hosts[plugin].as_ref().is_some_and(|host| host.info.supports(op::READ));
        if !local && (!can_read || self.edit_kind(plugin) == EditKind::ReadOnly) {
            return self.toast("Files can't be created here");
        }
        // One dialog per folder: Shift+F4 again brings it back to the front.
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::NewFile { uid: u, dir: d } if *u == uid && *d == dir)) {
            return;
        }
        let p = self.panel(self.active);
        // The name of the file under the cursor, all selected, so typing
        // replaces it (Enter edits that file).
        let text = match p.item(p.cursor) {
            Some(Item::Row(r)) if !r.entry.is_dir() => r.entry.name.clone(),
            _ => String::new(),
        };
        let prompt = Prompt::new(
            PromptText {
                title: format!("Edit file in {}", p.tab_label()),
                context_label: "In",
                context: dir.clone(),
                context_is_dir: true,
                label: "File name",
                action: "Edit",
                busy_action: "Creating…",
            },
            text,
        );
        self.open_prompt(ctx, PromptFor::NewFile { uid, dir }, prompt);
    }

    /// Edits file `name` of folder `dir` of tab `uid`, creating it empty
    /// first if there is none.
    fn edit_new_file(&mut self, uid: u64, dir: String, name: String) {
        let Some((side, tab)) = self.tab_index(uid) else { return };
        let p = &self.sides[side].tabs[tab];
        let (plugin, sep) = (p.plugin, p.sep.clone());
        // `display_path` is of the folder the tab shows now.
        let display = if p.listing.path == dir { p.display_path() } else { dir.clone() };
        let display = path::join(&display, &name, &sep);
        let file = path::join(&dir, &name, &sep);
        let Some(host) = self.hosts[plugin].clone() else {
            return self.toast("The plugin of this panel is not running");
        };
        if host.info.local {
            let created = std::fs::File::options().write(true).create_new(true).open(&file);
            match created {
                Ok(_) => self.reread_folder(plugin, &dir),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return self.toast(format!("Error: could not create “{name}”: {error}")),
            }
            return self.launch_editor(std::path::Path::new(&file), &name);
        }
        if self.edit_kind(plugin) != EditKind::Archive || self.edits.find(plugin, &file).is_some() {
            // The plugin creates it, if it isn't there, before it is read.
            return self.open_plugin_copy(plugin, file, dir, name, display, Opening::Editor, true);
        }
        // In an archive: an archive edit adds it, then it opens as any file
        // of the archive (in `finish_archive_edits`).
        let empty = match self.edits.empty_file() {
            Ok(empty) => empty,
            Err(error) => return self.toast(format!("Error: could not create “{name}”: {error}")),
        };
        let edit = crate::container_writeback::Edit::Create { path: file.trim_start_matches('/').to_owned(), file: empty.clone() };
        match self.start_archive_edit(plugin, edit, None, Vec::new(), None) {
            Ok(req) => {
                self.new_files.insert(req, NewFile { plugin, file, dir, name: name.clone(), display, empty });
                self.announce(format!("Creating {name}"));
            }
            Err(error) => {
                let _ = std::fs::remove_file(&empty);
                self.toast(format!("Error: could not create “{name}”: {error}"));
            }
        }
    }

    /// The archive edit adding a file for Shift+F4 ended: the file opens for
    /// editing if it is there (also when it was there already).
    fn new_file_created(&mut self, new: NewFile, error: Option<String>) {
        let _ = std::fs::remove_file(&new.empty);
        match error {
            None => self.open_plugin_copy(new.plugin, new.file, new.dir, new.name, new.display, Opening::Editor, false),
            Some(error) => self.toast(format!("Error: could not create “{}”: {error}", new.display)),
        }
    }

    /// Opens a downloaded copy.
    fn open_copy(&mut self, local: std::path::PathBuf, name: String, opening: Opening) {
        match opening {
            Opening::Editor => self.launch_editor(&local, &name),
            Opening::DefaultApp => {
                let dir = local.parent().map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_default();
                self.opener.open(self.main_window, local.to_string_lossy().into_owned(), dir, name.clone());
                self.announce(format!("Opening {name}"));
            }
        }
    }

    fn poll_edits(&mut self) {
        let outcomes = self.edits.poll();
        self.apply_edit_outcomes(outcomes);
    }

    fn apply_edit_outcomes(&mut self, outcomes: Vec<EditOutcome>) {
        for outcome in outcomes {
            match outcome {
                EditOutcome::Open { local, name, opening } => self.open_copy(local, name, opening),
                EditOutcome::Message(message) => self.toast(message),
                EditOutcome::Save(id) => self.save_edit(id),
                EditOutcome::Saved { plugin, dir } => self.reread_folder(plugin, &dir),
                EditOutcome::ReplaceInArchive { id, plugin, entry, file, base } => {
                    let edit = crate::container_writeback::Edit::Replace { path: entry, file, base };
                    match self.start_archive_edit(plugin, edit, None, Vec::new(), None) {
                        Ok(req) => {
                            self.edit_saves.insert(req, id);
                        }
                        Err(error) => {
                            let more = self.edits.archive_finished(id, Err(error.to_string()));
                            self.apply_edit_outcomes(more);
                        }
                    }
                }
            }
        }
    }

    /// A copy was saved: writes it back.
    fn save_edit(&mut self, id: u64) {
        let Some((kind, plugin)) = self.edits.kind(id) else { return };
        let more = match kind {
            EditKind::Write => match self.hosts.get(plugin).and_then(Option::as_ref) {
                Some(host) if host.info.supports(op::WRITE) => {
                    let host = host.clone();
                    self.edits.save(id, host)
                }
                _ => self.edits.cannot_save(id, "its plugin is not running"),
            },
            EditKind::Archive => self.edits.stage(id),
            EditKind::ReadOnly => Vec::new(),
        };
        self.apply_edit_outcomes(more);
    }

    /// Are the plugin's paths paths in this computer's file system?
    fn plugin_is_local(&self) -> bool {
        self.hosts[self.panel(self.active).plugin].as_ref().is_some_and(|h| h.info.local)
    }

    fn local_terminal_enabled(&self) -> bool {
        self.panel(self.active).plugin == LOCAL && self.plugin_is_local() && !self.panel(self.active).listing.path.is_empty()
    }

    fn plugin_terminal_key(&self) -> Option<(usize, String)> {
        let p = self.panel(self.active);
        if !self.hosts[p.plugin].as_ref()?.info.supports(op::SHELL) { return None; }
        let (path, key) = self.terminal_contexts.get(&p.uid)?;
        (path == &p.listing.path).then(|| key.clone()).flatten().map(|key| (p.plugin, key))
    }

    fn terminal_enabled(&self) -> bool {
        self.local_terminal_enabled() || self.plugin_terminal_key().is_some()
    }

    fn active_terminal(&mut self) -> Option<&mut crate::terminal::LocalTerminal> {
        if self.local_terminal_enabled() { self.terminal.as_mut() }
        else { let key = self.plugin_terminal_key()?; self.plugin_terminals.get_mut(&key) }
    }

    fn update_terminal(&mut self, ctx: &egui::Context) {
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

    fn buffered_command_completed(&mut self, plugin: usize, (tab, original, path): (u64, String, String)) {
        for side in 0..2 {
            let panel = self.panel(side);
            if panel.uid == tab && panel.plugin == plugin && panel.listing.path == original && path != original {
                self.navigate(side, path, None);
                break;
            }
        }
    }

    fn update_local_terminal(&mut self, ctx: &egui::Context) {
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

    fn submit_terminal_command(&mut self, ctx: &egui::Context) {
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

    fn show_terminal_command_line(&mut self, ui: &mut egui::Ui, theme: &Theme) -> Option<TerminalAction> {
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
    fn show_terminal(&mut self, ui: &mut egui::Ui, lines: Option<u16>, grow: u16, theme: &Theme, attached: Option<(f32, f32)>) -> Option<TerminalAction> {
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
    fn terminal_action(&mut self, ctx: &egui::Context, action: TerminalAction) {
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
    fn show_terminal_windows(&mut self, ctx: &egui::Context, theme: &Theme) {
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

    fn go_up(&mut self, idx: usize) {
        if self.panel(idx).in_search() {
            return self.leave_search(idx);
        }
        if self.compared(self.panel(idx).uid) {
            return self.compare_up();
        }
        let p = self.panel(idx);
        let cur = p.listing.path.clone();
        if cur == p.sep {
            if let Some(parent) = self.mount_parents[p.plugin].clone() {
                let tab = self.sides[idx].current;
                self.navigate_plugin(idx, tab, parent.plugin, parent.dir, None, Some(parent.name));
                return;
            }
        }
        // The plugin's parent (from `location`, available even while the
        // folder is still loading) wins; the textual one is a fallback.
        let Some(parent) = p.listing.parent.clone().or_else(|| path::parent(&cur, &p.sep)) else { return };
        let select = path::file_name(&cur, &p.sep);
        self.navigate(idx, parent, Some(select));
    }

    /// Alt+← / Alt+→: the folder this tab showed before / after, with the
    /// cursor on the item it was on then.
    /// A search in the history shows again: its items as they were kept
    /// (with the folders' listings), or the offer to search again.
    fn go_history(&mut self, idx: usize, back: bool) {
        // Compare mode: both tabs together, if both places pair up.
        if self.compared(self.panel(idx).uid) && self.compare_history(back) {
            return;
        }
        let p = self.panel_mut(idx);
        let here = p.visit();
        let (from, to) = if back { (&mut p.back, &mut p.forward) } else { (&mut p.forward, &mut p.back) };
        // Entries for the place shown now (left and come back to) are skipped.
        let Some(visit) = std::iter::from_fn(|| from.pop()).find(|v| !v.same(&here)) else { return };
        to.push(here);
        p.history_nav = true;
        p.next_search = visit.search;
        let tab = self.sides[idx].current;
        self.navigate_plugin(idx, tab, visit.plugin, visit.path, None, visit.select);
    }

    /// The app got the focus back: each panel's shown tab, if it is a
    /// local folder (not a search, nor being read already), is read again.
    /// Remote and archive folders aren't: reading them costs more, and
    /// another program rarely changes them.
    fn refresh_on_focus(&mut self) {
        for idx in 0..self.sides.len() {
            let tab = self.sides[idx].current;
            let p = &self.sides[idx].tabs[tab];
            if p.plugin != LOCAL || p.in_search() || p.list_req.is_some() || p.listing.path.is_empty() {
                continue;
            }
            let (path, name) = (p.listing.path.clone(), p.cursor_name());
            self.cache.remove(&(LOCAL, path.clone()));
            self.navigate_tab(idx, tab, path, name);
        }
    }

    fn refresh(&mut self, idx: usize) {
        // A search: searched again (in its place in the history).
        if let Some(r) = &self.panel(idx).results {
            let spec = r.spec.clone();
            let tab = self.sides[idx].current;
            return self.search_in_tab(idx, tab, spec, false);
        }
        let p = self.panel(idx);
        let (path, name) = (p.listing.path.clone(), p.cursor_name());
        self.navigate(idx, path, name);
    }

    // ---------------------------------------------------------- plugin --

    fn process_events(&mut self) {
        self.finish_archive_edits();
        while let Ok(response) = self.transfer_rx.try_recv() {
            if let Response::Done { id, path, .. } = &response {
                if self.ops.iter().any(|o| o.req == Some(*id) && o.cross_move_source.is_some()) {
                    self.finish_cross_move_copy(*id, path.clone(), false);
                    continue;
                }
            }
            self.handle_response(response);
        }
        self.request_plugins.retain(|id, _| self.pending.contains_key(id));
        for plugin in 0..self.hosts.len() {
            let host = match &self.hosts[plugin] {
                Some(h) => h.clone(),
                None => continue,
            };
            let events = host.drain();
            for ev in events {
                match ev {
                HostEvent::Response(r) => {
                    if let Response::Form { id, q, title, message, fields, choices } = r {
                        if !host.is_form_active(id, q) { continue; }
                        self.plugin_forms.retain(|f| !(Arc::ptr_eq(&f.host, &host) && f.target == id));
                        self.plugin_forms.push(crate::plugin_form::PluginForm::new(host.clone(), id, q, title, message, fields, choices));
                        continue;
                    }
                    if matches!(r, Response::Done { .. } | Response::Error { .. }) {
                        self.plugin_forms.retain(|f| !(Arc::ptr_eq(&f.host, &host) && f.target == r.id()));
                    }
                    if self.request_plugins.get(&r.id()) == Some(&plugin) {
                        self.handle_response(r);
                    }
                }
                HostEvent::RequestFinished(id) => {
                    self.plugin_forms.retain(|f| !(Arc::ptr_eq(&f.host, &host) && f.target == id));
                }
                HostEvent::Exited => {
                    self.plugin_terminals.retain(|(owner, _), _| *owner != plugin);
                    self.terminal_windows.retain(|w| w.plugin != Some(plugin));
                    self.plugin_terminal_errors.retain(|(owner, _), _| *owner != plugin);
                    self.plugin_forms.retain(|f| !Arc::ptr_eq(&f.host, &host));
                    let message = format!("The {} plugin stopped unexpectedly", self.plugin_keys[plugin]);
                    self.plugin_errors[plugin] = Some(message.clone());
                    self.hosts[plugin] = None;
                    let ids: Vec<_> = self.request_plugins.iter()
                        .filter_map(|(&id, &p)| (p == plugin && self.pending.contains_key(&id)
                            && !self.ops.iter().any(|o| o.req == Some(id) && o.cross_cancel.is_some())
                            && !self.archive_edits.contains_key(&id)).then_some(id))
                        .collect();
                    for id in ids {
                        self.handle_response(Response::Error { id, message: message.clone(), code: None });
                    }
                    self.drives.failed(plugin, message);
                }
                }
            }
        }
        self.request_plugins.retain(|id, _| self.pending.contains_key(id));
        self.collect_mounts();
    }

    fn finish_cross_move_copy(&mut self, id: u64, destination: Option<String>, cancelled: bool) {
        let Some(k) = self.ops.iter().position(|op| op.req == Some(id)) else { return };
        let o = &self.ops[k];
        let plugin = o.plugin;
        let dir = o.dir.clone();
        let uid = o.uid;
        let source = o.cross_move_source.as_ref().expect("cross move source").clone();
        let stopped = cancelled || o.cross_cancel.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire));
        let same_snapshot = self.hosts[plugin].as_ref().is_some_and(|host| Arc::ptr_eq(host, &source));
        let rename = o.dlg.dest.as_ref().and_then(|dest| dest.name.clone());
        let items: Vec<_> = o.names.iter().map(|name| (name.clone(), Some(rename.clone().unwrap_or_else(|| name.clone())))).collect();
        let paths = o.names.iter().map(|name| path::join(&dir, name, "/").trim_start_matches('/').to_owned()).collect();
        self.ops[k].cross_move_copied = true;
        if stopped || !same_snapshot {
            let reason = if stopped { "Move stopped" } else { "Source archive changed during the copy" };
            self.handle_response(Response::Error { id, code: None, message: format!("{reason}; items were copied but not removed from the source") });
            return;
        }
        match self.start_archive_edit(plugin, crate::container_writeback::Edit::Delete(paths), None, items, destination) {
            Ok(edit_id) => {
                self.pending.remove(&id);
                self.request_plugins.remove(&id);
                let o = &mut self.ops[k];
                o.req = Some(edit_id);
                o.cross_cancel = None;
                o.cross_move_source = None;
                self.pending.insert(edit_id, Pending::Op { uid, dir });
                self.request_plugins.insert(edit_id, plugin);
            }
            Err(error) => {
                self.handle_response(Response::Error {
                    id, code: None, message: format!("{error}; items were copied but not removed from the source"),
                });
            }
        }
    }

    fn collect_mounts(&mut self) {
        let mut used = HashSet::new();
        for panel in self.sides.iter().flat_map(|side| &side.tabs) {
            used.insert(panel.plugin);
            used.extend(panel.back.iter().chain(&panel.forward).map(|v| v.plugin));
        }
        used.extend(self.closed_tabs.iter().map(|(_, _, plugin)| *plugin));
        used.extend(self.request_plugins.values().copied());
        used.extend(self.archive_edits.values().flat_map(|(_, _, plugins)| plugins.iter().copied()));
        // Archives with files being edited (F4), to write them back into.
        used.extend(self.edits.plugins());
        let mut ancestors: Vec<_> = used.iter().copied().collect();
        while let Some(plugin) = ancestors.pop() {
            if let Some(Some(parent)) = self.mount_parents.get(plugin) {
                if used.insert(parent.plugin) {
                    ancestors.push(parent.plugin);
                }
            }
        }
        for plugin in 3..self.mount_parents.len() {
            if self.mount_parents[plugin].is_some() && !used.contains(&plugin) {
                self.plugin_terminals.retain(|(owner, _), _| *owner != plugin);
                self.terminal_windows.retain(|w| w.plugin != Some(plugin));
                self.plugin_terminal_errors.retain(|(owner, _), _| *owner != plugin);
                self.hosts[plugin] = None;
                self.mount_parents[plugin] = None;
                self.cache.retain(|(cached_plugin, _)| *cached_plugin != plugin);
            }
        }
    }

    fn handle_response(&mut self, resp: Response) {
        let Some(&plugin) = self.request_plugins.get(&resp.id()) else { return };
        let Some(resp) = self.multi_rename_response(plugin, resp) else { return };
        let Some(resp) = self.properties_response(plugin, resp) else { return };
        match resp {
            Response::ShellContext { id, path, key } => {
                if let Some(&Pending::List(uid)) = self.pending.get(&id) {
                    if self.tab_by_uid(uid).is_some_and(|p| p.plugin == plugin && p.listing.path == path) {
                        self.terminal_contexts.insert(uid, (path, key));
                    }
                }
            }
            Response::Location { id, path, parent } => {
                // The plugin's normalized form of the requested path.
                if let Some(&Pending::List(uid)) = self.pending.get(&id) {
                    // Normalized to or from the top level (whose columns may
                    // be others): its columns, before any items come.
                    let info = self.hosts[plugin].as_ref().map(|h| &h.info).filter(|i| !i.root_columns.is_empty());
                    let key = &self.plugin_keys[plugin];
                    let columns = info.zip(self.sides.iter().flat_map(|s| s.tabs.iter()).find(|p| p.uid == uid))
                        .filter(|(_, p)| p.listing.path.is_empty() != path.is_empty())
                        .map(|(info, p)| Arc::new(columns_at(&self.settings, key, info, &path, p.column_set.as_deref())));
                    if let Some(p) = self.tab_by_uid(uid) {
                        if let Some(columns) = columns {
                            p.listing.set_columns(columns);
                        }
                        p.listing.path = path;
                        p.listing.parent = parent;
                    }
                    self.mark_settings_dirty();
                }
            }
            Response::Items { id, items } => match self.pending.get(&id) {
                Some(&Pending::List(uid)) => {
                    if let Some(p) = self.tab_by_uid(uid) {
                        p.listing.apply_items(items);
                    }
                }
                // The created or renamed item, as it is now.
                Some(Pending::Mkdir { dir, .. }) => {
                    let dir = dir.clone();
                    self.sizes_changed(plugin, &dir, &[]);
                    self.update_folder(plugin, &dir, &[], items);
                }
                Some(Pending::Rename { dir, old, .. }) => {
                    let (dir, old) = (dir.clone(), old.clone());
                    self.sizes_changed(plugin, &dir, &[&old]);
                    self.update_folder(plugin, &dir, &[&old], items);
                }
                _ => {}
            },
            Response::Details { id, items } => {
                if let Some(Pending::Details(uid, dir, _)) = self.pending.get(&id) {
                    let (uid, dir) = (*uid, dir.clone());
                    if let Some(p) = self.tab_by_uid(uid) {
                        if p.listing.path == dir {
                            p.listing.apply_details(items);
                        }
                    }
                }
            }
            Response::Size { id, name, bytes, files, folders, complete, partial } => {
                if let Some(Pending::Size { uid, dir, .. }) = self.pending.get(&id) {
                    let (uid, dir) = (*uid, dir.clone());
                    // (Not all of it could be read: shown, but not kept.)
                    if complete && !partial {
                        if let Some(sep) = self.hosts[plugin].as_ref().map(|h| h.info.sep.clone()) {
                            self.cache_size(plugin, &path::join(&dir, &name, &sep), bytes, files, folders);
                        }
                    }
                    let size = FolderSize { bytes: Value::Int(bytes.min(i64::MAX as u64) as i64), files, folders, complete, cached: None };
                    self.set_folder_size(uid, &dir, &name, size);
                }
            }
            Response::SubSize { id, path: sub, bytes, files, folders } => {
                if let Some(Pending::Size { .. }) = self.pending.get(&id) {
                    self.cache_size(plugin, &sub, bytes, files, folders);
                    // Shown at once where its folder is.
                    if let Some(sep) = self.hosts[plugin].as_ref().map(|h| h.info.sep.clone()) {
                        if let Some(parent) = path::parent(&sub, &sep) {
                            self.show_cached_sizes(plugin, &parent);
                        }
                    }
                }
            }
            Response::Done { id, path, parent, name } => match self.pending.remove(&id) {
                Some(Pending::Size { uid, dir, names }) => self.sizes_stopped(uid, &dir, &names),
                Some(Pending::Roots(plugin)) => self.drives.finished(plugin),
                // What the action made: shown, as if chosen in the menu.
                Some(Pending::RootAction { plugin, side, new_tab, at_end, open }) => {
                    let Some(path) = path else { return };
                    if open {
                        self.open_menu_place(side, plugin, path, new_tab, at_end);
                    } else if self.panel(side).plugin == plugin && self.panel(side).is_plugin_list() {
                        // F7 in the list: the new entry, under the cursor.
                        let sep = self.panel(side).sep.clone();
                        let name = path.trim_end_matches(sep.as_str()).rsplit(sep.as_str()).next().unwrap_or_default().to_owned();
                        self.navigate(side, String::new(), Some(name));
                    }
                }
                Some(Pending::Reorder { side, name }) => {
                    if self.panel(side).is_plugin_list() {
                        self.navigate(side, String::new(), Some(name));
                    }
                }
                Some(Pending::Mkdir { uid, dir, .. }) => self.mkdir_done(id, uid, &dir, name),
                Some(Pending::Rename { uid, dir, old }) => self.rename_done(id, uid, &dir, &old, name),
                Some(Pending::Op { uid, dir }) => self.op_finished(id, uid, &dir, path, None),
                Some(Pending::List(uid)) => {
                    let focused = self.is_focused_tab(uid);
                    let Some(p) = self.tab_by_uid(uid) else { return };
                    p.list_req = None;
                    if let Some(path) = path {
                        p.listing.path = path; // plugins without `location`
                    }
                    p.finish_listing(parent);
                    p.refresh();
                    // The rows stay in the panel; they go to the cache when it leaves.
                    if focused {
                        let s = p.listing.stats();
                        let place = p.display_path();
                        let shown = s.dirs + s.files;
                        let msg = if p.listing.filter().is_some() {
                            format!("{place}, {shown} of {} items shown by the filter", shown + s.filtered)
                        } else {
                            format!("{place}, {shown} items")
                        };
                        self.announce(msg);
                    }
                    self.listed_for_sizes(uid);
                }
                _ => {}
            },
            Response::Error { id, message, code } => match self.pending.remove(&id) {
                Some(Pending::Size { uid, dir, names }) => {
                    if code.as_deref() != Some(code::CANCELLED) {
                        self.toast(format!("Can't calculate folder sizes: {message}"));
                    }
                    self.sizes_stopped(uid, &dir, &names);
                }
                Some(Pending::Roots(plugin)) => self.drives.failed(plugin, message),
                Some(Pending::RootAction { .. }) => {
                    if code.as_deref() != Some(code::CANCELLED) {
                        self.toast(message);
                    }
                }
                // Not kept: the list as the plugin has it again.
                Some(Pending::Reorder { side, name }) => {
                    self.toast(message);
                    if self.panel(side).is_plugin_list() {
                        self.navigate(side, String::new(), Some(name));
                    }
                }
                Some(Pending::Mkdir { uid, dir, typed }) => self.mkdir_failed(id, uid, &dir, &typed, code, message),
                Some(Pending::Rename { uid, dir, .. }) => self.rename_failed(id, uid, &dir, code, message),
                Some(Pending::Op { uid, dir }) => self.op_finished(id, uid, &dir, None, Some((code, message))),
                Some(Pending::List(uid)) => {
                    if code.as_deref() != Some(code::CANCELLED) && self.is_focused_tab(uid) {
                        self.announcement = format!("Error: {message}");
                    }
                    let Some(p) = self.tab_by_uid(uid) else { return };
                    p.list_req = None;
                    match code.as_deref() {
                        Some(code::CANCELLED) => {}
                        Some(code::NOT_FOUND) | Some(code::INVALID_PATH) => {
                            // Gone: drop its rows and everything cached below it.
                            p.listing.clear_rows();
                            p.listing.fail(message);
                            // (Compare mode tells a folder that isn't there
                            // from one it can't read.)
                            p.listing.missing = code.as_deref() == Some(code::NOT_FOUND);
                            p.refresh();
                            let (plugin, dir) = (p.plugin, p.listing.path.clone());
                            let prefix = path::join(&dir, "", &p.sep);
                            if !prefix.is_empty() {
                                self.cache
                                    .retain(|(pl, k)| *pl != plugin || (k != &dir && !k.starts_with(&prefix)));
                            }
                        }
                        _ => {
                            // Other errors (access denied, network…): keep showing what we had.
                            p.listing.fail(message);
                            p.refresh();
                        }
                    }
                }
                _ => {}
            },
            Response::Progress { id, done, total, bytes, total_bytes, current, skipped, waiting } => {
                if let Some(o) = self.ops.iter_mut().find(|o| o.req == Some(id)) {
                    let d = &mut o.dlg;
                    (d.done, d.total, d.bytes, d.total_bytes, d.skipped) = (done, total, bytes, total_bytes, skipped);
                    d.waiting = waiting;
                    if current.is_some() {
                        d.current = current;
                    }
                }
            }
            Response::Item { id, name, to } => {
                let Some(Pending::Op { uid, dir }) = self.pending.get(&id) else { return };
                let (uid, dir) = (*uid, dir.clone());
                let Some(o) = self.ops.iter_mut().find(|o| o.req == Some(id)) else { return };
                let op = o.dlg.op;
                if op.is_transfer() {
                    o.arrived.push(to.unwrap_or_else(|| name.clone()));
                }
                // The name in the tab: with its folder, for an item found.
                let (root, tab_name) = (o.dir.clone(), path::join(o.sub(), &name, &o.sep));
                if op == Op::Copy {
                    // Done with it: no longer selected.
                    if let Some((s, t)) = self.tab_index(uid) {
                        let p = &mut self.sides[s].tabs[t];
                        if p.listing.path == root && p.selected.remove(&tab_name) {
                            p.refresh();
                        }
                    }
                } else {
                    // Deleted or moved away: its row goes at once.
                    let sep = o.sep.clone();
                    self.update_folder(plugin, &dir, &[&name], Vec::new());
                    self.forget_below(plugin, &sep, &dir, &name);
                }
            }
            Response::Ask { id, q, kind, name: _, message, choices, all, src, dst } => {
                if let Some(o) = self.ops.iter_mut().find(|o| o.req == Some(id)) {
                    o.dlg.ask(Question { q, kind, message, choices, all_allowed: all, for_all: false, src, dst });
                    self.focus_viewport = Some(o.win.viewport);
                    let msg = format!("A question needs your answer in the {} window", o.dlg.op.verb());
                    self.announce(msg);
                }
            }
            Response::Roots { id, group, path, items, actions } => {
                if let Some(&Pending::Roots(plugin)) = self.pending.get(&id) {
                    self.drives.set(plugin, group, path, items);
                    self.root_actions.insert(plugin, actions.clone());
                    self.drives.set_actions(plugin, actions);
                }
            }
            Response::Hello { .. } | Response::Data { .. } | Response::WriteReady { .. } | Response::Form { .. }
            | Response::Props { .. } | Response::Principals { .. }
            | Response::ShellData { .. } | Response::ShellCwd { .. } => {}
        }
    }

    /// Opens (or closes) the drive menu of `side` and asks the plugins for
    /// their places; what they said last time is shown meanwhile.
    /// `new_tab`: from ▾ after "+", a place chosen opens in a new tab; else
    /// (the path's icon, Alt+F1 / Alt+F2) in the current one.
    /// `on_bookmarks`: with its first bookmark lit (Ctrl+D).
    fn toggle_drives(&mut self, side: usize, new_tab: bool, keyboard: bool, on_bookmarks: bool) {
        if self.drives.opened() == Some((side, new_tab)) {
            self.drives.close();
            return;
        }
        self.palette.close();
        self.status.close();
        let p = self.panel(side);
        let current = (p.plugin, p.listing.path.clone());
        let (rows, of) = (self.bookmark_rows(), self.bookmark_of(side));
        self.drives.set_bookmarks(rows, of);
        // Hangs from the button that opened it; with the path's icon not
        // drawn yet, from ▾.
        let icon = self.panel(side).drives_button;
        let anchor = if new_tab || !icon.is_positive() { self.drive_buttons[side] } else { icon };
        self.drives.open(side, anchor, current, new_tab, keyboard, on_bookmarks);
        if self.panel(side).plugin == BOOKMARKS && !on_bookmarks {
            self.drives.in_bookmarks();
        }
        for plugin in [LOCAL, S3, SFTP] {
            if let Some(host) = &self.hosts[plugin] {
                if !host.info.supports(op::ROOTS) {
                    continue;
                }
                let old: Vec<_> = self.pending.iter().filter_map(|(&id, pending)| {
                    matches!(pending, Pending::Roots(p) if *p == plugin).then_some(id)
                }).collect();
                for id in old {
                    host.cancel(id);
                    self.pending.remove(&id);
                }
                let id = host.next_id();
                self.drives.loading(plugin, host.info.root_name.as_deref().unwrap_or(&host.info.name));
                self.drives.set_icon(plugin, host.info.root_icon.as_deref());
                match host.send(&Request::Roots { id }) {
                    Ok(()) => {
                        self.pending.insert(id, Pending::Roots(plugin));
                        self.request_plugins.insert(id, plugin);
                    }
                    Err(e) => self.drives.failed(plugin, e.to_string()),
                }
            } else if let Some(error) = &self.plugin_errors[plugin] {
                self.drives.loading(plugin, &self.plugin_keys[plugin]);
                self.drives.failed(plugin, error.clone());
            }
        }
    }

    /// A place chosen in the drive menu: shown in the side's current tab,
    /// or in a new tab: at the end (`at_end`: from ▾, as + beside it adds
    /// one), else next to the current one (Ctrl+click from the path's icon).
    fn open_menu_place(&mut self, side: usize, plugin: usize, path: String, new_tab: bool, at_end: bool) {
        self.active = side;
        if new_tab {
            self.new_tab_for_plugin(side, plugin, path, None, true, at_end);
        } else {
            self.select_plugin_place(side, plugin, path, false);
        }
    }

    /// An action a plugin offers in the drive menu (New connection…):
    /// asked of the plugin, which may ask with its forms. When it is done,
    /// what it made is shown on `side` (in a new tab) if `open`, else
    /// put under the cursor in the plugin's list there (F7).
    #[allow(clippy::too_many_arguments)]
    fn run_root_action(&mut self, side: usize, plugin: usize, action: String, new_tab: bool, at_end: bool, open: bool) {
        let Some(host) = self.hosts.get(plugin).cloned().flatten() else {
            return self.toast(format!("{} plugin is not available", self.plugin_keys[plugin]));
        };
        let id = host.next_id();
        match host.send(&Request::RootAction { id, action }) {
            Ok(()) => {
                self.pending.insert(id, Pending::RootAction { plugin, side, new_tab, at_end, open });
                self.request_plugins.insert(id, plugin);
            }
            Err(e) => self.toast(format!("Plugin is not responding: {e}")),
        }
    }

    /// The panel on `side` shows a list the user puts in order: the
    /// Bookmarks location, or a plugin's list that keeps an order (SFTP's
    /// saved connections; `reorder`).
    fn orderable_list(&self, side: usize) -> bool {
        let p = self.panel(side);
        p.plugin == BOOKMARKS
            || (p.is_plugin_list() && self.hosts.get(p.plugin).and_then(Option::as_ref).is_some_and(|h| h.info.supports(op::REORDER)))
    }

    /// Alt+↑ / Alt+↓ in a plugin's list the user orders: the entry at the
    /// cursor moves `by` places in that order, at once (shown as listed, so
    /// the move is seen), and the plugin is told the new order.
    fn move_list_entry(&mut self, side: usize, by: isize) {
        let p = self.panel(side);
        let Some(name) = p.cursor_name() else { return };
        // The list's order: as the plugin listed it (or as moved since).
        let mut rows: Vec<(usize, Entry)> = p.listing.all_rows().map(|r| (r.listed, r.entry.clone())).collect();
        rows.sort_by_key(|(listed, _)| *listed);
        let mut entries: Vec<Entry> = rows.into_iter().map(|(_, e)| e).collect();
        let Some(from) = entries.iter().position(|e| e.name == name) else { return };
        let Some(to) = from.checked_add_signed(by).filter(|&to| to < entries.len()) else { return };
        let plugin = p.plugin;
        let Some(host) = self.hosts.get(plugin).cloned().flatten() else { return };
        let moved = entries.remove(from);
        entries.insert(to, moved);
        let names: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
        let n = names.len();
        // Shown at once: the rows take their new places (as read in this
        // order), the cursor with the entry.
        let p = self.panel_mut(side);
        if p.sort != Sort::as_listed() {
            p.set_sort(Sort::as_listed());
        }
        p.listing.apply_items(entries);
        p.refresh();
        p.select_name(&name);
        self.mark_settings_dirty();
        self.announce(format!("{name}, {} of {n}", to + 1));
        let id = host.next_id();
        match host.send(&Request::Reorder { id, path: String::new(), names }) {
            Ok(()) => {
                self.pending.insert(id, Pending::Reorder { side, name });
                self.request_plugins.insert(id, plugin);
            }
            Err(e) => self.toast(format!("Plugin is not responding: {e}")),
        }
    }

    /// Asks plugin `plugin` for its places, to learn its actions (for F7 in
    /// its list), unless they are known or being asked for.
    fn learn_root_actions(&mut self, plugin: usize) {
        if self.root_actions.contains_key(&plugin)
            || self.pending.values().any(|p| matches!(p, Pending::Roots(j) if *j == plugin))
        {
            return;
        }
        let Some(host) = self.hosts.get(plugin).cloned().flatten() else { return };
        if !host.info.supports(op::ROOTS) {
            return;
        }
        let id = host.next_id();
        if host.send(&Request::Roots { id }).is_ok() {
            self.pending.insert(id, Pending::Roots(plugin));
            self.request_plugins.insert(id, plugin);
        }
    }

    // -------------------------------------------------------- bookmarks --

    /// The plugin with id `key`: one of those xcmd starts (not one opened
    /// for an archive).
    fn plugin_by_key(&self, key: &str) -> Option<usize> {
        [LOCAL, S3, SFTP].into_iter().find(|&j| self.plugin_keys.get(j).is_some_and(|k| k == key))
    }

    /// What a bookmark of the folder `side` shows would hold: its plugin's
    /// id and its path. None inside an archive, or with no plugin.
    fn bookmark_target(&self, side: usize) -> Option<(String, String)> {
        let p = self.panel(side);
        [LOCAL, S3, SFTP].contains(&p.plugin).then(|| (self.plugin_keys[p.plugin].clone(), p.listing.path.clone()))
    }

    /// The bookmark of the folder `side` shows, if it has one.
    fn bookmark_of(&self, side: usize) -> Option<usize> {
        let (plugin, path) = self.bookmark_target(side)?;
        self.settings.bookmarks.iter().position(|b| b.plugin == plugin && b.path == path)
    }

    /// The bookmarks as the drive menu and the Settings window show them.
    fn bookmark_rows(&self) -> Vec<crate::drives::BookmarkRow> {
        self.settings.bookmarks.iter().map(|b| {
            let plugin = self.plugin_by_key(&b.plugin);
            let unavailable = match plugin {
                None => Some(format!("The “{}” plugin isn't installed", b.plugin)),
                Some(j) if self.hosts[j].is_none() => Some(
                    self.plugin_errors[j].clone().unwrap_or_else(|| format!("The {} plugin isn't running", self.plugin_name(&b.plugin))),
                ),
                Some(_) => None,
            };
            let label = if b.plugin == "local" { b.path.clone() } else { format!("{} · {}", self.plugin_name(&b.plugin), b.path) };
            crate::drives::BookmarkRow {
                name: b.name.clone(),
                plugin: plugin.filter(|_| unavailable.is_none()),
                path: b.path.clone(),
                label,
                unavailable,
            }
        }).collect()
    }

    /// What plugin `plugin` is, as it said in `hello`, or the Bookmarks
    /// location's description; None for a plugin that isn't running.
    fn plugin_info(&self, plugin: usize) -> Option<xcmd_protocol::PluginInfo> {
        match self.hosts.get(plugin)? {
            Some(host) => Some(host.info.clone()),
            None => (plugin == BOOKMARKS).then(bookmarks_info),
        }
    }

    /// The Bookmarks location's rows: a folder per bookmark, with where it is.
    fn bookmark_entries(&self) -> Vec<Entry> {
        bookmark_names(&self.settings.bookmarks)
            .into_iter()
            .zip(self.bookmark_rows())
            .map(|(name, row)| Entry {
                name,
                kind: xcmd_protocol::Kind::Dir,
                hidden: false,
                link: false,
                values: vec![Value::Text(row.label)],
            })
            .collect()
    }

    /// The bookmark the row named `name` of the Bookmarks location shows.
    fn bookmark_by_row(&self, name: &str) -> Option<usize> {
        bookmark_names(&self.settings.bookmarks).iter().position(|n| n == name)
    }

    /// The bookmarks changed: saved soon, shown in the open drive menu and
    /// in the Bookmarks location wherever a tab shows it.
    fn bookmarks_changed(&mut self) {
        self.mark_settings_dirty();
        for side in 0..2 {
            for t in 0..self.sides[side].tabs.len() {
                if self.sides[side].tabs[t].plugin != BOOKMARKS {
                    continue;
                }
                if t == self.sides[side].current {
                    let name = self.sides[side].tabs[t].cursor_name();
                    self.navigate_tab(side, t, String::new(), name);
                } else {
                    self.sides[side].tabs[t].needs_load = true;
                }
            }
        }
        if let Some(side) = self.drives.side() {
            let (rows, of) = (self.bookmark_rows(), self.bookmark_of(side));
            self.drives.set_bookmarks(rows, of);
        }
    }

    /// Moves bookmark `from` to place `to` (Alt+↑ / Alt+↓ in Bookmarks).
    fn move_bookmark(&mut self, from: usize, to: usize) {
        let n = self.settings.bookmarks.len();
        if from >= n || to >= n || from == to {
            return;
        }
        let b = self.settings.bookmarks.remove(from);
        let name = b.name.clone();
        self.settings.bookmarks.insert(to, b);
        self.bookmarks_changed();
        self.announce(format!("{name}, {} of {n}", to + 1));
    }

    /// Shows bookmark `i` in the current tab of `side`.
    fn open_bookmark(&mut self, side: usize, i: usize) {
        self.open_bookmark_in(side, i, None);
    }

    /// Shows bookmark `i` in the current tab of `side`, or in a new one.
    /// `new_tab`: `None` goes there in this tab; `Some(switch_to)` opens a
    /// new tab, switched to or left in the background.
    fn open_bookmark_in(&mut self, side: usize, i: usize, new_tab: Option<bool>) {
        let Some(row) = self.bookmark_rows().into_iter().nth(i) else { return };
        match (row.plugin, row.unavailable) {
            (_, Some(why)) => self.toast(why),
            (Some(plugin), None) => {
                self.active = side;
                match new_tab {
                    Some(switch_to) => self.new_tab_for_plugin(side, plugin, row.path, None, switch_to, false),
                    None => self.select_plugin_place(side, plugin, row.path, false),
                }
            }
            (None, None) => {}
        }
    }

    /// The bookmark at the cursor of the Bookmarks location on `side`.
    fn bookmark_at_cursor(&self, side: usize) -> Option<usize> {
        self.bookmark_by_row(&self.panel(side).cursor_name()?)
    }

    /// Enter (or a middle-click) in the Bookmarks location: goes to the
    /// bookmark at the cursor, in this tab (or a new one).
    fn open_bookmark_row(&mut self, side: usize, new_tab: Option<bool>) {
        if let Some(i) = self.bookmark_at_cursor(side) {
            self.open_bookmark_in(side, i, new_tab);
        }
    }

    /// Alt+↑ / Alt+↓ in the Bookmarks location: moves the bookmark at the
    /// cursor `by` places in the list, the cursor with it. Sorted by a
    /// column, the list goes back to the bookmarks' order so the move is
    /// seen.
    fn move_bookmark_row(&mut self, side: usize, by: isize) {
        let Some(from) = self.bookmark_at_cursor(side) else { return };
        let Some(to) = from.checked_add_signed(by).filter(|&to| to < self.settings.bookmarks.len()) else { return };
        if self.panel(side).sort != bookmark_order() {
            self.panel_mut(side).set_sort(bookmark_order());
            self.mark_settings_dirty();
        }
        self.move_bookmark(from, to);
        // Its row's name may have changed ("src (2)" is the second "src").
        let name = bookmark_names(&self.settings.bookmarks).swap_remove(to);
        self.navigate(side, String::new(), Some(name));
    }

    /// F8 / Delete in the Bookmarks location: asks before removing the
    /// selected bookmarks, or the one at the cursor.
    fn ask_remove_bookmarks(&mut self, ctx: &egui::Context, side: usize) {
        let names: Vec<String> = self.panel(side).targets().into_iter().map(|(name, _)| name).collect();
        if names.is_empty() {
            return self.toast("Select a bookmark to remove it");
        }
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::RemoveBookmarks { names: n } if *n == names)) {
            return;
        }
        // As the Delete dialog asks: one item in full, several by their
        // first names.
        let (title, question, context, list) = match names.as_slice() {
            [one] => (format!("Remove bookmark {one}"), "Remove this bookmark?".to_owned(), one.clone(), None),
            many => {
                let items: Vec<(String, bool)> = many.iter().map(|n| (n.clone(), true)).collect();
                let n = many.len();
                (format!("Remove {n} bookmarks"), format!("Remove these {n} bookmarks?"), "Bookmarks".to_owned(), Some(Several::new(&items).names))
            }
        };
        let prompt = Prompt::new(
            PromptText {
                title,
                context_label: "In",
                context,
                context_is_dir: true,
                label: "",
                action: "Remove",
                busy_action: "Removing…",
            },
            String::new(),
        )
        .confirm(question, list, "Only the bookmarks go: their folders stay as they are.".to_owned());
        self.open_prompt_for(ctx, PromptFor::RemoveBookmarks { names }, UNKNOWN, "/".into(), prompt);
    }

    /// Removes the bookmarks of rows `names` of the Bookmarks location.
    /// Only bookmarks: no folder is touched.
    fn remove_bookmarks(&mut self, names: &[String]) {
        let mut doomed: Vec<usize> = names.iter().filter_map(|n| self.bookmark_by_row(n)).collect();
        if doomed.is_empty() {
            return;
        }
        doomed.sort_unstable();
        doomed.dedup();
        let removed: Vec<Bookmark> = doomed.iter().rev().map(|&i| self.settings.bookmarks.remove(i)).collect();
        for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()).filter(|p| p.plugin == BOOKMARKS) {
            p.selected.retain(|n| !names.contains(n));
        }
        self.bookmarks_changed();
        match removed.as_slice() {
            [one] => self.toast(format!("Removed bookmark {}", one.name)),
            many => self.toast(format!("Removed {} bookmarks", many.len())),
        }
    }

    /// A command in the Bookmarks location: the ones that mean something
    /// for bookmarks act on them; those for files are refused. False: as
    /// anywhere else (moving, selecting, tabs…).
    fn run_in_bookmarks(&mut self, ctx: &egui::Context, side: usize, cmd: CommandId) -> bool {
        match cmd {
            CommandId::Open => self.open_bookmark_row(side, None),
            CommandId::OpenInNewTab => self.open_bookmark_row(side, Some(true)),
            CommandId::Rename => {
                if let Some(i) = self.bookmark_at_cursor(side) {
                    self.ask_edit_bookmark(ctx, i);
                }
            }
            CommandId::Delete | CommandId::DeletePermanently => self.ask_remove_bookmarks(ctx, side),
            // Alt+↑ / Alt+↓.
            CommandId::PrevChangedFile => self.move_bookmark_row(side, -1),
            CommandId::NextChangedFile => self.move_bookmark_row(side, 1),
            CommandId::NewFolder | CommandId::ToggleBookmark => self.ask_new_bookmark(ctx, side),
            CommandId::GoHome => {
                if let Some(home) = self.hosts[LOCAL].as_ref().map(|h| h.info.home.clone()) {
                    self.select_plugin_place(side, LOCAL, home, false);
                }
            }
            CommandId::Copy | CommandId::Move | CommandId::CopyHere | CommandId::MoveHere | CommandId::Pack
            | CommandId::Extract | CommandId::CalcSizes | CommandId::CopyToClipboard | CommandId::CutToClipboard | CommandId::Paste
            | CommandId::View | CommandId::QuickView | CommandId::CompareFiles | CommandId::CompareFilesInPanels
            | CommandId::Edit | CommandId::EditNew | CommandId::FindFiles | CommandId::RevealItem
            | CommandId::MultiRename | CommandId::OpenContainer | CommandId::Compare | CommandId::Properties
            | CommandId::ChangeAttributes | CommandId::OpenSystemProperties
            | CommandId::CompareOnlyDifferences | CommandId::CompareIgnoreHour | CommandId::SelectDifferences => {
                self.toast("In Bookmarks: Enter goes to one, F2 renames, F8 removes, F7 adds");
            }
            _ => return false,
        }
        true
    }

    /// The plugins a bookmark can be in, as the bookmark form offers them:
    /// named and drawn as Settings' Columns lists plugins.
    fn plugin_choices(&self) -> Vec<crate::bookmark_dlg::PluginChoice> {
        [LOCAL, S3, SFTP]
            .into_iter()
            .map(|plugin| {
                let key = self.plugin_keys[plugin].clone();
                let label = self.plugin_name(&key);
                let icon = self.plugin_icon(&key);
                crate::bookmark_dlg::PluginChoice { plugin, label, key, icon }
            })
            .collect()
    }

    /// Add bookmark… (Ctrl+Shift+D, F7 in Bookmarks, the drive menu): the
    /// bookmark form, filled in with the folder `side` shows (from the
    /// Bookmarks location, the other panel's) and its plugin.
    fn ask_new_bookmark(&mut self, ctx: &egui::Context, side: usize) {
        if let Some(o) = self.bookmark_forms.iter_mut().find(|o| o.form.editing.is_none()) {
            o.form.focus_field();
            return o.win.focus(ctx);
        }
        let from = if self.panel(side).plugin == BOOKMARKS { 1 - side } else { side };
        // Inside an archive: no folder to offer, in the local plugin.
        let (key, path) = self.bookmark_target(from).unwrap_or_else(|| (self.plugin_keys[LOCAL].clone(), String::new()));
        let plugin = self.plugin_by_key(&key).unwrap_or(LOCAL);
        let form = crate::bookmark_dlg::BookmarkForm::add(self.plugin_choices(), plugin, path);
        let win = self.new_window(ctx, form.title().to_owned());
        self.bookmark_forms.push(OpenBookmarkForm { form, win });
    }

    /// F2 in Bookmarks: bookmark `i` in the bookmark form, to change its
    /// name, plugin or folder.
    fn ask_edit_bookmark(&mut self, ctx: &egui::Context, i: usize) {
        if let Some(o) = self.bookmark_forms.iter_mut().find(|o| o.form.editing == Some(i)) {
            o.form.focus_field();
            return o.win.focus(ctx);
        }
        let Some(b) = self.settings.bookmarks.get(i).cloned() else { return };
        let plugin = self.plugin_by_key(&b.plugin).unwrap_or(LOCAL);
        let form = crate::bookmark_dlg::BookmarkForm::edit(self.plugin_choices(), i, b.name, plugin, b.path);
        let win = self.new_window(ctx, format!("Edit bookmark {}", self.settings.bookmarks[i].name));
        self.bookmark_forms.push(OpenBookmarkForm { form, win });
    }

    /// Draws the open bookmark forms and acts on what was done in them.
    fn show_bookmark_forms(&mut self, ctx: &egui::Context, theme: &Theme) {
        let mut done = Vec::new();
        for (k, o) in self.bookmark_forms.iter_mut().enumerate() {
            let bookmarks = &self.settings.bookmarks;
            let editing = o.form.editing;
            let check = |name: &str, plugin: &str, path: &str| -> Result<(), String> {
                if path.is_empty() {
                    return Err("Type the folder".into());
                }
                if name.is_empty() {
                    return Err("Type a name".into());
                }
                let taken = bookmarks.iter().enumerate().any(|(j, b)| Some(j) != editing && b.plugin == plugin && b.path == path);
                if taken { Err("This folder is bookmarked already".into()) } else { Ok(()) }
            };
            let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
            let form = &mut o.form;
            let shown = o.win.show(ctx, &env, |ui, own_window| form.ui(ui, theme, own_window, check));
            let outcome = if shown.close_requested { Some(crate::bookmark_dlg::FormOutcome::Cancel) } else { shown.inner.flatten() };
            if let Some(outcome) = outcome {
                done.push((k, outcome));
            }
        }
        for (k, outcome) in done.into_iter().rev() {
            let o = self.bookmark_forms.remove(k);
            let crate::bookmark_dlg::FormOutcome::Submit(f) = outcome else {
                self.announce("Cancelled");
                continue;
            };
            match o.form.editing {
                Some(i) if i < self.settings.bookmarks.len() => {
                    self.settings.bookmarks[i] = Bookmark { name: f.name.clone(), plugin: f.plugin, path: f.path };
                    self.bookmarks_changed();
                    self.toast(format!("Bookmark {} saved", f.name));
                }
                Some(_) => self.toast("That bookmark was removed meanwhile"),
                None => {
                    self.settings.bookmarks.push(Bookmark { name: f.name.clone(), plugin: f.plugin, path: f.path });
                    self.bookmarks_changed();
                    self.toast(format!("Bookmarked {}", f.name));
                }
            }
        }
    }

    /// Asks the plugin for the lazy columns (e.g. Version) of the rows on
    /// screen. A panel sorted by a lazy column needs it for every row, so it
    /// also asks for the rest, a few batches at a time.
    fn request_details(&mut self) {
        for p in self.sides.iter_mut().map(|s| s.cur_mut()) {
            // Items found below the folder: not asked for (yet).
            if p.in_search() {
                continue;
            }
            let Some(host) = &self.hosts[p.plugin] else { continue };
            // The tab's own columns: the top level's may have lazy ones (a
            // drive's free space) when its folders' have none.
            if !p.listing.columns().has_lazy() {
                continue;
            }
            let sort_col = p.listing.lazy_sort_column();
            let columns = p.listing.columns().clone();
            let lazy: Vec<_> = columns
                .defs
                .iter()
                .enumerate()
                .filter(|&(i, c)| c.lazy && (c.visible || Some(i) == sort_col))
                .map(|(_, c)| c)
                .collect();
            if lazy.is_empty() {
                continue;
            }
            let wants = |r: &Row, names: &[String]| {
                let name = &r.entry.name;
                r.details.is_none()
                    && !p.details_requested.contains(name)
                    && !names.contains(name)
                    && lazy.iter().any(|c| c.applies_to_item(name, r.entry.is_dir()))
            };
            let mut names = Vec::new();
            for i in p.visible.clone() {
                if names.len() >= DETAILS_BATCH {
                    break;
                }
                if let Some(Item::Row(r)) = p.item(i) {
                    if wants(r, &names) {
                        names.push(r.entry.name.clone());
                    }
                }
            }
            if sort_col.is_some() && !p.details_paused && names.len() < DETAILS_BATCH {
                let uid = p.uid;
                let in_flight =
                    self.pending.values().filter(|x| matches!(x, Pending::Details(u, ..) if *u == uid)).count();
                if in_flight < SORT_DETAILS_IN_FLIGHT {
                    for i in 0..p.listing.len() {
                        if names.len() >= DETAILS_BATCH {
                            break;
                        }
                        if let Some(r) = p.listing.get(i) {
                            if wants(r, &names) {
                                names.push(r.entry.name.clone());
                            }
                        }
                    }
                }
            }
            if names.is_empty() {
                continue;
            }
            p.details_requested.extend(names.iter().cloned());
            let id = host.next_id();
            let keys = lazy.iter().map(|c| c.key.clone()).collect();
            let dir = p.listing.path.clone();
            let asked = names.clone();
            if host.send(&Request::Details { id, path: dir.clone(), names, columns: keys }).is_ok() {
                self.pending.insert(id, Pending::Details(p.uid, dir, asked));
                self.request_plugins.insert(id, p.plugin);
                self.started.insert(id, Instant::now());
            }
        }
    }

    // ------------------------------------------------- file operations --

    // ---------------------------------------------------- folder sizes --

    /// What the viewer would show for the item under side `side`'s cursor.
    fn cursor_target(&self, side: usize) -> viewer::Target {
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
            },
            Some(Item::Up) | None => viewer::Target::Nothing,
        }
    }

    /// Ctrl+F3 (in a window) and Ctrl+Shift+F3 (`in_panels`): two files
    /// compared, the left one before and the right one after: two selected
    /// in the active panel (in the list's order), or else the file under the
    /// cursor in each panel; in compare mode, the pair under the cursor.
    fn compare_files_command(&mut self, ctx: &egui::Context, in_panels: bool) {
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
    fn open_comparison(&mut self, ctx: &egui::Context, targets: [viewer::Target; 2], in_panels: bool, tabs: [bool; 2]) {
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
    fn compared_file(&self) -> bool {
        let p = self.panel(self.active);
        self.compared(p.uid) && p.pair_at(p.cursor).is_some_and(|pair| !pair.is_dir && (pair.left.is_some() || pair.right.is_some()))
    }

    /// Shift+F3 in compare mode, on a pair of files: they are compared in
    /// the panels, each where its list was (compare mode goes on below).
    fn diff_in_panels(&mut self, ctx: &egui::Context, targets: [viewer::Target; 2], tabs: [bool; 2]) {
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
    fn close_diff(&mut self) {
        if self.diff.take().is_some() {
            let place = self.panel(self.active).display_path();
            self.announce(place);
        }
    }

    /// What the comparison in the panels asked for.
    fn diff_action(&mut self, ctx: &egui::Context, a: viewer::Action) {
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
    fn diff_keys(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.diff else { return };
        let mut actions = Vec::new();
        let mut commands = Vec::new();
        ctx.input_mut(|i| {
            i.events.retain(|e| {
                // Ctrl+Shift+F3 closes it, Ctrl+F3 moves it into a window
                // (before the viewer takes F3 for itself).
                if let egui::Event::Key { key: Key::F3, pressed: true, modifiers, .. } = e {
                    if modifiers.command && !modifiers.alt {
                        commands.push(if modifiers.shift { CommandId::CompareFilesInPanels } else { CommandId::CompareFiles });
                        return false;
                    }
                }
                // Ctrl+U swaps the panels, and the files with them.
                if let egui::Event::Key { key: Key::U, pressed: true, modifiers, .. } = e {
                    if modifiers.command && !modifiers.shift && !modifiers.alt {
                        commands.push(CommandId::SwapPanels);
                        return false;
                    }
                }
                if let Some(a) = d.input(e) {
                    actions.extend(a);
                    return false;
                }
                match e {
                    egui::Event::Key { key, pressed: true, modifiers, .. } => match key_action(*key, *modifiers) {
                        Some(KeyAction::Run(cmd)) if keeps_diff(cmd) || cmd == CommandId::QuickView => {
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
    fn row_target(&self, side: usize, r: &Row) -> viewer::Target {
        let p = self.panel(side);
        if self.found_in_archive(side, &r.entry.name) {
            return viewer::Target::Note {
                title: r.entry.name.clone(),
                text: "Items found inside archives can't be viewed from search results; press Enter to open the archive".to_owned(),
            };
        }
        let path = path::join(&p.listing.path, &r.entry.name, &p.sep);
        match &self.hosts[p.plugin] {
            Some(host) if host.info.local => viewer::Target::File { path, name: r.entry.name.clone() },
            Some(host) if host.info.ops.iter().any(|op| op == xcmd_protocol::op::READ) => {
                viewer::Target::RemoteFile { path, name: r.entry.name.clone(), host: viewer::RemoteHost(host.clone()) }
            }
            _ => viewer::Target::Note { title: r.entry.name.clone(), text: "Files from here can't be viewed yet".to_owned() },
        }
    }

    /// F3: the file under the cursor in a viewer window. With the quick
    /// view open, its file goes to a window instead (and the quick view closes).
    fn view_command(&mut self, ctx: &egui::Context) {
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

    fn open_viewer_window(&mut self, ctx: &egui::Context, target: viewer::Target) {
        self.next_prompt += 1;
        self.palette.close();
        self.status.close();
        if let viewer::Target::File { name, .. } | viewer::Target::RemoteFile { name, .. } = &target {
            self.announce(format!("Viewing {name}"));
        }
        self.viewers.push(ViewerWindow::new(ctx, self.next_prompt, target));
    }

    /// Shift+F3: opens the quick view in the other side, or closes it.
    fn toggle_quick_view(&mut self, ctx: &egui::Context) {
        if self.pane.is_some() {
            return self.close_quick_view();
        }
        self.palette.close();
        self.status.close();
        let mut viewer = Viewer::new(ctx);
        viewer.follow(self.cursor_target(self.active));
        self.pane = Some(Pane { side: 1 - self.active, viewer });
        self.viewer_focus = false;
        self.announce("Quick view");
    }

    fn pane_action(&mut self, ctx: &egui::Context, a: viewer::Action) {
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
    fn follow_cursor(&mut self) -> bool {
        if self.pane.as_ref().is_some_and(|p| p.side == self.active) {
            self.close_quick_view();
            return true;
        }
        let Some(pane) = &self.pane else { return false };
        let target = self.cursor_target(self.active);
        if *pane.viewer.target() == target {
            return false;
        }
        if let Some(pane) = &mut self.pane {
            pane.viewer.follow(target);
        }
        true
    }

    fn close_quick_view(&mut self) {
        if self.pane.take().is_some() {
            self.viewer_focus = false;
        }
    }

    /// Draws the viewer windows; closes those that were closed.
    fn show_viewers(&mut self, ctx: &egui::Context, theme: &Theme) {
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

    /// Alt+F7: opens the Find files dialog for the active tab, filled in
    /// with the names searched for last; in a tab showing a search, with
    /// that search, to change it. Again with it open: back to the front.
    fn start_find(&mut self, ctx: &egui::Context) {
        self.palette.close();
        let uid = self.panel(self.active).uid;
        if let Some(o) = self.finds.iter_mut().find(|o| o.form.uid == uid) {
            o.win.focus(ctx);
            o.form.focus();
            return;
        }
        let p = self.panel(self.active);
        if p.is_drives() {
            return self.toast("Open a drive to search it");
        }
        let history = self.settings.find_names.clone();
        let form = match &p.results {
            Some(r) => FindDialog::again(&r.spec.form, uid, history),
            None => {
                let archives_ok = self.hosts[p.plugin].as_ref().is_some_and(|h| h.info.local || h.info.supports(op::READ));
                let names = history.first().cloned().unwrap_or_default();
                FindDialog::new(uid, p.listing.path.clone(), names, history, archives_ok)
            }
        };
        let name = path::file_name(&form.root, &p.sep);
        let title = format!("Find files in {}", if name.is_empty() { form.root.as_str() } else { name.as_str() });
        let plugin = p.plugin;
        let win = self.new_window(ctx, title).with_width(crate::find_dlg::WIDTH);
        self.finds.push(OpenFind { plugin, form, win });
    }

    /// Draws the Find files dialogs (each in its own window) and acts on
    /// what was done in them.
    fn show_finds(&mut self, ctx: &egui::Context, theme: &Theme) {
        if self.finds.is_empty() {
            return;
        }
        let mut done = Vec::new();
        for (k, o) in self.finds.iter_mut().enumerate() {
            let uid = o.form.uid;
            // Its tab closed: so does the dialog.
            let Some(tab) = self.sides.iter().flat_map(|s| s.tabs.iter()).find(|t| t.uid == uid) else {
                done.push((k, DialogAction::Cancel));
                continue;
            };
            // In selection: the items selected in the folder searched.
            let selected = if tab.listing.path == o.form.root { tab.selected.len() } else { 0 };
            let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
            let form = &mut o.form;
            let shown = o.win.show(ctx, &env, |ui, own_window| form.ui(ui, theme, own_window, selected));
            // The window's own close button cancels.
            let action = if shown.close_requested { Some(DialogAction::Cancel) } else { shown.inner.flatten() };
            if let Some(action) = action {
                done.push((k, action));
            }
        }
        // Back to front, so indices stay valid while removing.
        for (k, action) in done.into_iter().rev() {
            match action {
                DialogAction::Cancel => {
                    self.finds.remove(k);
                }
                DialogAction::Forget(name) => {
                    self.settings.find_names.retain(|h| *h != name);
                    self.mark_settings_dirty();
                    let history = self.settings.find_names.clone();
                    for o in &mut self.finds {
                        o.form.set_history(history.clone());
                    }
                }
                DialogAction::Find { criteria, names, description, selected, form } => {
                    let o = self.finds.remove(k);
                    self.find_in_tab(o.plugin, criteria, names, description, selected, *form);
                }
            }
        }
    }

    /// Find in the Find files dialog for a tab of plugin `plugin`: the
    /// search starts in the tab, and goes into its history.
    fn find_in_tab(&mut self, plugin: usize, mut criteria: Criteria, names: String, description: String, selected: bool, form: FindDialog) {
        let Some((side, tab)) = self.tab_index(form.uid) else { return };
        if self.sides[side].tabs[tab].plugin != plugin {
            return self.toast("The tab is somewhere else now: open Find files there again");
        }
        // Hidden items: found if the panels show them.
        criteria.hidden = self.show_hidden;
        if !names.is_empty() {
            let history = &mut self.settings.find_names;
            history.retain(|h| *h != names);
            history.insert(0, names.clone());
            history.truncate(crate::find_dlg::HISTORY);
            self.mark_settings_dirty();
            let history = self.settings.find_names.clone();
            for o in &mut self.finds {
                o.form.set_history(history.clone());
            }
        }
        // In selection: the items selected now (in the list's order).
        let p = &self.sides[side].tabs[tab];
        let selection = (selected && p.listing.path == form.root).then(|| {
            (0..p.listing.len())
                .filter_map(|i| p.listing.get(i))
                .filter(|r| p.selected.contains(&r.entry.name))
                .map(|r| r.entry.clone())
                .collect::<Vec<Entry>>()
        });
        self.next_search += 1;
        let spec = SearchSpec { id: self.next_search, plugin, root: form.root.clone(), criteria, description, selection, form };
        if self.sides[side].current == tab {
            self.active = side;
        }
        self.search_in_tab(side, tab, Arc::new(spec), true);
    }

    /// Runs search `spec` in tab `tab` of side `side`: its list shows the
    /// items found. `record`: a new search, so where the tab was goes into
    /// its history (not when a search runs again).
    fn search_in_tab(&mut self, side: usize, tab: usize, spec: Arc<SearchSpec>, record: bool) {
        let plugin = self.sides[side].tabs[tab].plugin;
        let Some(host) = self.hosts[plugin].clone() else {
            return self.toast(format!("{} plugin is not available", self.plugin_keys[plugin]));
        };
        let (waker, show_hidden, archives) = (self.waker.clone(), self.show_hidden, self.find_archives());
        let p = &mut self.sides[side].tabs[tab];
        // The folder's own reading stops.
        if let Some(req) = p.list_req.take() {
            host.cancel(req);
            self.pending.remove(&req);
        }
        if record {
            let here = p.visit();
            p.back.push(here);
            if p.back.len() > HISTORY {
                p.back.remove(0);
            }
            p.forward.clear();
        }
        let old_results = p.results.take(); // stops a search still running
        let root = spec.root.clone();
        let (columns, sort) = (p.listing.columns().clone(), p.sort.clone());
        let placeholder = Listing::new(root.clone(), None, sort.clone(), show_hidden, columns.clone());
        let old = std::mem::replace(&mut p.listing, placeholder);
        p.selected.clear();
        p.reset(Listing::new(root.clone(), None, sort, show_hidden, columns), None);
        p.results = Some(FindResults::start(host, spec.clone(), Some(archives), waker));
        // What it showed is kept, to be there again: a folder's items, or
        // another search's (for its place in the history).
        match old_results {
            Some(r) if r.spec.id != spec.id && !r.expired => {
                let old_spec = r.spec.clone();
                let (kept, items) = r.put_away();
                let mut old = old;
                old.apply_items(items);
                keep_search(&mut self.cache, &mut self.kept_searches, &old_spec, old, kept);
            }
            Some(_) => {}
            None if old.row_count() > 0 || old.state == LoadState::Complete => self.cache.put((plugin, old.path.clone()), old.into_cached()),
            None => {}
        }
        self.announce(format!("Searching {root}"));
    }

    /// How Find files opens the archives it finds: with their provider, as
    /// Enter on one does; a local one straight from its file (searching
    /// only reads it), another plugin's by reading parts of it.
    fn find_archives(&self) -> xcmd_core::find::Archives {
        let waker = self.waker.clone();
        xcmd_core::find::Archives {
            is_archive: is_searchable_archive,
            open: Arc::new(move |source: Arc<PluginHost>, file: String, cancelled: Arc<AtomicBool>| {
                // The provider: chosen by the name and the first bytes, as
                // Enter chooses it.
                let name = path::file_name(&file, &source.info.sep);
                let mut bytes: Box<dyn ByteSource> = if source.info.local {
                    Box::new(LocalFile::open(std::path::Path::new(&file))?)
                } else {
                    Box::new(PluginFile::open(source.clone(), file.clone(), cancelled.clone())?)
                };
                let mut prefix = vec![0; bytes.len().min(xcmd_protocol::MAX_CONTAINER_PROBE_BYTES as u64) as usize];
                let count = bytes.read_at(0, &mut prefix)?;
                prefix.truncate(count);
                drop(bytes);
                let (_, mut command) = crate::containers::find(&name, &prefix, &cancelled)?;
                if source.info.local {
                    // (Searching only reads it: no snapshot.)
                    command.arg(&file);
                    PluginHost::spawn_cancellable(command, waker.clone(), &cancelled)
                } else {
                    let file = PluginFile::open(source, file, cancelled.clone())?;
                    PluginHost::spawn_with_ranges(command, file, cancelled, waker.clone())
                }
            }),
        }
    }

    /// Item `name` of side `side`'s tab was found inside an archive.
    fn found_in_archive(&self, side: usize, name: &str) -> bool {
        self.panel(side).results.as_ref().is_some_and(|r| r.archive_of(name).is_some())
    }

    /// What the command would act on in side `side`'s tab (the selection,
    /// or the item under the cursor) has items found inside archives, which
    /// can't be changed from search results: said, and true.
    fn refuse_archive_items(&mut self, side: usize) -> bool {
        let p = self.panel(side);
        let Some(r) = &p.results else { return false };
        if !p.targets().iter().any(|(n, _)| r.archive_of(n).is_some()) {
            return false;
        }
        self.toast("Items found inside archives can't be changed from search results; press Enter on one to open its archive");
        true
    }

    /// Enter on item `name`, found inside an archive: the tab opens the
    /// archive (as Enter on it does), at the item, with the cursor on it.
    fn open_in_archive(&mut self, idx: usize, name: &str) {
        let p = self.panel(idx);
        let Some(archive) = p.results.as_ref().and_then(|r| r.archive_of(name)).map(str::to_owned) else { return };
        let (root, sep) = (p.search_root().unwrap_or_default(), p.sep.clone());
        let file = path::join(&root, &archive, &sep);
        let Some(dir) = path::parent(&file, &sep) else { return };
        let archive_name = path::file_name(&file, &sep);
        // The item in the archive: the folders to it, and its name.
        let inner = name.strip_prefix(archive.as_str()).unwrap_or(name).trim_start_matches(sep.as_str());
        let mut folders: Vec<String> = inner.split(sep.as_str()).map(str::to_owned).collect();
        let item = folders.pop().unwrap_or_default();
        let uid = self.panel(idx).uid;
        self.navigate(idx, dir.clone(), Some(archive_name.clone()));
        self.open_container(idx, dir, archive_name.clone(), Some(archive_name));
        if self.mounting.contains_key(&uid) {
            self.mount_targets.insert(uid, (folders, item));
        }
    }

    /// Leaves search mode in side `side`'s tab: back to the folder searched,
    /// with the cursor on the folder (or file) the item under it is in.
    fn leave_search(&mut self, side: usize) {
        let p = self.panel(side);
        let Some(root) = p.search_root() else { return };
        let sep = p.sep.clone();
        let select = p.cursor_name().filter(|n| n != crate::panel::UP_NAME).and_then(|n| n.split(sep.as_str()).next().map(str::to_owned));
        self.navigate(side, root, select);
    }

    /// Shift+Enter: in search results, shows the folder the item under the
    /// cursor is in, with the cursor on it. Elsewhere, as Enter.
    fn reveal_item(&mut self, idx: usize) {
        let p = self.panel(idx);
        if p.results.is_none() {
            return self.open_at_cursor(idx);
        }
        let Some(Item::Row(r)) = p.item(p.cursor) else { return };
        if self.found_in_archive(idx, &r.entry.name) {
            let name = r.entry.name.clone();
            return self.open_in_archive(idx, &name);
        }
        let full = path::join(&p.listing.path, &r.entry.name, &p.sep);
        let name = path::file_name(&full, &p.sep);
        let Some(dir) = path::parent(&full, &p.sep) else { return };
        self.navigate(idx, dir, Some(name));
    }

    /// Adds up the sizes of folders `names` of the active panel's folder.
    /// `quiet`: nothing is said if the plugin can't (Space on a folder).
    fn calculate_sizes(&mut self, names: Vec<String>, quiet: bool) {
        self.calculate_sizes_on(self.active, names, quiet);
    }

    /// The same, in side `side`'s panel.
    fn calculate_sizes_on(&mut self, side: usize, names: Vec<String>, quiet: bool) {
        if self.panel(side).in_search() {
            if !quiet {
                self.toast("Folder sizes can't be added up in search results yet");
            }
            return;
        }
        let plugin = self.panel(side).plugin;
        if !self.hosts[plugin].as_ref().is_some_and(|h| h.info.supports(op::SIZE)) {
            if !quiet {
                self.toast("This file system can't calculate folder sizes");
            }
            return;
        }
        let p = self.panel(side);
        let (uid, dir) = (p.uid, p.listing.path.clone());
        if p.is_drives() {
            return; // the list of drives
        }
        // Not those already being added up.
        let busy: HashSet<String> = self
            .pending
            .values()
            .filter_map(|x| match x {
                Pending::Size { uid: u, dir: d, names } if *u == uid && *d == dir => Some(names),
                _ => None,
            })
            .flatten()
            .cloned()
            .collect();
        let names: Vec<String> = names.into_iter().filter(|n| !busy.contains(n)).collect();
        if names.is_empty() {
            if !quiet && busy.is_empty() {
                self.toast("No folders here");
            }
            return;
        }
        let plugin = p.plugin;
        let Some(host) = &self.hosts[plugin] else { return };
        let id = host.next_id();
        // Its folders' sizes too, for the folder size cache.
        let subfolders = host.info.supports(op::SIZE_SUBFOLDERS).then(SubSizes::default);
        if host.send(&Request::Size { id, path: dir.clone(), names: names.clone(), subfolders }).is_err() {
            return;
        }
        self.started.insert(id, Instant::now());
        for n in &names {
            self.set_folder_size(uid, &dir, n, FolderSize::pending());
        }
        self.pending.insert(id, Pending::Size { uid, dir, names });
        self.request_plugins.insert(id, plugin);
    }

    /// Alt+Shift+Enter: the selected folders, or else all of them.
    fn calculate_sizes_command(&mut self) {
        if self.compared(self.panel(self.active).uid) {
            return self.compare_contents(true);
        }
        let names = self.panel(self.active).folders_to_size();
        let n = names.len();
        self.calculate_sizes(names, false);
        if n > 0 {
            self.announce(format!("Calculating the size of {}", fmt::plural(n, "folder", "folders")));
        }
    }

    /// A size for folder `name` of `dir`: shown by the tab that asked and
    /// by every other tab showing that folder.
    fn set_folder_size(&mut self, uid: u64, dir: &str, name: &str, size: FolderSize) {
        let Some(plugin) = self.tab_by_uid(uid).map(|p| p.plugin) else { return };
        let complete = size.complete;
        let mut said = None;
        for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
            if p.plugin == plugin && p.listing.path == dir {
                if p.uid != uid && !complete {
                    continue; // others get only the result
                }
                p.listing.set_folder_size(name, size.clone());
                if complete && p.uid == uid && p.cursor_name().as_deref() == Some(name) {
                    said = Some(size.clone());
                }
            }
        }
        if let (Some(f), true) = (said, self.is_focused_tab(uid)) {
            let bytes = f.bytes.as_i64().unwrap_or(0).max(0) as u64;
            self.announce(format!("{name}, {}", fmt::size(bytes)));
        }
    }

    /// A `size` request ended: folders it didn't finish show no size.
    fn sizes_stopped(&mut self, uid: u64, dir: &str, names: &[String]) {
        let Some(p) = self.tab_by_uid(uid) else { return };
        if p.listing.path == dir {
            for n in names {
                p.listing.forget_unfinished_size(n);
            }
        }
    }

    fn plugin_supports(&self, op: &str) -> bool {
        let plugin = self.panel(self.active).plugin;
        self.hosts[plugin].as_ref().is_some_and(|h| h.info.supports(op))
            || (matches!(op, op::MKDIR | op::RENAME | op::DELETE | op::COPY | op::MOVE) && self.archive_root(plugin).is_some())
    }

    fn archive_root(&self, mut plugin: usize) -> Option<(usize, usize, String, String)> {
        loop {
            let provider = self.hosts.get(plugin)?.as_ref()?;
            if !provider.info.supports(op::CONTAINER_REWRITE) || provider.info.sep != "/" {
                return None;
            }
            let parent = self.mount_parents.get(plugin)?.as_ref()?;
            if self.mount_parents.get(parent.plugin)?.is_none() {
                let host = self.hosts.get(parent.plugin)?.as_ref()?;
                if (host.info.local && !host.info.supports(op::WRITE_COMPARE))
                    || (!host.info.local && (!host.info.supports(op::READ)
                        || (!host.info.supports(op::WRITE) && !host.info.supports(op::WRITE_COMPARE)))) {
                    return None;
                }
                let path = path::join(&parent.dir, &parent.name, &host.info.sep);
                return Some((plugin, parent.plugin, path, parent.revision.clone()?));
            }
            plugin = parent.plugin;
        }
    }

    fn start_archive_edit(&mut self, plugin: usize, edit: crate::container_writeback::Edit, name: Option<String>, items: Vec<(String, Option<String>)>, destination: Option<String>) -> std::io::Result<u64> {
        let (root_mount, root_plugin, path, revision) = self.archive_root(plugin)
            .ok_or_else(|| std::io::Error::other("Archive source does not support safe write-back"))?;
        if self.archive_edits.values().any(|(source, target, _)| *source == root_plugin && *target == path) {
            return Err(std::io::Error::other("An edit of this archive is already running"));
        }
        let root = self.hosts[root_plugin].as_ref().expect("checked archive source").clone();
        let mut current = plugin;
        let mut inner = None;
        let mut layers = Vec::new();
        let mut chain = Vec::new();
        let mut commands = Vec::new();
        loop {
            let host = self.hosts[current].as_ref().ok_or_else(|| std::io::Error::other("Archive provider is unavailable"))?.clone();
            layers.push((host.clone(), inner));
            chain.push((current, host));
            let parent = self.mount_parents[current].as_ref().expect("checked archive chain");
            commands.push(parent.command.as_ref().ok_or_else(|| std::io::Error::other("Container provider command is unavailable"))?.clone());
            if current == root_mount { break; }
            inner = Some(path::join(&parent.dir, &parent.name, "/").trim_start_matches('/').to_owned());
            current = parent.plugin;
        }
        let id = root.next_id();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let tx = self.archive_edit_tx.clone();
        let waker = self.waker.clone();
        let target_path = path.clone();
        let mounted = chain.iter().map(|(plugin, _)| *plugin).collect();
        thread::Builder::new().name("xcmd-archive-edit".into()).spawn(move || {
            let result = layers.into_iter()
                .map(|(host, inner)| Ok(crate::container_writeback::Layer { snapshot: host.snapshot(worker_cancelled.clone())?, host, inner }))
                .collect::<std::io::Result<Vec<_>>>()
                .map_err(|error| crate::container_writeback::Failure { error, may_have_changed: false })
                .and_then(|layers| crate::container_writeback::commit(layers, edit, root, &target_path, &revision, worker_cancelled.clone()))
                .and_then(|(outputs, revision, removals)| {
                    let mut hosts = Vec::with_capacity(outputs.len());
                    for (snapshot, command) in outputs.into_iter().zip(commands) {
                        let host = PluginHost::spawn_with_snapshot(command.command(), snapshot, waker.clone())
                            .map_err(|error| crate::container_writeback::Failure { error, may_have_changed: true })?;
                        hosts.push(host);
                    }
                    if let Some(removals) = removals {
                        removals.remove(&worker_cancelled)
                            .map_err(|error| {
                                crate::container_writeback::Failure {
                                    error: std::io::Error::other(format!("{error}; archive was written, but source removal may be partial")),
                                    may_have_changed: true,
                                }
                            })?;
                    }
                    Ok((hosts, revision))
                });
            if tx.send(ArchiveEditResult { id, root_mount, chain, name, items, destination, result }).is_ok() { waker(); }
        })?;
        self.archive_edits.insert(id, (root_plugin, path, mounted));
        self.archive_cancel.insert(id, cancelled);
        Ok(id)
    }

    fn finish_archive_edits(&mut self) {
        while let Ok(edit) = self.archive_edit_rx.try_recv() {
            self.archive_edits.remove(&edit.id);
            let cancelled = self.archive_cancel.remove(&edit.id).is_some_and(|flag| flag.load(Ordering::Acquire));
            // Writing an edited copy back (F4): it is told how it went.
            let edit_save = self.edit_saves.remove(&edit.id);
            // Adding a file to edit (Shift+F4): it opens once there.
            let new_file = self.new_files.remove(&edit.id);
            match edit.result {
                Ok((hosts, revision)) => {
                    if edit.chain.iter().any(|(plugin, old)| !self.hosts[*plugin].as_ref().is_some_and(|current| Arc::ptr_eq(current, old))) {
                        if let Some(parent) = self.mount_parents[edit.root_mount].as_mut() { parent.revision = None; }
                        self.handle_response(Response::Error { id: edit.id, code: None, message: "Archive was written, but its view changed; reopen it".into() });
                        if let Some(id) = edit_save {
                            let more = self.edits.archive_finished(id, Ok(Some("the archive's view changed; reopen it".into())));
                            self.apply_edit_outcomes(more);
                        }
                        if let Some(new) = new_file {
                            self.new_file_created(new, Some("it was added, but the archive's view changed; reopen it".into()));
                        }
                        continue;
                    }
                    let plugins: HashSet<usize> = edit.chain.iter().map(|(plugin, _)| *plugin).collect();
                    let obsolete: Vec<_> = self.pending.iter().filter_map(|(&id, pending)| {
                        let plugin = self.request_plugins.get(&id)?;
                        (plugins.contains(plugin) && matches!(pending, Pending::List(_) | Pending::Details(..) | Pending::Size { .. })).then_some((id, *plugin))
                    }).collect();
                    for (id, plugin) in obsolete {
                        if let Some(host) = &self.hosts[plugin] { host.cancel(id); }
                        self.pending.remove(&id);
                        self.started.remove(&id);
                    }
                    for ((plugin, _), host) in edit.chain.into_iter().zip(hosts) {
                        self.hosts[plugin] = Some(Arc::new(host));
                    }
                    if let Some(parent) = self.mount_parents[edit.root_mount].as_mut() { parent.revision = Some(revision); }
                    self.cache.retain(|(plugin, _)| !plugins.contains(plugin));
                    if let Some(parent) = self.mount_parents[edit.root_mount].as_ref() {
                        let (source, dir) = (parent.plugin, parent.dir.clone());
                        self.reread_folder(source, &dir);
                    }
                    let cross_move = self.ops.iter().any(|op| op.req == Some(edit.id) && op.cross_move_source.is_some());
                    if cross_move {
                        let tabs: Vec<_> = self.sides.iter().enumerate().flat_map(|(side, value)| {
                            value.tabs.iter().enumerate().filter(|(_, tab)| plugins.contains(&tab.plugin))
                                .map(move |(tab, panel)| (side, tab, panel.listing.path.clone(), panel.cursor_name()))
                        }).collect();
                        for (side, tab, path, cursor) in tabs { self.navigate_tab(side, tab, path, cursor); }
                        self.finish_cross_move_copy(edit.id, edit.destination, cancelled);
                        continue;
                    }
                    for (name, to) in edit.items {
                        self.handle_response(Response::Item { id: edit.id, name, to });
                    }
                    let tabs: Vec<_> = self.sides.iter().enumerate().flat_map(|(side, value)| {
                        value.tabs.iter().enumerate().filter(|(_, tab)| plugins.contains(&tab.plugin))
                            .map(move |(tab, panel)| (side, tab, panel.listing.path.clone(), panel.cursor_name()))
                    }).collect();
                    for (side, tab, path, cursor) in tabs { self.navigate_tab(side, tab, path, cursor); }
                    self.handle_response(Response::Done { id: edit.id, path: edit.destination, parent: None, name: edit.name });
                    if let Some(id) = edit_save {
                        let more = self.edits.archive_finished(id, Ok(None));
                        self.apply_edit_outcomes(more);
                    }
                    if let Some(new) = new_file {
                        self.new_file_created(new, None);
                    }
                }
                Err(failure) => {
                    if failure.may_have_changed {
                        if let Some(parent) = self.mount_parents[edit.root_mount].as_mut() { parent.revision = None; }
                    }
                    let message = if failure.may_have_changed {
                        format!("{}; the archive may have changed, reopen it before editing", failure.error)
                    } else { failure.error.to_string() };
                    let message = if self.ops.iter().any(|op| op.req == Some(edit.id) && op.cross_move_copied) {
                        format!("{message}; items were copied to the destination")
                    } else { message };
                    let code = (failure.error.kind() == std::io::ErrorKind::Interrupted && !failure.may_have_changed
                        && !self.ops.iter().any(|op| op.req == Some(edit.id) && op.cross_move_copied))
                        .then(|| code::CANCELLED.to_owned());
                    if let Some(id) = edit_save {
                        let more = self.edits.archive_finished(id, Err(message.clone()));
                        self.apply_edit_outcomes(more);
                    }
                    if let Some(new) = new_file {
                        // There already: edited as it is.
                        let exists = failure.error.kind() == std::io::ErrorKind::AlreadyExists && !failure.may_have_changed;
                        self.new_file_created(new, (!exists).then(|| message.clone()));
                    }
                    self.handle_response(Response::Error { id: edit.id, code, message });
                }
            }
        }
    }

    /// Side and position of the tab with this uid.
    fn tab_index(&self, uid: u64) -> Option<(usize, usize)> {
        self.sides.iter().enumerate().find_map(|(si, s)| s.tabs.iter().position(|t| t.uid == uid).map(|ti| (si, ti)))
    }

    /// F7: asks for the name of a new folder in the active panel's folder,
    /// in a dialog window of its own.
    fn start_new_folder(&mut self, ctx: &egui::Context) {
        // A plugin's list (SFTP's saved connections): F7 adds to it as the
        // drive menu's action does (New connection…), with its own form.
        let (a, plugin) = (self.active, self.panel(self.active).plugin);
        if self.panel(a).is_plugin_list() {
            if let Some(action) = self.root_actions.get(&plugin).and_then(|v| v.first()).map(|x| x.id.clone()) {
                return self.run_root_action(a, plugin, action, false, false, false);
            }
        }
        if !self.plugin_supports(op::MKDIR) {
            return self.toast("Folders can't be created here");
        }
        let (uid, dir) = (self.panel(self.active).uid, self.panel(self.active).listing.path.clone());
        if self.panel(self.active).is_drives() {
            return self.toast("Open a drive to create a folder on it");
        }
        // One dialog per folder: F7 again brings it back to the front.
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::NewFolder { uid: u, dir: d } if *u == uid && *d == dir)) {
            return;
        }
        let p = self.panel(self.active);
        // Like Total Commander: start from the name of the item under the
        // cursor (a file's without its extension), all selected, so typing
        // replaces it.
        let text = match p.item(p.cursor) {
            Some(Item::Row(r)) => split_ext(&r.entry.name, r.entry.is_dir()).0.to_owned(),
            _ => String::new(),
        };
        let prompt = Prompt::new(
            PromptText {
                title: format!("New folder in {}", p.tab_label()),
                context_label: "Create in",
                context: dir.clone(),
                context_is_dir: true,
                label: "Folder name",
                action: "Create",
                busy_action: "Creating…",
            },
            text,
        );
        self.open_prompt(ctx, PromptFor::NewFolder { uid, dir }, prompt);
    }

    /// Opens a dialog window, centered over the upper part of the main window.
    fn open_prompt(&mut self, ctx: &egui::Context, what: PromptFor, prompt: Prompt) {
        let Some((side, tab)) = what.uid().and_then(|uid| self.tab_index(uid)) else { return };
        let panel = &self.sides[side].tabs[tab];
        let (plugin, sep) = (panel.plugin, panel.sep.clone());
        self.open_prompt_for(ctx, what, plugin, sep, prompt);
    }

    /// Opens a dialog for plugin `plugin`, whose paths use `sep`.
    fn open_prompt_for(&mut self, ctx: &egui::Context, what: PromptFor, plugin: usize, sep: String, prompt: Prompt) {
        let win = self.new_window(ctx, prompt.title.clone());
        self.prompts.push(OpenPrompt { what, plugin, sep, prompt, req: None, win });
    }

    fn new_window(&mut self, ctx: &egui::Context, title: String) -> DialogWindow {
        self.next_prompt += 1;
        self.palette.close();
        self.status.close();
        DialogWindow::new(ctx, self.next_prompt, title)
    }

    /// Brings the dialog `is_it` finds to the front; false if there is none.
    fn focus_prompt(&mut self, ctx: &egui::Context, is_it: impl Fn(&PromptFor) -> bool) -> bool {
        match self.prompts.iter_mut().find(|o| is_it(&o.what)) {
            Some(o) => {
                o.win.focus(ctx);
                o.prompt.focus_field();
                true
            }
            None => false,
        }
    }

    /// Draws the open dialogs (each in its own window) and acts on what
    /// was done in them.
    fn show_prompts(&mut self, ctx: &egui::Context, theme: &Theme) {
        if self.prompts.is_empty() {
            return;
        }
        let mut done = Vec::new();
        for (k, o) in self.prompts.iter_mut().enumerate() {
            let uid = o.what.uid();
            let tab = self.sides.iter().flat_map(|s| s.tabs.iter()).find(|t| Some(t.uid) == uid);
            let sep = &o.sep;
            let rules = self.hosts[o.plugin].as_ref().map_or_else(|| NameRules::basic(sep), |h| h.info.names.clone());
            let what = &o.what;
            // For a column set's name: the plugin's sets, and the one copied.
            let (sets, copied) = match what {
                PromptFor::ColumnSet { key, from, .. } => {
                    let sets = self.settings.columns.get(key).cloned().unwrap_or_default();
                    let copied = sets.resolve(from.as_deref()).unwrap_or("Default").to_owned();
                    (sets, copied)
                }
                _ => (ColumnSets::default(), String::new()),
            };
            let check = |t: &str| match what {
                PromptFor::ColumnSet { rename: None, tab, .. } => sets.check_name(t, None).map(|_| {
                    let whose = if tab.is_some() { ", for this tab" } else { "" };
                    Some(format!("A copy of the “{copied}” column set{whose}"))
                }),
                PromptFor::ColumnSet { rename: Some(old), .. } => sets
                    .check_name(t, Some(old.as_str()))
                    .map(|_| Some("Every tab showing it keeps showing it".to_owned())),
                PromptFor::RemoveBookmarks { .. } | PromptFor::DeleteColumnSet { .. } | PromptFor::RestartToUpdate => Ok(None),
                PromptFor::NewFolder { .. } => rules.components(t, sep).map(|parts| folder_preview(&parts)),
                PromptFor::NewFile { dir, .. } => {
                    rules.check(t)?;
                    // As the tab shows the folder (the plugin checks too).
                    let shown = tab.filter(|t| t.listing.path == *dir).and_then(|tab| tab.listing.row_by_name(t));
                    match shown {
                        Some(row) if row.entry.is_dir() => Err(format!("“{t}” is a folder")),
                        Some(_) => Ok(Some(format!("“{t}” exists: it opens for editing"))),
                        None => Ok(Some("A new, empty file".to_owned())),
                    }
                }
                PromptFor::Rename { dir, old, .. } => {
                    rules.check(t)?;
                    if t == old {
                        return Ok(None); // Enter just closes the dialog
                    }
                    // Taken in the folder as the tab shows it (the plugin checks too).
                    let shown = tab.filter(|t| t.listing.path == *dir);
                    if shown.is_some_and(|tab| tab.listing.row_by_name(t).is_some()) {
                        return Err(format!("“{t}” already exists"));
                    }
                    Ok(rules.same_name(t, old).then(|| "Only the letter case changes".to_owned()))
                }
                PromptFor::Select { dir, .. } => {
                    let pattern = Pattern::parse(t).ok_or_else(|| "Type a pattern, such as *.txt".to_owned())?;
                    let (dirs, files) = tab.filter(|t| t.listing.path == *dir).map_or((0, 0), |t| t.matching_counts(&pattern));
                    Ok(Some(match (dirs, files) {
                        (0, 0) => "Matches nothing".to_owned(),
                        (d, 0) => format!("Matches {}", fmt::plural(d, "folder", "folders")),
                        (0, f) => format!("Matches {}", fmt::plural(f, "file", "files")),
                        (d, f) => format!(
                            "Matches {} and {} (end with / for folders only)",
                            fmt::plural(d, "folder", "folders"),
                            fmt::plural(f, "file", "files")
                        ),
                    }))
                }
            };
            let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
            let prompt = &mut o.prompt;
            let shown = o.win.show(ctx, &env, |ui, own_window| prompt.ui(ui, theme, own_window, check));
            // The window's own close button cancels.
            let outcome = if shown.close_requested { Some(PromptOutcome::Cancel) } else { shown.inner.flatten() };
            if let Some(outcome) = outcome {
                done.push((k, outcome));
            }
        }
        // Back to front, so indices stay valid while removing.
        for (k, outcome) in done.into_iter().rev() {
            match outcome {
                // A request already sent still finishes; its result shows in the panels.
                PromptOutcome::Cancel => {
                    self.prompts.remove(k);
                    self.announce("Cancelled");
                }
                PromptOutcome::Submit(_) if matches!(self.prompts[k].what, PromptFor::RestartToUpdate) => {
                    self.prompts.remove(k);
                    self.updater.restart_and_close(ctx);
                }
                PromptOutcome::Submit(text) => self.submit_prompt(k, text),
            }
        }
    }

    fn submit_prompt(&mut self, k: usize, text: String) {
        if let Some(OpenPrompt { what: PromptFor::DeleteColumnSet { key, name }, .. }) = self.prompts.get(k) {
            let (key, name) = (key.clone(), name.clone());
            self.prompts.remove(k);
            return self.delete_plugin_column_set(&key, &name);
        }
        if let Some(OpenPrompt { what: PromptFor::RemoveBookmarks { names }, .. }) = self.prompts.get(k) {
            let names = names.clone();
            self.prompts.remove(k);
            return self.remove_bookmarks(&names);
        }
        if let Some(OpenPrompt { what: PromptFor::ColumnSet { tab, key, rename, from }, .. }) = self.prompts.get(k) {
            let (tab, key, rename, from) = (*tab, key.clone(), rename.clone(), from.clone());
            self.prompts.remove(k);
            return self.name_plugin_column_set(tab, &key, rename, from, text);
        }
        if let Some(OpenPrompt { what: PromptFor::NewFile { uid, dir }, .. }) = self.prompts.get(k) {
            let (uid, dir) = (*uid, dir.clone());
            self.prompts.remove(k);
            return self.edit_new_file(uid, dir, text);
        }
        if let Some(OpenPrompt { what: PromptFor::Select { uid, dir, select }, .. }) = self.prompts.get(k) {
            let (uid, dir, select) = (*uid, dir.clone(), *select);
            self.prompts.remove(k);
            return self.select_pattern(uid, &dir, &text, select);
        }
        // Renaming to the current name: nothing to do.
        if matches!(self.prompts.get(k), Some(OpenPrompt { what: PromptFor::Rename { old, .. }, .. }) if *old == text) {
            self.prompts.remove(k);
            return;
        }
        let archive = self.prompts.get(k).and_then(|open| {
            self.mount_parents.get(open.plugin)?.as_ref()?;
            let relative = |dir: &str, name: &str| path::join(dir, name, "/").trim_start_matches('/').to_owned();
            match &open.what {
                PromptFor::NewFolder { uid, dir } => Some((
                    open.plugin,
                    crate::container_writeback::Edit::Mkdir(relative(dir, &text)),
                    text.split('/').next().unwrap_or(&text).to_owned(),
                    Pending::Mkdir { uid: *uid, dir: dir.clone(), typed: text.clone() },
                )),
                PromptFor::Rename { uid, dir, old } => Some((
                    open.plugin,
                    crate::container_writeback::Edit::Rename { from: relative(dir, old), to: relative(dir, &text) },
                    text.clone(),
                    Pending::Rename { uid: *uid, dir: dir.clone(), old: old.clone() },
                )),
                PromptFor::Select { .. } | PromptFor::NewFile { .. } | PromptFor::ColumnSet { .. }
                | PromptFor::RemoveBookmarks { .. } | PromptFor::DeleteColumnSet { .. } | PromptFor::RestartToUpdate => None,
            }
        });
        if let Some((plugin, edit, name, pending)) = archive {
            match self.start_archive_edit(plugin, edit, Some(name), Vec::new(), None) {
                Ok(id) => {
                    let open = &mut self.prompts[k];
                    open.prompt.busy = true;
                    open.req = Some(id);
                    self.pending.insert(id, pending);
                    self.request_plugins.insert(id, plugin);
                }
                Err(error) => self.prompts[k].prompt.refused(error.to_string()),
            }
            return;
        }
        let Some(open) = self.prompts.get_mut(k) else { return };
        let Some(host) = &self.hosts[open.plugin] else {
            open.prompt.refused("The plugin is not available".into());
            return;
        };
        match &open.what {
            // Handled above (without the plugin).
            PromptFor::Select { .. } | PromptFor::NewFile { .. } | PromptFor::ColumnSet { .. }
            | PromptFor::RemoveBookmarks { .. } | PromptFor::DeleteColumnSet { .. } | PromptFor::RestartToUpdate => {}
            PromptFor::Rename { uid, dir, old, .. } => {
                let id = host.next_id();
                match host.send(&Request::Rename { id, path: dir.clone(), name: old.clone(), to: text }) {
                    Ok(()) => {
                        open.prompt.busy = true;
                        open.req = Some(id);
                        self.pending.insert(id, Pending::Rename { uid: *uid, dir: dir.clone(), old: old.clone() });
                        self.request_plugins.insert(id, open.plugin);
                    }
                    Err(e) => open.prompt.refused(format!("The plugin is not responding: {e}")),
                }
            }
            PromptFor::NewFolder { uid, dir } => {
                let id = host.next_id();
                match host.send(&Request::Mkdir { id, path: dir.clone(), name: text.clone() }) {
                    Ok(()) => {
                        open.prompt.busy = true;
                        open.req = Some(id);
                        self.pending.insert(id, Pending::Mkdir { uid: *uid, dir: dir.clone(), typed: text });
                        self.request_plugins.insert(id, open.plugin);
                    }
                    Err(e) => open.prompt.refused(format!("The plugin is not responding: {e}")),
                }
            }
        }
    }

    /// The dialog that sent request `req`, if it is still open.
    fn prompt_of(&self, req: u64) -> Option<usize> {
        self.prompts.iter().position(|o| o.req == Some(req))
    }

    /// F2: asks for a new name for the item under the cursor, in
    /// a dialog window of its own.
    fn start_rename(&mut self, ctx: &egui::Context) {
        if self.refuse_archive_items(self.active) {
            return;
        }
        if !self.plugin_supports(op::RENAME) {
            return self.toast("Items can't be renamed here");
        }
        let p = self.panel(self.active);
        if p.is_drives() {
            return self.toast("Drives can't be renamed");
        }
        let (old, is_dir) = match p.item(p.cursor) {
            Some(Item::Row(r)) => (r.entry.name.clone(), r.entry.is_dir()),
            Some(Item::Up) => return self.toast("The parent folder can't be renamed from here"),
            None => return self.toast("Select an item to rename it"),
        };
        let (uid, mut dir, full) = (p.uid, p.listing.path.clone(), path::join(&p.listing.path, &old, &p.sep));
        // An item found by Find files is renamed in its own folder.
        let mut old = old;
        if p.results.is_some() {
            if let Some(i) = old.rfind(p.sep.as_str()) {
                dir = path::join(&dir, &old[..i], &p.sep);
                old = old[i + p.sep.len()..].to_owned();
            }
        }
        // One dialog per item: F2 again brings it back to the front.
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::Rename { uid: u, dir: d, old: o } if *u == uid && *d == dir && *o == old)) {
            return;
        }
        let prompt = Prompt::new(
            PromptText {
                title: format!("Rename {old}"),
                context_label: if is_dir { "Rename folder" } else { "Rename file" },
                context: full,
                context_is_dir: is_dir,
                label: "New name",
                action: "Rename",
                busy_action: "Renaming…",
            },
            old.clone(),
        )
        .for_item_name(is_dir);
        self.open_prompt(ctx, PromptFor::Rename { uid, dir, old }, prompt);
    }

    /// Applies an operation's result to every tab showing folder `dir` (of
    /// `plugin`): rows `remove` go, `items` are added or
    /// updated. A cached copy of the folder is dropped.
    fn update_folder(&mut self, plugin: usize, dir: &str, remove: &[&str], items: Vec<Entry>) {
        for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
            if p.plugin != plugin {
                continue;
            }
            // Search results show the items of the folders below theirs,
            // named with their folder.
            if let Some(sub) = p.results.as_ref().map(|r| r.rel(dir)) {
                let Some(sub) = sub else { continue };
                let sep = p.sep.clone();
                let remove: Vec<String> = remove.iter().map(|n| path::join(&sub, n, &sep)).collect();
                p.listing.remove_rows(&remove.iter().map(String::as_str).collect::<Vec<_>>());
                let items = items.iter().cloned().map(|mut e| {
                    e.name = path::join(&sub, &e.name, &sep);
                    e
                });
                p.listing.apply_items(items.collect());
                p.refresh();
                continue;
            }
            if p.listing.path == dir {
                p.listing.remove_rows(remove);
                p.listing.apply_items(items.clone());
                // Keeps the cursor on its item, or in place if that one went.
                p.refresh();
            }
        }
        self.cache.remove(&(plugin, dir.to_owned()));
    }

    /// Puts the cursor of tab `uid` on `name` after an operation in `dir`.
    /// If the folder is still being read (the read could predate the
    /// change), or the item is not there, it is read again.
    fn select_after_op(&mut self, uid: u64, dir: &str, name: &str) {
        let Some((side, tab)) = self.tab_index(uid) else { return };
        let p = &mut self.sides[side].tabs[tab];
        // Search results: on the item, if it is among them (never read again).
        if let Some(sub) = p.results.as_ref().map(|r| r.rel(dir)) {
            if let Some(sub) = sub {
                let name = path::join(&sub, name, &p.sep);
                if p.listing.row_by_name(&name).is_some() {
                    p.pending_select = Some(name);
                    p.refresh();
                }
            }
            return;
        }
        if p.listing.path != dir {
            return; // the user went elsewhere meanwhile
        }
        if p.listing.is_loading() || p.listing.row_by_name(name).is_none() {
            self.navigate_tab(side, tab, dir.to_owned(), Some(name.to_owned()));
        } else {
            p.pending_select = Some(name.to_owned());
            p.refresh();
        }
    }

    fn mkdir_done(&mut self, req: u64, uid: u64, dir: &str, name: Option<String>) {
        if self.compare_folder_created(req, None) || self.group_folder_made(req, None) {
            return;
        }
        if let Some(k) = self.prompt_of(req) {
            self.prompts.remove(k);
        }
        match name {
            Some(name) => {
                self.select_after_op(uid, dir, &name);
                self.toast(format!("Created folder “{name}” in {dir}"));
            }
            None => self.toast("Folder created"),
        }
    }

    fn mkdir_failed(&mut self, req: u64, uid: u64, dir: &str, typed: &str, code: Option<String>, message: String) {
        if self.compare_folder_created(req, Some((code.clone(), message.clone())))
            || self.group_folder_made(req, Some((code.clone(), message.clone())))
        {
            return;
        }
        // The folder is already there: go to it, as if it had been created.
        if code.as_deref() == Some(code::EXISTS) {
            let sep = self.prompt_of(req).map(|k| self.prompts[k].sep.clone())
                .or_else(|| self.tab_index(uid).map(|(s, t)| self.sides[s].tabs[t].sep.clone()))
                .unwrap_or_default();
            let rules = self.request_plugins.get(&req).and_then(|&p| self.hosts[p].as_ref())
                .map_or_else(|| NameRules::basic(&sep), |h| h.info.names.clone());
            let parts = rules.components(typed, &sep).unwrap_or_default();
            let existing_dir = self.tab_index(uid).is_some_and(|(s, t)| {
                parts.len() == 1 && self.sides[s].tabs[t].listing.row_by_name(parts[0]).is_some_and(|r| r.entry.is_dir())
            });
            if existing_dir {
                let name = parts[0].to_owned();
                if let Some(k) = self.prompt_of(req) {
                    self.prompts.remove(k);
                }
                self.select_after_op(uid, dir, &name);
                return self.toast(message);
            }
        }
        match self.prompt_of(req) {
            // Shown in the dialog, which stays open to correct the name.
            Some(k) => {
                let o = &mut self.prompts[k];
                o.req = None;
                o.prompt.refused(message);
                self.focus_viewport = Some(o.win.viewport);
            }
            None => self.toast(message),
        }
    }

    fn rename_done(&mut self, req: u64, uid: u64, dir: &str, old: &str, name: Option<String>) {
        let Some(&plugin) = self.request_plugins.get(&req) else { return };
        let sep = self.hosts[plugin].as_ref().map(|h| h.info.sep.clone()).unwrap_or_default();
        if let Some(k) = self.prompt_of(req) {
            self.prompts.remove(k);
        }
        let new = name.unwrap_or_default();
        if !new.is_empty() && new != old {
            self.update_folder(plugin, dir, &[old], Vec::new()); // in case no item was sent
        }
        // A renamed folder's contents (and its subfolders') are cached under
        // the old path.
        let old_path = path::join(dir, old, &sep);
        let below = path::join(&old_path, "", &sep);
        self.cache.retain(|(pl, k)| *pl != plugin || (k != &old_path && !k.starts_with(&below)));
        if new.is_empty() {
            return self.toast("Renamed");
        }
        self.select_after_op(uid, dir, &new);
        self.toast(format!("Renamed “{old}” to “{new}”"));
    }

    fn rename_failed(&mut self, req: u64, uid: u64, dir: &str, code: Option<String>, message: String) {
        let gone = code.as_deref() == Some(code::NOT_FOUND);
        match self.prompt_of(req) {
            // The item is gone: nothing left to rename.
            Some(k) if gone => {
                self.prompts.remove(k);
                self.toast(message);
            }
            // Shown in the dialog, which stays open to correct the name.
            Some(k) => {
                let o = &mut self.prompts[k];
                o.req = None;
                o.prompt.refused(message);
                self.focus_viewport = Some(o.win.viewport);
            }
            None => self.toast(message),
        }
        if gone {
            if let Some((side, tab)) = self.tab_index(uid) {
                if self.sides[side].tabs[tab].listing.path == dir {
                    self.navigate_tab(side, tab, dir.to_owned(), None);
                }
            }
        }
    }

    /// `+` / `-`: asks for a pattern, then selects (or deselects) the items
    /// of the active panel that match.
    fn start_select(&mut self, ctx: &egui::Context, select: bool) {
        let p = self.panel(self.active);
        let (uid, dir, label, place) = (p.uid, p.listing.path.clone(), p.tab_label(), p.display_path());
        if self.focus_prompt(ctx, |w| matches!(w, PromptFor::Select { uid: u, .. } if *u == uid)) {
            return;
        }
        let verb = if select { "Select" } else { "Deselect" };
        let prompt = Prompt::new(
            PromptText {
                title: format!("{verb} in {label}"),
                context_label: if select { "Select in" } else { "Deselect in" },
                context: place,
                context_is_dir: true,
                label: "Pattern (several: separate with ;)",
                action: verb,
                busy_action: verb,
            },
            self.last_pattern.clone(),
        );
        self.open_prompt(ctx, PromptFor::Select { uid, dir, select }, prompt);
    }

    fn select_pattern(&mut self, uid: u64, dir: &str, text: &str, select: bool) {
        let Some(pattern) = Pattern::parse(text) else { return };
        self.last_pattern = text.trim().to_owned();
        let Some((s, t)) = self.tab_index(uid) else { return };
        let p = &mut self.sides[s].tabs[t];
        if p.listing.path != dir {
            return self.toast("That panel shows another folder now");
        }
        let names = p.matching(&pattern);
        let n = names.len();
        for name in names {
            if select {
                p.selected.insert(name);
            } else {
                p.selected.remove(&name);
            }
        }
        let total = p.selected.len();
        let verb = if select { "Selected" } else { "Deselected" };
        let msg = match (select, total) {
            (true, t) if t == n => format!("{verb} {}", fmt::plural(n, "item", "items")),
            (_, 0) => format!("{verb} {}; nothing is selected", fmt::plural(n, "item", "items")),
            _ => format!("{verb} {}; {total} selected in all", fmt::plural(n, "item", "items")),
        };
        self.toast(msg);
    }

    /// F8 / Delete (to the trash, if the plugin has one), Shift+F8 /
    /// Shift+Delete (permanently): asks in a dialog window, which then
    /// shows the progress.
    fn start_delete(&mut self, ctx: &egui::Context, permanently: bool) {
        if self.refuse_archive_items(self.active) {
            return;
        }
        if !self.plugin_supports(op::DELETE) {
            return self.toast("Items can't be deleted here");
        }
        let trash = !permanently && self.plugin_supports(op::TRASH);
        let p = self.panel(self.active);
        if p.is_drives() {
            return self.toast("Drives can't be deleted");
        }
        // The selection, or else the item under the cursor.
        let targets = p.targets();
        if targets.is_empty() {
            return self.toast("Select an item to delete it");
        }
        let (uid, dir, plugin, sep) = (p.uid, p.listing.path.clone(), p.plugin, p.sep.clone());
        let names: Vec<String> = targets.iter().map(|(n, _)| n.clone()).collect();
        // One dialog per set of items: again brings it back to the front.
        if let Some(o) = self.ops.iter().find(|o| o.plugin == plugin && o.dir == dir && o.names == names && !o.dlg.op.is_transfer()) {
            return o.win.focus(ctx);
        }
        // A plugin's top level (SFTP's saved connections): what goes are
        // entries of its list, named after it ("SFTP"), not folders.
        let entries = p.is_plugin_list().then(|| p.display_path());
        let (title, dlg) = if let [(name, is_dir)] = &targets[..] {
            let title = match &entries {
                Some(_) => format!("Remove {name}"),
                None if trash => format!("Move {name} to the {TRASH}"),
                None => format!("Delete {name}"),
            };
            let shown = if entries.is_some() { name.clone() } else { path::join(&dir, name, &p.sep) };
            (title, OpDialog::new(Op::Delete { trash }, shown, *is_dir, None))
        } else {
            let n = targets.len();
            let title = match &entries {
                Some(_) => format!("Remove {n} items"),
                None if trash => format!("Move {n} items to the {TRASH}"),
                None => format!("Delete {n} items"),
            };
            let shown = entries.clone().unwrap_or_else(|| dir.clone());
            (title, OpDialog::new(Op::Delete { trash }, shown, true, Some(Several::new(&targets))))
        };
        let dlg = match entries {
            Some(of) => dlg.removing_entries(of),
            None => dlg,
        };
        let win = self.new_window(ctx, title);
        let folders: Vec<String> = targets.iter().filter(|(_, d)| *d).map(|(n, _)| n.clone()).collect();
        let groups = op_groups(&dir, &names, &folders, &sep);
        self.ops.push(OpenOp { uid, plugin, destination_plugin: plugin, cross_cancel: None, cross_move_source: None, cross_move_copied: false, sep, dir, names, folders, dlg, win, req: None, started: Instant::now(), arrived: Vec::new(), groups, group: 0, whole: None, group_folder: None });
    }

    /// F5 (Copy), F6 (Move): the selection, or else the item under the
    /// cursor, to the other panel's folder; with Shift (`here`) to its own
    /// folder. A dialog asks first: the destination can be changed, and a
    /// single item renamed on the way.
    fn start_transfer(&mut self, ctx: &egui::Context, which: Op, here: bool) {
        if self.refuse_archive_items(self.active) {
            return;
        }
        let (verb, past) = (which.verb(), which.past());
        let name_op = if which == Op::Move { op::MOVE } else { op::COPY };
        let p = self.panel(self.active);
        if p.is_drives() {
            return self.toast(format!("Drives can't be {past}; open one to {} what is on it", verb.to_lowercase()));
        }
        let targets = p.targets();
        if targets.is_empty() {
            return self.toast(format!("Select an item to {} it", verb.to_lowercase()));
        }
        let (uid, dir, sep) = (p.uid, p.listing.path.clone(), p.sep.clone());
        // To the other panel's folder (if it shows one of the same plugin).
        let other = self.panel(1 - self.active);
        let destination_plugin = if here { p.plugin } else { other.plugin };
        if destination_plugin != p.plugin {
            let archive_source = self.archive_root(p.plugin).is_some();
            let conditional_source = self.hosts[p.plugin].as_ref()
                .is_some_and(|host| host.info.local || host.info.supports(op::REMOVE_IF_REVISION));
            if which != Op::Copy && !archive_source && !conditional_source {
                return self.toast("Moving between plugins is not supported");
            }
            let source = self.hosts[p.plugin].as_ref();
            let destination = self.hosts[destination_plugin].as_ref();
            if !source.is_some_and(|h| h.info.local || h.info.supports(op::READ))
                || !(destination.is_some_and(|h| h.info.local || h.info.supports(op::WRITE))
                    || self.archive_root(destination_plugin).is_some()) {
                return self.toast("These plugins cannot transfer files");
            }
            if targets.iter().any(|(_, directory)| *directory)
                && !(destination.is_some_and(|h| h.info.local || h.info.supports(op::MKDIR))
                    || self.archive_root(destination_plugin).is_some()) {
                return self.toast("The destination cannot create folders");
            }
        } else if !self.plugin_supports(name_op) {
            return self.toast(format!("Items can't be {past} here"));
        }
        let to = if here {
            dir.clone()
        } else if !other.listing.path.is_empty() {
            other.listing.path.clone()
        } else {
            String::new()
        };
        self.open_transfer(ctx, which, uid, dir, &sep, targets, to, destination_plugin);
    }

    /// Items dragged from a panel left the window: the drag goes on in the
    /// system (Windows, macOS), so they can be dropped into Explorer,
    /// Finder or any other program that takes files. Returns true if it did
    /// (the drag is over for egui then). The folder they came from is read
    /// again afterwards, in case they were moved: on Windows when this
    /// returns, on macOS when the system says the drag ended.
    fn drag_out(&mut self, ctx: &egui::Context, d: &DragItems) -> bool {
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
    fn dragged_out_ended(&mut self, plugin: usize, dir: &str, count: usize, outcome: crate::os_drag::Outcome) {
        self.reread_folder(plugin, dir);
        if outcome == crate::os_drag::Outcome::Moved {
            self.toast(format!("Moved {}", fmt::plural(count, "item", "items")));
        }
    }

    /// Files dragged in from another program (Explorer…): the panel under
    /// the mouse pointer is marked while they are over it, and a drop opens
    /// the Copy dialog into its folder.
    fn external_drops(&mut self, ctx: &egui::Context) {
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
    fn side_under_pointer(&self, ctx: &egui::Context) -> usize {
        let ppp = ctx.pixels_per_point();
        let pos = crate::owner::cursor_pos(self.main_window)
            .map(|(x, y)| egui::pos2(x / ppp, y / ppp))
            .or_else(|| ctx.input(|i| i.pointer.latest_pos()));
        pos.and_then(|p| (0..2).find(|&s| self.panel(s).last_rect.contains(p))).unwrap_or(self.active)
    }

    /// Files from another program were dropped onto side `side`: copy them
    /// into its folder (one dialog per folder they come from).
    fn drop_files(&mut self, ctx: &egui::Context, side: usize, paths: Vec<std::path::PathBuf>) {
        self.transfer_paths(ctx, side, paths, Op::Copy, false);
    }

    /// Copies (or moves) files of this computer, given by their full paths,
    /// into the folder of `side`: their dialog opens, or with `start` they
    /// start at once (a paste, as in Explorer), showing their progress.
    fn transfer_paths(&mut self, ctx: &egui::Context, side: usize, paths: Vec<std::path::PathBuf>, which: Op, start: bool) {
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
    fn copy_to_clipboard(&mut self, cut: bool) {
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
    fn paste(&mut self, ctx: &egui::Context, asked: bool) {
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
    fn reread_folder(&mut self, plugin: usize, dir: &str) {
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
    fn drop_items(&mut self, ctx: &egui::Context, side: usize, dst: String, items: Arc<DragItems>) {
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

    /// Opens the Copy or Move dialog for `targets` of folder `dir` (in tab
    /// `uid`), with `to` as the destination; or brings back the one already
    /// open for them.
    #[allow(clippy::too_many_arguments)]
    fn open_transfer(
        &mut self,
        ctx: &egui::Context,
        which: Op,
        uid: u64,
        dir: String,
        sep: &str,
        targets: Vec<(String, bool)>,
        to: String,
        destination_plugin: usize,
    ) {
        let verb = which.verb();
        let Some((side, tab)) = self.tab_index(uid) else { return };
        let plugin = self.sides[side].tabs[tab].plugin;
        // Search results: a file in a selected folder goes with the folder.
        let found = self.sides[side].tabs[tab].results.is_some();
        let targets = if found { pack::outermost(targets, sep) } else { targets };
        let names: Vec<String> = targets.iter().map(|(n, _)| n.clone()).collect();
        if let Some(o) = self.ops.iter_mut().find(|o| o.plugin == plugin && o.destination_plugin == destination_plugin && o.dir == dir && o.names == names && o.dlg.op == which) {
            // Not started yet: to the new destination.
            if let (Stage::Confirm, Some(d)) = (&o.dlg.stage, &mut o.dlg.dest) {
                d.dir = to;
                d.error = None;
            }
            return o.win.focus(ctx);
        }
        let (title, dlg) = if let [(name, is_dir)] = &targets[..] {
            // An item found by Find files keeps its own name, not its path.
            let dlg = OpDialog::new(which, path::join(&dir, name, sep), *is_dir, None)
                .with_destination(Destination::new(to, Some(path::file_name(name, sep)), *is_dir));
            (format!("{verb} {name}"), dlg)
        } else {
            let dlg = OpDialog::new(which, dir.clone(), true, Some(Several::new(&targets)))
                .with_destination(Destination::new(to, None, true));
            (format!("{verb} {} items", targets.len()), dlg)
        };
        // Their folders are offered only if some are in folders below the
        // searched one (otherwise every item goes to the same place either way).
        let dlg = if found && pack::below_searched(&targets, sep) { dlg.found(self.transfer_keep_folders, pack::clashes(&targets, sep)) } else { dlg };
        let win = self.new_window(ctx, title).with_width(TRANSFER_WIDTH);
        let folders: Vec<String> = targets.iter().filter(|(_, d)| *d).map(|(n, _)| n.clone()).collect();
        let groups = op_groups(&dir, &names, &folders, sep);
        self.ops.push(OpenOp { uid, plugin, destination_plugin, cross_cancel: None, cross_move_source: None, cross_move_copied: false, sep: sep.to_owned(), dir, names, folders, dlg, win, req: None, started: Instant::now(), arrived: Vec::new(), groups, group: 0, whole: None, group_folder: None });
    }

    /// Draws the Delete dialogs and acts on what was done in them.
    fn show_ops(&mut self, ctx: &egui::Context, theme: &Theme) {
        self.receive_pack_formats();
        if self.ops.is_empty() {
            return;
        }
        let mut actions = Vec::new();
        let editable_archives: Vec<bool> = (0..self.mount_parents.len())
            .map(|plugin| self.mount_parents[plugin].is_some() && self.archive_root(plugin).is_some())
            .collect();
        for (k, o) in self.ops.iter_mut().enumerate() {
            let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
            let sep = &o.sep;
            let destination = self.hosts[o.destination_plugin].as_ref();
            let rules = destination.map_or_else(|| NameRules::basic(sep), |h| h.info.names.clone());
            let empty_root = destination.is_some_and(|h| !h.info.local && h.info.home.is_empty());
            let (op, dir, names, folders) = (o.dlg.op, &o.dir, &o.names, &o.folders);
            let cross = o.destination_plugin != o.plugin;
            let archive = editable_archives[o.plugin];
            let (pack_extensions, pack_one_file, pack_clash) = o.dlg.pack.as_ref().map_or((None, false, None), |p| {
                ((!p.loading()).then(|| p.extensions()), p.single_file(), p.clash())
            });
            let transfer_clash = o.dlg.clash();
            let extract_preview = o.dlg.extract.as_ref().map(|e| e.preview());
            let check = |to: &str, name: Option<&str>| {
                if op == Op::Extract {
                    if to.trim().is_empty() && !empty_root {
                        return Err("Type the folder to extract to".to_owned());
                    }
                    return Ok(extract_preview.clone());
                }
                if op == Op::Pack {
                    let preview = pack::check(&rules, empty_root, to, name, pack_extensions.as_deref(), pack_one_file)?;
                    return pack_clash.clone().map_or(Ok(preview), Err);
                }
                if let Some(clash) = &transfer_clash {
                    return Err(clash.clone());
                }
                if cross {
                    if to.trim().is_empty() && !empty_root {
                        return Err("Type the destination folder".to_owned());
                    }
                    if let Some(name) = name {
                        rules.check(name)?;
                    } else {
                        // (Search results are named by their paths.)
                        for name in names {
                            rules.check(&path::file_name(name, sep))?;
                        }
                    }
                    Ok(None)
                } else if archive && op.is_transfer() {
                    if to.trim().is_empty() {
                        return Err("Type the destination folder".to_owned());
                    }
                    let dest = crate::container_writeback::normalize(to.trim(), dir).map_err(|error| error.to_string())?;
                    if let Some(name) = name { rules.check(name)?; }
                    if dest == *dir && name.is_none_or(|name| names.len() != 1 || name == names[0]) {
                        return Err("Choose a different destination or name".to_owned());
                    }
                    Ok(None)
                } else {
                    transfer_check(op, &rules, sep, dir, names, folders, to, name, empty_root)
                }
            };
            let dlg = &mut o.dlg;
            let shown = o.win.show(ctx, &env, |ui, own_window| dlg.ui(ui, theme, own_window, check));
            let action = if shown.close_requested {
                // The window's close button: cancel, or stop what runs.
                Some(match o.dlg.stage {
                    Stage::Confirm | Stage::Failed(_) => OpAction::Close,
                    _ => OpAction::Stop,
                })
            } else {
                shown.inner.flatten()
            };
            if let Some(a) = action {
                actions.push((k, a));
            }
        }
        for (k, action) in actions.into_iter().rev() {
            self.op_action(k, action);
        }
    }

    fn op_action(&mut self, k: usize, action: OpAction) {
        // Pack works on all its items at once, in a worker of its own.
        if self.ops[k].dlg.op == Op::Pack && matches!(action, OpAction::Start) {
            return self.start_pack_op(k);
        }
        // So does Extract.
        if self.ops[k].dlg.op == Op::Extract && matches!(action, OpAction::Start) {
            return self.start_extract_op(k);
        }
        // Into a folder compare mode showed as missing: created first.
        if matches!(action, OpAction::Start) && self.compare_create_first(k) {
            return;
        }
        // Stopped while a group's folder is made: ends there (its answer
        // is let go).
        if let (OpAction::Stop, Some((_, Some(req)))) = (&action, self.ops[k].group_folder) {
            self.pending.remove(&req);
            let o = &mut self.ops[k];
            o.group_folder = None;
            o.req = Some(req);
            let (uid, dir) = (o.uid, o.dir.clone());
            return self.op_finished(req, uid, &dir, None, Some((Some(code::CANCELLED.to_owned()), "Stopped".to_owned())));
        }
        let start = matches!(action, OpAction::Start);
        if start && self.ops[k].group == 0 && self.ops[k].group_folder.is_none() {
            if let Some(clash) = self.ops[k].dlg.clash() {
                return self.ops[k].dlg.refused(clash);
            }
            if let Some(keep) = self.ops[k].dlg.keep_folders {
                self.transfer_keep_folders = keep;
            }
        }
        // Search results keeping their folders: the group's folder at the
        // destination first.
        if start && self.make_group_folder(k) {
            return;
        }
        // Starting: the request is for the current group's items.
        if start {
            let o = &self.ops[k];
            let into = o.keeps_folders().then(|| match &self.hosts[o.destination_plugin] {
                Some(host) if self.mount_parents[o.destination_plugin].is_none() => host.info.sep.clone(),
                _ => "/".to_owned(),
            });
            self.ops[k].enter_group(into.as_deref());
        }
        let n = self.ops.len();
        self.op_action_inner(k, action);
        if start && self.ops.len() == n {
            self.ops[k].leave_group();
        }
    }

    /// Search results keeping their folders, the current group's not made
    /// yet at a plugin's destination: asks for it (with the levels above),
    /// and true; the group starts once it is there (see
    /// `group_folder_made`). In an archive it is made by the edit itself.
    fn make_group_folder(&mut self, k: usize) -> bool {
        let o = &self.ops[k];
        if !o.keeps_folders() || self.mount_parents[o.destination_plugin].is_some() || o.group_folder == Some((o.group, None)) {
            return false;
        }
        let (Some(dest), Some(host)) = (&o.dlg.dest, self.hosts[o.destination_plugin].clone()) else { return false };
        let name = o.sub().split(o.sep.as_str()).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(host.info.sep.as_str());
        let (base, uid, plugin) = (dest.dir.trim().to_owned(), o.uid, o.destination_plugin);
        let id = host.next_id();
        if let Err(error) = host.send(&Request::Mkdir { id, path: base.clone(), name: name.clone() }) {
            self.ops[k].dlg.stage = Stage::Failed(format!("The plugin is not responding: {error}"));
            return true;
        }
        self.pending.insert(id, Pending::Mkdir { uid, dir: base, typed: name.clone() });
        self.request_plugins.insert(id, plugin);
        let o = &mut self.ops[k];
        o.group_folder = Some((o.group, Some(id)));
        o.dlg.stage = Stage::Running;
        o.dlg.current = Some(format!("Creating {name}"));
        true
    }

    /// The folder `make_group_folder` asked for was made (`error` None, or
    /// it was there already), or not. True if the request was that one: the
    /// group starts, or the operation ends with why.
    fn group_folder_made(&mut self, req: u64, error: Option<(Option<String>, String)>) -> bool {
        let Some(k) = self.ops.iter().position(|o| o.group_folder.is_some_and(|(_, asked)| asked == Some(req))) else { return false };
        let o = &mut self.ops[k];
        o.dlg.current = None;
        if let Some((code_, message)) = error.filter(|(code_, _)| code_.as_deref() != Some(code::EXISTS)) {
            o.group_folder = None;
            // Ends as a failed request would (earlier groups may be done).
            o.req = Some(req);
            let (uid, dir) = (o.uid, o.dir.clone());
            self.op_finished(req, uid, &dir, None, Some((code_, format!("The folder could not be created: {message}"))));
            return true;
        }
        o.group_folder = Some((o.group, None));
        self.op_action(k, OpAction::Start);
        true
    }

    fn op_action_inner(&mut self, k: usize, action: OpAction) {
        if matches!(action, OpAction::Close) {
            self.ops.remove(k);
            return;
        }
        if matches!(action, OpAction::Stop) {
            if let Some(flag) = self.ops[k].req.and_then(|id| self.archive_cancel.get(&id)) {
                flag.store(true, Ordering::Release);
                self.ops[k].dlg.stage = Stage::Stopping;
                return;
            }
        }
        if matches!(action, OpAction::Start)
            && self.ops[k].plugin != self.ops[k].destination_plugin
            && self.mount_parents[self.ops[k].destination_plugin].is_some()
        {
            let o = &self.ops[k];
            let source_plugin = o.plugin;
            let destination_plugin = o.destination_plugin;
            let moving = o.dlg.op == Op::Move;
            let move_source = self.hosts[source_plugin].clone();
            let uid = o.uid;
            let dir = o.dir.clone();
            let keep_folders = o.keeps_folders();
            let prepared = (|| {
                let source = self.hosts[source_plugin].clone().ok_or_else(|| std::io::Error::other("Source plugin is unavailable"))?;
                let destination = o.dlg.dest.as_ref().ok_or_else(|| std::io::Error::other("Missing archive destination"))?;
                if !destination.dir.trim().starts_with('/') {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "Destination folder must be an absolute archive path"));
                }
                let dst = crate::container_writeback::normalize(destination.dir.trim(), "/")?;
                let mut files = Vec::new();
                let mut items = Vec::new();
                for name in &o.names {
                    let target = destination.name.as_ref().unwrap_or(name);
                    files.push((path::join(&dir, name, &source.info.sep), path::join(&dst, target, "/").trim_start_matches('/').to_owned(), o.folders.contains(name)));
                    items.push((name.clone(), Some(target.clone())));
                }
                Ok((crate::container_writeback::Edit::Import {
                    source,
                    items: files,
                    moving: moving && self.mount_parents[source_plugin].is_none(),
                    folder: keep_folders.then(|| dst.trim_matches('/').to_owned()),
                }, items, dst))
            })();
            let result = prepared.and_then(|(edit, items, dst)| self.start_archive_edit(destination_plugin, edit, None, items, Some(dst)));
            match result {
                Ok(id) => {
                    let o = &mut self.ops[k];
                    o.cross_move_source = if moving && self.mount_parents[source_plugin].is_some() { move_source } else { None };
                    o.cross_move_copied = false;
                    o.req = Some(id);
                    o.started = Instant::now();
                    o.arrived.clear();
                    o.dlg.stage = Stage::Running;
                    self.pending.insert(id, Pending::Op { uid, dir });
                    self.request_plugins.insert(id, source_plugin);
                }
                Err(error) => self.ops[k].dlg.refused(error.to_string()),
            }
            return;
        }
        if matches!(action, OpAction::Start) && self.mount_parents[self.ops[k].plugin].is_some()
            && self.ops[k].destination_plugin == self.ops[k].plugin {
            let o = &self.ops[k];
            let plugin = o.plugin;
            let dir = o.dir.clone();
            let names = o.names.clone();
            let uid = o.uid;
            let keep_folders = o.keeps_folders();
            let relative = |dir: &str, name: &str| path::join(dir, name, "/").trim_start_matches('/').to_owned();
            let prepared = match (o.dlg.op, &o.dlg.dest) {
                (Op::Delete { .. }, _) => Ok((
                    crate::container_writeback::Edit::Delete(names.iter().map(|name| relative(&dir, name)).collect()),
                    names.iter().map(|name| (name.clone(), None)).collect(),
                    None,
                )),
                (op, Some(dest)) => crate::container_writeback::normalize(dest.dir.trim(), &dir).map(|dst| {
                    let items: Vec<_> = names.iter().map(|name| {
                        let target = dest.name.as_ref().unwrap_or(name);
                        (relative(&dir, name), relative(&dst, target))
                    }).collect();
                    let arrived = names.iter().map(|name| (name.clone(), Some(dest.name.clone().unwrap_or_else(|| name.clone())))).collect();
                    let folder = keep_folders.then(|| dst.trim_matches('/').to_owned());
                    (crate::container_writeback::Edit::Copy { items, moving: op == Op::Move, folder }, arrived, Some(dst))
                }),
                (_, None) => Err(std::io::Error::other("Missing archive destination")),
            };
            let result = prepared.and_then(|(edit, items, destination)| self.start_archive_edit(plugin, edit, None, items, destination));
            match result {
                Ok(id) => {
                    let o = &mut self.ops[k];
                    o.req = Some(id);
                    o.started = Instant::now();
                    o.arrived.clear();
                    o.dlg.stage = Stage::Running;
                    self.pending.insert(id, Pending::Op { uid, dir });
                    self.request_plugins.insert(id, plugin);
                }
                Err(error) => self.ops[k].dlg.refused(error.to_string()),
            }
            return;
        }
        let o = &mut self.ops[k];
        if matches!(action, OpAction::Stop) {
            if let Some(cancelled) = &o.cross_cancel {
                cancelled.store(true, Ordering::Release);
                o.dlg.stage = Stage::Stopping;
                return;
            }
        }
        let Some(host) = &self.hosts[o.plugin] else {
            o.dlg.stage = Stage::Failed("The plugin is not available".into());
            return;
        };
        match action {
            OpAction::Close => unreachable!(),
            OpAction::Start => {
                let id = host.next_id();
                let (path, names) = (o.dir.clone(), o.names.clone());
                if o.destination_plugin != o.plugin {
                    let Some(destination) = self.hosts[o.destination_plugin].clone() else {
                        o.dlg.stage = Stage::Failed("The destination plugin is not available".into());
                        return;
                    };
                    let Some(dest) = &o.dlg.dest else { return };
                    let dst = dest.dir.trim().to_owned();
                    let rename_to = dest.name.clone();
                    let folders = o.folders.clone();
                    let moving = o.dlg.op == Op::Move;
                    let source = host.clone();
                    o.cross_move_copied = false;
                    if moving && self.mount_parents[o.plugin].is_some() {
                        o.cross_move_source = Some(source.clone());
                    } else {
                        o.cross_move_source = None;
                    }
                    let deferred_move = o.cross_move_source.is_some();
                    let cancelled = Arc::new(AtomicBool::new(false));
                    let worker_cancelled = cancelled.clone();
                    let tx = self.transfer_tx.clone();
                    let waker = self.waker.clone();
                    let spawn = thread::Builder::new().name("xcmd-cross-transfer".into()).spawn(move || {
                        crate::cross_transfer::copy(crate::cross_transfer::Copy {
                            id, source, destination, dir: &path, dst: &dst, names: &names, folders: &folders,
                            rename_to: rename_to.as_deref(), moving: moving && !deferred_move, cancelled: worker_cancelled,
                        }, |response| {
                            // Archive moves report items only after committing source removal.
                            if deferred_move && matches!(response, Response::Item { .. }) { return; }
                            if tx.send(response).is_ok() { waker(); }
                        });
                    });
                    if let Err(error) = spawn {
                        o.dlg.stage = Stage::Failed(format!("Cannot start transfer: {error}"));
                        return;
                    }
                    o.cross_cancel = Some(cancelled);
                    o.req = Some(id);
                    o.started = Instant::now();
                    o.arrived.clear();
                    o.dlg.stage = Stage::Running;
                    self.pending.insert(id, Pending::Op { uid: o.uid, dir: o.dir.clone() });
                    self.request_plugins.insert(id, o.plugin);
                    return;
                }
                let req = match (o.dlg.op, &o.dlg.dest) {
                    (Op::Delete { trash }, _) => Request::Delete { id, path, names, trash },
                    (op, Some(d)) => {
                        let rename_to = d.name.clone().filter(|n| names.first() != Some(n));
                        Request::Copy { id, path, names, dst: d.dir.trim().to_owned(), rename_to, move_items: op == Op::Move }
                    }
                    (_, None) => unreachable!("Copy and Move have a destination"),
                };
                match host.send(&req) {
                    Ok(()) => {
                        o.req = Some(id);
                        o.started = Instant::now();
                        o.arrived.clear();
                        o.dlg.stage = Stage::Running;
                        self.pending.insert(id, Pending::Op { uid: o.uid, dir: o.dir.clone() });
                        self.request_plugins.insert(id, o.plugin);
                    }
                    Err(e) => o.dlg.stage = Stage::Failed(format!("The plugin is not responding: {e}")),
                }
            }
            OpAction::Stop => match o.req {
                Some(req) => {
                    host.cancel(req);
                    o.dlg.stage = Stage::Stopping;
                }
                None => {
                    self.ops.remove(k);
                }
            },
            OpAction::Answer { q, choice, all } => {
                if let Some(target) = o.req {
                    match host.send(&Request::Answer { id: host.next_id(), target, q, choice, all }) {
                        Ok(()) => o.dlg.stage = Stage::Running,
                        Err(e) => o.dlg.stage = Stage::Failed(format!("The plugin is not responding: {e}")),
                    }
                }
            }
        }
    }

    /// A `delete`, `copy` or `move` ended: done (`error` None), stopped, or
    /// failed. `to`: where a copy or move went (from the plugin).
    /// (`_dir`: the folder of the request's items; the operation's own is
    /// used, which differs for items found by Find files.)
    fn op_finished(
        &mut self,
        req: u64,
        uid: u64,
        _dir: &str,
        to: Option<String>,
        error: Option<(Option<String>, String)>,
    ) {
        let Some(k) = self.ops.iter().position(|o| o.req == Some(req)) else { return };
        self.ops[k].req = None;
        if self.ops[k].dlg.op == Op::Pack {
            return self.pack_finished(k, to, error);
        }
        if self.ops[k].dlg.op == Op::Extract {
            return self.extract_finished(k, to, error);
        }
        // Items in several folders: on to the next one.
        if error.is_none() && self.ops[k].group + 1 < self.ops[k].groups.len() {
            self.ops[k].group += 1;
            return self.op_action(k, OpAction::Start);
        }
        // What the whole operation was on (for one folder: as requested).
        let whole_dir = self.ops[k].dir.clone();
        let dir = whole_dir.as_str();
        if self.ops[k].dlg.op.is_transfer() {
            return self.transfer_finished(k, uid, dir, to, error);
        }
        let o = &self.ops[k];
        let names = o.names.clone();
        let (trash, done, skipped, is_dir) = (o.dlg.trash(), o.dlg.done, o.dlg.skipped, o.dlg.is_dir);
        // Whatever happened, the items' contents may have changed.
        let (plugin, sep) = (o.plugin, o.sep.clone());
        for name in &names {
            self.forget_below(plugin, &sep, dir, name);
        }
        match error {
            None => {
                self.ops.remove(k);
                // Rows still there are items (partly) skipped.
                let left = self.tab_index(uid).map_or(0, |(s, t)| {
                    let l = &self.sides[s].tabs[t].listing;
                    if l.path != dir {
                        0
                    } else {
                        names.iter().filter(|n| l.row_by_name(n).is_some()).count()
                    }
                });
                let gone = names.len() - left;
                let moved = if trash { format!("Moved to the {TRASH}") } else { "Deleted".to_owned() };
                self.toast(match (&names[..], left) {
                    ([name], 0) if trash => format!("Moved “{name}” to the {TRASH}"),
                    ([name], 0) => format!("Deleted “{name}”"),
                    ([name], _) if is_dir => format!(
                        "“{name}” was not deleted completely: {} skipped",
                        fmt::plural(skipped as usize, "item", "items")
                    ),
                    ([name], _) => format!("“{name}” was skipped"),
                    (_, 0) => format!("{moved}: {}", fmt::plural(gone, "item", "items")),
                    (_, _) => format!(
                        "{moved}: {gone} of {}; {} skipped",
                        fmt::plural(names.len(), "item", "items"),
                        fmt::plural(skipped as usize, "item", "items")
                    ),
                });
            }
            Some((code, _)) if code.as_deref() == Some(code::CANCELLED) => {
                self.ops.remove(k);
                let what = if trash { "moved" } else { "deleted" };
                self.toast(format!("Stopped. {} {what} before that.", fmt::plural(done as usize, "item was", "items were")));
            }
            Some((_, message)) => {
                let o = &mut self.ops[k];
                o.dlg.stage = Stage::Failed(message);
                self.focus_viewport = Some(o.win.viewport);
            }
        }
    }

    /// A `copy` or `move` (dialog `k`) ended.
    fn transfer_finished(
        &mut self,
        k: usize,
        _uid: u64,
        dir: &str,
        to: Option<String>,
        error: Option<(Option<String>, String)>,
    ) {
        let o = &self.ops[k];
        let op = o.dlg.op;
        let (names, arrived, done, skipped, is_dir) =
            (o.names.clone(), o.arrived.clone(), o.dlg.done, o.dlg.skipped, o.dlg.is_dir);
        let refresh_source = op == Op::Move && o.plugin != o.destination_plugin
            && self.hosts[o.plugin].as_ref().is_some_and(|host| host.info.local
                || (error.is_some() && host.info.supports(op::REMOVE_IF_REVISION)));
        let (source_plugin, source_sep) = (o.plugin, o.sep.clone());
        let dst = to.or_else(|| o.dlg.dest.as_ref().map(|d| d.dir.trim().to_owned())).unwrap_or_default();
        let past = op.past();
        let same_dir = dst == dir;
        // Show what arrived: re-read the destination wherever it is shown,
        // with the cursor on the item if it was one.
        if !dst.is_empty() || self.hosts[o.destination_plugin].as_ref().is_some_and(|h| !h.info.local && h.info.home.is_empty()) {
            let plugin = o.destination_plugin;
            self.cache.remove(&(plugin, dst.clone()));
            // What arrived may have been merged into folders there.
            let replaced: Vec<&str> = arrived.iter().chain(&names).map(String::as_str).collect();
            self.sizes_changed(plugin, &dst, &replaced);
            let showing: Vec<(usize, usize, Option<String>)> = self
                .sides
                .iter()
                .enumerate()
                .flat_map(|(si, s)| s.tabs.iter().enumerate().map(move |(ti, t)| (si, ti, t)))
                .filter(|(_, _, t)| t.plugin == plugin && t.listing.path == dst && !t.in_search())
                .map(|(si, ti, t)| (si, ti, t.cursor_name()))
                .collect();
            for (si, ti, cursor) in showing {
                let select = match &arrived[..] {
                    [one] => Some(one.clone()),
                    _ => cursor,
                };
                self.navigate_tab(si, ti, dst.clone(), select);
            }
        }
        if refresh_source {
            for name in &names {
                self.forget_below(source_plugin, &source_sep, dir, name);
            }
            self.reread_folder(source_plugin, dir);
        }
        match error {
            None => {
                self.ops.remove(k);
                let n = names.len();
                self.toast(match (&names[..], &arrived[..]) {
                    ([name], [new]) if new != name && op == Op::Move && same_dir => format!("Renamed “{name}” to “{new}”"),
                    ([name], [new]) if new != name => format!("{} “{name}” as “{new}”", op.verb_past()),
                    ([name], [_]) => format!("{} “{name}”", op.verb_past()),
                    ([name], _) if is_dir => format!(
                        "“{name}” was not {past} completely: {} skipped",
                        fmt::plural(skipped as usize, "item", "items")
                    ),
                    ([name], _) => format!("“{name}” was skipped"),
                    (_, a) if a.len() == n => format!("{}: {}", op.verb_past(), fmt::plural(n, "item", "items")),
                    (_, a) => format!(
                        "{}: {} of {}; {} skipped",
                        op.verb_past(),
                        a.len(),
                        fmt::plural(n, "item", "items"),
                        fmt::plural(skipped as usize, "item", "items")
                    ),
                });
            }
            Some((code, _)) if code.as_deref() == Some(code::CANCELLED) => {
                self.ops.remove(k);
                self.toast(format!("Stopped. {} {past} before that.", fmt::plural(done as usize, "item was", "items were")));
            }
            Some((_, message)) => {
                // Refused before starting (no such folder…): back to the form.
                let o = &mut self.ops[k];
                o.dlg.refused(message);
                self.focus_viewport = Some(o.win.viewport);
            }
        }
    }

    /// Item `name` of folder `dir` was deleted, or partly: drops what is
    /// cached under it, and re-reads tabs showing a folder inside it.
    fn forget_below(&mut self, plugin: usize, sep: &str, dir: &str, name: &str) {
        let item = path::join(dir, name, sep);
        let below = path::join(&item, "", sep);
        self.cache.retain(|(pl, k)| *pl != plugin || (k != &item && !k.starts_with(&below)));
        self.size_removed(plugin, &item);
        let inside: Vec<(usize, usize, String)> = self
            .sides
            .iter()
            .enumerate()
            .flat_map(|(si, s)| s.tabs.iter().enumerate().map(move |(ti, t)| (si, ti, t)))
            .filter(|(_, _, t)| t.plugin == plugin && (t.listing.path == item || t.listing.path.starts_with(&below)))
            .map(|(si, ti, t)| (si, ti, t.listing.path.clone()))
            .collect();
        for (si, ti, path) in inside {
            self.navigate_tab(si, ti, path, None);
        }
    }

    // -------------------------------------------------------- commands --

    fn run(&mut self, ctx: &egui::Context, cmd: CommandId) {
        // Files compared in the panels cover both lists: a command that
        // needs one closes the comparison first (Shift+F3 just closes it).
        if self.diff.is_some() {
            if matches!(cmd, CommandId::QuickView | CommandId::CompareFilesInPanels) {
                return self.close_diff();
            }
            // Ctrl+F3: the same comparison, in a window.
            if cmd == CommandId::CompareFiles {
                return self.diff_action(ctx, viewer::Action::PopOut);
            }
            if !keeps_diff(cmd) {
                self.close_diff();
            }
        }
        let a = self.active;
        // Commands that change the side the quick view covers close it, so
        // that side's list is seen again.
        if let Some(pane) = &self.pane {
            let closes = match cmd {
                CommandId::SwapPanels | CommandId::MirrorPanel | CommandId::MoveTabToOtherPanel => true,
                CommandId::FolderToLeft | CommandId::DrivesLeft => pane.side == 0,
                CommandId::Bookmarks | CommandId::GoToBookmark(_) => pane.side == a,
                CommandId::FolderToRight | CommandId::DrivesRight => pane.side == 1,
                _ => false,
            };
            if closes {
                self.close_quick_view();
            }
        }
        if self.panel(a).plugin == BOOKMARKS && self.run_in_bookmarks(ctx, a, cmd) {
            return;
        }
        // Alt+↑ / Alt+↓ in a plugin's list the user orders: the entry moves.
        if self.panel(a).plugin != BOOKMARKS && self.orderable_list(a) {
            match cmd {
                CommandId::PrevChangedFile => return self.move_list_entry(a, -1),
                CommandId::NextChangedFile => return self.move_list_entry(a, 1),
                _ => {}
            }
        }
        match cmd {
            CommandId::ShowPalette => {
                self.status.close();
                self.palette.open_commands();
            }
            CommandId::OpenSettings => self.open_settings(ctx, None),
            CommandId::ShowShortcuts => self.open_settings(ctx, Some(Section::Keyboard)),
            CommandId::ShowTasks => {
                self.palette.close();
                self.status.open(Popup::Tasks, true);
            }
            CommandId::CancelAllTasks => self.cancel_all_tasks(),
            CommandId::Open => self.open_at_cursor(a),
            CommandId::OpenContainer => self.open_container_at_cursor(a),
            CommandId::GoUp => self.go_up(a),
            CommandId::GoHome => {
                if let Some(host) = &self.hosts[self.panel(a).plugin] {
                    self.navigate(a, host.info.home.clone(), None);
                }
            }
            CommandId::GoTo => {
                self.status.close();
                self.palette.open_goto(&self.sides[a].cur().listing.path);
            }
            CommandId::Refresh if self.compare.is_some() => self.compare_refresh(),
            CommandId::Refresh => {
                self.forget_sizes_here(a);
                self.refresh(a);
            }
            CommandId::Copy => self.start_transfer(ctx, Op::Copy, false),
            CommandId::Move => self.start_transfer(ctx, Op::Move, false),
            CommandId::CopyHere => self.start_transfer(ctx, Op::Copy, true),
            CommandId::MoveHere => self.start_transfer(ctx, Op::Move, true),
            CommandId::Pack => self.start_pack(ctx),
            CommandId::Extract => self.start_extract(ctx),
            CommandId::CalcSizes => self.calculate_sizes_command(),
            CommandId::Compare => self.toggle_compare(),
            CommandId::CompareOnlyDifferences | CommandId::CompareIgnoreHour | CommandId::SelectDifferences => {
                self.compare_command(cmd)
            }
            CommandId::NextChangedFile => self.go_to_changed_file(true),
            CommandId::PrevChangedFile => self.go_to_changed_file(false),
            CommandId::CopyToClipboard => self.copy_to_clipboard(false),
            CommandId::CutToClipboard => self.copy_to_clipboard(true),
            CommandId::Paste => self.paste(ctx, true),
            CommandId::NewFolder => self.start_new_folder(ctx),
            CommandId::FindFiles => self.start_find(ctx),
            CommandId::RevealItem => self.reveal_item(a),
            CommandId::Rename => self.start_rename(ctx),
            CommandId::MultiRename => self.start_multi_rename(ctx),
            CommandId::Properties => self.start_properties(ctx, None),
            CommandId::ChangeAttributes => {
                self.start_properties(ctx, Some(&[xcmd_protocol::group::ATTRIBUTES, xcmd_protocol::group::PERMISSIONS]))
            }
            CommandId::OpenSystemProperties => self.open_system_properties(),
            CommandId::UndoProperties => self.undo_properties(),
            CommandId::UndoMultiRename => self.undo_multi_rename(ctx, 0),
            CommandId::UndoMultiRenameBatch(n) => self.undo_multi_rename(ctx, n),
            CommandId::Delete => self.start_delete(ctx, false),
            CommandId::SelectAll => {
                self.panel_mut(a).select_all(true);
            }
            CommandId::DeselectAll => {
                self.panel_mut(a).select_all(false);
            }
            CommandId::InvertSelection => self.panel_mut(a).invert_selection(),
            CommandId::RegexSearch => self.panel_mut(a).start_search("/"),
            CommandId::Search => {
                let p = self.panel_mut(a);
                if p.search.is_none() {
                    p.start_search("");
                }
            }
            CommandId::Filter => self.panel_mut(a).open_filter(),
            CommandId::ClearFilter => self.panel_mut(a).clear_filter(),
            CommandId::SelectPattern => self.start_select(ctx, true),
            CommandId::DeselectPattern => self.start_select(ctx, false),
            CommandId::DeletePermanently => self.start_delete(ctx, true),
            // With the quick view open, Tab goes between it and the list.
            CommandId::SwitchPanel if self.pane.is_some() => self.viewer_focus = !self.viewer_focus,
            CommandId::SwitchPanel => self.active = 1 - a,
            CommandId::View => self.view_command(ctx),
            CommandId::CompareFiles => self.compare_files_command(ctx, false),
            CommandId::CompareFilesInPanels => self.compare_files_command(ctx, true),
            CommandId::Edit => self.edit_command(),
            CommandId::EditNew => self.start_edit_new(ctx),
            CommandId::QuickView if self.pane.is_none() && self.compared_file() => {
                let targets = [self.cursor_target(0), self.cursor_target(1)];
                self.diff_in_panels(ctx, targets, [true, true]);
            }
            CommandId::QuickView => self.toggle_quick_view(ctx),
            CommandId::DrivesLeft => self.toggle_drives(0, false, true, false),
            CommandId::DrivesRight => self.toggle_drives(1, false, true, false),
            CommandId::Bookmarks => self.toggle_drives(a, false, true, true),
            CommandId::ToggleBookmark => self.ask_new_bookmark(ctx, a),
            CommandId::GoToBookmark(i) => self.open_bookmark(a, i),
            CommandId::SwapPanels => {
                // Requests are routed by tab uid, so nothing else to fix up.
                self.sides.swap(0, 1);
                // Files compared in the panels go with them.
                if let Some(d) = &mut self.diff {
                    d.swap();
                    self.diff_tabs.swap(0, 1);
                }
                self.mark_settings_dirty();
            }
            CommandId::Back => self.go_history(a, true),
            CommandId::Forward => self.go_history(a, false),
            CommandId::FolderToLeft | CommandId::FolderToRight => {
                // As in Total Commander. Towards the other panel: it opens
                // the folder under the cursor ([..]: the parent), or this
                // folder if the cursor is on a file. Towards this panel: it
                // shows the other panel's folder.
                let to = usize::from(cmd == CommandId::FolderToRight);
                let src = self.panel(1 - to);
                let plugin = src.plugin;
                let under_cursor = match src.item(src.cursor) {
                    _ if to == a => None,
                    Some(Item::Up) => src.listing.parent.clone().or_else(|| path::parent(&src.listing.path, &src.sep)),
                    // Search results: an item found inside an archive goes
                    // to the archive's folder, at the archive.
                    Some(Item::Row(r)) if src.results.as_ref().is_some_and(|f| f.archive_of(&r.entry.name).is_some()) => None,
                    Some(Item::Row(r)) if r.entry.is_dir() => Some(src.child_path(&r.entry.name)),
                    _ => None,
                };
                // The folder itself: with the cursor on the same item as there.
                let (path, select) = match under_cursor {
                    Some(p) => (p, None),
                    None => match (&src.results, src.item(src.cursor)) {
                        (Some(found), Some(Item::Row(r))) => {
                            let name = found.archive_of(&r.entry.name).unwrap_or(&r.entry.name);
                            let (path, select) = found_item_place(&src.listing.path, name, &src.child_path(name), &src.sep, to == a);
                            (path, Some(select))
                        }
                        (Some(_), _) => (src.listing.path.clone(), None),
                        _ => (src.listing.path.clone(), src.cursor_name()),
                    },
                };
                if self.panel(to).plugin != plugin {
                    self.select_plugin_place(to, plugin, path, false);
                    if let Some(select) = select {
                        self.panel_mut(to).pending_select = Some(select);
                    }
                } else if self.panel(to).listing.path != path || self.panel(to).in_search() {
                    // (Showing search results there: they make way.)
                    self.navigate(to, path, select);
                } else if let Some(select) = select {
                    // Already there: the cursor goes to the item.
                    self.panel_mut(to).select_name(&select);
                }
            }
            CommandId::MirrorPanel => {
                let p = self.panel(a);
                let (plugin, path) = (p.plugin, p.listing.path.clone());
                self.select_plugin_place(1 - a, plugin, path, false);
            }
            CommandId::NewTab => {
                let path = self.panel(a).listing.path.clone();
                self.new_tab(a, path, true);
            }
            CommandId::OpenInNewTab => self.open_in_new_tab(a, true),
            CommandId::CloseTab => {
                let t = self.sides[a].current;
                self.close_tab(a, t);
            }
            CommandId::ReopenTab => self.reopen_tab(),
            CommandId::NextTab | CommandId::PrevTab => {
                let n = self.sides[a].tabs.len();
                let cur = self.sides[a].current;
                let t = if cmd == CommandId::NextTab { (cur + 1) % n } else { (cur + n - 1) % n };
                self.activate_tab(a, t);
            }
            CommandId::MoveTabLeft | CommandId::MoveTabRight => {
                let (cur, n) = (self.sides[a].current, self.sides[a].tabs.len());
                let to = if cmd == CommandId::MoveTabLeft { cur.checked_sub(1) } else { (cur + 1 < n).then_some(cur + 1) };
                if let Some(to) = to {
                    self.move_tab(a, cur, a, to);
                }
            }
            CommandId::MoveTabToOtherPanel => {
                let cur = self.sides[a].current;
                // After the other panel's current tab, like a new tab.
                let to = self.sides[1 - a].current + 1;
                self.move_tab(a, cur, 1 - a, to);
            }
            CommandId::GoToTab(k) => {
                // 1–8 pick that tab, 9 the last one (like browsers).
                let n = self.sides[a].tabs.len();
                let t = if k >= 9 { n - 1 } else { (k as usize - 1).min(n - 1) };
                self.activate_tab(a, t);
            }
            CommandId::ToggleHidden => {
                self.show_hidden = !self.show_hidden;
                for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
                    p.listing.set_show_hidden(self.show_hidden);
                    p.refresh();
                }
                self.toast(if self.show_hidden { "Showing hidden files" } else { "Hiding hidden files" });
                self.settings.show_hidden = self.show_hidden;
                self.settings.save();
            }
            CommandId::ToggleTerminal => {
                self.settings.show_terminal = !self.settings.show_terminal;
                self.terminal_start_error = None;
                self.plugin_terminal_errors.clear();
                self.settings.save();
                if self.settings.show_terminal {
                    // Shown: it takes the keyboard, ready to type into.
                    self.terminal_focus = self.terminal_enabled();
                } else if !self.terminal_expanded {
                    self.terminal_focus = false;
                }
            }
            CommandId::ExpandTerminal => {
                self.terminal_expanded = !self.terminal_expanded;
                self.terminal_focus = self.terminal_expanded && self.terminal_enabled();
            }
            CommandId::RestartTerminal => {
                if let Some(key) = self.plugin_terminal_key() {
                    self.plugin_terminals.remove(&key);
                    self.plugin_terminal_errors.remove(&key);
                } else {
                    self.terminal = None;
                }
                self.terminal_panel = None;
                self.terminal_start_error = None;
            }
            CommandId::ToggleColumn(c) => {
                if let Some(key) = self.panel(a).listing.columns().defs.get(c).map(|d| d.key.clone()) {
                    self.toggle_column(a, &key);
                }
            }
            // 0: the default set; n: the plugin's set number n, as menus list them.
            CommandId::UseColumnSet(n) => {
                let names = self.panel(a).column_sets.names.clone();
                match n.checked_sub(1) {
                    None => self.use_column_set(a, None),
                    Some(i) => {
                        if let Some(name) = names.get(i) {
                            self.use_column_set(a, Some(name.clone()));
                        }
                    }
                }
            }
            CommandId::NewColumnSet => self.ask_column_set_name(ctx, a, false),
            CommandId::RenameColumnSet => self.ask_column_set_name(ctx, a, true),
            CommandId::DeleteColumnSet => self.delete_column_set(ctx, a),
            CommandId::ResetColumns => self.reset_columns(a),
            CommandId::ColumnSettings => self.open_column_settings(ctx, a),
            CommandId::SortBy(c) => {
                if let Some(key) = self.panel(a).listing.columns().defs.get(c).map(|d| d.key.clone()) {
                    let orderable = self.orderable_list(a);
                    let p = self.panel_mut(a);
                    let sort = next_sort(&p.sort, &key, orderable);
                    p.set_sort(sort);
                }
            }
            CommandId::ToggleTheme => {
                let mode = if self.theme.dark { ThemeMode::Light } else { ThemeMode::Dark };
                self.set_theme(ctx, mode);
            }
            CommandId::SetTheme(mode) => self.set_theme(ctx, mode),
            CommandId::DownloadUpdate => {
                // Its progress shows in the status bar's update button.
                if self.updater.busy {
                    self.toast("An update check or download is already in progress");
                } else if self.updater.downloaded() {
                    self.toast("The update is downloaded: Restart in the status bar installs it");
                } else if !self.updater.available() {
                    self.toast("No update available. Check now is in Settings > About.");
                } else {
                    self.updater.download(ctx);
                }
            }
            CommandId::InstallUpdate => self.ask_restart_to_update(ctx),
            CommandId::ToggleAutoRestartUpdates => {
                self.settings.auto_restart_updates = !self.settings.auto_restart_updates;
                self.settings.save();
                self.toast(if self.settings.auto_restart_updates {
                    "Installing updates automatically enabled"
                } else {
                    "Installing updates automatically disabled"
                });
            }
            CommandId::ZoomIn => egui::gui_zoom::zoom_in(ctx),
            CommandId::ZoomOut => egui::gui_zoom::zoom_out(ctx),
            CommandId::ZoomReset => ctx.set_zoom_factor(1.0),
            CommandId::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        }
    }

    fn set_theme(&mut self, ctx: &egui::Context, mode: ThemeMode) {
        self.theme_preview = None;
        self.settings.theme = mode;
        self.apply_theme(ctx);
        self.settings.save();
        self.toast(mode.label());
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        let (mode, dark, light) = match &self.theme_preview {
            Some(choice) if choice.palette.dark => (ThemeMode::Dark, &choice.palette, &self.light_theme.palette),
            Some(choice) => (ThemeMode::Light, &self.dark_theme.palette, &choice.palette),
            None => (self.settings.theme, &self.dark_theme.palette, &self.light_theme.palette),
        };
        let more = crate::theme::more_contrast(self.settings.more_contrast);
        let (dark, light) = (dark.contrasted(more), light.contrasted(more));
        Theme::install(ctx, mode, &dark, &light);
        crate::fonts::apply_file_list(ctx, &self.file_font);
        // (The contrast theme's, while one is on.)
        self.theme = Theme::current(ctx, &dark, &light);
        self.shown = (dark, light);
        ctx.request_repaint();
    }

    fn set_more_contrast(&mut self, ctx: &egui::Context, on: bool) {
        self.settings.more_contrast = on;
        self.apply_theme(ctx);
        self.settings.save();
        self.toast(if on { "More contrast on" } else { "More contrast off" });
    }

    fn preview_theme(&mut self, ctx: &egui::Context, choice: ThemeChoice) {
        self.theme_preview = Some(choice);
        self.apply_theme(ctx);
    }

    fn set_file_font(&mut self, ctx: &egui::Context, family: String, size: f32) {
        match self.fonts.file_list_font(ctx, &family, size) {
            Ok(font) => {
                self.file_font = font;
                self.settings.file_font_family = family;
                self.settings.file_font_size = size;
                self.font_error = None;
                crate::fonts::apply_file_list(ctx, &self.file_font);
                self.settings.save();
            }
            Err(error) => {
                eprintln!("xcmd: {error}");
                self.font_error = Some(error.clone());
                self.toast(error);
            }
        }
    }

    fn confirm_theme(&mut self, ctx: &egui::Context) {
        if let Some(choice) = self.theme_preview.take() {
            // The theme of its kind; the mode stays (Settings' previews show
            // the theme while the other kind is in use).
            let message = format!("{} saved as your {} theme", choice.name, choice.kind().to_ascii_lowercase());
            let (id, file, saved) = if choice.palette.dark {
                (&mut self.settings.dark_theme, &mut self.settings.dark_theme_file, &mut self.dark_theme)
            } else {
                (&mut self.settings.light_theme, &mut self.settings.light_theme_file, &mut self.light_theme)
            };
            match &choice.source {
                ThemeSource::BuiltIn(builtin) => { *id = *builtin; *file = None; }
                ThemeSource::File(path) => *file = path.file_name().map(std::path::PathBuf::from),
            };
            *saved = choice;
            self.theme_error = None;
            self.settings.save();
            self.apply_theme(ctx);
            self.toast(message);
        }
    }

    fn cancel_theme_preview(&mut self, ctx: &egui::Context) {
        if self.theme_preview.take().is_some() {
            self.apply_theme(ctx);
        }
    }

    /// The palette, a status bar popup or a dialog drawn inside the main
    /// window has the keyboard.
    fn overlay_open(&self) -> bool {
        self.palette.is_open()
            || self.status.is_open()
            // A dialog drawn inside the main window while its field has the keyboard.
            || self.prompts.iter().any(|o| o.win.embedded && o.prompt.has_focus)
            || self.bookmark_forms.iter().any(|o| o.win.embedded && o.form.has_focus)
            || self.finds.iter().any(|o| o.win.embedded && o.form.has_focus())
            || self.multi_rename_has_keyboard()
            || self.properties_have_keyboard()
            || self.ops.iter().any(|o| o.win.embedded && o.dlg.has_focus)
            || self.settings_win.as_ref().is_some_and(|w| w.win.embedded && w.has_focus())
            || self.theme_editor.as_ref().is_some_and(|w| w.win.embedded && w.e.has_focus)
            || self.theme_deletion.as_ref().is_some_and(|d| d.win.embedded && d.has_focus)
            || self.drives.is_open()
            // A viewer window drawn inside the main window takes its keys.
            || self.viewers.iter().any(|w| w.win.embedded)
    }

    /// The drive menu, while it is open: drawn, and given the keys before
    /// anything else this frame. It is modal for the keyboard: what it
    /// doesn't use is dropped, so no shortcut, terminal, quick view or
    /// panel behind it sees a key while it is open.
    fn drive_menu(&mut self, ctx: &egui::Context) {
        if !self.drives.is_open() {
            return;
        }
        let theme = self.theme.clone();
        // Opened from ▾ (beside +): its new tabs go at the end; from the
        // path's icon, next to the current tab.
        let at_end = self.drives.opened().is_some_and(|(_, from_tabs)| from_tabs);
        let actions = self.drives.show(ctx, &theme);
        ctx.input_mut(|i| {
            i.events.retain(|e| {
                !matches!(
                    e,
                    egui::Event::Key { .. } | egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Copy | egui::Event::Cut | egui::Event::Ime(_)
                )
            })
        });
        for a in actions {
            match a {
                crate::drives::DriveAction::Go { side, plugin, path, new_tab } => {
                    self.open_menu_place(side, plugin, path, new_tab, at_end);
                }
                crate::drives::DriveAction::Announce(msg) => self.announce(msg),
                crate::drives::DriveAction::Unavailable(why) => self.toast(why),
                crate::drives::DriveAction::AddBookmark { side } => self.ask_new_bookmark(ctx, side),
                crate::drives::DriveAction::OpenBookmarks { side, new_tab } => {
                    self.open_menu_place(side, BOOKMARKS, String::new(), new_tab, at_end);
                }
                crate::drives::DriveAction::PluginAction { side, plugin, action, new_tab } => {
                    self.active = side;
                    self.run_root_action(side, plugin, action, new_tab, at_end, true);
                }
            }
        }
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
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
                match event {
                    egui::Event::Key { key, pressed: true, repeat, modifiers, .. }
                        if matches!(key, Key::O | Key::Backtick) && modifiers.ctrl && !modifiers.alt && !modifiers.shift => {
                            if *key == Key::O || !repeat {
                                shortcuts.push(*key);
                            }
                            false
                        }
                    _ => true,
                }
            });
            shortcuts
        });
        for key in terminal_shortcuts {
            if key == Key::O {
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
            if let Some(at) = ctx.input(|i| first_typed(&i.events, i.modifiers, after_alt_key)) {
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
                ctx.input_mut(|i| {
                    // Ctrl+C copies the viewer's selection, not files;
                    // text typed goes to its search field, if open.
                    i.events.retain(|e| match pane.viewer.input(e, false) {
                        Some(a) => {
                            actions.extend(a);
                            false
                        }
                        None => !matches!(e, egui::Event::Text(_) | egui::Event::Paste(_)),
                    })
                });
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
                        after_alt_key = m.alt && !m.command && event_action(e, held).is_some();
                    }
                    _ => {}
                }
                let (action, typed) = (event_action(e, held), box_input(e));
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
                KeyAction::Run(c) => self.run(ctx, c),
            }
        }
        if paste_files {
            self.paste(ctx, false);
        }
    }

    /// Keeps egui's keyboard focus on the active panel's cursor row, so
    /// screen readers (through AccessKit) announce the item under the
    /// cursor. The focus lock stops egui from moving focus itself on
    /// arrows/Tab/Escape — those keys are xcmd's.
    fn keep_focus_on_cursor(&self, ctx: &egui::Context) {
        // The quick view has the keys: it keeps the focus on itself.
        if self.overlay_open() || self.terminal_focus || (self.viewer_focus && self.pane.is_some()) {
            return;
        }
        if let Some(id) = self.panel(self.active).cursor_row_id {
            let filter = egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true };
            ctx.memory_mut(|m| {
                if m.focused() != Some(id) {
                    m.request_focus(id);
                }
                m.set_focus_lock_filter(id, filter);
            });
        }
    }

    /// Remembers the window's normal geometry and maximized state; saved a
    /// second after the last change (moving/resizing sends many updates),
    /// or immediately when the window is closing.
    fn track_window(&mut self, ctx: &egui::Context) {
        // Closing with an update downloaded: it is installed once xcmd has
        // exited, so the download isn't lost (Restart only does it sooner).
        if ctx.input(|i| i.viewport().close_requested()) {
            self.updater.install_on_exit();
        }
        self.restorer.update(ctx);
        if !self.restorer.is_done() {
            return; // don't overwrite the saved geometry with a transient one
        }
        let (maximized, minimized, closing) = ctx.input(|i| {
            let v = i.viewport();
            (v.maximized, v.minimized, v.close_requested())
        });

        let mut changed = false;
        if let (Some(m), false) = (maximized, minimized == Some(true)) {
            if m != self.settings.maximized {
                self.settings.maximized = m;
                changed = true;
            }
        }
        if let Some(g) = WindowGeometry::current(ctx) {
            if self.settings.window != Some(g) {
                self.settings.window = Some(g);
                changed = true;
            }
        }
        if changed {
            self.settings_dirty = Some(Instant::now());
        }
        self.flush_settings(ctx, closing);
    }

    /// Copies the open tabs into the settings (saved with the debounce).
    fn sync_tabs_setting(&mut self) {
        let tabs = [0, 1].map(|i| {
            self.sides[i].tabs.iter().map(|p| {
                let mut plugin = p.plugin;
                let mut path = p.listing.path.clone();
                while let Some(parent) = &self.mount_parents[plugin] {
                    plugin = parent.plugin;
                    path = parent.dir.clone();
                }
                SavedTab::new(path, p.sort.clone()).with_plugin(&self.plugin_keys[plugin]).with_column_set(p.column_set.as_deref())
            }).collect::<Vec<_>>()
        });
        let current = [self.sides[0].current, self.sides[1].current];
        if tabs != self.settings.tabs || current != self.settings.current_tab || self.active != self.settings.active_panel {
            self.settings.tabs = tabs;
            self.settings.current_tab = current;
            self.settings.active_panel = self.active;
            self.mark_settings_dirty();
        }
    }

    /// Writes pending settings a second after the last change, or right away
    /// when the window is closing.
    fn flush_settings(&mut self, ctx: &egui::Context, closing: bool) {
        self.sync_tabs_setting();
        if let Some(since) = self.settings_dirty {
            let wait = Duration::from_secs(1).saturating_sub(since.elapsed());
            if closing || wait.is_zero() {
                self.settings.save();
                self.settings_dirty = None;
            } else {
                ctx.request_repaint_after(wait);
            }
        }
    }

    /// Ctrl+mouse wheel: one notch = one 10 % step, like Ctrl+Plus/Minus (and
    /// browsers). Pixel-precise wheels/touchpads step every ~50 px; a touchpad
    /// pinch zooms smoothly. egui itself already keeps Ctrl+wheel from
    /// scrolling the lists.
    fn wheel_zoom(&mut self, ctx: &egui::Context) {
        wheel_zoom(ctx, &mut self.zoom_wheel);
    }

    fn save_zoom_if_changed(&mut self, ctx: &egui::Context) {
        let zoom = ctx.zoom_factor().clamp(MIN_ZOOM, MAX_ZOOM);
        if (zoom - self.settings.zoom).abs() > 0.001 {
            self.settings.zoom = zoom;
            // Saved with the usual 1 s debounce: wheel zooming changes it often.
            self.mark_settings_dirty();
            self.toast(format!("Zoom {:.0} %", zoom * 100.0));
        }
    }

    /// Opens the Settings window, or brings it to the front; at `section`
    /// if given (else where it was, or General).
    fn open_settings(&mut self, ctx: &egui::Context, section: Option<Section>) {
        self.palette.close();
        self.status.close();
        match &mut self.settings_win {
            Some(w) => {
                if let Some(s) = section {
                    w.go_to(ctx, s);
                } else {
                    w.win.focus(ctx);
                }
            }
            None => {
                // The Columns setting starts with the active tab's columns.
                self.settings_columns = None;
                // Its own viewport id: there is only ever one.
                let min = crate::settings_dlg::MIN_SIZE;
                let size = self.settings.settings_size.map_or(crate::settings_dlg::SIZE, |[w, h]| vec2(w, h).max(min));
                let win = DialogWindow::new(ctx, u64::MAX, "Settings".to_owned()).resizable(size, min);
                self.settings_win = Some(SettingsWindow::new(win, section.unwrap_or(Section::General)));
            }
        }
        self.refresh_themes(ctx, true);
        self.announce("Settings");
    }

    /// Opens the Settings window at the Columns setting, showing the plugin
    /// and column set of the panel on `side`.
    fn open_column_settings(&mut self, ctx: &egui::Context, side: usize) {
        let (plugin, shown, top) = (self.panel(side).plugin, self.shown_column_set(side), self.at_top_level(side));
        self.open_settings(ctx, Some(Section::Panels));
        if plugin != UNKNOWN {
            self.settings_columns = Some((self.plugin_keys[plugin].clone(), shown));
            self.settings_top = top;
        }
    }

    /// Draws the Settings window, if open, and applies what was changed in it.
    fn show_settings(&mut self, ctx: &egui::Context, theme: &Theme) {
        if self.settings_win.is_none() {
            return;
        }
        self.refresh_themes(ctx, false);
        // The plugins xcmd starts itself (the archive plugins, Settings asks).
        let plugins = [LOCAL, SFTP, S3].into_iter().map(|index| {
            let key = self.plugin_keys[index].clone();
            let host = self.hosts[index].as_ref();
            let off = self.settings.disabled_plugins.contains(&key);
            let status = match (host, &self.plugin_errors[index]) {
                _ if off => crate::settings_dlg::PluginStatus::Disabled,
                (_, Some(error)) => crate::settings_dlg::PluginStatus::Failed(error.clone()),
                (Some(_), None) => crate::settings_dlg::PluginStatus::Ready,
                (None, None) => crate::settings_dlg::PluginStatus::NotInstalled(format!(
                    "Put xcmd-plugin-{key}{} next to xcmd to add it.",
                    std::env::consts::EXE_SUFFIX
                )),
            };
            PluginView {
                name: self.plugin_name(&key),
                icon: self.plugin_icon(&key),
                version: host.and_then(|h| h.info.version.clone()),
                read_only: host.is_some_and(|h| !h.info.ops.iter().any(|o| crate::containers::changes(o))),
                status,
                switch: (key != "local").then(|| key.clone()),
                restart: Some(key),
            }
        }).collect();
        // The Columns setting: one plugin's columns, in one of its sets.
        let (key, set) = self.settings_columns_target();
        let top = self.settings_columns_on_top();
        let sets = self.settings.columns.get(&key);
        let declared = if top { self.declared_top_columns(&key) } else { self.declared_columns(&key) };
        let columns = ColumnsView {
            plugins: self.column_plugins(),
            has_top: self.declared_top_columns(&key).is_some(),
            top,
            columns: declared.map(|declared| {
                let prefs = sets.map(|sets| sets.prefs_at(set.as_deref(), top).clone()).unwrap_or_default();
                Columns::with_prefs(declared, &prefs)
                    .defs
                    .into_iter()
                    .map(|d| {
                        let label = if d.label.is_empty() { d.key.clone() } else { d.label.clone() };
                        let hideable = can_hide(&d);
                        (d.key, label, d.visible, hideable)
                    })
                    .collect()
            }),
            customized: sets.is_some_and(|sets| !sets.prefs_at(set.as_deref(), top).is_empty()),
            sets: sets.map_or_else(Vec::new, |sets| sets.names().into_iter().map(str::to_owned).collect()),
            plugin: key,
            set,
        };
        let view = SettingsView {
            theme_mode: self.settings.theme,
            more_contrast: self.settings.more_contrast,
            dark_theme: &self.dark_theme,
            light_theme: &self.light_theme,
            custom_themes: &self.custom_themes,
            theme_error: self.theme_error.as_deref(),
            theme_file_errors: &self.themes_dir.errors,
            system_dark: ctx.system_theme().unwrap_or_else(|| ctx.options(|o| o.fallback_theme)) == egui::Theme::Dark,
            font_families: &self.fonts.families,
            monospace_fonts: &self.fonts.monospace,
            file_font: &self.file_font,
            preview_font: self.font_preview.as_ref().map(|(_, f)| egui::FontId::new(self.settings.file_font_size, f.family.clone())),
            file_font_family: &self.settings.file_font_family,
            file_font_size: self.settings.file_font_size,
            font_error: self.font_error.as_deref(),
            show_hidden: self.show_hidden,
            show_terminal: self.settings.show_terminal,
            interactive_terminal: self.settings.interactive_terminal,
            auto_restart_updates: self.settings.auto_restart_updates,
            disabled_plugins: &self.settings.disabled_plugins,
            zoom: ctx.zoom_factor(),
            config_file: crate::settings::config_file(),
            editor: &self.settings.editor,
            plugins,
            columns,
            update: &self.updater,
        };
        let Some(w) = &mut self.settings_win else { return };
        let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
        let (actions, close) = w.show(ctx, &env, &view);
        for a in actions {
            match a {
                SettingsAction::Run(cmd) => self.run(ctx, cmd),
                SettingsAction::SelectTheme(choice) => self.select_theme(ctx, choice),
                SettingsAction::SetMoreContrast(on) => self.set_more_contrast(ctx, on),
                SettingsAction::DeleteTheme(path) => self.ask_delete_theme(ctx, path),
                SettingsAction::NewTheme => {
                    // From the theme the app shows now; Based on in the
                    // editor makes it light or dark.
                    let from = if self.theme.dark { self.dark_theme.clone() } else { self.light_theme.clone() };
                    self.copy_theme(ctx, from);
                }
                SettingsAction::EditTheme(choice) => self.open_theme_editor(ctx, &choice, false),
                SettingsAction::ShowThemesFolder => match crate::themes_dir::ensure() {
                    Ok(dir) => self.show_local(ctx, &dir, None),
                    Err(e) => self.toast(format!("Cannot make the themes folder: {e}")),
                },
                SettingsAction::SetPluginEnabled(key, on) => self.set_plugin_enabled(&key, on),
                SettingsAction::RestartPlugin(key) => {
                    if let Some(plugin) = self.plugin_keys.iter().position(|k| *k == key) {
                        self.restart_plugin(plugin);
                    }
                }
                SettingsAction::ShowFile(path) => {
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
                    if let Some(dir) = path.parent() {
                        self.show_local(ctx, dir, name);
                    }
                }
                SettingsAction::AddThemeFiles(paths) => self.add_theme_files(ctx, paths),
                SettingsAction::SetFileFont(family, size) => self.set_file_font(ctx, family, size),
                SettingsAction::PreviewFont(family) => {
                    self.font_preview = family.filter(|f| *f != self.settings.file_font_family).and_then(|f| {
                        let font = self.fonts.preview_font(ctx, &f, self.settings.file_font_size).ok()?;
                        Some((f, font))
                    });
                }
                SettingsAction::SetZoom(zoom) => {
                    ctx.set_zoom_factor(zoom.clamp(crate::settings::MIN_ZOOM, crate::settings::MAX_ZOOM));
                }
                SettingsAction::Columns(action) => self.settings_columns_action(ctx, action),
                SettingsAction::SetEditor(editor) => {
                    self.settings.editor = editor;
                    self.mark_settings_dirty();
                }
                SettingsAction::SetInteractiveTerminal(interactive) => {
                    self.settings.interactive_terminal = interactive;
                    self.settings.save();
                    self.terminal_panel = None;
                    for terminal in self.plugin_terminals.values_mut() { terminal.desired = None; }
                    if let Some(terminal) = self.active_terminal() {
                        terminal.capture.keyboard = false;
                        terminal.capture.mouse = false;
                    }
                }
                SettingsAction::UpdateChannel(channel) => self.updater.select(channel, ctx),
                SettingsAction::UpdateCheck => self.updater.start_check(ctx),
                SettingsAction::CopyVersion => {
                    ctx.copy_text(crate::settings_dlg::version_info(self.updater.channel_label()));
                    self.toast("Version info copied");
                }
                SettingsAction::UpdateCancel => self.cancel_task(TaskId::Update),
                SettingsAction::UpdateReplaceUnknown(replace) => self.updater.replace_unknown = replace,
            }
        }
        if close {
            if let Some(size) = self.settings_win.as_ref().and_then(|w| w.win.inner_size(ctx)) {
                self.settings.settings_size = Some([size.x, size.y]);
                self.mark_settings_dirty();
            }
            self.settings_win = None;
        }
    }

    // ---------------------------------------------------------- themes --

    /// Makes `choice` the theme of its kind (the mode stays).
    fn select_theme(&mut self, ctx: &egui::Context, choice: ThemeChoice) {
        // The theme editor's preview, if open, is taken over and shown again.
        let editing = self.theme_preview.take();
        self.preview_theme(ctx, choice);
        self.confirm_theme(ctx);
        if let (Some(preview), Some(_)) = (editing, &self.theme_editor) {
            self.preview_theme(ctx, preview);
        }
    }

    /// Reads the themes folder again if it changed (at most once a second
    /// unless `now`), and updates the themes chosen from it.
    fn refresh_themes(&mut self, ctx: &egui::Context, now: bool) {
        if self.themes_dir.refresh(now) {
            self.sync_custom_themes(ctx);
        }
    }

    /// The custom themes: the folder's. A chosen one follows its file; if
    /// the file is gone, the built-in theme is used instead, and if it is
    /// now of the other kind, it is chosen for that kind.
    fn sync_custom_themes(&mut self, ctx: &egui::Context) {
        let customs = self.themes_dir.themes.clone();
        let mut repaint = false;
        // A chosen theme made the other kind (in the editor): chosen for
        // that kind instead, the built-in one taking its old place.
        let mut switched = None;
        for dark in [true, false] {
            let chosen = if dark { self.dark_theme.clone() } else { self.light_theme.clone() };
            if !matches!(chosen.source, ThemeSource::File(_)) {
                continue;
            }
            let fresh = self.themes_dir.themes.iter().find(|c| c.source == chosen.source && c.palette.dark == dark).cloned();
            let next = match fresh {
                Some(fresh) if fresh.palette == chosen.palette && fresh.name == chosen.name => continue,
                Some(fresh) => fresh,
                None => {
                    // Still a theme, of the other kind now (edited so)?
                    let other_kind = self.themes_dir.themes.iter().find(|c| c.source == chosen.source).cloned();
                    let (id, file) = if dark {
                        (self.settings.dark_theme, &mut self.settings.dark_theme_file)
                    } else {
                        (self.settings.light_theme, &mut self.settings.light_theme_file)
                    };
                    *file = None;
                    self.settings.save();
                    if let Some(moved) = other_kind {
                        let (was, now) = if dark { ("dark", "light") } else { ("light", "dark") };
                        self.toast(format!("{} is now your {now} theme; {} is your {was} theme again", moved.name, id.label()));
                        switched = Some(moved);
                    } else {
                        self.toast(format!("{} is no longer a theme; using {} instead", chosen.name, id.label()));
                    }
                    ThemeChoice::builtin(id)
                }
            };
            if dark {
                self.dark_theme = next;
            } else {
                self.light_theme = next;
            }
            repaint = true;
        }
        if let Some(moved) = switched {
            let name = match &moved.source {
                ThemeSource::File(path) => path.file_name().map(std::path::PathBuf::from),
                ThemeSource::BuiltIn(_) => None,
            };
            if moved.palette.dark {
                self.settings.dark_theme_file = name;
                self.dark_theme = moved;
            } else {
                self.settings.light_theme_file = name;
                self.light_theme = moved;
            }
            self.settings.save();
        }
        self.custom_themes = customs;
        if repaint {
            self.apply_theme(ctx);
        }
    }

    /// Shows the local folder `dir` in the active panel (with the cursor on
    /// `select`), and brings the main window to the front.
    fn show_local(&mut self, ctx: &egui::Context, dir: &std::path::Path, select: Option<String>) {
        let (idx, tab) = (self.active, self.sides[self.active].current);
        self.navigate_plugin(idx, tab, LOCAL, dir.to_string_lossy().into_owned(), None, select);
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Focus);
    }

    /// A new theme, a copy of `from` under a free name, in the theme editor.
    /// Its file is made, and it is chosen, when it is saved.
    fn copy_theme(&mut self, ctx: &egui::Context, from: ThemeChoice) {
        let dir = match crate::themes_dir::ensure() {
            Ok(dir) => dir,
            Err(e) => return self.toast(format!("Cannot make the themes folder: {e}")),
        };
        let taken: Vec<String> = ThemeId::ALL.iter().map(|id| id.label().to_owned())
            .chain(self.custom_themes.iter().map(|c| c.name.clone())).collect();
        let name = crate::themes_dir::copy_name(&from.name, taken.iter().map(String::as_str));
        // Where it will go: its file is made when it is first saved (see
        // `Editor::save`), so closing the editor unsaved leaves nothing.
        let path = crate::themes_dir::free_path(&dir, &name);
        let base = from.base();
        let copy = ThemeChoice { source: ThemeSource::File(path), name, palette: from.palette, base: Some(base) };
        self.open_theme_editor(ctx, &copy, true);
    }

    /// Asks before deleting the theme file `path`, as Delete asks about a
    /// file: to the trash, or for good only if its volume has none.
    fn ask_delete_theme(&mut self, ctx: &egui::Context, path: std::path::PathBuf) {
        if let Some(d) = &self.theme_deletion {
            if d.path == path {
                return d.win.focus(ctx);
            }
        }
        let trash = xcmd_plugin_local::trash::available(&path);
        let win = self.new_window(ctx, "Delete theme".to_owned());
        self.theme_deletion = Some(ThemeDeletion { path, trash, win, focus: true, has_focus: false });
    }

    /// Draws the question before deleting a theme, if asked, and deletes it
    /// on yes.
    fn show_theme_deletion(&mut self, ctx: &egui::Context, theme: &Theme) {
        let Some(d) = &mut self.theme_deletion else { return };
        let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
        let ThemeDeletion { path, trash, win, focus, has_focus } = d;
        let shown = win.show(ctx, &env, |ui, own_window| {
            // Escape cancels (inside the main window: while it has the keyboard).
            if (own_window || *has_focus) && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                return Some(false);
            }
            ui.spacing_mut().item_spacing = vec2(8.0, 0.0);
            let trash_name = crate::op_dlg::TRASH;
            let title = if *trash {
                format!("Move this theme to the {trash_name}?")
            } else {
                "Delete this theme permanently?".to_owned()
            };
            crate::dialog::heading(ui, theme, &title);
            crate::dialog::context_box(ui, theme, &path.display().to_string(), false);
            ui.add_space(10.0);
            let (note, color) = if *trash {
                (format!("You can restore it from the {trash_name}."), theme.muted)
            } else {
                ("It can't be restored.".to_owned(), theme.error)
            };
            ui.label(egui::RichText::new(note).size(12.5).color(color));
            ui.add_space(16.0);
            let go = if *trash {
                crate::dialog::Button::primary(crate::op_dlg::TO_TRASH)
            } else {
                crate::dialog::Button::danger("Delete")
            };
            let b = crate::dialog::footer(ui, theme, own_window, &[crate::dialog::Button::plain("Cancel"), go]);
            if std::mem::take(focus) {
                b[1].request_focus();
            }
            *has_focus = b.iter().any(|r| r.has_focus());
            if b[0].clicked() {
                Some(false)
            } else if b[1].clicked() {
                Some(true)
            } else {
                None
            }
        });
        let outcome = if shown.close_requested { Some(false) } else { shown.inner.flatten() };
        if let Some(yes) = outcome {
            let Some(d) = self.theme_deletion.take() else { return };
            if yes {
                self.delete_theme(ctx, &d.path, !d.trash);
            } else {
                self.announce("Cancelled");
            }
        }
    }

    /// Deletes the theme file `path` (asked already): to the trash, unless
    /// `permanent` or its volume has none. Its editor closes; if it was a
    /// chosen theme, the built-in one takes over (see `sync_custom_themes`).
    fn delete_theme(&mut self, ctx: &egui::Context, path: &std::path::Path, permanent: bool) {
        let name = self.theme_name(path);
        let trash = !permanent && xcmd_plugin_local::trash::available(path);
        let result = if trash { xcmd_plugin_local::trash::move_to_trash(path) } else { std::fs::remove_file(path) };
        match result {
            Ok(()) => {
                if self.theme_editor.as_ref().is_some_and(|e| e.e.path == path) {
                    self.theme_editor = None;
                    self.cancel_theme_preview(ctx);
                }
                self.refresh_themes(ctx, true);
                self.toast(if trash {
                    format!("Moved theme {name} to the {}", xcmd_plugin_local::trash::NAME)
                } else {
                    format!("Deleted theme {name}")
                });
            }
            Err(e) => self.toast(format!("Cannot delete theme {name}: {e}")),
        }
    }

    /// The theme file `old` was renamed to the editor's file: where it is a
    /// chosen theme, the setting follows it.
    fn theme_renamed(&mut self, old: &std::path::Path) {
        let Some(new) = self.theme_editor.as_ref().map(|e| e.e.path.clone()) else { return };
        let old_source = ThemeSource::File(old.to_owned());
        for dark in [true, false] {
            let (chosen, file) = if dark {
                (&mut self.dark_theme, &mut self.settings.dark_theme_file)
            } else {
                (&mut self.light_theme, &mut self.settings.light_theme_file)
            };
            if chosen.source == old_source {
                chosen.source = ThemeSource::File(new.clone());
                *file = new.file_name().map(std::path::PathBuf::from);
                self.settings.save();
            }
        }
        if let Some(preview) = &mut self.theme_preview {
            if preview.source == old_source {
                preview.source = ThemeSource::File(new);
            }
        }
    }

    /// A theme file's theme name, else its file name.
    fn theme_name(&self, path: &std::path::Path) -> String {
        let source = ThemeSource::File(path.to_owned());
        self.custom_themes.iter().find(|c| c.source == source).map_or_else(
            || path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            |c| c.name.clone(),
        )
    }

    /// Copies theme files (dropped on Settings) into the themes folder,
    /// never over a file that is there: under a free name instead.
    fn add_theme_files(&mut self, ctx: &egui::Context, paths: Vec<std::path::PathBuf>) {
        let dir = match crate::themes_dir::ensure() {
            Ok(dir) => dir,
            Err(e) => return self.toast(format!("Cannot make the themes folder: {e}")),
        };
        let mut added = 0;
        for path in paths {
            if path.parent() == Some(dir.as_path()) {
                continue;
            }
            let choice = match ThemeChoice::load(&path) {
                Ok(choice) => choice,
                Err(e) => {
                    self.toast(format!("Cannot add theme: {e}"));
                    continue;
                }
            };
            // Named after its theme, as the folder's files are.
            let target = crate::themes_dir::free_path(&dir, &choice.name);
            match std::fs::copy(&path, &target) {
                Ok(_) => added += 1,
                Err(e) => self.toast(format!("Cannot copy {}: {e}", path.display())),
            }
        }
        if added > 0 {
            self.refresh_themes(ctx, true);
            self.toast(format!("Added {}", crate::fmt::plural(added, "theme", "themes")));
        }
    }

    /// Opens the theme editor on `choice` (a theme file), or brings it to
    /// the front if it is already editing that file.
    /// `new`: it was just made (the window says "New theme").
    fn open_theme_editor(&mut self, ctx: &egui::Context, choice: &ThemeChoice, new: bool) {
        let ThemeSource::File(path) = &choice.source else { return };
        if let Some(editor) = &self.theme_editor {
            if &editor.e.path == path {
                return editor.win.focus(ctx);
            }
        }
        // Not its kind: Based on in the editor can change that.
        let title = if new { "New theme" } else { "Edit theme" }.to_owned();
        let win = DialogWindow::new(ctx, u64::MAX - 1, title).resizable(crate::theme_editor::SIZE, crate::theme_editor::MIN_SIZE);
        self.theme_editor = ThemeEditor::new(win, choice, new);
    }

    /// Does what the theme editor asks.
    fn editor_action(&mut self, ctx: &egui::Context, action: EditorAction) {
        match action {
            EditorAction::Preview(choice) => self.preview_theme(ctx, choice),
            // The folder's change shows the saved theme (and updates it
            // where it is chosen).
            EditorAction::Saved { renamed, first } => {
                // A chosen theme renamed with its file stays chosen.
                if let Some(old) = renamed {
                    self.theme_renamed(&old);
                }
                self.refresh_themes(ctx, true);
                // A new theme, saved: now it is a theme, and chosen.
                if first {
                    let path = self.theme_editor.as_ref().map(|e| ThemeSource::File(e.e.path.clone()));
                    if let Some(saved) = self.custom_themes.iter().find(|c| Some(&c.source) == path.as_ref()).cloned() {
                        self.select_theme(ctx, saved);
                    }
                }
            }
        }
    }

    /// Draws the theme editor, if open, and does what it asks.
    fn show_theme_editor(&mut self, ctx: &egui::Context, theme: &Theme) {
        let Some(editor) = &mut self.theme_editor else { return };
        let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
        let (actions, close) = editor.show(ctx, &env);
        for action in actions {
            self.editor_action(ctx, action);
        }
        if close {
            self.theme_editor = None;
            self.cancel_theme_preview(ctx);
        } else if self.settings_win.is_none() {
            self.refresh_themes(ctx, false);
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = &ui.ctx().clone();
        let theme = self.theme.clone();
        let tasks = self.tasks();
        let plugin_error = &self.plugin_errors[self.panel(self.active).plugin];
        let opening = self.mounting.get(&self.panel(self.active).uid)
            .map(|mount| format!("Opening {} — Esc to cancel", mount.name));
        let message = if let Some(err) = plugin_error {
            Some((err.as_str(), theme.error))
        } else if let Some(message) = &opening {
            Some((message.as_str(), theme.text))
        } else if let Some((message, _)) = &self.toast {
            Some((message.as_str(), theme.text))
        } else {
            None
        };
        let view = StatusView {
            tasks: &tasks,
            message,
            update: self.update_badge(),
        };
        let actions = self.status.show(ui, &theme, &view);
        for a in actions {
            match a {
                StatusAction::Run(cmd) => self.run(ctx, cmd),
                StatusAction::Update(click) => {
                    use crate::status::UpdateClick;
                    match click {
                        UpdateClick::Download => self.run(ctx, CommandId::DownloadUpdate),
                        UpdateClick::Cancel => self.cancel_task(TaskId::Update),
                        UpdateClick::Restart => self.run(ctx, CommandId::InstallUpdate),
                        // As far as it got: install again if downloaded, else download again.
                        UpdateClick::TryAgain if self.updater.downloaded() => self.run(ctx, CommandId::InstallUpdate),
                        UpdateClick::TryAgain => self.run(ctx, CommandId::DownloadUpdate),
                        UpdateClick::Details => self.open_settings(ctx, Some(Section::About)),
                    }
                    ctx.request_repaint();
                }
                StatusAction::Cancel(id) => { self.cancel_task(id); ctx.request_repaint(); }
                StatusAction::CancelAll => { self.cancel_all_tasks(); ctx.request_repaint(); }
                StatusAction::Announce(msg) => self.announce(msg),
            }
        }
        let text = self.plugin_errors[self.panel(self.active).plugin].clone().unwrap_or_else(|| self.announcement.clone());
        if !text.is_empty() {
            ctx.accesskit_node_builder(egui::Id::unique("xcmd-announce"), |b| {
                b.set_role(egui::accesskit::Role::Status);
                b.set_live(egui::accesskit::Live::Polite);
                b.set_label(text);
            });
        }
    }

    // ----------------------------------------------------------- tasks --

    /// Everything running in the background: folder reads and lazy column
    /// reads, per tab.
    fn tasks(&mut self) -> Vec<TaskInfo> {
        let pending = &self.pending;
        self.started.retain(|id, _| pending.contains_key(id));
        let mut out = Vec::new();
        for (si, side) in self.sides.iter().enumerate() {
            let side_name = if si == 0 { "Left panel" } else { "Right panel" };
            for (ti, p) in side.tabs.iter().enumerate() {
                let columns = p.listing.columns();
                let lazy: Vec<&str> = columns.defs.iter().filter(|c| c.lazy).map(|c| c.label.as_str()).collect();
                let details_title = if lazy.is_empty() {
                    "Reading file details".to_owned()
                } else {
                    format!("Reading {}", lazy.join(", ").to_lowercase())
                };
                let place =
                    if side.tabs.len() > 1 { format!("{side_name}, tab {}", ti + 1) } else { side_name.to_owned() };
                if let Some(mount) = self.mounting.get(&p.uid) {
                    out.push(TaskInfo {
                        id: TaskId::Mount(p.uid),
                        title: "Opening archive".to_owned(),
                        path: path::join(&p.display_path(), &mount.name, &p.sep),
                        place: place.clone(),
                        progress: "Preparing".to_owned(),
                        started: mount.started,
                    });
                }
                if let Some(req) = p.list_req {
                    if let Some(&started) = self.started.get(&req) {
                        let s = p.listing.stats();
                        out.push(TaskInfo {
                            id: TaskId::List(req),
                            title: "Reading folder".to_owned(),
                            path: p.display_path(),
                            place: place.clone(),
                            progress: fmt::plural(s.dirs + s.files, "item", "items"),
                            started,
                        });
                    }
                }
                let mut files = 0;
                let mut first: Option<Instant> = None;
                for (id, req) in &self.pending {
                    if let Pending::Details(uid, _, names) = req {
                        if *uid == p.uid {
                            files += names.len();
                            if let Some(&t) = self.started.get(id) {
                                first = Some(first.map_or(t, |f| f.min(t)));
                            }
                        }
                    }
                }
                for (id, req) in &self.pending {
                    let Pending::Size { uid, names, .. } = req else { continue };
                    let Some(&started) = self.started.get(id) else { continue };
                    if *uid != p.uid {
                        continue;
                    }
                    // So far, from what the rows show.
                    let (mut bytes, mut files) = (0u64, 0u64);
                    for r in names.iter().filter_map(|n| p.listing.row_by_name(n)) {
                        if let Some(f) = &r.folder_size {
                            bytes += f.bytes.as_i64().unwrap_or(0).max(0) as u64;
                            files += f.files;
                        }
                    }
                    let folders = if let [one] = names.as_slice() { one.clone() } else { fmt::plural(names.len(), "folder", "folders") };
                    out.push(TaskInfo {
                        id: TaskId::Size(*id),
                        title: format!("Calculating size of {folders}"),
                        path: p.display_path(),
                        place: place.clone(),
                        progress: format!("{}, {}", fmt::size(bytes), fmt::plural(files as usize, "file", "files")),
                        started,
                    });
                }
                if let Some(started) = first {
                    out.push(TaskInfo {
                        id: TaskId::Details(p.uid),
                        title: details_title.clone(),
                        path: p.display_path(),
                        place,
                        progress: fmt::plural(files, "file", "files"),
                        started,
                    });
                }
            }
        }
        for o in &self.ops {
            if let Some(req) = o.req {
                out.push(TaskInfo {
                    id: TaskId::Job(req),
                    title: o.dlg.running_title(),
                    path: o.dlg.path.clone(),
                    place: format!("{} window", o.dlg.op.verb()),
                    progress: o.dlg.progress_text(),
                    started: o.started,
                });
            }
        }
        for (si, side) in self.sides.iter().enumerate() {
            for (ti, p) in side.tabs.iter().enumerate() {
                let Some(r) = p.results.as_ref().filter(|r| r.is_running()) else { continue };
                let side_name = if si == 0 { "Left panel" } else { "Right panel" };
                let place = if side.tabs.len() > 1 { format!("{side_name}, tab {}", ti + 1) } else { side_name.to_owned() };
                out.push(TaskInfo {
                    id: TaskId::Find(p.uid),
                    title: "Finding files".to_owned(),
                    path: r.spec.root.clone(),
                    place,
                    progress: r.progress_text(),
                    started: r.started(),
                });
            }
        }
        for task in self.edits.tasks() {
            out.push(TaskInfo {
                id: TaskId::Edit(task.id),
                title: task.title,
                path: task.path,
                place: "Copy for editing".to_owned(),
                progress: task.progress,
                started: task.started,
            });
        }
        out.extend(self.compare_tasks());
        if let Some(d) = self.updater.download_task() {
            let progress = match (d.verifying, d.total) {
                (true, _) => "Verifying".to_owned(),
                (false, Some(total)) => format!("{} of {}", fmt::size(d.received), fmt::size(total)),
                (false, None) => fmt::size(d.received),
            };
            out.push(TaskInfo {
                id: TaskId::Update,
                title: "Downloading update".to_owned(),
                path: d.name,
                place: "Updates".to_owned(),
                progress,
                started: d.started,
            });
        }
        out.sort_by_key(|t| t.started);
        out
    }

    fn cancel_task(&mut self, task: TaskId) {
        match task {
            TaskId::Mount(uid) => { self.cancel_mount(uid); }
            TaskId::Edit(id) => {
                // Written back into an archive: that edit is stopped.
                for (req, _) in self.edit_saves.iter().filter(|(_, copy)| **copy == id) {
                    if let Some(flag) = self.archive_cancel.get(req) { flag.store(true, Ordering::Release); }
                }
                self.edits.cancel(id);
            }
            TaskId::List(req) => {
                let Some(Pending::List(uid)) = self.pending.remove(&req) else { return };
                if let Some(host) = self.request_plugins.get(&req).and_then(|&p| self.hosts[p].as_ref()) { host.cancel(req); }
                let Some(p) = self.tab_by_uid(uid) else { return };
                p.list_req = None;
                p.listing.cancel();
                p.refresh();
                let msg = format!("Stopped reading {}", p.display_path());
                self.toast(msg);
            }
            TaskId::Size(req) => {
                let Some(Pending::Size { uid, dir, names }) = self.pending.remove(&req) else { return };
                if let Some(host) = self.request_plugins.get(&req).and_then(|&p| self.hosts[p].as_ref()) { host.cancel(req); }
                self.sizes_stopped(uid, &dir, &names);
            }
            TaskId::Job(req) => {
                if let Some(k) = self.ops.iter().position(|o| o.req == Some(req)) {
                    self.op_action(k, OpAction::Stop);
                }
            }
            TaskId::Compare(id) => self.stop_compare_run(id),
            TaskId::Update => {
                if self.updater.cancel_download() {
                    self.toast("Update download cancelled");
                }
            }
            TaskId::Find(uid) => {
                if let Some(r) = self.tab_by_uid(uid).and_then(|p| p.results.as_ref()) {
                    r.stop();
                }
            }
            TaskId::Details(uid) => {
                let ids: Vec<u64> = self
                    .pending
                    .iter()
                    .filter(|(_, p)| matches!(p, Pending::Details(u, ..) if *u == uid))
                    .map(|(id, _)| *id)
                    .collect();
                let mut names = Vec::new();
                for id in ids {
                    if let Some(Pending::Details(_, _, n)) = self.pending.remove(&id) {
                        if let Some(host) = self.request_plugins.get(&id).and_then(|&p| self.hosts[p].as_ref()) { host.cancel(id); }
                        names.extend(n);
                    }
                }
                if let Some(p) = self.tab_by_uid(uid) {
                    // Rows on screen are asked for again (they are cheap and
                    // wanted); the rest of a lazy sort column is not.
                    p.details_paused = true;
                    for n in &names {
                        p.details_requested.remove(n);
                    }
                }
                self.toast("Stopped reading file details");
            }
        }
    }

    fn cancel_all_tasks(&mut self) {
        let tasks = self.tasks();
        if tasks.is_empty() {
            self.toast("No background tasks are running");
            return;
        }
        for t in &tasks {
            self.cancel_task(t.id);
        }
        self.toast(format!("Cancelled {}", fmt::plural(tasks.len(), "task", "tasks")));
    }
}

impl eframe::App for XcmdApp {
    /// The window background behind the panels: the theme's, so a seam
    /// between panels (at fractional display scaling, sizes land between
    /// pixels) shows nothing instead of eframe's default dark gray.
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = &ui.ctx().clone();
        self.updater.poll(ctx, self.settings.auto_restart_updates);
        {
            let theme = self.theme.clone();
            self.show_update_result(ctx, &theme);
        }
        if self.main_window.is_none() {
            self.main_window = owner::native_handle(frame);
        }
        // Follows the system's settings (once started, this does nothing).
        crate::system::watch(ctx, self.main_window);
        // A contrast theme or animations turned on or off: Windows said so,
        // or (in case it didn't) we're back from elsewhere. Then the styles
        // are made again.
        let back = ctx.input(|i| i.focused) && !self.was_focused;
        if (crate::system::changed() || back) && crate::system::refresh() {
            self.apply_theme(ctx);
        }
        // In System mode the OS can switch between light and dark at any
        // time. A contrast theme comes first, even before a theme preview.
        self.theme = match crate::system::high_contrast() {
            Some(c) => Theme::high_contrast(&c),
            None => match &self.theme_preview {
                // The preview, as `apply_theme` made it.
                Some(choice) if choice.palette.dark => self.shown.0.clone(),
                Some(_) => self.shown.1.clone(),
                None => Theme::current(ctx, &self.shown.0, &self.shown.1),
            },
        };
        self.process_events();
        // Back from another program: the folders shown may have changed
        // there, so the panels' local folders are read again (keeping the
        // cursor and selection); and items cut here may have been pasted
        // (moved) there, so their folder is read again too.
        let focused = ctx.input(|i| i.focused);
        if focused && !self.was_focused {
            self.refresh_on_focus();
            if let Some((plugin, dir)) = self.cut_from.clone() {
                self.reread_folder(plugin, &dir);
            }
        }
        self.was_focused = focused;
        for msg in self.opener.failures() {
            self.toast(msg);
        }
        self.poll_edits();
        for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
            if let Some(wait) = p.tick() {
                ctx.request_repaint_after(wait);
            }
        }
        self.sync_compare();
        if let Some((_, at)) = &self.toast {
            let stays = if self.toast_long { 10 } else { 4 };
            let left = Duration::from_secs(stays).saturating_sub(at.elapsed());
            if left.is_zero() {
                self.toast = None;
            } else {
                ctx.request_repaint_after(left);
            }
        }

        if ctx.input(|i| i.pointer.delta() != egui::Vec2::ZERO || i.pointer.any_pressed()) {
            self.mouse_mode = true;
        }
        // First: an open drive menu has the keyboard to itself.
        self.drive_menu(ctx);
        self.handle_keys(ctx);
        self.sync_compare();
        self.cancel_moved_mounts();
        self.follow_cursor();
        let theme = self.theme.clone();
        self.update_column_set_menus();
        // "Sort by …" for each sortable column of the active tab, "Show …
        // column" / "Hide … column" for each column but the name, and
        // "Column set: …" for each set of its plugin.
        let active_columns = self.panel(self.active).listing.columns().clone();
        let mut sort_commands: Vec<DynCommand> = active_columns
            .defs
            .iter()
            .enumerate()
            .filter(|(_, c)| c.sortable)
            .map(|(i, c)| DynCommand { id: CommandId::SortBy(i), title: format!("Sort by {}", c.label.to_lowercase()) })
            .collect();
        sort_commands.extend(active_columns.defs.iter().enumerate().filter(|(_, c)| can_hide(c)).map(|(i, c)| DynCommand {
            id: CommandId::ToggleColumn(i),
            title: format!("{} {} column", if c.visible { "Hide" } else { "Show" }, c.label),
        }));
        let menu = &self.panel(self.active).column_sets;
        if !menu.names.is_empty() {
            let sets = std::iter::once("Default").chain(menu.names.iter().map(String::as_str));
            sort_commands.extend(sets.enumerate().map(|(n, name)| DynCommand {
                id: CommandId::UseColumnSet(n),
                title: format!("Column set: {name}"),
            }));
        }
        // "Go to bookmark: …" for each bookmark.
        sort_commands.extend(self.settings.bookmarks.iter().enumerate().map(|(i, b)| DynCommand {
            id: CommandId::GoToBookmark(i),
            title: format!("Go to bookmark: {}", b.name),
        }));
        // "Undo multi-rename of …" for each batch in the log (read once the
        // palette is open).
        if self.palette.is_open() {
            let undo = self.undo_commands();
            sort_commands.extend(undo.into_iter().map(|(n, title)| DynCommand { id: CommandId::UndoMultiRenameBatch(n), title }));
        }
        if let Some(outcome) = self.palette.show(ctx, &theme, &sort_commands) {
            match outcome {
                Outcome::Run(cmd) => self.run(ctx, cmd),
                Outcome::GoTo(path) => self.navigate_input(self.active, path),
            }
        }

        self.show_prompts(ctx, &theme);
        self.show_theme_deletion(ctx, &theme);
        self.show_bookmark_forms(ctx, &theme);
        self.show_finds(ctx, &theme);
        self.show_multi_renames(ctx, &theme);
        self.show_properties(ctx, &theme);
        self.show_ops(ctx, &theme);
        let form_env = WindowEnv { theme: &theme, icon: &self.icon, main_window: self.main_window };
        self.plugin_forms.retain_mut(|form| form.show(ctx, &form_env));
        self.show_settings(ctx, &theme);
        self.show_theme_editor(ctx, &theme);
        self.show_viewers(ctx, &theme);
        if let Some(v) = self.focus_viewport.take() {
            ctx.send_viewport_cmd_to(v, egui::ViewportCommand::Focus);
        }
        self.status_bar(ui);
        self.update_terminal(ctx);
        self.show_terminal_windows(ctx, &theme);
        // A press on a splitter only resizes: no panel (or the quick view)
        // becomes the active one.
        let mut splitter_pressed = false;
        // The panels and the terminal share what is above the status bar.
        let region = ui.available_rect_before_wrap();
        // The splitter between the panels and the non-expanded terminal.
        let mut terminal_grip: Option<Rect> = None;
        let mut terminal_action = None;
        if self.settings.show_terminal && !self.terminal_expanded {
            // As many rows as asked for, while the panels keep their minimum.
            let room = region.height() - MIN_PANELS_H;
            let mut fits = crate::terminal::lines_for_height(ui, room);
            if fits > 1 && crate::terminal::height_for_lines(ui, fits) > room {
                fits -= 1;
            }
            let lines = if self.settings.interactive_terminal { self.settings.terminal_lines.min(fits).max(1) } else { 1 };
            // A command being typed that doesn't fit: shown whole for now,
            // as far as there is room; back to the set size on Enter.
            let grow = if self.settings.interactive_terminal && self.terminal_enabled() { self.active_terminal().map_or(1, |t| t.command_rows()) } else { 1 };
            let grow = grow.min(fits).max(1);
            // Exactly the terminal's height and the margins (2 + 2).
            let height = crate::terminal::height_for_lines(ui, lines.max(grow)) + 4.0;
            let shown = egui::Panel::bottom("terminal-line").show_separator_line(false).exact_size(height)
                .frame(egui::Frame::NONE.fill(theme.bg).inner_margin(Margin { left: 4, right: 4, top: 2, bottom: 2 }))
                .show(ui, |ui| self.show_terminal(ui, Some(lines), grow, &theme, None));
            terminal_action = shown.inner;
            let top = shown.response.rect.top();
            if self.settings.interactive_terminal {
                terminal_grip = Some(Rect::from_min_max(pos2(region.left(), top - 4.0), pos2(region.right(), top + 4.0)));
            }
        }
        if self.terminal_expanded {
            // The expanded terminal's top edge, under the tabs (the central
            // panel's 4 pt margin, then the tab bar): a thin strip just
            // inside the terminal, so it doesn't take presses from the tabs.
            let top = region.top() + 4.0 + crate::tabs::BAR_H;
            if top + 5.0 < region.bottom() {
                terminal_grip = Some(Rect::from_min_max(pos2(region.left(), top), pos2(region.right(), top + 5.0)));
            }
        }
        let mut terminal_line = None;
        if terminal_grip.is_some() || self.terminal_expanded {
            let grip = terminal_grip.unwrap_or(Rect::NOTHING);
            let blocked = crate::panel::dragged(ctx).is_some() || crate::tabs::dragging(ctx);
            let split = splitter_input(ui, grip, "xcmd-terminal-splitter-drag", blocked);
            splitter_pressed |= split.pressed;
            if split.double {
                // Back to one line.
                self.terminal_expanded = false;
                if !self.settings.show_terminal {
                    self.settings.show_terminal = true;
                    self.mark_settings_dirty();
                }
                if self.settings.terminal_lines != 1 {
                    self.settings.terminal_lines = 1;
                    self.mark_settings_dirty();
                }
            } else if let (true, Some(p)) = (split.dragging, split.pointer) {
                // The terminal's height with its top edge at the pointer, in
                // whole rows; past the panels' minimum, the whole window.
                let height = region.bottom() - 2.0 - p.y;
                if height > region.height() - MIN_PANELS_H {
                    if !self.terminal_expanded {
                        self.terminal_expanded = true;
                        self.terminal_focus = self.terminal_enabled();
                    }
                } else {
                    self.terminal_expanded = false;
                    // Expanded with Ctrl+O while the line was hidden: made
                    // smaller, it stays as the line below the panels.
                    if !self.settings.show_terminal {
                        self.settings.show_terminal = true;
                        self.mark_settings_dirty();
                    }
                    let n = crate::terminal::lines_for_height(ui, height).min(crate::settings::MAX_TERMINAL_LINES);
                    if n != self.settings.terminal_lines {
                        self.settings.terminal_lines = n;
                        self.mark_settings_dirty();
                    }
                }
            }
            if split.over || split.dragging {
                ctx.set_cursor_icon(CursorIcon::ResizeVertical);
            }
            // Expanded, the line is inside the terminal's top edge (the
            // strip's middle), below the active tab's border.
            if splitter_lit(ctx, "xcmd-terminal-splitter-hover", split.over, split.dragging) {
                terminal_line = Some((grip.center().y, theme.border_active));
            }
        }

        let mut actions: Vec<(usize, PanelAction)> = Vec::new();
        let mut tab_actions: Vec<(usize, TabAction)> = Vec::new();
        let mut pane_actions: Vec<viewer::Action> = Vec::new();
        let viewer_focus = self.viewer_focus;
        let diff_tabs = self.diff_tabs;
        if self.terminal_expanded {
            for side in 0..2 {
                self.panel_mut(side).external_drop = false;
            }
        } else {
            self.external_drops(ctx);
        }
        // Items dragged from a panel, if any (a drop onto a tab takes them).
        let dragged = crate::panel::dragged(ctx);
        let mut dropped = dragged.clone();
        let mut split = self.settings.split;
        let drives_open = self.drives.opened();
        let mut drive_buttons = self.drive_buttons;
        let compared = self.compare.as_ref().map(|_| [self.panel(0).uid, self.panel(1).uid]);
        let compare_bar = if self.terminal_expanded || self.diff.is_some() { None } else { self.compare_bar_view() };
        let mut diff_actions = Vec::new();
        let mut bar_actions = Vec::new();
        {
            let terminal_expanded = self.terminal_expanded;
            egui::CentralPanel::default()
                .frame(
                    // Little room below: the status bar's own margin is the rest
                    // of the gap (see `status::BAR_H`).
                    egui::Frame::NONE.fill(theme.bg).inner_margin(Margin { left: 4, right: 4, top: 4, bottom: 2 }),
                )
                .show(ui, |ui| {
                    let active = self.active;
                    let hover = self.mouse_mode;
                    // A tab of a plugin that failed offers to start it again.
                    for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
                        let off = self.settings.disabled_plugins.iter().any(|k| *k == self.plugin_keys[p.plugin]);
                        p.restartable = match p.plugin {
                            S3 | SFTP if off => Some("Enable the plugin"),
                            LOCAL | S3 | SFTP if self.plugin_errors[p.plugin].is_some() => Some("Restart the plugin"),
                            _ => None,
                        };
                    }
                    let sides = &mut self.sides;
                    let mounting = &self.mounting;
                    let pane = &mut self.pane;
                    let diff = &mut self.diff;
                    // Two panels with a splitter in the gap between them: drag it
                    // to resize, double-click it to make them equal again.
                    let mut full = ui.available_rect_before_wrap();
                    // Where the joined panels' surface goes (see below): under
                    // everything in them.
                    let frame = ui.painter().add(egui::Shape::Noop);
                    let bottom = full.bottom();
                    // Compare mode's bar, at the bottom of the joined panels.
                    if let Some(view) = &compare_bar {
                        let bar = Rect::from_min_max(pos2(full.left(), full.bottom() - compare_mode::BAR_H), full.max);
                        full.max.y = bar.top();
                        bar_actions = compare_mode::compare_bar(ui, bar, view, &theme);
                    }
                    let gap = 4.0;
                    let avail = (full.width() - gap).max(0.0);
                    let min_w = MIN_PANEL_W.min(avail / 2.0);
                    let left_w = (avail * split).clamp(min_w, avail - min_w);
                    let split_rect = Rect::from_min_max(pos2(full.left() + left_w, full.top()), pos2(full.left() + left_w + gap, full.bottom()));
                    let rects = [
                        Rect::from_min_max(full.min, pos2(split_rect.left(), full.bottom())),
                        Rect::from_min_max(pos2(split_rect.right(), full.top()), full.max),
                    ];
                    let mut terminal_tab = None;
                    // The splitter: the gap and the panels' borders beside it.
                    // What it reacts to is worked out here, from exactly this
                    // area: egui also gives a widget presses a few points beside
                    // it, which made the grab area spill well over the panels.
                    let grip_rect = split_rect.expand2(vec2(2.0, 0.0));
                    let (pointer, pressed, down, double) = ui.input(|i| {
                        (
                            i.pointer.latest_pos(),
                            i.pointer.primary_pressed(),
                            i.pointer.primary_down(),
                            i.pointer.button_double_clicked(egui::PointerButton::Primary),
                        )
                    });
                    // Not while items or a tab are dragged across it.
                    // Files compared inline in the panels: one column, no splitter.
                    let no_splitter = terminal_expanded || diff.as_ref().is_some_and(|d| d.is_inline());
                    let drag_id = splitter_drag_id();
                    let was_dragging = ui.ctx().data(|d| d.get_temp::<bool>(drag_id)).unwrap_or(false);
                    // Nor while the button is held since a press elsewhere
                    // (a scrollbar, a selection…): no hover, no grab.
                    let busy = down && !pressed && !was_dragging;
                    let over = !no_splitter && !busy && pointer.is_some_and(|p| grip_rect.contains(p))
                        && ui.rect_contains_pointer(grip_rect)
                        && dragged.is_none()
                        && !crate::tabs::dragging(ui.ctx());
                    let mut dragging = !no_splitter && down && was_dragging;
                    if pressed && over {
                        dragging = true;
                        splitter_pressed = true;
                    }
                    ui.ctx().data_mut(|d| d.insert_temp(drag_id, dragging));
                    if double && over {
                        split = DEFAULT_SPLIT;
                    } else if dragging {
                        if let Some(p) = pointer {
                            let w = (p.x - full.left() - gap / 2.0).clamp(min_w, avail - min_w);
                            if avail > 0.0 {
                                split = (w / avail).clamp(MIN_SPLIT, MAX_SPLIT);
                            }
                        }
                    }
                    if over || dragging {
                        ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
                    }
                    // With the quick view, it and the list beside it are one
                    // panel, and so are the two lists in compare mode: their
                    // surface and border are drawn round both (here, under
                    // them, once the lists' tabs are known).
                    let joined = !terminal_expanded && (pane.is_some() || compared.is_some());
                    let mut list_tabs: Vec<(f32, f32)> = Vec::new();
                    let mut panels_top = full.top();
                    if splitter_lit(ui.ctx(), "xcmd-splitter-hover", over, dragging) {
                        let x = split_rect.center().x;
                        ui.painter().vline(x, full.top() + 4.0..=full.bottom() - 4.0, Stroke::new(SPLITTER_LINE, theme.border_active));
                    }
                    for (i, rect) in rects.into_iter().enumerate() {
                        let mut col = ui.new_child(UiBuilder::new().max_rect(rect).layout(egui::Layout::top_down(egui::Align::Min)));
                        let col = &mut col;
                        let side = &mut sides[i];
                        let n = side.tabs.len();
                        let infos: Vec<TabInfo> = side
                            .tabs
                            .iter()
                            .map(|t| TabInfo {
                                icon: t.root_icon().map(|name| crate::tabs::RootIcon::from_name(Some(name))),
                                label: t.tab_label(),
                                path: t.display_path(),
                                loading: (t.listing.is_loading() && !t.needs_load) || mounting.contains_key(&t.uid),
                                drop_ok: dragged.as_ref().is_some_and(|d| t.can_accept_drop(d)),
                                drop_target: t.drop_target && (dragged.is_some() || t.external_drop),
                                filtered: t.listing.filter().is_some() || t.in_search(),
                                compared: compared.is_some_and(|c| c.contains(&t.uid)),
                            })
                            .collect();
                        // Under the quick view no tab is the current one: none is
                        // drawn joined to the viewer.
                        // (Files compared in the panels: a panel neither file
                        // comes from has no tab joined to them.)
                        let covered = if terminal_expanded {
                            i != active
                        } else {
                            pane.as_ref().is_some_and(|p| p.side == i) || (diff.is_some() && !diff_tabs[i])
                        };
                        let current = if covered { usize::MAX } else { side.current };
                        // The list with the keyboard is drawn active: not while
                        // the quick view has it.
                        let list_active = i == active && (!viewer_focus || terminal_expanded);
                        // Compare mode: both lists are one panel, so both
                        // current tabs are drawn active.
                        // Files compared in the panels: both current tabs are
                        // joined to the comparison, both drawn active.
                        let tabs_active = if diff.is_some() && !terminal_expanded {
                            diff_tabs[i]
                        } else {
                            list_active || (compared.is_some() && !terminal_expanded)
                        };
                        let bar = tab_bar(col, i, &infos, current, tabs_active, hover, drives_open == Some((i, true)), &theme);
                        tab_actions.extend(bar.actions.into_iter().map(|a| (i, a)));
                        drive_buttons[i] = bar.drives_button;
                        let attached = bar.attached;
                        side.cur_mut().tab_target = bar.current_target;
                        panels_top = col.available_rect_before_wrap().top();
                        if terminal_expanded {
                            if i == active { terminal_tab = attached; }
                            continue;
                        }
                        // Files compared: drawn across both, below.
                        if diff.is_some() {
                            list_tabs.extend(attached);
                            continue;
                        }
                        // The quick view covers this side's list.
                        if let Some(pane) = pane.as_mut().filter(|p| p.side == i) {
                            let look = Look { theme: &theme, focused: viewer_focus, in_window: false, attached: None, joined: true };
                            pane_actions.extend(pane.viewer.show(col, look));
                            continue;
                        }
                        let pos = (n > 1).then_some((side.current + 1, n));
                        let opening = mounting.contains_key(&side.cur().uid);
                        side.cur_mut().joined = joined;
                        side.cur_mut().drives_open = drives_open == Some((i, false));
                        if joined {
                            list_tabs.extend(attached);
                        }
                        for a in side.cur_mut().show(col, i, pos, attached, list_active, hover, opening, &theme) {
                            actions.push((i, a));
                        }
                    }
                    if let Some(d) = diff.as_mut().filter(|_| !terminal_expanded) {
                        // One panel across both, split where the splitter is.
                        let outer = Rect::from_min_max(pos2(full.left(), panels_top), pos2(full.right(), bottom));
                        ui.painter().set(frame, crate::panel::joined_surface(outer, &list_tabs, &theme));
                        let mut inner = ui.new_child(UiBuilder::new().max_rect(outer.shrink(1.0)).layout(egui::Layout::top_down(egui::Align::Min)));
                        diff_actions = d.show(&mut inner, &theme, (split_rect.left(), split_rect.right()));
                    } else if joined {
                        let outer = Rect::from_min_max(pos2(full.left(), panels_top), pos2(full.right(), bottom));
                        let strip = bottom - full.bottom();
                        ui.painter().set(frame, crate::panel::joined_outline(outer, &list_tabs, split_rect.left()..=split_rect.right(), strip, &theme));
                    }
                    // Claim presses on the splitter, last so it is on top of the
                    // panels' edges: they don't go to a row next to it (which
                    // would start dragging items) or anything else under it. What
                    // it does is decided above.
                    if terminal_expanded {
                        let top = (full.top() + crate::tabs::BAR_H).min(full.bottom());
                        let rect = Rect::from_min_max(pos2(full.left(), top), full.max);
                        let mut terminal_ui = ui.new_child(UiBuilder::new().max_rect(rect).layout(egui::Layout::top_down(egui::Align::Min)));
                        terminal_action = terminal_action.or(self.show_terminal(&mut terminal_ui, None, 1, &theme, terminal_tab));
                    } else if !no_splitter {
                        let _ = ui.interact(grip_rect, ui.scope_id().with("xcmd-splitter"), Sense::click_and_drag());
                    }
                });
        }
        // The terminal's splitter: drawn and claimed after the panels, so it
        // is on top of their edges (see the panels' splitter).
        if let Some(grip) = terminal_grip {
            if let Some((y, color)) = terminal_line {
                ui.painter().hline(region.left() + 4.0..=region.right() - 4.0, y, Stroke::new(SPLITTER_LINE, color));
            }
            let _ = ui.interact(grip, egui::Id::unique("xcmd-terminal-splitter"), Sense::click_and_drag());
        }
        if let Some(action) = terminal_action {
            self.terminal_action(ctx, action);
        }
        for a in bar_actions {
            self.compare_bar_action(a);
        }
        for a in diff_actions {
            self.diff_action(ctx, a);
        }
        if self.cancel_moved_mounts() {
            ctx.request_repaint();
        }
        self.drive_buttons = drive_buttons;
        if (split - self.settings.split).abs() > 1e-4 {
            self.settings.split = split;
            self.mark_settings_dirty();
        }

        for (i, a) in tab_actions {
            // A tab needs its list: files compared in the panels close.
            self.close_diff();
            self.active = i;
            self.viewer_focus = false;
            self.terminal_focus = false;
            match a {
                TabAction::Activate(t) => self.activate_tab(i, t),
                TabAction::Close(t) => self.close_tab(i, t),
                TabAction::Move { from, to } => self.move_tab(i, from, i, to),
                TabAction::MoveToOther { from, to } => self.move_tab(i, from, 1 - i, to),
                TabAction::New => {
                    let path = self.panel(i).listing.path.clone();
                    self.new_tab_at(i, path, None, true, true);
                }
                TabAction::Drives => self.toggle_drives(i, true, false, false),
                TabAction::Drop(t) => {
                    if let Some(items) = dropped.take() {
                        let dst = self.sides[i].tabs[t].listing.path.clone();
                        self.drop_items(ctx, i, dst, items);
                    }
                }
            }
            if self.terminal_expanded && self.terminal_enabled() {
                self.terminal_focus = true;
            }
        }
        if splitter_pressed {
            actions.retain(|(_, a)| !matches!(a, PanelAction::Focus));
            pane_actions.retain(|a| *a != viewer::Action::Focus);
        }
        // A click anywhere else takes the keyboard from the quick view.
        if ctx.input(|i| i.pointer.any_pressed()) && !splitter_pressed && !pane_actions.contains(&viewer::Action::Focus) {
            self.viewer_focus = false;
        }
        for a in pane_actions {
            self.terminal_focus = false;
            self.pane_action(ctx, a);
        }
        for (i, a) in actions {
            self.terminal_focus = false;
            self.viewer_focus = false;
            match a {
                PanelAction::Focus => self.active = i,
                PanelAction::GoTo => {
                    self.active = i;
                    self.run(ctx, CommandId::GoTo);
                }
                PanelAction::Drives => {
                    self.active = i;
                    self.toggle_drives(i, false, false, false);
                }
                PanelAction::Activate => {
                    self.active = i;
                    self.open_at_cursor(i);
                }
                PanelAction::OpenInNewTab { switch } => {
                    self.active = i;
                    // Background, like a browser; Shift: switched to.
                    self.open_in_new_tab(i, switch);
                }
                PanelAction::Drop { dst, items } => self.drop_items(ctx, i, dst, items),
                PanelAction::Sort(key) => {
                    let orderable = self.orderable_list(i);
                    let p = self.panel_mut(i);
                    let sort = next_sort(&p.sort, &key, orderable);
                    p.set_sort(sort);
                }
                PanelAction::ResizeColumn { key, width } => {
                    self.edit_columns(i, |p, d| p.set_width(d, &key, width));
                }
                PanelAction::ToggleColumn(key) => self.toggle_column(i, &key),
                PanelAction::MoveColumn { key, before } => {
                    self.edit_columns(i, |p, d| p.move_before(d, &key, before.as_deref()));
                }
                PanelAction::ResetColumns => self.reset_columns(i),
                PanelAction::ColumnSettings => self.open_column_settings(ctx, i),
                PanelAction::UseColumnSet(name) => self.use_column_set(i, name),
                PanelAction::ChangeSearch => {
                    self.active = i;
                    self.start_find(ctx);
                }
                PanelAction::SearchAgain => {
                    self.active = i;
                    self.refresh(i);
                }
                PanelAction::RestartPlugin => {
                    self.active = i;
                    let plugin = self.panel(i).plugin;
                    let key = self.plugin_keys[plugin].clone();
                    if self.settings.disabled_plugins.contains(&key) {
                        self.set_plugin_enabled(&key, true);
                    } else {
                        self.restart_plugin(plugin);
                    }
                }
            }
        }

        if let Some(outcome) = crate::os_drag::drag_finished() {
            if let Some((plugin, dir, count)) = self.drag_out_pending.take() {
                self.dragged_out_ended(plugin, &dir, count, outcome);
            }
        }
        if let Some(d) = &dragged {
            if !self.drag_out(ctx, d) {
                drag_label(ctx, d, &theme);
                drag_cursor(ctx);
            }
        } else {
            self.dragged_out = false;
        }
        // The mouse's back / forward buttons, in the panel they were pressed
        // over (a press there makes it the active one).
        let (back, fwd) = ctx.input(|i| {
            (i.pointer.button_pressed(egui::PointerButton::Extra1), i.pointer.button_pressed(egui::PointerButton::Extra2))
        });
        if (back || fwd) && !self.overlay_open() && !self.terminal_expanded {
            self.go_history(self.active, back);
        }

        self.finish_mounts_after_input(ctx);
        // Clicks and scrolling in either compared list, for the other one.
        if self.sync_compare() {
            ctx.request_repaint();
        }
        if self.follow_cursor() {
            ctx.request_repaint();
        }
        self.keep_focus_on_cursor(ctx);
        self.wheel_zoom(ctx);
        self.save_zoom_if_changed(ctx);
        self.track_window(ctx);
        self.request_details();
        update_title(ctx, &self.panel(self.active).listing.path);
    }
}

/// What a drop does: Copy, or Move with Shift held (Ctrl: copy).
fn drop_op(m: egui::Modifiers) -> Op {
    if m.shift && !m.command {
        Op::Move
    } else {
        Op::Copy
    }
}

/// While items are dragged: the pointer says whether they can be dropped
/// here (panels and tabs set the Copy pointer where they can), and whether
/// that copies or moves. On Windows it is the system's own drag pointer.
fn drag_cursor(ctx: &egui::Context) {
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
fn drag_label(ctx: &egui::Context, d: &DragItems, theme: &Theme) {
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

enum KeyAction {
    Move(Move),
    /// ← / →: the columns scrolled sideways (-1 / 1), if wider than the panel.
    ScrollColumns(f32),
    /// Shift+movement: move and select the range.
    Extend(Move),
    /// Insert (true: also move down) / Space.
    Toggle(bool),
    /// Deselects all, or with nothing selected clears the filter.
    Escape,
    Run(CommandId),
}

/// A key or text while the active panel's search box (searching or
/// filtering) takes what is typed.
#[derive(Debug, PartialEq)]
enum BoxInput {
    Text(String),
    Backspace,
    /// ↑ / ↓.
    Prev,
    Next,
    /// Insert.
    Toggle,
    /// Moves the caret or deletes: ← → Home End Del, Ctrl+← →; with Shift
    /// (true) selecting.
    Edit(EditKey, bool),
    /// Ctrl+A: all the text.
    SelectAll,
    /// Ctrl+C / Ctrl+X (and Shift+Del): the selected text to the clipboard.
    CopyText,
    CutText,
    Enter,
    Escape,
    /// Ctrl+F.
    Filter,
    /// Ctrl+S.
    Search,
    /// A key whose text follows as a Text event (letters, digits, Space,
    /// AltGr combinations), or a paste shortcut: nothing to do.
    Swallow,
    /// Any other key: the box closes (the filter stops taking typing) and
    /// the key does its usual job.
    Other,
}

/// What an input event means to the search box.
fn box_input(e: &egui::Event) -> Option<BoxInput> {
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

fn box_key(key: Key, m: Modifiers) -> BoxInput {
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
fn first_typed(events: &[egui::Event], held: Modifiers, mut after_alt_key: bool) -> Option<usize> {
    for (i, e) in events.iter().enumerate() {
        match e {
            egui::Event::Text(t) => {
                if !after_alt_key && starts_search(t) {
                    return Some(i);
                }
                after_alt_key = false;
            }
            egui::Event::Key { pressed: true, modifiers: m, .. } => {
                after_alt_key = m.alt && !m.command && event_action(e, held).is_some();
            }
            _ => {}
        }
    }
    None
}

fn starts_search(t: &str) -> bool {
    !t.is_empty() && !t.chars().any(char::is_control) && !matches!(t, "+" | "-" | "*" | " ")
}

/// What an input event does: keys through [`key_action`]. On Windows,
/// egui turns Shift+Delete (the old Cut shortcut) into a Cut event instead of
/// a key, so a Cut with Shift held (and not Ctrl, which is Ctrl+X) is
/// Shift+Delete here: there is no text to cut in the panels.
fn event_action(e: &egui::Event, held: Modifiers) -> Option<KeyAction> {
    match e {
        // With Shift, "." can arrive as ">", which has no key of its own:
        // Cmd+Shift+. (macOS) is found by the key's place instead.
        egui::Event::Key { key, physical_key, pressed: true, modifiers, .. } => key_action(*key, *modifiers)
            .or_else(|| physical_key.filter(|k| *k == Key::Period).and_then(|k| key_action(k, *modifiers))),
        egui::Event::Cut if held.shift && !held.command => key_action(Key::Delete, held),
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

/// The file (not a folder) named `name` among `rows`: of exactly that
/// name, or else the only one whose name differs just in case.
fn same_name<'r>(rows: impl Iterator<Item = &'r Row>, name: &str) -> Option<&'r Row> {
    let files: Vec<&Row> = rows.filter(|r| !r.entry.is_dir()).collect();
    if let Some(r) = files.iter().find(|r| r.entry.name == name) {
        return Some(*r);
    }
    let lower = name.to_lowercase();
    let mut alike = files.into_iter().filter(|r| r.entry.name.to_lowercase() == lower);
    match (alike.next(), alike.next()) {
        (Some(r), None) => Some(r),
        _ => None,
    }
}

/// Commands that leave files compared in the panels open: they don't need
/// a panel's list. Any other closes the comparison first.
fn keeps_diff(cmd: CommandId) -> bool {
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

/// The keyboard map. `command` is Ctrl on Windows/Linux and Cmd on macOS.
fn key_action(key: Key, m: Modifiers) -> Option<KeyAction> {
    use CommandId as C;
    use KeyAction::{Move as M, Run as R};
    if m.alt {
        return match key {
            // In compare mode: the previous / next changed file (else Alt+↑
            // goes up, as in Explorer).
            Key::ArrowUp if !m.command => Some(R(C::PrevChangedFile)),
            Key::ArrowDown if !m.command => Some(R(C::NextChangedFile)),
            Key::ArrowLeft if !m.command => Some(R(C::Back)),
            Key::ArrowRight if !m.command => Some(R(C::Forward)),
            // The drive menus, as in Total Commander.
            Key::F1 if !m.command => Some(R(C::DrivesLeft)),
            Key::F2 if !m.command => Some(R(C::DrivesRight)),
            // As in Dolphin and Midnight Commander.
            Key::Period if !m.command => Some(R(C::ToggleHidden)),
            // As in Total Commander.
            Key::Enter if m.shift && !m.command => Some(R(C::CalcSizes)),
            // As in Explorer and Total Commander.
            Key::Enter if !m.command => Some(R(C::Properties)),
            Key::F7 if !m.shift && !m.command => Some(R(C::FindFiles)),
            // Pack into archive, as in Total Commander.
            Key::F5 if !m.shift && !m.command => Some(R(C::Pack)),
            // Extract, as in Total Commander.
            Key::F9 if !m.shift && !m.command => Some(R(C::Extract)),
            _ => None,
        };
    }
    if m.command {
        return Some(match key {
            Key::P => R(C::ShowPalette), // Ctrl+P and Ctrl+Shift+P
            Key::L => R(C::GoTo),
            Key::R => R(C::Refresh),
            // Ctrl+H, as in GNOME, KDE and others. On macOS Cmd+H hides the
            // app, so there it is Cmd+Shift+., as in Finder.
            Key::H if !cfg!(target_os = "macos") => R(C::ToggleHidden),
            Key::Period if m.shift && cfg!(target_os = "macos") => R(C::ToggleHidden),
            Key::U => R(C::SwapPanels),
            Key::T if m.shift => R(C::ReopenTab),
            Key::A if m.shift => R(C::DeselectAll),
            Key::A => R(C::SelectAll),
            Key::T => R(C::NewTab),
            Key::W => R(C::CloseTab),
            Key::Tab if m.shift => R(C::PrevTab),
            Key::Tab => R(C::NextTab),
            Key::ArrowUp => R(C::OpenInNewTab),
            Key::ArrowLeft => R(C::FolderToLeft),
            Key::ArrowRight => R(C::FolderToRight),
            Key::Num1 => R(C::GoToTab(1)),
            Key::Num2 => R(C::GoToTab(2)),
            Key::Num3 => R(C::GoToTab(3)),
            Key::Num4 => R(C::GoToTab(4)),
            Key::Num5 => R(C::GoToTab(5)),
            Key::Num6 => R(C::GoToTab(6)),
            Key::Num7 => R(C::GoToTab(7)),
            Key::Num8 => R(C::GoToTab(8)),
            Key::Num9 => R(C::GoToTab(9)),
            Key::Q => R(C::Quit),
            // As in Total Commander; with Shift: undo the last one.
            Key::M if m.shift => R(C::UndoMultiRename),
            Key::M => R(C::MultiRename),
            // Finder's Get Info.
            Key::I if cfg!(target_os = "macos") && !m.shift => R(C::Properties),
            Key::Z if !m.shift => R(C::UndoProperties),
            Key::Comma => R(C::OpenSettings),
            Key::F if !m.shift => R(C::Filter),
            // Total Commander's directory hotlist key.
            Key::D if m.shift => R(C::ToggleBookmark),
            Key::D => R(C::Bookmarks),
            Key::S if !m.shift => R(C::Search),
            // Like browsers.
            Key::PageUp if m.shift => R(C::MoveTabLeft),
            Key::PageDown if m.shift => R(C::MoveTabRight),
            Key::PageUp => R(C::GoUp),
            Key::PageDown => R(C::OpenContainer),
            Key::F3 if m.shift => R(C::CompareFilesInPanels),
            Key::F3 => R(C::CompareFiles),
            Key::Home => M(Move::Home),
            Key::End => M(Move::End),
            _ => return None,
        });
    }
    use KeyAction::{Extend as E, Toggle as T};
    if m.shift {
        let extend = match key {
            Key::ArrowUp => Some(Move::Up),
            Key::ArrowDown => Some(Move::Down),
            Key::PageUp => Some(Move::PageUp),
            Key::PageDown => Some(Move::PageDown),
            Key::Home => Some(Move::Home),
            Key::End => Some(Move::End),
            _ => None,
        };
        if let Some(mv) = extend {
            return Some(E(mv));
        }
    }
    Some(match key {
        Key::Insert => T(true),
        Key::Space => T(false),
        Key::Escape => KeyAction::Escape,
        Key::F1 => R(C::ShowPalette),
        Key::F2 if m.shift => R(C::Compare),
        Key::F2 => R(C::Rename),
        Key::F3 if m.shift => R(C::QuickView),
        Key::F3 => R(C::View),
        Key::F4 if m.shift => R(C::EditNew),
        Key::F4 => R(C::Edit),
        Key::F5 if m.shift => R(C::CopyHere),
        Key::F5 => R(C::Copy),
        Key::F6 if m.shift => R(C::MoveHere),
        Key::F6 => R(C::Move),
        Key::F7 => R(C::NewFolder),
        Key::F8 | Key::Delete if m.shift => R(C::DeletePermanently),
        Key::F8 | Key::Delete => R(C::Delete),
        Key::Backspace => R(C::GoUp),
        Key::Enter if m.shift => R(C::RevealItem),
        Key::Enter => R(C::Open),
        Key::Tab => R(C::SwitchPanel),
        Key::ArrowUp => M(Move::Up),
        Key::ArrowDown => M(Move::Down),
        Key::PageUp => M(Move::PageUp),
        Key::PageDown => M(Move::PageDown),
        Key::Home => M(Move::Home),
        Key::End => M(Move::End),
        // As in Total Commander, when the columns don't fit.
        Key::ArrowLeft => KeyAction::ScrollColumns(-1.0),
        Key::ArrowRight => KeyAction::ScrollColumns(1.0),
        _ => return None,
    })
}

/// Ctrl+mouse wheel in a window (`ctx` while drawing it): one notch = one
/// 10 % step, like Ctrl+Plus/Minus (and browsers). Pixel-precise
/// wheels/touchpads step every ~50 px; a touchpad pinch zooms smoothly.
/// `acc`: wheel movement not yet turned into a step.
pub fn wheel_zoom(ctx: &egui::Context, acc: &mut f32) {
    let (notches, pinch) = ctx.input(|i| {
        let (mut notches, mut pinch) = (0.0_f32, 1.0_f32);
        for e in &i.events {
            match e {
                egui::Event::MouseWheel { unit, delta, modifiers, .. } if modifiers.command || modifiers.ctrl => {
                    notches += match unit {
                        egui::MouseWheelUnit::Line => delta.y,
                        egui::MouseWheelUnit::Page => delta.y * 3.0,
                        egui::MouseWheelUnit::Point => delta.y / 50.0,
                    };
                }
                egui::Event::Zoom(f) => pinch *= f,
                _ => {}
            }
        }
        (notches, pinch)
    });
    if notches == 0.0 && pinch == 1.0 {
        return;
    }
    // Computed here and set once: egui's zoom value only updates next frame.
    let mut zoom = ctx.zoom_factor();
    *acc += notches;
    let steps = acc.trunc();
    if steps != 0.0 {
        *acc -= steps;
        zoom = ((zoom + 0.1 * steps) * 10.0).round() / 10.0;
    }
    zoom = (zoom * pinch).clamp(MIN_ZOOM, MAX_ZOOM);
    if (zoom - ctx.zoom_factor()).abs() > 1e-4 {
        ctx.set_zoom_factor(zoom);
    }
}

fn update_title(ctx: &egui::Context, path: &str) {
    let id = egui::Id::unique("xcmd-title");
    let last: Option<String> = ctx.data(|d| d.get_temp(id));
    if last.as_deref() != Some(path) {
        let title = if path.is_empty() { "Cross Commander".to_owned() } else { format!("{path} — Cross Commander") };
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        ctx.data_mut(|d| d.insert_temp(id, path.to_owned()));
    }
}

/// Judges the destination typed in a Copy or Move dialog: `Ok` with a note
/// on what will happen, or `Err` with what's wrong. The plugin checks again.
#[allow(clippy::too_many_arguments)]
fn transfer_check(
    op: Op,
    rules: &NameRules,
    sep: &str,
    dir: &str,
    names: &[String],
    folders: &[String],
    to: &str,
    name: Option<&str>,
    empty_root: bool,
) -> crate::prompt::Check {
    if !op.is_transfer() {
        return Ok(None);
    }
    let to = to.trim();
    let verb = op.verb().to_lowercase();
    if to.is_empty() && !empty_root {
        return Err(format!("Type the folder to {verb} to"));
    }
    if let Some(n) = name {
        rules.check(n)?;
    }
    // Compare paths the way the file system does.
    let norm = |p: &str| {
        let p = p.trim_end_matches(['/', '\\']);
        if rules.case_sensitive { p.to_owned() } else { p.to_lowercase() }
    };
    let (to_n, dir_n) = (norm(to), norm(dir));
    for f in folders {
        let item = if dir.is_empty() && empty_root { format!("{sep}{f}") } else { path::join(dir, f, sep) };
        let item = norm(&item);
        if to_n == item || to_n.starts_with(&format!("{item}{sep}")) {
            return Err(format!("“{f}” can't be {} into itself", op.past()));
        }
    }
    if to_n != dir_n {
        return Ok(match (name, names) {
            (Some(n), [old]) if n != old => Some(format!("It will be named “{n}” there")),
            _ => None,
        });
    }
    // The same folder.
    match (op, name, names) {
        (Op::Move, Some(n), [old]) if n == old => Err(format!("“{old}” is in this folder already")),
        (Op::Move, Some(_), _) => Ok(Some("It will be renamed".to_owned())),
        (Op::Move, None, _) => Err("The items are in this folder already".to_owned()),
        (_, Some(n), [old]) if rules.same_name(n, old) => {
            Ok(Some("A copy is made next to it, with a number added to its name".to_owned()))
        }
        (_, Some(_), _) => Ok(None),
        _ => Ok(Some("Copies are made next to them, with a number added to their names".to_owned())),
    }
}

#[cfg(test)]
mod key_tests;
