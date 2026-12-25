//! Application state: two sides (left/right), each with one or more tabs;
//! plugins, a shared directory cache and the command palette.

use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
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
use xcmd_core::registry::{Launch, Registry};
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

mod archive_edits;
mod bookmarks;
mod columns;
mod compare_mode;
mod copy_differences;
mod drag_drop;
mod editing;
mod events;
mod extract;
mod find_files;
mod folder_sizes;
mod history;
mod item_icons;
mod keys;
mod links;
mod live;
mod mounts;
mod multi_rename;
mod open_path;
mod ops;
mod own_commands;
mod pack;
mod path_bar;
mod plugin_packages;
mod prompts;
mod properties;
mod secrets;
mod settings_window;
mod tasks;
mod terminals;
mod themes;
mod viewing;

pub use open_path::path_argument;

use drag_drop::{drag_cursor, drag_label};
use crate::keymap::{KeyAction, Keymap};
use keys::keeps_diff;
use multi_rename::OpenMultiRename;
use properties::{OpenProperties, UndoProps};

/// Listing cache limits: number of folders and estimated memory of their
/// rows (roughly 150–250 bytes per item, so ~600k items).
const CACHE_DIRS: usize = 400;
const CACHE_BYTES: usize = 128 * 1024 * 1024;
/// The slots of plugins: Local files first; the app's own places at 2
/// (a plugin that isn't there) and 4 (Bookmarks); the registry's other file
/// systems at 1, 3, 5, 6, 7…, in the order found; mounted archives after
/// them.
const LOCAL: usize = 0;
/// The Bookmarks location: a place the app lists itself, with no plugin
/// behind it (the bookmarks, each going to its folder in its plugin).
const BOOKMARKS: usize = 4;
const UNKNOWN: usize = 2;
/// The keys of the app's own places.
const UNKNOWN_KEY: &str = "xcmd.unknown";
const BOOKMARKS_KEY: &str = "xcmd.bookmarks";
/// The slots tests give their fixture plugins (as `with_hosts` takes them).
#[cfg(test)]
const S3: usize = 1;
#[cfg(test)]
const SFTP: usize = 3;
#[cfg(test)]
const MSSQL: usize = 5;

/// The slot of the registry's `n`th file system other than Local files.
fn file_system_slot(n: usize) -> usize {
    match n {
        0 => 1,
        1 => 3,
        n => n + 3,
    }
}

/// The file systems xcmd starts itself: their keys by slot, their manifest
/// members, and which slots they are (archives' mounts come and go after
/// them).
struct PluginSlots {
    keys: Vec<String>,
    exes: Vec<Option<xcmd_protocol::manifest::Executable>>,
    file_systems: Vec<usize>,
}

impl PluginSlots {
    fn from_registry(registry: &Registry) -> PluginSlots {
        let others: Vec<_> = registry.serving(xcmd_protocol::manifest::role::FILESYSTEM)
            .filter(|e| e.key != crate::settings::LOCAL_KEY)
            .collect();
        let len = 6.max(others.len().checked_sub(1).map_or(0, file_system_slot) + 1);
        let mut keys = vec![String::new(); len];
        let mut exes = vec![None; len];
        keys[UNKNOWN] = UNKNOWN_KEY.into();
        keys[BOOKMARKS] = BOOKMARKS_KEY.into();
        keys[LOCAL] = crate::settings::LOCAL_KEY.into();
        exes[LOCAL] = registry.entry(crate::settings::LOCAL_KEY).map(|e| e.exe.clone());
        let mut file_systems = vec![LOCAL];
        for (n, entry) in others.into_iter().enumerate() {
            let slot = file_system_slot(n);
            keys[slot] = entry.key.clone();
            exes[slot] = Some(entry.exe.clone());
            file_systems.push(slot);
        }
        PluginSlots { keys, exes, file_systems }
    }

    /// What tests' `with_hosts` gives: Local files, S3, SFTP and SQL Server
    /// at the slots of today's fixtures.
    #[cfg(test)]
    fn fixtures() -> PluginSlots {
        let keys = ["local.files", "s3.files", UNKNOWN_KEY, "sftp.files", BOOKMARKS_KEY, "mssql.servers"];
        let exe = |name: &str, icon: &str| Some(xcmd_protocol::manifest::Executable {
            roles: vec![xcmd_protocol::manifest::role::FILESYSTEM.into()],
            name: Some(name.into()),
            root_icon: Some(icon.into()),
            ..Default::default()
        });
        let exes = vec![
            exe("Local files", "drive"), exe("Amazon S3", "bucket"), None,
            exe("SFTP", "terminal"), None, exe("SQL Server", "database"),
        ];
        PluginSlots { keys: keys.map(String::from).into(), exes, file_systems: vec![LOCAL, S3, SFTP, MSSQL] }
    }
}

/// The packages built into xcmd: Local files, run by xcmd itself. Every
/// other plugin (archives too) is a package of its own.
pub fn built_in_packages() -> Vec<(xcmd_protocol::manifest::Manifest, Vec<(String, Launch)>)> {
    vec![xcmd_core::registry::local_package()]
}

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
        layouts: Vec::new(),
        root_item_icon: None,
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
        package: None,
        contribution: None,
        roles: Vec::new(),
        actions: Vec::new(),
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
    /// `link`: a new link in folder `dir`, for tab `uid` (hard or symbolic).
    Link { uid: u64, dir: String, hard: bool },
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
    /// Folder `dir`'s folders, as read so far, for the path being edited
    /// in tab `uid` to suggest from.
    PathNames { uid: u64, plugin: usize, dir: String, names: Vec<String> },
    /// A local folder shown, read again beside the panels.
    Reread(live::Reread),
}

/// What the open prompt dialog asks for.
enum PromptFor {
    /// The name of a new folder in folder `dir` of tab `uid`.
    NewFolder { uid: u64, dir: String },
    /// A new name for item `old` in folder `dir`.
    Rename { uid: u64, dir: String, old: String },
    /// The name of a new link to `target` (a full path) in folder `dir`,
    /// shown by tab `uid`: a hard link, or a symbolic one.
    Link { uid: u64, dir: String, target: String, hard: bool },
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
    /// Yes to installing plugin package `package`, which something the user
    /// did needs; `then` is done again once it is installed.
    InstallPlugin { package: String, then: plugin_packages::Offered },
}

impl PromptFor {
    /// The tab it is for, if any.
    fn uid(&self) -> Option<u64> {
        match self {
            PromptFor::NewFolder { uid, .. } | PromptFor::Rename { uid, .. } | PromptFor::Select { uid, .. }
            | PromptFor::NewFile { uid, .. } | PromptFor::Link { uid, .. } => Some(*uid),
            PromptFor::ColumnSet { tab, .. } => *tab,
            PromptFor::RemoveBookmarks { .. } | PromptFor::DeleteColumnSet { .. } | PromptFor::RestartToUpdate
            | PromptFor::InstallPlugin { .. } => None,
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

/// An operation's `dir`, `names` and `folders`, and the folder it goes to,
/// while one of its groups is worked on.
type WholeOp = (String, Vec<String>, Vec<String>, Option<String>);

/// The dialog of a Delete, Copy or Move of one item or several:
/// confirmation, then progress.
struct OpenOp {
    /// Tab it was started from, folder and items.
    uid: u64,
    plugin: usize,
    destination_plugin: usize,
    cross_cancel: Option<Arc<AtomicBool>>,
    /// Where answers go when a worker of xcmd's own asks (a copy between
    /// plugins, Extract); None: to the plugin.
    answers: Option<Sender<xcmd_core::clash::Answer>>,
    cross_move_source: Option<Arc<PluginHost>>,
    /// The items of such a move that were copied whole, which alone leave
    /// the archive; None: all of them.
    cross_move_complete: Option<Arc<Mutex<Vec<String>>>>,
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
    whole: Option<WholeOp>,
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
    /// A table's rows instead, when the cursor is on a table.
    grid: Option<crate::grid::Grid>,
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
    /// The file's first bytes, as read to find its plugin (for the offer of
    /// one when none here opens it).
    head: Vec<u8>,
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

/// The columns a tab of plugin `key` (described by `info`) shows at `path`,
/// whose `location` named layout `named`, in column set `set`: the
/// layout's (the top level's, a database's tables'), with its settings,
/// whatever set the tab picked; or its folders'.
fn columns_at(settings: &Settings, key: &str, info: &xcmd_protocol::PluginInfo, path: &str, named: Option<&str>, set: Option<&str>) -> Columns {
    let layout = info.layout_at(path, named);
    let declared = info.columns_in(layout.as_deref()).unwrap_or(&info.columns).to_vec();
    match settings.columns.get(key) {
        Some(sets) => Columns::with_prefs(declared, sets.prefs_at(set, layout.as_deref())),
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

/// An archive an installed archive plugin opens, by its name (as its
/// manifest's `match` says).
fn is_searchable_archive(name: &str) -> bool {
    crate::containers::opens_name(name)
}

impl Side {
    fn cur(&self) -> &Panel {
        &self.tabs[self.current]
    }
    fn cur_mut(&mut self) -> &mut Panel {
        &mut self.tabs[self.current]
    }
}

struct StartingPlugin {
    rx: Receiver<std::io::Result<PluginHost>>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for StartingPlugin {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

fn start_plugin_in_background(launch: &Launch, slot: usize, waker: Waker) -> std::io::Result<StartingPlugin> {
    let command = launch.command()?;
    let (tx, rx) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    thread::Builder::new().name(format!("xcmd-plugin-start-{slot}")).spawn(move || {
        let _wake_on_exit = crate::WakeOnDrop(waker.clone());
        let tx = tx;
        let result = PluginHost::spawn_cancellable(command, waker, &flag);
        let _ = tx.send(result);
    })?;
    Ok(StartingPlugin { rx, cancelled })
}

pub struct XcmdApp {
    hosts: Vec<Option<Arc<PluginHost>>>,
    plugin_errors: Vec<Option<String>>,
    starting_plugins: HashMap<usize, StartingPlugin>,
    home_tabs: HashSet<u64>,
    columns: Vec<Arc<Columns>>,
    plugin_keys: Vec<String>,
    /// Every package found, and how to start each executable.
    registry: Arc<Registry>,
    /// The manifest members of the file systems, by slot (None past them).
    plugin_exes: Vec<Option<xcmd_protocol::manifest::Executable>>,
    /// The slots of the file systems xcmd starts itself (Local files first).
    file_systems: Vec<usize>,
    mount_parents: Vec<Option<MountParent>>,
    mount_tx: Sender<MountResult>,
    mount_rx: Receiver<MountResult>,
    transfer_tx: Sender<Response>,
    own_commands: own_commands::OwnCommands,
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
    /// The layouts folders named when listed (plugin, path): their items'
    /// icons, for the tabs and dialogs that show those items.
    folder_layouts: HashMap<(usize, String), String>,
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
    /// Plugin packages being installed or removed (Settings → Plugins), by id.
    plugin_jobs: HashMap<String, plugin_packages::PluginJob>,
    /// Offers to install a plugin, to show at the next frame.
    offers: Vec<plugin_packages::Offer>,
    /// What to do again once a package installed from an offer is in.
    offered: HashMap<String, plugin_packages::Offered>,
    /// The key of the saved passwords (portable), once the master password
    /// was given this session; in memory only.
    secrets_key: Option<xcmd_core::secrets::Key>,
    /// Plugins waiting for that key.
    unlocks: Vec<secrets::Unlock>,
    /// The master password's dialog, if open.
    master_dialog: Option<secrets::MasterDialog>,
    /// Extract's choice of last time (this session).
    extract_own_folder: bool,
    /// The Settings window, while open (there is at most one).
    settings_win: Option<SettingsWindow>,
    /// The plugin (id) and column set the Columns setting shows, once one
    /// was picked there or "Column settings…" was chosen in a tab (else the
    /// active tab's).
    settings_columns: Option<(String, Option<String>)>,
    /// It shows the columns of the plugin's top level or of one of its
    /// layouts (by key; see `PluginInfo::layout_at`) instead of the set;
    /// with no plugin picked, as the active tab is.
    settings_layout: Option<String>,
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
    /// The folders shown are kept up to date.
    live: live::Live,
    /// The list of the active tab's history (Alt+↓), while it is open.
    history_menu: Option<history::HistoryMenu>,
    /// A path given on the command line, waiting for the local plugin.
    to_open: Option<std::path::PathBuf>,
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
    /// An egui menu or popup is open (a column's menu, a right-click
    /// one…), as the frame began: the keys are its, not the panels'.
    popup_open: bool,
    /// Where each side's ▾ was drawn last: the menu opens under it.
    drive_buttons: [Rect; 2],
    /// The last key pressed was an Alt shortcut (Alt+., Alt+←…): the text
    /// Windows makes of it (a ".") is not typing.
    after_alt_key: bool,
    /// What keys do in the panels.
    keymap: Keymap,
    /// The quick view, while open.
    pane: Option<Pane>,
    /// The quick view has the keyboard (Tab switches between it and the list).
    viewer_focus: bool,
    /// Viewer windows (F3), each showing one file.
    viewers: Vec<ViewerWindow>,
    /// Tables' rows (F3 on a table of a database).
    grids: Vec<crate::grid::GridWindow>,
    /// Removes the files made to view cells and streams decompressed,
    /// when the app ends.
    _scratch: crate::scratch::Scratch,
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

/// Is plugin `key` (a long key) turned off in Settings → Plugins: it, or
/// its whole package?
fn plugin_disabled_in(settings: &Settings, key: &str) -> bool {
    let package = xcmd_protocol::manifest::split_key(key).map(|(p, _)| p);
    settings.disabled_plugins.iter().any(|k| k == key || Some(k.as_str()) == package)
}

impl XcmdApp {
    pub fn new(ctx: &egui::Context, settings: Settings, restorer: Restorer, registry: Registry) -> Self {
        let context = ctx.clone();
        let waker: Waker = Arc::new(move || context.request_repaint());
        for problem in &registry.problems {
            eprintln!("xcmd: plugin: {problem}");
        }
        let slots = PluginSlots::from_registry(&registry);
        let registry = Arc::new(registry);
        crate::containers::set_registry(registry.clone());
        let hosts: Vec<Option<PluginHost>> = (0..slots.keys.len()).map(|_| None).collect();
        let mut errors: Vec<Option<String>> = vec![None; slots.keys.len()];
        let mut starting_plugins = HashMap::new();
        // Local files now; another file system when first needed (a tab
        // of it, the drive menu, going there), except those of saved tabs.
        let in_tabs: HashSet<&str> = settings.tabs.iter().flatten().map(|t| t.plugin.as_str()).collect();
        for &slot in &slots.file_systems {
            let key = &slots.keys[slot];
            // Not the ones turned off in Settings → Plugins.
            if slot != LOCAL && (plugin_disabled_in(&settings, key) || !in_tabs.contains(key.as_str())) {
                continue;
            }
            let Some(entry) = registry.entry(key) else {
                errors[slot] = Some("Local files plugin not found".to_owned());
                continue;
            };
            let name = entry.exe.name.clone().unwrap_or_else(|| key.clone());
            match start_plugin_in_background(&entry.launch, slot, waker.clone()) {
                Ok(starting) => { starting_plugins.insert(slot, starting); }
                Err(e) => errors[slot] = Some(format!("Could not start the {name} plugin: {e}")),
            }
        }
        let mut app = Self::with_plugins(ctx, settings, restorer, hosts, errors, slots, registry, starting_plugins);
        app.updater = crate::updater::Updater::new();
        app
    }

    #[cfg(test)]
    fn with_hosts<const N: usize>(
        ctx: &egui::Context,
        settings: Settings,
        restorer: Restorer,
        hosts: [Option<PluginHost>; N],
        plugin_errors: [Option<String>; N],
    ) -> Self {
        Self::with_plugins(ctx, settings, restorer, hosts.into(), plugin_errors.into(), PluginSlots::fixtures(), Arc::default(), HashMap::new())
    }

    fn with_plugins(
        ctx: &egui::Context,
        settings: Settings,
        restorer: Restorer,
        hosts: Vec<Option<PluginHost>>,
        plugin_errors: Vec<Option<String>>,
        slots: PluginSlots,
        registry: Arc<Registry>,
        starting_plugins: HashMap<usize, StartingPlugin>,
    ) -> Self {
        let PluginSlots { keys: plugin_keys, exes: plugin_exes, file_systems } = slots;
        let mut hosts = hosts;
        let mut plugin_errors = plugin_errors;
        crate::containers::set_disabled(&settings.disabled_plugins);
        // What the archive plugins open, asked now (in the background), so
        // the viewer knows a compressed stream from the first file shown.
        crate::containers::inspected();
        let (keymap, key_problems) = Keymap::new(&settings.keys);
        hosts.resize_with(plugin_keys.len(), || None);
        plugin_errors.resize_with(plugin_keys.len(), || None);
        crate::edit_menu::install(ctx);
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
        // The plugin's own description; the Bookmarks location's is the app's.
        let info_of = |i: usize| hosts[i].as_ref().map(|h| h.info.clone()).or_else(|| (i == BOOKMARKS).then(bookmarks_info));
        let columns: Vec<Arc<Columns>> = (0..plugin_keys.len()).map(|i| {
            let declared = info_of(i).map(|info| info.columns).unwrap_or_default();
            Arc::new(plugin_columns(&settings, &plugin_keys[i], declared, None))
        }).collect();

        // Restore the saved tabs (or one tab at home per side).
        let mut next_uid = 1;
        let mut home_tabs = HashSet::new();
        let mut sides = [0, 1].map(|side| {
            let mut saved = settings.tabs[side].clone();
            let default_home = saved.is_empty() && starting_plugins.contains_key(&LOCAL);
            if saved.is_empty() {
                saved.push(SavedTab::new(home.clone(), Sort::default()));
            }
            let tabs = saved
                .into_iter()
                .map(|SavedTab { path, sort, plugin, column_set, icon, back, forward }| {
                    let plugin_index = plugin_keys.iter().position(|key| *key == plugin).unwrap_or(UNKNOWN);
                    let info = info_of(plugin_index);
                    let error = plugin_errors[plugin_index].clone().or_else(|| {
                        (info.is_none() && !starting_plugins.contains_key(&plugin_index)).then(|| {
                            if plugin_disabled_in(&settings, &plugin) {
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
                                Some(info) => columns_at(&settings, &plugin, info, &path, None, column_set.as_deref()),
                                None => plugin_columns(&settings, &plugin, Vec::new(), column_set.as_deref()),
                            };
                            Listing::new(path, None, sort.clone(), settings.show_hidden, Arc::new(columns))
                        }
                    };
                    next_uid += 1;
                    let sep = info.as_ref().map(|i| i.sep.clone())
                        .unwrap_or_else(|| if plugin_index != LOCAL && plugin_index != UNKNOWN { "/".into() } else { std::path::MAIN_SEPARATOR.to_string() });
                    let mut p = Panel::new(next_uid, listing, sep.clone());
                    if default_home { home_tabs.insert(p.uid); }
                    p.plugin = plugin_index;
                    p.plugin_key = plugin;
                    if let Some(info) = &info { p.set_plugin_info(info); }
                    p.sort = sort;
                    p.column_set = column_set;
                    p.needs_load = error.is_none();
                    p.back = history::restored_visits(back, &plugin_keys);
                    p.forward = history::restored_visits(forward, &plugin_keys);
                    p.saved_icon = icon.as_deref().and_then(crate::drives::PlaceIcon::from_saved);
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
            plugin_errors,
            starting_plugins,
            home_tabs,
            columns,
            mount_parents: vec![None; plugin_keys.len()],
            plugin_keys,
            registry,
            plugin_exes,
            file_systems,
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
            live: live::Live::new(waker.clone()),
            own_commands: own_commands::OwnCommands::new(waker.clone()),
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
            folder_layouts: HashMap::new(),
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
            plugin_jobs: HashMap::new(),
            offers: Vec::new(),
            offered: HashMap::new(),
            secrets_key: None,
            unlocks: Vec::new(),
            master_dialog: None,
            pack_formats_rx: None,
            extract_own_folder: true,
            settings_win: None,
            settings_columns: None,
            settings_layout: None,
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
            history_menu: None,
            to_open: None,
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
            keymap,
            drives: Default::default(),
            popup_open: false,
            cut_from: None,
            was_focused: true,
            drive_buttons: [Rect::NOTHING; 2],
            pane: None,
            viewer_focus: false,
            viewers: Vec::new(),
            grids: Vec::new(),
            _scratch: crate::scratch::Scratch,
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
            if !app.starting_plugins.contains_key(&app.panel(side).plugin) {
                app.navigate(side, path, None);
            }
        }
        if let Some(error) = app.theme_error.clone() {
            app.toast(error);
        }
        if let Some(error) = app.font_error.clone() {
            app.toast(error);
        }
        if !key_problems.is_empty() {
            app.long_toast(format!("Keys in settings skipped: {}", key_problems.join("; ")));
        }
        app.read_own_commands();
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

    /// The layout of the folder the panel on `side` shows, if it has one:
    /// its plugin's top level, or a folder whose `location` named one
    /// (columns of their own, with settings of their own, and no column
    /// sets).
    fn layout_at(&self, side: usize) -> Option<String> {
        let p = self.panel(side);
        self.hosts.get(p.plugin).and_then(Option::as_ref).and_then(|h| h.info.layout_at(&p.listing.path, p.listing.layout.as_deref()))
    }

    /// Plugin `key`'s description: as a plugin with that id that is running
    /// answered `hello`, or, for an archive plugin, as it answered when
    /// asked without an archive. None if neither.
    fn plugin_info_by_key(&self, key: &str) -> Option<std::borrow::Cow<'_, xcmd_protocol::PluginInfo>> {
        use std::borrow::Cow;
        let running = (0..self.hosts.len().min(self.plugin_keys.len()))
            .find_map(|j| if self.plugin_keys[j] == key { self.hosts[j].as_ref() } else { None });
        match running {
            Some(host) => Some(Cow::Borrowed(&host.info)),
            None if crate::containers::is_container_key(key) => crate::containers::describe(key).map(|info| Cow::Owned((*info).clone())),
            None if key == BOOKMARKS_KEY => Some(Cow::Owned(bookmarks_info())),
            None => None,
        }
    }

    /// A plugin's name, by id.
    /// A plugin's icon, as the drive menu shows it (an archive plugin's:
    /// an archive).
    fn plugin_icon(&self, key: &str) -> crate::tabs::RootIcon {
        let running = (0..self.hosts.len().min(self.plugin_keys.len()))
            .find_map(|j| if self.plugin_keys[j] == key { self.hosts[j].as_ref() } else { None });
        match running {
            _ if crate::containers::is_container_key(key) => crate::tabs::RootIcon::Archive,
            _ if key == BOOKMARKS_KEY => crate::tabs::RootIcon::Bookmark,
            Some(host) => crate::tabs::RootIcon::from_name(host.info.root_icon.as_deref()),
            None => crate::tabs::RootIcon::from_name(self.plugin_exe(key).and_then(|e| e.root_icon.as_deref())),
        }
    }

    /// The manifest members of file system `key`, as found (also when it
    /// isn't running).
    fn plugin_exe(&self, key: &str) -> Option<&xcmd_protocol::manifest::Executable> {
        let slot = self.plugin_by_key(key)?;
        self.plugin_exes.get(slot)?.as_ref()
    }

    /// Plugin `key` (a long key) is turned off in Settings → Plugins: it,
    /// or its whole package.
    fn plugin_disabled(&self, key: &str) -> bool {
        plugin_disabled_in(&self.settings, key)
    }

    fn plugin_name(&self, key: &str) -> String {
        let running = (0..self.hosts.len().min(self.plugin_keys.len()))
            .find_map(|j| if self.plugin_keys[j] == key { self.hosts[j].as_ref() } else { None });
        match running {
            Some(host) => host.info.name.clone(),
            None if key == BOOKMARKS_KEY => "Bookmarks".into(),
            None if crate::containers::is_container_key(key) => crate::containers::keys_and_names().into_iter()
                .find_map(|(k, name)| (k == key).then_some(name))
                .unwrap_or_else(|| crate::containers::bundled_name(key)),
            None => self.plugin_exe(key).and_then(|e| e.name.clone()).unwrap_or_else(|| key.to_owned()),
        }
    }

    /// Starts file system `plugin` (one xcmd starts itself) again after it
    /// failed to start or stopped: as at startup; then its tabs are read
    /// again (the others when first shown), and the drive menu asks it for
    /// its places when next opened.
    fn restart_plugin(&mut self, plugin: usize) {
        if !self.file_systems.contains(&plugin) || self.hosts[plugin].is_some() || self.starting_plugins.contains_key(&plugin) {
            return;
        }
        let key = self.plugin_keys[plugin].clone();
        if plugin != LOCAL && self.plugin_disabled(&key) {
            return;
        }
        let name = self.plugin_name(&key);
        let command = self.registry.entry(&key).and_then(|e| e.launch.command().ok());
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
        self.finish_plugin_start(plugin, host);
        self.toast(format!("The {name} plugin started again"));
    }

    fn finish_plugin_start(&mut self, plugin: usize, host: PluginHost) {
        let key = self.plugin_keys[plugin].clone();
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
                if self.home_tabs.remove(&p.uid) && p.listing.path.is_empty() {
                    p.listing.path = info.home.clone();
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
        if plugin == LOCAL {
            self.open_waiting_path();
        }
        if self.drives.opened().is_some() {
            self.request_plugin_roots(plugin);
        }
    }

    fn poll_starting_plugins(&mut self) {
        let finished: Vec<_> = self.starting_plugins.iter().filter_map(|(&slot, starting)| {
            match starting.rx.try_recv() {
                Ok(result) => Some((slot, result)),
                Err(mpsc::TryRecvError::Disconnected) => Some((slot, Err(std::io::Error::other("startup thread stopped unexpectedly")))),
                Err(mpsc::TryRecvError::Empty) => None,
            }
        }).collect();
        for (slot, result) in finished {
            self.starting_plugins.remove(&slot);
            match result {
                Ok(host) => self.finish_plugin_start(slot, host),
                Err(error) => self.fail_plugin_start(slot, error),
            }
        }
    }

    fn fail_plugin_start(&mut self, slot: usize, error: std::io::Error) {
        let name = self.plugin_name(&self.plugin_keys[slot]);
        let message = format!("Could not start the {name} plugin: {error}");
        self.plugin_errors[slot] = Some(message.clone());
        for panel in self.sides.iter_mut().flat_map(|side| side.tabs.iter_mut()).filter(|p| p.plugin == slot) {
            panel.listing = Listing::failed(panel.listing.path.clone(), message.clone());
            panel.needs_load = false;
        }
        self.drives.failed(slot, message.clone());
        self.toast(message);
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
        if key == crate::settings::LOCAL_KEY || key == crate::settings::LOCAL_PACKAGE {
            return;
        }
        let was_on = !self.plugin_disabled(key);
        if on == was_on {
            return;
        }
        let package = xcmd_protocol::manifest::split_key(key).map(|(p, _)| p.to_owned());
        let off = &mut self.settings.disabled_plugins;
        if on {
            off.retain(|k| k != key && Some(k) != package.as_ref());
        } else {
            off.push(key.to_owned());
        }
        self.settings.save();
        crate::containers::set_disabled(&self.settings.disabled_plugins);
        crate::containers::inspect_again();
        // Pack's formats are asked again: the plugin's are offered, or not.
        self.pack_formats = None;
        self.pack_formats_rx = None;
        let name = self.plugin_name(key);
        let Some(plugin) = self.file_systems.iter().copied().find(|&p| p != LOCAL && self.plugin_keys[p] == key) else {
            return self.toast(format!("{name} {}", if on { "enabled" } else { "disabled" }));
        };
        if on {
            self.plugin_errors[plugin] = None;
            self.restart_plugin(plugin);
            return;
        }
        // Off: stopped as if it had exited, its tabs saying so.
        self.stop_plugin(plugin, format!("The {name} plugin is disabled in Settings → Plugins"));
        self.toast(format!("{name} disabled"));
    }

    /// Stops file system `plugin` as if it had exited: its terminals and
    /// forms go, what waits on it fails with `message`, and its tabs say so.
    fn stop_plugin(&mut self, plugin: usize, message: String) {
        self.starting_plugins.remove(&plugin);
        if let Some(host) = self.hosts[plugin].take() {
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
        }
        for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()).filter(|p| p.plugin == plugin) {
            p.listing = Listing::failed(p.listing.path.clone(), message.clone());
            p.needs_load = false;
        }
        self.plugin_errors[plugin] = None;
        self.drives.forget(plugin);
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

    /// Starts file system `plugin` if it isn't running yet and nothing
    /// keeps it from it (turned off, or it failed); whether it runs.
    fn ensure_started(&mut self, plugin: usize) -> bool {
        if self.hosts.get(plugin).is_some_and(Option::is_some) {
            return true;
        }
        let startable = self.file_systems.contains(&plugin)
            && self.plugin_errors[plugin].is_none()
            && !self.starting_plugins.contains_key(&plugin)
            && !self.plugin_disabled(&self.plugin_keys[plugin]);
        if startable {
            self.restart_plugin(plugin);
        }
        self.hosts.get(plugin).is_some_and(Option::is_some)
    }

    fn navigate_plugin(&mut self, idx: usize, tab: usize, plugin: usize, path: String, base: Option<String>, select: Option<String>) {
        self.ensure_started(plugin);
        if self.starting_plugins.contains_key(&plugin) {
            if self.sides[idx].tabs[tab].plugin != plugin || self.sides[idx].tabs[tab].listing.path != path || base.is_some() {
                self.toast(format!("{} plugin is still starting", self.plugin_keys[plugin]));
            }
            return;
        }
        // Going anywhere else in a compared tab ends compare mode (reading
        // its folder again doesn't).
        if !self.compare_nav && self.compared(self.sides[idx].tabs[tab].uid) {
            let p = &self.sides[idx].tabs[tab];
            if p.plugin != plugin || p.listing.path != path || base.is_some() || p.results.is_some() || p.next_search.is_some() {
                self.end_compare();
            }
        }
        if plugin == LOCAL {
            self.drop_rereads(&path);
        }
        let host = self.hosts[plugin].clone();
        let Some(info) = self.plugin_info(plugin) else {
            self.sides[idx].tabs[tab].history_nav = false;
            self.sides[idx].tabs[tab].next_search = None;
            self.toast(format!("{} plugin is not available", self.plugin_keys[plugin]));
            return;
        };
        if plugin != LOCAL || !path.is_empty() || base.is_some() {
            self.home_tabs.remove(&self.sides[idx].tabs[tab].uid);
        }
        // The Bookmarks location is one place, whose rows the app makes.
        let path = if plugin == BOOKMARKS { String::new() } else { path };
        let bookmark_items = (plugin == BOOKMARKS).then(|| self.bookmark_entries());
        // A plugin's list (SFTP's saved connections): its actions are
        // learnt, for F7 there.
        let at_list = path.is_empty() && !info.local && plugin != BOOKMARKS;
        // Any plugin's top level: its places are asked for, for their icons
        // (elsewhere once, as this may be one of them, or be below one).
        let ask_roots = plugin != BOOKMARKS && (path.is_empty() || !self.drives.knows(plugin));
        // A list the user puts in order (Alt+↑ / Alt+↓).
        let orderable = plugin == BOOKMARKS || (at_list && info.supports(op::REORDER));
        let outer_crumbs = self.mount_crumbs(plugin);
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
        // A folder whose layout lists its items in the plugin's order (a
        // database's kinds of objects) is shown so once its `location`
        // says so; read again, it keeps the user's sort.
        let entering = old_plugin != plugin || panel.listing.path != path;
        let ordered_here = !entering && info.ordered_in(panel.listing.layout.as_deref());
        panel.entering = entering;
        if entering {
            panel.saved_icon = None;
        }
        if orderable && entering {
            panel.sort = bookmark_order();
        } else if !orderable && !ordered_here && panel.sort.column == xcmd_core::listing::AS_LISTED {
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
            Arc::new(columns_at(&self.settings, &self.plugin_keys[plugin], &info, &path, None, panel.column_set.as_deref()));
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
        panel.outer_crumbs = outer_crumbs;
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
        // Rows kept from a folder whose `location` named a layout: their
        // values are that layout's.
        let columns = match cached.as_ref().and_then(|c| c.layout.as_deref()) {
            Some(named) => Arc::new(columns_at(&self.settings, &self.plugin_keys[plugin], &info, &path, Some(named), panel.column_set.as_deref())),
            None => columns,
        };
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
            self.learn_bookmarked_roots();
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
        if ask_roots {
            self.learn_roots(plugin);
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
        self.ensure_started(plugin);
        let Some(info) = self.plugin_info(plugin) else {
            self.toast(format!("{} plugin is not available", self.plugin_keys[plugin]));
            return;
        };
        let outer_crumbs = self.mount_crumbs(plugin);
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
        let columns = columns_at(&self.settings, &self.plugin_keys[plugin], &info, &path, None, set.as_deref());
        let listing = Listing::new(path.clone(), None, sort.clone(), self.show_hidden, Arc::new(columns));
        let mut tab = Panel::new(self.next_uid, listing, sep);
        tab.column_set = set;
        tab.plugin = plugin;
        tab.plugin_key = self.plugin_keys[plugin].clone();
        tab.set_plugin_info(&info);
        tab.mounted = self.mount_parents[plugin].is_some();
        tab.mount_name = self.mount_parents[plugin].as_ref().map(|parent| parent.name.clone());
        tab.mount_path = self.mount_parents[plugin].as_ref().map(|parent| parent.display.clone());
        tab.outer_crumbs = outer_crumbs;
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
            let columns = columns_at(&self.settings, &self.plugin_keys[plugin], &host.info, &path, None, set.as_deref());
            let listing = Listing::new(path.clone(), None, sort, self.show_hidden, Arc::new(columns));
            let mut replacement = Panel::new(self.next_uid, listing, sep);
            replacement.column_set = set;
            replacement.plugin = plugin;
            replacement.plugin_key = self.plugin_keys[plugin].clone();
            replacement.set_plugin_info(&host.info);
            replacement.mounted = self.mount_parents[plugin].is_some();
            replacement.mount_name = self.mount_parents[plugin].as_ref().map(|parent| parent.name.clone());
            replacement.mount_path = self.mount_parents[plugin].as_ref().map(|parent| parent.display.clone());
            replacement.outer_crumbs = self.mount_crumbs(plugin);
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
            Pending::Mkdir { .. } | Pending::Rename { .. } | Pending::Link { .. } | Pending::Op { .. } | Pending::Roots(_) => true,
            // A drive menu action: the side's, not the tab's (its form may still be open).
            Pending::RootAction { .. } | Pending::Reorder { .. } => true,
            // The windows' own.
            Pending::MrStep { .. } | Pending::MrBatch { .. } | Pending::MrDetails { .. } | Pending::MrList { .. } => true,
            Pending::PropsGet { .. } | Pending::PropsSize { .. } | Pending::PropsSet { .. } | Pending::PropsPrincipals { .. }
            | Pending::PropsMtime { .. } | Pending::PropsUndo { .. } => true,
            Pending::PathNames { uid, .. } => *uid != closed.uid,
            Pending::Reread(_) => true,
        });
        let path = closed.listing.path.clone();
        let history = [self.saved_visits(&closed.back), self.saved_visits(&closed.forward)];
        if !closed.in_search() && (closed.listing.row_count() > 0 || closed.listing.state == LoadState::Complete) {
            self.cache.put((closed.plugin, path.clone()), closed.listing.into_cached());
        }
        let saved = SavedTab::new(path, closed.sort.clone()).with_plugin(&closed.plugin_key).with_column_set(closed.column_set.as_deref()).with_history(history);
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

    fn close_other_tabs(&mut self, side: usize, keep: usize) {
        if keep >= self.sides[side].tabs.len() {
            return;
        }
        self.activate_tab(side, keep);
        let keep_uid = self.sides[side].tabs[keep].uid;
        loop {
            let tabs = &mut self.sides[side].tabs;
            let to_close = tabs.iter().rposition(|tab| tab.uid != keep_uid);
            let Some(to_close) = to_close else {
                break;
            };
            self.close_tab(side, to_close);
        }
    }

    fn close_tabs_to_the_right(&mut self, side: usize, from: usize) {
        if from >= self.sides[side].tabs.len() {
            return;
        }
        self.activate_tab(side, from);
        while self.sides[side].tabs.len() > from + 1 {
            self.close_tab(side, self.sides[side].tabs.len() - 1);
        }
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
                let (back, forward) = (history::restored_visits(tab.back, &self.plugin_keys), history::restored_visits(tab.forward, &self.plugin_keys));
                let p = self.panel_mut(side);
                (p.back, p.forward) = (back, forward);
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
        // Search results: to the item, in its folder (Shift+Enter opens it).
        let p = self.panel(idx);
        if p.results.is_some() && matches!(p.item(p.cursor), Some(Item::Row(_))) {
            return self.go_to_found(idx);
        }
        let p = self.panel(idx);
        let target = match p.item(p.cursor) {
            Some(Item::Up) => None,
            Some(Item::Row(r)) if r.entry.is_dir() => Some(p.child_path(&r.entry.name)),
            Some(Item::Row(r)) => {
                let (name, dir) = (r.entry.name.clone(), p.listing.path.clone());
                // Recognized archives: as folders, as Ctrl+PgDn does.
                // Anything else, with the system's app.
                if self.opens_as_folder(&name) {
                    let cursor = p.cursor_name();
                    return self.open_container(idx, dir, name, cursor);
                }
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

    /// Is this name recognized by an installed, available, or bundled
    /// archive provider? A missing or disabled provider must not make Enter
    /// open an archive with the system's app instead.
    fn opens_as_folder(&self, name: &str) -> bool {
        static ARCHIVES: std::sync::OnceLock<xcmd_protocol::manifest::Manifest> = std::sync::OnceLock::new();
        let bundled = ARCHIVES.get_or_init(|| {
            xcmd_protocol::manifest::Manifest::parse(include_str!("../../../packages/archives/plugin.json"))
                .expect("the archives package manifest")
        });
        self.registry.serving(xcmd_protocol::manifest::role::CONTAINER)
            .map(|e| &e.exe)
            .chain(bundled.executables().map(|(_, exe)| exe))
            .any(|exe| exe.container.as_ref().is_some_and(|rules| rules.matches_name(name)))
            || self.updater.catalog().iter().any(|entry| entry.opens(name, None))
    }

    /// Are the plugin's paths paths in this computer's file system?
    fn plugin_is_local(&self) -> bool {
        self.hosts[self.panel(self.active).plugin].as_ref().is_some_and(|h| h.info.local)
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
            let path = p.listing.path.clone();
            if !self.rereading(&path) {
                self.reread_quietly(&path);
            }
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
        for plugin in self.file_systems.clone() {
            // Opening the menu asks every file system for its places.
            self.ensure_started(plugin);
            if self.hosts[plugin].is_some() {
                self.request_plugin_roots(plugin);
            } else if self.starting_plugins.contains_key(&plugin) {
                self.drives.loading(plugin, &self.plugin_name(&self.plugin_keys[plugin]));
            } else if let Some(error) = &self.plugin_errors[plugin] {
                self.drives.loading(plugin, &self.plugin_keys[plugin]);
                self.drives.failed(plugin, error.clone());
            }
        }
    }

    fn request_plugin_roots(&mut self, plugin: usize) {
        let Some(host) = &self.hosts[plugin] else { return };
        if !host.info.supports(op::ROOTS) {
            self.drives.forget(plugin);
            return;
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
        self.drives.set_icons(plugin, &host.info);
        match host.send(&Request::Roots { id }) {
            Ok(()) => {
                self.pending.insert(id, Pending::Roots(plugin));
                self.request_plugins.insert(id, plugin);
            }
            Err(e) => self.drives.failed(plugin, e.to_string()),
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
    /// The panel on `side` shows a list with an order of its own: one the
    /// user orders, or a folder its plugin lists in order (`ordered`
    /// layouts). Name sorts A to Z, Z to A, then as listed again.
    fn listed_in_order(&self, side: usize) -> bool {
        let p = self.panel(side);
        self.orderable_list(side)
            || self.hosts.get(p.plugin).and_then(Option::as_ref).is_some_and(|h| h.info.ordered_in(p.listing.layout.as_deref()))
    }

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

    /// Asks plugin `plugin`, whose top level is being listed, for its
    /// places: their icons may have changed (a stick plugged in), and its
    /// actions are for F7 there. Not if they are being asked for.
    fn learn_roots(&mut self, plugin: usize) {
        if self.pending.values().any(|p| matches!(p, Pending::Roots(j) if *j == plugin)) {
            return;
        }
        let Some(host) = self.hosts.get(plugin).cloned().flatten() else { return };
        if !host.info.supports(op::ROOTS) {
            return;
        }
        let id = host.next_id();
        if host.send(&Request::Roots { id }).is_ok() {
            self.drives.loading(plugin, host.info.root_name.as_deref().unwrap_or(&host.info.name));
            self.drives.set_icons(plugin, &host.info);
            self.pending.insert(id, Pending::Roots(plugin));
            self.request_plugins.insert(id, plugin);
        }
    }

    // -------------------------------------------------------- bookmarks --

    /// The plugin with id `key`: one of those xcmd starts (not one opened
    /// for an archive).
    fn plugin_by_key(&self, key: &str) -> Option<usize> {
        self.file_systems.iter().copied().find(|&j| self.plugin_keys.get(j).is_some_and(|k| k == key))
    }

    /// What plugin `plugin` is, as it said in `hello`, or the Bookmarks
    /// location's description; None for a plugin that isn't running.
    fn plugin_info(&self, plugin: usize) -> Option<xcmd_protocol::PluginInfo> {
        match self.hosts.get(plugin)? {
            Some(host) => Some(host.info.clone()),
            None => (plugin == BOOKMARKS).then(bookmarks_info),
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

    /// Side and position of the tab with this uid.
    fn tab_index(&self, uid: u64) -> Option<(usize, usize)> {
        self.sides.iter().enumerate().find_map(|(si, s)| s.tabs.iter().position(|t| t.uid == uid).map(|ti| (si, ti)))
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
                self.read_own_commands();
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
                self.panel_mut(a).edit_path();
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
            CommandId::PackMove => self.start_pack_as(ctx, true),
            CommandId::Extract => self.start_extract(ctx),
            CommandId::CalcSizes => self.calculate_sizes_command(),
            CommandId::Compare => self.toggle_compare(),
            CommandId::CompareOnlyDifferences | CommandId::CompareIgnoreHour | CommandId::SelectDifferences => {
                self.compare_command(cmd)
            }
            CommandId::CopyDifferencesRight => self.start_copy_differences(ctx, true),
            CommandId::CopyDifferencesLeft => self.start_copy_differences(ctx, false),
            CommandId::NextChangedFile => self.go_to_changed_file(true),
            CommandId::PrevChangedFile => self.go_to_changed_file(false),
            CommandId::CopyToClipboard => self.copy_to_clipboard(false),
            CommandId::CutToClipboard => self.copy_to_clipboard(true),
            CommandId::Paste => self.paste(ctx, true),
            CommandId::NewFolder => self.start_new_folder(ctx),
            CommandId::SymbolicLink => self.start_link(ctx, false),
            CommandId::HardLink => self.start_link(ctx, true),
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
            CommandId::OwnCommand(i) => self.run_own_command(i),
            CommandId::NewOwnCommand => self.ask_new_command(ctx, crate::own_commands::OwnCommand::new("", "")),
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
            CommandId::FolderHistory => self.open_history(ctx),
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
                    let orderable = self.listed_in_order(a);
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

    /// The palette, a status bar popup or a dialog drawn inside the main
    /// window has the keyboard.
    fn overlay_open(&self) -> bool {
        self.palette.is_open()
            || self.status.is_open()
            || self.path_editing()
            // A dialog drawn inside the main window while its field has the keyboard.
            || self.prompts.iter().any(|o| o.win.embedded && o.prompt.has_focus)
            || self.bookmark_forms.iter().any(|o| o.win.embedded && o.form.has_focus)
            || self.own_commands.forms.iter().any(|o| o.win.embedded && o.form.has_focus)
            || self.finds.iter().any(|o| o.win.embedded && o.form.has_focus())
            || self.multi_rename_has_keyboard()
            || self.properties_have_keyboard()
            || self.ops.iter().any(|o| o.win.embedded && o.dlg.has_focus)
            || self.settings_win.as_ref().is_some_and(|w| w.win.embedded && w.has_focus())
            || self.theme_editor.as_ref().is_some_and(|w| w.win.embedded && w.e.has_focus)
            || self.theme_deletion.as_ref().is_some_and(|d| d.win.embedded && d.has_focus)
            || self.drives.is_open()
            || self.history_menu.is_some()
            || self.popup_open
            // A viewer window drawn inside the main window takes its keys.
            || self.viewers.iter().any(|w| w.win.embedded)
            || self.grids.iter().any(|w| w.win.embedded)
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
            self.sides[i].tabs.iter().filter(|p| !self.home_tabs.contains(&p.uid) || p.plugin != LOCAL || !p.listing.path.is_empty()).map(|p| {
                let mut plugin = p.plugin;
                let mut path = p.listing.path.clone();
                while let Some(parent) = &self.mount_parents[plugin] {
                    plugin = parent.plugin;
                    path = parent.dir.clone();
                }
                let icon = if plugin == p.plugin { self.tab_icon(p) } else { self.location_icon(plugin, &path) };
                SavedTab::new(path, p.sort.clone()).with_plugin(&self.plugin_keys[plugin]).with_column_set(p.column_set.as_deref()).with_icon(icon.saved())
                    .with_history([self.saved_visits(&p.back), self.saved_visits(&p.forward)])
            }).collect::<Vec<_>>()
        });
        let current = [0, 1].map(|i| {
            self.sides[i].tabs[..self.sides[i].current].iter()
                .filter(|p| !self.home_tabs.contains(&p.uid) || p.plugin != LOCAL || !p.listing.path.is_empty())
                .count().min(tabs[i].len().saturating_sub(1))
        });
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

    // ---------------------------------------------------------- themes --

    // ----------------------------------------------------------- tasks --
}

/// How long a press may be held and still be a click, set on each new press
/// (before egui reads it for the frame). egui's default (0.8 s) is for
/// touch screens, where holding still opens the context menu instead; with a
/// mouse, a button held a while and released in place is still a click.
fn click_hold_limit(ctx: &egui::Context, raw_input: &egui::RawInput) {
    let pressed = raw_input.events.iter().any(|e| matches!(e, egui::Event::PointerButton { pressed: true, .. }));
    if !pressed {
        return;
    }
    let touch = raw_input.events.iter().any(|e| matches!(e, egui::Event::Touch { phase: egui::TouchPhase::Start, .. }));
    let limit = if touch { egui::InputOptions::default().max_click_duration } else { f64::INFINITY };
    if ctx.options(|o| o.input_options.max_click_duration) != limit {
        ctx.options_mut(|o| o.input_options.max_click_duration = limit);
    }
}

impl eframe::App for XcmdApp {
    /// The window background behind the panels: the theme's, so a seam
    /// between panels (at fractional display scaling, sizes land between
    /// pixels) shows nothing instead of eframe's default dark gray.
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        crate::autoscroll::filter_input(ctx, raw_input);
        click_hold_limit(ctx, raw_input);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = &ui.ctx().clone();
        self.popup_open = egui::Popup::is_any_open(ctx) || crate::edit_menu::is_open(ctx);
        self.poll_starting_plugins();
        self.updater.poll(ctx, self.settings.auto_restart_updates);
        self.poll_plugin_jobs(ctx);
        self.show_offers(ctx);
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
            self.read_own_commands();
            if let Some((plugin, dir)) = self.cut_from.clone() {
                self.reread_folder(plugin, &dir);
            }
        }
        self.was_focused = focused;
        for msg in self.opener.failures() {
            self.toast(msg);
        }
        self.poll_own_commands();
        self.poll_edits();
        for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
            if let Some(wait) = p.tick() {
                ctx.request_repaint_after(wait);
            }
        }
        self.offer_for_searches();
        self.sync_compare();
        self.follow_folders(ctx);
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
        self.show_history(ctx);
        self.handle_keys(ctx);
        self.sync_compare();
        self.cancel_moved_mounts();
        self.follow_cursor();
        let theme = self.theme.clone();
        self.update_column_set_menus();
        // (What a context menu opened in this frame, or open, has.)
        if self.popup_open || ctx.input(|i| !i.events.is_empty()) {
            for side in 0..2 {
                let menu = self.own_menu(side);
                self.panel_mut(side).own_menu = menu;
            }
        }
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
        // The user's own commands, and "Undo multi-rename of …" for each
        // batch in the log (read once the palette is open).
        if self.palette.is_open() {
            sort_commands.extend(self.own_command_entries());
            let undo = self.undo_commands();
            sort_commands.extend(undo.into_iter().map(|(n, title)| DynCommand { id: CommandId::UndoMultiRenameBatch(n), title }));
        }
        if let Some(outcome) = self.palette.show(ctx, &theme, &self.keymap, &sort_commands) {
            match outcome {
                Outcome::Run(cmd) => self.run(ctx, cmd),
            }
        }

        self.show_prompts(ctx, &theme);
        self.show_theme_deletion(ctx, &theme);
        self.show_bookmark_forms(ctx, &theme);
        self.show_command_forms(ctx, &theme);
        self.show_finds(ctx, &theme);
        self.show_multi_renames(ctx, &theme);
        self.show_properties(ctx, &theme);
        self.show_ops(ctx, &theme);
        let form_env = WindowEnv { theme: &theme, icon: &self.icon, main_window: self.main_window };
        self.plugin_forms.retain_mut(|form| form.show(ctx, &form_env));
        self.show_secrets(ctx, &theme);
        self.show_settings(ctx, &theme);
        self.show_theme_editor(ctx, &theme);
        self.show_viewers(ctx, &theme);
        self.show_grids(ctx, &theme);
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
        for side in 0..2 {
            let p = self.panel(side);
            let icons = if !p.listing.path.is_empty() {
                Vec::new()
            } else if p.plugin == BOOKMARKS {
                self.bookmark_icons()
            } else {
                self.drives.place_icons(p.plugin)
            };
            let p = self.panel(side);
            let (location, folders) = (self.tab_icon(p), self.folder_icon(p.plugin, &p.listing.path));
            let p = self.panel_mut(side);
            p.place_icons = icons;
            p.location_icon = location;
            p.folders_icon = folders;
        }
        let tab_icons = [0, 1].map(|side: usize| -> Vec<crate::drives::PlaceIcon> {
            self.sides[side].tabs.iter().map(|t| self.tab_icon(t)).collect()
        });
        let mut drive_buttons = self.drive_buttons;
        let compared = self.compare.as_ref().map(|_| [self.panel(0).uid, self.panel(1).uid]);
        let compare_bar = if self.terminal_expanded || self.diff.is_some() { None } else { self.compare_bar_view() };
        // The keys of tabs whose file system the release offers to install.
        let offerable_keys: HashSet<String> = self.sides.iter().flat_map(|s| s.tabs.iter())
            .filter(|p| p.plugin == UNKNOWN && self.offered_file_system(&p.plugin_key).is_some())
            .map(|p| p.plugin_key.clone())
            .collect();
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
                    // A tab of a plugin that failed offers to start it again;
                    // one of a plugin not installed, to install it.
                    let (settings, keys) = (&self.settings, &self.plugin_keys);
                    for p in self.sides.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
                        let off = keys.get(p.plugin).is_some_and(|k| plugin_disabled_in(settings, k));
                        p.restartable = match p.plugin {
                            p if off && p != LOCAL && self.file_systems.contains(&p) => Some("Enable the plugin"),
                            p if self.file_systems.contains(&p) && self.plugin_errors[p].is_some() => Some("Restart the plugin"),
                            UNKNOWN if offerable_keys.contains(&p.plugin_key) => Some("Install the plugin"),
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
                            .zip(&tab_icons[i])
                            .map(|(t, &icon)| TabInfo {
                                icon,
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
                            match &mut pane.grid {
                                Some(grid) => pane_actions.extend(grid.show(col, look)),
                                None => pane_actions.extend(pane.viewer.show(col, look)),
                            }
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
            self.compare_bar_action(ctx, a);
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
                TabAction::CloseOthers(t) => self.close_other_tabs(i, t),
                TabAction::CloseRight(t) => self.close_tabs_to_the_right(i, t),
                TabAction::Reopen => self.reopen_tab(),
                TabAction::MoveLeft(t) => {
                    if t > 0 {
                        self.move_tab(i, t, i, t - 1);
                    }
                }
                TabAction::MoveRight(t) => {
                    if t + 1 < self.sides[i].tabs.len() {
                        self.move_tab(i, t, i, t + 1);
                    }
                }
                TabAction::MoveTabToOther(t) => {
                    let to = self.sides[1 - i].current + 1;
                    self.move_tab(i, t, 1 - i, to);
                }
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
                PanelAction::Crumb { plugin, path, select } => self.go_to_crumb(i, plugin, path, select),
                PanelAction::CrumbInNewTab { plugin, path, switch } => {
                    self.active = i;
                    self.new_tab_for_plugin(i, plugin, path, None, switch, false);
                }
                PanelAction::OpenPath(text) => {
                    self.active = i;
                    self.navigate_input(i, text);
                }
                PanelAction::PathNames { plugin, dir } => self.list_path_names(i, plugin, dir),
                PanelAction::Drives => {
                    self.active = i;
                    self.toggle_drives(i, false, false, false);
                }
                PanelAction::Activate => {
                    self.active = i;
                    self.open_at_cursor(i);
                }
                PanelAction::Command(command) => {
                    self.active = i;
                    self.run(ctx, command);
                }
                PanelAction::SystemContextMenu { name } => {
                    self.active = i;
                    let panel = self.panel(i);
                    let plugin = panel.plugin;
                    let dir = panel.listing.path.clone();
                    let full = path::join(&dir, &name, &panel.sep);
                    match crate::os_context_menu::show(self.main_window, &full) {
                        Ok(true) => self.reread_folder(plugin, &dir),
                        Ok(false) => {}
                        Err(error) => self.toast(format!("Can't open the system context menu: {error}")),
                    }
                }
                PanelAction::OpenInNewTab { switch } => {
                    self.active = i;
                    // Background, like a browser; Shift: switched to.
                    self.open_in_new_tab(i, switch);
                }
                PanelAction::Drop { dst, items } => self.drop_items(ctx, i, dst, items),
                PanelAction::Sort(key) => {
                    let orderable = self.listed_in_order(i);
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
                PanelAction::ErrorCopied => self.toast("Error copied"),
                PanelAction::RestartPlugin if self.panel(i).plugin == UNKNOWN => {
                    self.active = i;
                    let (key, uid) = (self.panel(i).plugin_key.clone(), self.panel(i).uid);
                    if let Some(package) = self.offered_file_system(&key) {
                        self.offer_plugin(package, "This tab".to_owned(), plugin_packages::Offered::Tab { uid });
                    }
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
        // Middle-button autoscroll outside the panels and the viewer.
        crate::autoscroll::finish(ctx, &theme);
        crate::edit_menu::finish(ctx);
    }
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

#[cfg(test)]
mod key_tests;
