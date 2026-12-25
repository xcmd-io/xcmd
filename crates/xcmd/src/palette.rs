//! Command palette (Ctrl+Shift+P / F1): fuzzy-searchable list of every
//! command, plus a "go to path" mode (Ctrl+L).

use crate::autoscroll::Area as _;
use eframe::egui::{
    self, text::LayoutJob, Align2, Color32, FontId, Id, Key, LayerId, Margin, Modifiers, Order, Sense, TextFormat,
};

use crate::keymap::Keymap;
use crate::theme::{Theme, ThemeMode};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CommandId {
    ShowPalette,
    Open,
    OpenContainer,
    GoUp,
    GoHome,
    /// The folder the tab showed before (Alt+←) / after (Alt+→).
    Back,
    Forward,
    /// The folders the tab showed, as a list (Alt+↓ outside compare mode).
    FolderHistory,
    /// From the other panel: the left (right) panel opens the folder under
    /// the cursor there (or that panel's folder, with the cursor on a file).
    /// From this panel: it shows the other panel's folder. As in Total
    /// Commander.
    FolderToLeft,
    FolderToRight,
    GoTo,
    Refresh,
    /// Copies the selection (or the item under the cursor) to the other
    /// panel's folder, after asking where to.
    Copy,
    /// Like Copy, but moves.
    Move,
    /// Copy, with the item's own folder as the destination (a copy under
    /// another name).
    CopyHere,
    /// Move, with the item's own folder as the destination (a rename that
    /// can also move it elsewhere).
    MoveHere,
    /// Packs the selection (or the item under the cursor) into a new
    /// archive in the other panel's folder, after asking its name and how.
    Pack,
    /// Pack, then delete the originals once the archive is written
    /// (Alt+Shift+F5).
    PackMove,
    /// Extracts the selected archives (or the one under the cursor) into
    /// the other panel's folder, after asking where and how.
    Extract,
    /// Adds up the sizes of the selected folders, or of all (Alt+Shift+Enter).
    CalcSizes,
    /// Compare mode (Shift+F2): the two panels' folders side by side as a
    /// diff, navigated together; again: back to the usual panels.
    Compare,
    /// Compare mode: list only the items that differ (again: all).
    CompareOnlyDifferences,
    /// Compare mode: times exactly an hour apart count as the same (again:
    /// they differ).
    CompareIgnoreHour,
    /// Compare mode: selects what is newer or only on each side.
    SelectDifferences,
    /// Compare mode: copies what is new or newer on one side to the other.
    CopyDifferencesRight,
    CopyDifferencesLeft,
    /// Compare mode: the cursor to the next / previous pair of files that
    /// differ (Alt+↓ / Alt+↑; outside compare mode Alt+↑ goes up).
    NextChangedFile,
    PrevChangedFile,
    /// The selected items to the clipboard, to paste in Explorer (or back here).
    CopyToClipboard,
    CutToClipboard,
    /// Files on the clipboard (from Explorer or xcmd) into this folder.
    Paste,
    /// Shows the file under the cursor in a viewer window (F3); with the
    /// quick view open, moves its file there.
    View,
    /// Opens or closes the quick view: the viewer in the other panel, which
    /// follows the cursor (Shift+F3).
    QuickView,
    /// Compares two files in a window (Ctrl+F3): two selected in the active
    /// panel, or else the file under the cursor in each panel (in compare
    /// mode: the pair under the cursor).
    CompareFiles,
    /// Compares the same files in the panels (Ctrl+Shift+F3); again:
    /// closes it.
    CompareFilesInPanels,
    /// Opens the file under the cursor in the editor chosen in Settings
    /// (F4); files of plugins are edited in a copy that is written back.
    Edit,
    /// Asks for the name of a file to edit, created empty if there is none
    /// (Shift+F4).
    EditNew,
    /// Asks for a name and creates a folder in the active panel.
    NewFolder,
    /// Asks for a name and creates a symbolic link to the item under the
    /// cursor in the other panel's folder (Ctrl+Shift+F5).
    SymbolicLink,
    /// Like SymbolicLink, but a hard link (files only).
    HardLink,
    /// Opens the Find files dialog for the active tab (Alt+F7).
    FindFiles,
    /// Opens the file under the cursor with the system's app, an archive
    /// too (Shift+Enter).
    RevealItem,
    /// Asks for a new name for the item under the cursor.
    Rename,
    /// Deletes the item under the cursor: to the trash where there is one.
    Delete,
    /// Deletes the item under the cursor permanently.
    DeletePermanently,
    SelectAll,
    DeselectAll,
    InvertSelection,
    /// Asks for a pattern and selects the matching items.
    SelectPattern,
    /// Asks for a pattern and deselects the matching items.
    DeselectPattern,
    /// Opens the search box in Search mode, empty (as typing in the list
    /// does, with the first character).
    Search,
    /// Opens quick search for a regular expression (`/`).
    RegexSearch,
    /// Opens the search box in Filter mode (only the items matching what is
    /// typed are shown).
    Filter,
    ClearFilter,
    SwitchPanel,
    /// The drive menu of the left (right) panel.
    DrivesLeft,
    DrivesRight,
    /// The active panel's drive menu, on its bookmarks (Ctrl+D).
    Bookmarks,
    /// Add bookmark…: asks for a folder to bookmark, at first the one the
    /// active panel shows.
    ToggleBookmark,
    /// Shows bookmark number n in the active panel (commands generated from
    /// the bookmarks).
    GoToBookmark(usize),
    /// Runs the user's own command number n (see `own_commands`).
    OwnCommand(usize),
    /// New command…: the form of a new one.
    NewOwnCommand,
    /// New names for the selected items (or all) from a pattern (Ctrl+M).
    MultiRename,
    /// Undoes the last multi-rename, after showing what it renames back
    /// (Ctrl+Shift+M).
    UndoMultiRename,
    /// Undoes batch n of the rename log, newest first (commands generated
    /// from the log).
    UndoMultiRenameBatch(usize),
    /// The Properties window of the selected items (Alt+Enter).
    Properties,
    /// The Properties window, on its Attributes or Permissions tab.
    ChangeAttributes,
    /// The system's own Properties window of the item (Windows).
    OpenSystemProperties,
    /// Puts back what the last change of properties replaced (Ctrl+Z).
    UndoProperties,
    SwapPanels,
    MirrorPanel,
    NewTab,
    OpenInNewTab,
    CloseTab,
    ReopenTab,
    NextTab,
    PrevTab,
    MoveTabLeft,
    MoveTabRight,
    /// The current tab to the other panel, after its current tab.
    MoveTabToOtherPanel,
    /// 1–8: that tab; 9: the last tab.
    GoToTab(u8),
    ToggleHidden,
    ToggleTerminal,
    ExpandTerminal,
    RestartTerminal,
    /// Sort by the active panel's column number n (commands generated from
    /// the plugin's columns).
    SortBy(usize),
    /// Shows or hides the active panel's column number n (display order).
    ToggleColumn(usize),
    /// The plugin's own columns again in the active panel.
    ResetColumns,
    /// Shows column set n in the active tab: 0 the default set, then the
    /// plugin's sets as menus list them.
    UseColumnSet(usize),
    /// Asks for the name of a new column set, a copy of the one shown.
    NewColumnSet,
    /// Renames, or deletes, the column set the active tab shows.
    RenameColumnSet,
    DeleteColumnSet,
    /// Opens the Settings window at the column settings.
    ColumnSettings,
    ToggleTheme,
    SetTheme(ThemeMode),
    ZoomIn,
    ZoomOut,
    ZoomReset,
    /// Opens the Settings window (or brings it to the front).
    OpenSettings,
    DownloadUpdate,
    InstallUpdate,
    ToggleAutoRestartUpdates,
    /// Opens the Settings window at the list of keyboard shortcuts.
    ShowShortcuts,
    /// Opens the background tasks popup in the status bar.
    ShowTasks,
    CancelAllTasks,
    Quit,
}

/// Every command with a fixed name (see [`CommandId::name`]), apart from
/// those with a parameter (tabs, themes).
const NAMED: &[CommandId] = {
    use CommandId as C;
    &[
        C::ShowPalette,
        C::Open,
        C::OpenContainer,
        C::GoUp,
        C::GoHome,
        C::Back,
        C::Forward,
        C::FolderHistory,
        C::FolderToLeft,
        C::FolderToRight,
        C::GoTo,
        C::Refresh,
        C::Copy,
        C::Move,
        C::CopyHere,
        C::MoveHere,
        C::Pack,
        C::PackMove,
        C::Extract,
        C::CalcSizes,
        C::Compare,
        C::CompareOnlyDifferences,
        C::CompareIgnoreHour,
        C::SelectDifferences,
        C::CopyDifferencesRight,
        C::CopyDifferencesLeft,
        C::NextChangedFile,
        C::PrevChangedFile,
        C::CopyToClipboard,
        C::CutToClipboard,
        C::Paste,
        C::View,
        C::QuickView,
        C::CompareFiles,
        C::CompareFilesInPanels,
        C::Edit,
        C::EditNew,
        C::NewFolder,
        C::SymbolicLink,
        C::HardLink,
        C::FindFiles,
        C::RevealItem,
        C::Rename,
        C::Delete,
        C::DeletePermanently,
        C::SelectAll,
        C::DeselectAll,
        C::InvertSelection,
        C::SelectPattern,
        C::DeselectPattern,
        C::Search,
        C::RegexSearch,
        C::Filter,
        C::ClearFilter,
        C::SwitchPanel,
        C::DrivesLeft,
        C::DrivesRight,
        C::Bookmarks,
        C::ToggleBookmark,
        C::NewOwnCommand,
        C::MultiRename,
        C::UndoMultiRename,
        C::Properties,
        C::ChangeAttributes,
        C::OpenSystemProperties,
        C::UndoProperties,
        C::SwapPanels,
        C::MirrorPanel,
        C::NewTab,
        C::OpenInNewTab,
        C::CloseTab,
        C::ReopenTab,
        C::NextTab,
        C::PrevTab,
        C::MoveTabLeft,
        C::MoveTabRight,
        C::MoveTabToOtherPanel,
        C::ToggleHidden,
        C::ToggleTerminal,
        C::ExpandTerminal,
        C::RestartTerminal,
        C::ResetColumns,
        C::NewColumnSet,
        C::RenameColumnSet,
        C::DeleteColumnSet,
        C::ColumnSettings,
        C::ToggleTheme,
        C::ZoomIn,
        C::ZoomOut,
        C::ZoomReset,
        C::OpenSettings,
        C::DownloadUpdate,
        C::InstallUpdate,
        C::ToggleAutoRestartUpdates,
        C::ShowShortcuts,
        C::ShowTasks,
        C::CancelAllTasks,
        C::Quit,
    ]
};

impl CommandId {
    /// The command's stable name, as settings save it (the keys of
    /// `[app.keys]`): kebab-case, such as `copy`, `go-to-tab-3` or
    /// `set-theme-dark`. Kept when a variant is renamed. `None` for
    /// commands about something made at run time (a bookmark, a column, a
    /// column set, an undo batch): they can't be saved.
    pub fn name(self) -> Option<std::borrow::Cow<'static, str>> {
        use CommandId as C;
        let name = match self {
            C::ShowPalette => "show-palette",
            C::Open => "open",
            C::OpenContainer => "open-container",
            C::GoUp => "go-up",
            C::GoHome => "go-home",
            C::Back => "back",
            C::Forward => "forward",
            C::FolderHistory => "folder-history",
            C::FolderToLeft => "folder-to-left",
            C::FolderToRight => "folder-to-right",
            C::GoTo => "go-to",
            C::Refresh => "refresh",
            C::Copy => "copy",
            C::Move => "move",
            C::CopyHere => "copy-here",
            C::MoveHere => "move-here",
            C::Pack => "pack",
            C::PackMove => "pack-move",
            C::Extract => "extract",
            C::CalcSizes => "calc-sizes",
            C::Compare => "compare",
            C::CompareOnlyDifferences => "compare-only-differences",
            C::CompareIgnoreHour => "compare-ignore-hour",
            C::SelectDifferences => "select-differences",
            C::CopyDifferencesRight => "copy-differences-right",
            C::CopyDifferencesLeft => "copy-differences-left",
            C::NextChangedFile => "next-changed-file",
            C::PrevChangedFile => "prev-changed-file",
            C::CopyToClipboard => "copy-to-clipboard",
            C::CutToClipboard => "cut-to-clipboard",
            C::Paste => "paste",
            C::View => "view",
            C::QuickView => "quick-view",
            C::CompareFiles => "compare-files",
            C::CompareFilesInPanels => "compare-files-in-panels",
            C::Edit => "edit",
            C::EditNew => "edit-new",
            C::NewFolder => "new-folder",
            C::SymbolicLink => "symbolic-link",
            C::HardLink => "hard-link",
            C::FindFiles => "find-files",
            C::RevealItem => "reveal-item",
            C::Rename => "rename",
            C::Delete => "delete",
            C::DeletePermanently => "delete-permanently",
            C::SelectAll => "select-all",
            C::DeselectAll => "deselect-all",
            C::InvertSelection => "invert-selection",
            C::SelectPattern => "select-pattern",
            C::DeselectPattern => "deselect-pattern",
            C::Search => "search",
            C::RegexSearch => "regex-search",
            C::Filter => "filter",
            C::ClearFilter => "clear-filter",
            C::SwitchPanel => "switch-panel",
            C::DrivesLeft => "drives-left",
            C::DrivesRight => "drives-right",
            C::Bookmarks => "bookmarks",
            C::ToggleBookmark => "toggle-bookmark",
            C::NewOwnCommand => "new-command",
            C::MultiRename => "multi-rename",
            C::UndoMultiRename => "undo-multi-rename",
            C::Properties => "properties",
            C::ChangeAttributes => "change-attributes",
            C::OpenSystemProperties => "open-system-properties",
            C::UndoProperties => "undo-properties",
            C::SwapPanels => "swap-panels",
            C::MirrorPanel => "mirror-panel",
            C::NewTab => "new-tab",
            C::OpenInNewTab => "open-in-new-tab",
            C::CloseTab => "close-tab",
            C::ReopenTab => "reopen-tab",
            C::NextTab => "next-tab",
            C::PrevTab => "prev-tab",
            C::MoveTabLeft => "move-tab-left",
            C::MoveTabRight => "move-tab-right",
            C::MoveTabToOtherPanel => "move-tab-to-other-panel",
            C::ToggleHidden => "toggle-hidden",
            C::ToggleTerminal => "toggle-terminal",
            C::ExpandTerminal => "expand-terminal",
            C::RestartTerminal => "restart-terminal",
            C::ResetColumns => "reset-columns",
            C::NewColumnSet => "new-column-set",
            C::RenameColumnSet => "rename-column-set",
            C::DeleteColumnSet => "delete-column-set",
            C::ColumnSettings => "column-settings",
            C::ToggleTheme => "toggle-theme",
            C::ZoomIn => "zoom-in",
            C::ZoomOut => "zoom-out",
            C::ZoomReset => "zoom-reset",
            C::OpenSettings => "open-settings",
            C::DownloadUpdate => "download-update",
            C::InstallUpdate => "install-update",
            C::ToggleAutoRestartUpdates => "toggle-auto-restart-updates",
            C::ShowShortcuts => "show-shortcuts",
            C::ShowTasks => "show-tasks",
            C::CancelAllTasks => "cancel-all-tasks",
            C::Quit => "quit",
            C::GoToTab(n) => return Some(format!("go-to-tab-{n}").into()),
            C::SetTheme(mode) => return Some(format!("set-theme-{}", mode.as_str()).into()),
            C::GoToBookmark(_) | C::OwnCommand(_) | C::UndoMultiRenameBatch(_) | C::SortBy(_) | C::ToggleColumn(_) | C::UseColumnSet(_) => return None,
        };
        Some(name.into())
    }

    /// The command named `name` (see [`CommandId::name`]).
    pub fn from_name(name: &str) -> Option<CommandId> {
        if let Some(n) = name.strip_prefix("go-to-tab-") {
            // Only as `name` writes it: not "03" or "+3".
            return n.parse::<u8>().ok().filter(|k| (1..=9).contains(k) && k.to_string() == n).map(CommandId::GoToTab);
        }
        if let Some(mode) = name.strip_prefix("set-theme-") {
            return [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark]
                .into_iter()
                .find(|m| m.as_str() == mode)
                .map(CommandId::SetTheme);
        }
        NAMED.iter().copied().find(|c| c.name().as_deref() == Some(name))
    }
}

pub struct Command {
    pub id: CommandId,
    pub title: &'static str,
    /// What else runs it, as the keyboard settings list it after its keys
    /// in the keymap: keys the panels take apart from the keymap (the
    /// clipboard's, zoom, typed `+`…), the mouse, or words ("or start
    /// typing"). "Ctrl" is the command key (Cmd on macOS).
    pub hints: &'static str,
}

impl Command {
    /// Its keys in `keymap`, then its hints, as they are pressed on this
    /// system (Cmd on macOS): "Alt+←, Mouse back".
    pub fn shown_keys(&self, keymap: &Keymap) -> String {
        let mut keys: Vec<String> = keymap.keys_of(self.id).map(|k| k.label()).collect();
        if !self.hints.is_empty() {
            keys.push(self.shown_hints());
        }
        keys.join(", ")
    }

    /// Its hints as pressed on this system (Cmd on macOS).
    pub fn shown_hints(&self) -> String {
        if cfg!(target_os = "macos") { self.hints.replace("Ctrl", "Cmd") } else { self.hints.to_owned() }
    }

    /// Where the Keyboard settings list it (see [`SHORTCUT_GROUPS`]).
    pub fn group(&self) -> usize {
        use CommandId as C;
        match self.id {
            C::Open | C::OpenContainer | C::GoUp | C::GoTo | C::GoHome | C::Back | C::Forward | C::FolderHistory | C::Refresh
            | C::Bookmarks | C::ToggleBookmark | C::DrivesLeft | C::DrivesRight => 0,
            C::Copy | C::Move | C::CopyHere | C::MoveHere | C::Pack | C::PackMove | C::Extract | C::CalcSizes | C::CopyToClipboard
            | C::CutToClipboard | C::Paste | C::Edit | C::EditNew | C::NewFolder | C::SymbolicLink | C::HardLink | C::Rename
            | C::MultiRename | C::NewOwnCommand
            | C::UndoMultiRename | C::Delete | C::DeletePermanently | C::Properties | C::ChangeAttributes
            | C::OpenSystemProperties | C::UndoProperties => 1,
            C::SelectAll | C::DeselectAll | C::InvertSelection | C::SelectPattern | C::DeselectPattern => 2,
            C::Search | C::RegexSearch | C::Filter | C::ClearFilter | C::FindFiles | C::RevealItem => 3,
            C::NewTab | C::OpenInNewTab | C::CloseTab | C::ReopenTab | C::NextTab | C::PrevTab | C::MoveTabLeft
            | C::MoveTabRight | C::MoveTabToOtherPanel => 4,
            C::SwitchPanel | C::FolderToLeft | C::FolderToRight | C::SwapPanels | C::MirrorPanel | C::ToggleHidden => 5,
            C::View | C::QuickView | C::CompareFiles | C::CompareFilesInPanels | C::Compare | C::NextChangedFile
            | C::PrevChangedFile => 6,
            C::ToggleTerminal | C::ExpandTerminal | C::RestartTerminal => 7,
            _ => 8,
        }
    }
}

/// The Keyboard settings' groups, in order (see [`Command::group`]).
pub const SHORTCUT_GROUPS: [&str; 9] =
    ["Navigation", "Files", "Selection", "Search and filter", "Tabs", "Panels", "View and compare", "Terminal", "Window"];

/// A command made at run time (e.g. "Sort by version" from a plugin column).
pub struct DynCommand {
    pub id: CommandId,
    pub title: String,
}

/// A command as listed in the palette: static or generated.
#[derive(Clone, Copy)]
struct Entry<'a> {
    id: CommandId,
    title: &'a str,
    keys: &'a str,
}

pub const COMMANDS: &[Command] = &[
    Command { id: CommandId::ToggleTerminal, title: "Show or hide terminal line", hints: "" },
    Command { id: CommandId::ExpandTerminal, title: "Expand or collapse terminal", hints: "" },
    Command { id: CommandId::RestartTerminal, title: "Restart terminal shell", hints: "" },
    Command { id: CommandId::Open, title: "Open selected item", hints: "" },
    Command { id: CommandId::OpenContainer, title: "Open folder or container", hints: "" },
    Command { id: CommandId::GoUp, title: "Go to parent folder", hints: "" },
    Command { id: CommandId::GoTo, title: "Go to path…", hints: "" },
    Command { id: CommandId::GoHome, title: "Go to home folder", hints: "" },
    Command { id: CommandId::Back, title: "Back (previous folder)", hints: "Mouse back" },
    Command { id: CommandId::Forward, title: "Forward", hints: "Mouse forward" },
    Command { id: CommandId::FolderHistory, title: "Folder history…", hints: "Alt+↓" },
    Command { id: CommandId::Refresh, title: "Refresh", hints: "" },
    Command { id: CommandId::Copy, title: "Copy to other panel…", hints: "" },
    Command { id: CommandId::Move, title: "Move to other panel…", hints: "" },
    Command { id: CommandId::CopyHere, title: "Copy within this folder…", hints: "" },
    Command { id: CommandId::MoveHere, title: "Move or rename in this folder…", hints: "" },
    Command { id: CommandId::Pack, title: "Pack into archive…", hints: "" },
    Command { id: CommandId::PackMove, title: "Move into archive…", hints: "" },
    Command { id: CommandId::Extract, title: "Extract archives…", hints: "" },
    Command { id: CommandId::CalcSizes, title: "Calculate folder sizes", hints: "Space" },
    Command { id: CommandId::Compare, title: "Compare folders (compare mode on or off)", hints: "" },
    Command { id: CommandId::CompareOnlyDifferences, title: "Compare: show only differences (or all items)", hints: "" },
    Command { id: CommandId::CompareIgnoreHour, title: "Compare: ignore time differences of exactly one hour (or not)", hints: "" },
    Command { id: CommandId::SelectDifferences, title: "Compare: select differences", hints: "" },
    Command { id: CommandId::CopyDifferencesRight, title: "Compare: copy differences to the right…", hints: "" },
    Command { id: CommandId::CopyDifferencesLeft, title: "Compare: copy differences to the left…", hints: "" },
    Command { id: CommandId::NextChangedFile, title: "Compare: next changed file", hints: "" },
    Command { id: CommandId::PrevChangedFile, title: "Compare: previous changed file", hints: "" },
    Command { id: CommandId::CopyToClipboard, title: "Copy to clipboard", hints: "Ctrl+C" },
    Command { id: CommandId::CutToClipboard, title: "Cut to clipboard", hints: "Ctrl+X" },
    Command { id: CommandId::Paste, title: "Paste files from clipboard", hints: "Ctrl+V" },
    Command { id: CommandId::View, title: "View file", hints: "" },
    Command { id: CommandId::QuickView, title: "Quick view in the other panel", hints: "" },
    Command { id: CommandId::CompareFiles, title: "Compare files in a window", hints: "" },
    Command { id: CommandId::CompareFilesInPanels, title: "Compare files in the panels", hints: "" },
    Command { id: CommandId::Edit, title: "Edit file", hints: "" },
    Command { id: CommandId::EditNew, title: "Edit new file…", hints: "" },
    Command { id: CommandId::NewFolder, title: "New folder…", hints: "" },
    Command { id: CommandId::SymbolicLink, title: "Create symbolic link…", hints: "" },
    Command { id: CommandId::HardLink, title: "Create hard link…", hints: "" },
    Command { id: CommandId::FindFiles, title: "Find files…", hints: "" },
    Command { id: CommandId::RevealItem, title: "Open with the system's app", hints: "" },
    Command { id: CommandId::Rename, title: "Rename…", hints: "" },
    Command { id: CommandId::MultiRename, title: "Multi-rename…", hints: "" },
    Command { id: CommandId::UndoMultiRename, title: "Undo last multi-rename…", hints: "" },
    Command { id: CommandId::Properties, title: "Properties…", hints: "" },
    Command { id: CommandId::ChangeAttributes, title: "Change attributes…", hints: "" },
    Command { id: CommandId::OpenSystemProperties, title: "Open system properties", hints: "" },
    Command { id: CommandId::UndoProperties, title: "Undo last property change", hints: "" },
    Command { id: CommandId::Delete, title: "Delete (to the Recycle Bin / Trash)…", hints: "" },
    Command { id: CommandId::DeletePermanently, title: "Delete permanently…", hints: "" },
    Command { id: CommandId::SelectAll, title: "Select all", hints: "" },
    Command { id: CommandId::DeselectAll, title: "Deselect all", hints: "Esc" },
    Command { id: CommandId::InvertSelection, title: "Invert selection", hints: "*" },
    Command { id: CommandId::SelectPattern, title: "Select by pattern…", hints: "+" },
    Command { id: CommandId::DeselectPattern, title: "Deselect by pattern…", hints: "-" },
    Command { id: CommandId::Search, title: "Search the list…", hints: "or start typing" },
    Command { id: CommandId::RegexSearch, title: "Search with a regular expression…", hints: "/" },
    Command { id: CommandId::Filter, title: "Filter the list…", hints: "" },
    Command { id: CommandId::ClearFilter, title: "Clear the filter", hints: "Esc" },
    Command { id: CommandId::SwitchPanel, title: "Switch to other panel", hints: "" },
    Command { id: CommandId::DrivesLeft, title: "Drives and places: left panel…", hints: "" },
    Command { id: CommandId::DrivesRight, title: "Drives and places: right panel…", hints: "" },
    Command { id: CommandId::Bookmarks, title: "Bookmarks…", hints: "" },
    Command { id: CommandId::ToggleBookmark, title: "Add bookmark…", hints: "" },
    Command { id: CommandId::NewOwnCommand, title: "New command…", hints: "" },
    Command { id: CommandId::MirrorPanel, title: "Show this folder in other panel", hints: "" },
    Command { id: CommandId::FolderToLeft, title: "Open folder in the left panel", hints: "" },
    Command { id: CommandId::FolderToRight, title: "Open folder in the right panel", hints: "" },
    Command { id: CommandId::SwapPanels, title: "Swap panels", hints: "" },
    Command { id: CommandId::NewTab, title: "New tab", hints: "" },
    Command { id: CommandId::OpenInNewTab, title: "Open folder in new tab", hints: "" },
    Command { id: CommandId::CloseTab, title: "Close tab", hints: "" },
    Command { id: CommandId::ReopenTab, title: "Reopen closed tab", hints: "" },
    Command { id: CommandId::NextTab, title: "Next tab", hints: "" },
    Command { id: CommandId::PrevTab, title: "Previous tab", hints: "" },
    Command { id: CommandId::MoveTabLeft, title: "Move tab left", hints: "" },
    Command { id: CommandId::MoveTabRight, title: "Move tab right", hints: "" },
    Command { id: CommandId::MoveTabToOtherPanel, title: "Move tab to other panel", hints: "" },
    Command { id: CommandId::ToggleHidden, title: "Toggle hidden files", hints: "" },
    Command { id: CommandId::ToggleTheme, title: "Toggle light / dark theme", hints: "" },
    Command { id: CommandId::SetTheme(ThemeMode::System), title: "Theme: follow system", hints: "" },
    Command { id: CommandId::SetTheme(ThemeMode::Light), title: "Theme: light", hints: "" },
    Command { id: CommandId::SetTheme(ThemeMode::Dark), title: "Theme: dark", hints: "" },
    Command { id: CommandId::ZoomIn, title: "Zoom in (larger text)", hints: "Ctrl++, Ctrl+Mouse wheel" },
    Command { id: CommandId::ZoomOut, title: "Zoom out (smaller text)", hints: "Ctrl+-, Ctrl+Mouse wheel" },
    Command { id: CommandId::ZoomReset, title: "Reset zoom", hints: "Ctrl+0" },
    Command { id: CommandId::OpenSettings, title: "Settings…", hints: "" },
    Command { id: CommandId::DownloadUpdate, title: "Download update", hints: "" },
    Command { id: CommandId::InstallUpdate, title: "Install update and restart", hints: "" },
    Command { id: CommandId::ToggleAutoRestartUpdates, title: "Automatically install updates (on or off)", hints: "" },
    Command { id: CommandId::ShowShortcuts, title: "Keyboard shortcuts", hints: "" },
    Command { id: CommandId::ColumnSettings, title: "Column settings…", hints: "" },
    Command { id: CommandId::ResetColumns, title: "Reset columns", hints: "" },
    Command { id: CommandId::NewColumnSet, title: "New column set…", hints: "" },
    Command { id: CommandId::RenameColumnSet, title: "Rename column set…", hints: "" },
    Command { id: CommandId::DeleteColumnSet, title: "Delete column set", hints: "" },
    Command { id: CommandId::ShowTasks, title: "Show background tasks", hints: "" },
    Command { id: CommandId::CancelAllTasks, title: "Cancel all background tasks", hints: "" },
    Command { id: CommandId::Quit, title: "Quit", hints: "" },
];

pub enum Outcome {
    Run(CommandId),
}

pub struct Palette {
    open: bool,
    query: String,
    selected: usize,
}

const MAX_SHOWN: usize = 12;
const ITEM_H: f32 = 32.0;

impl Palette {
    pub fn new() -> Self {
        Palette { open: false, query: String::new(), selected: 0 }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn open_commands(&mut self) {
        self.open = true;
        self.query.clear();
        self.selected = 0;
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn show(&mut self, ctx: &egui::Context, theme: &Theme, keymap: &Keymap, extra: &[DynCommand]) -> Option<Outcome> {
        if !self.open {
            return None;
        }

        // Navigation keys are taken before the text field sees them.
        let (up, down, page_up, page_down, enter, esc) = ctx.input_mut(|i| {
            (
                i.count_and_consume_key(Modifiers::NONE, Key::ArrowUp),
                i.count_and_consume_key(Modifiers::NONE, Key::ArrowDown),
                i.count_and_consume_key(Modifiers::NONE, Key::PageUp),
                i.count_and_consume_key(Modifiers::NONE, Key::PageDown),
                i.consume_key(Modifiers::NONE, Key::Enter),
                i.consume_key(Modifiers::NONE, Key::Escape),
            )
        });
        if esc {
            self.close();
            return None;
        }

        // The keys as pressed on this system (Cmd on macOS), kept for the
        // entries to borrow.
        let shown: Vec<String> = COMMANDS.iter().map(|c| c.shown_keys(keymap)).collect();
        let label = |id: CommandId| keymap.keys_of(id).map(|k| k.label()).collect::<Vec<_>>().join(", ");
        let extra_keys: Vec<String> = extra.iter().map(|d| label(d.id)).collect();
        let all: Vec<Entry<'_>> = COMMANDS
            .iter()
            .zip(&shown)
            .map(|(c, keys)| Entry { id: c.id, title: c.title, keys: keys.as_ref() })
            .chain(extra.iter().zip(&extra_keys).map(|(d, keys)| Entry { id: d.id, title: &d.title, keys }))
            .collect();
        let mut m: Vec<(usize, i32, Vec<usize>)> = all
            .iter()
            .enumerate()
            .filter_map(|(i, c)| fuzzy(&self.query, c.title).map(|(score, pos)| (i, score, pos)))
            .collect();
        m.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let matches: Vec<(usize, Vec<usize>)> = m.into_iter().map(|(i, _, p)| (i, p)).collect();
        let count = matches.len();
        let page = MAX_SHOWN - 1;
        let before = self.selected;
        self.selected = (self.selected + down + page_down * page).saturating_sub(up + page_up * page);
        self.selected = self.selected.min(count.saturating_sub(1));
        // Keep the highlighted command in view when it moves by keyboard
        // (mouse-wheel scrolling is left alone otherwise).
        let follow = self.selected != before || up + down + page_up + page_down > 0;

        if enter {
            let outcome = matches.get(self.selected).map(|(i, _)| Outcome::Run(all[*i].id));
            self.close();
            return outcome;
        }

        // Dim everything behind the palette.
        let screen = ctx.viewport_rect();
        ctx.layer_painter(LayerId::new(Order::Middle, Id::unique("xcmd-palette-backdrop"))).rect_filled(
            screen,
            0.0,
            Color32::from_black_alpha(if theme.dark { 110 } else { 60 }),
        );

        let width = (screen.width() * 0.55).clamp(360.0, 640.0);
        let mut outcome = None;
        let area = egui::Area::new(Id::unique("xcmd-palette"))
            .order(Order::Foreground)
            .fixed_pos(egui::pos2(screen.center().x - width / 2.0, screen.top() + screen.height().min(900.0) * 0.12))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .fill(theme.raised)
                    .corner_radius(10)
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(width - 16.0);
                        let hint = "Type a command…";
                        let edit = egui::TextEdit::singleline(&mut self.query)
                            .hint_text(hint)
                            .font(FontId::proportional(17.0))
                            .desired_width(f32::INFINITY)
                            .frame(egui::Frame::NONE);
                        let resp = ui.add(edit);
                        resp.request_focus();
                        let mut follow = follow;
                        if resp.changed() {
                            self.selected = 0;
                            follow = true;
                        }
                        let field_name = "Command palette";
                        ctx.accesskit_node_builder(resp.id, |b| b.set_label(field_name));
                        ui.add_space(6.0);
                        let sep_y = ui.cursor().top();
                        ui.painter().hline(ui.max_rect().x_range(), sep_y, egui::Stroke::new(1.0_f32, theme.border));
                        ui.add_space(6.0);

                        // Focus stays in the text field, so the highlighted command
                        // is announced through a polite live region.
                        let status = match matches.get(self.selected) {
                            Some((ci, _)) => {
                                let c = all[*ci];
                                let keys = if c.keys.is_empty() { String::new() } else { format!(", {}", c.keys) };
                                format!("{}{keys}, {} of {}", c.title, self.selected + 1, matches.len())
                            }
                            None => "No matching commands".to_owned(),
                        };
                        ctx.accesskit_node_builder(Id::unique("xcmd-palette-status"), |b| {
                            b.set_role(egui::accesskit::Role::Status);
                            b.set_live(egui::accesskit::Live::Polite);
                            b.set_label(status);
                        });

                        if matches.is_empty() {
                            ui.label(egui::RichText::new("No matching commands").color(theme.muted));
                        }
                        // Shows up to MAX_SHOWN rows (fewer if the window is short);
                        // the rest scroll (wheel or keys). The height is set
                        // explicitly: the surrounding Area remembers its size from
                        // the previous frame, so leaving it to the available space
                        // would keep the list as small as it once was.
                        let item_gap = ui.spacing().item_spacing.y;
                        let room = ((screen.bottom() - ui.cursor().top() - 48.0) / (ITEM_H + item_gap)).floor();
                        let rows = matches.len().min(MAX_SHOWN).min(room.max(3.0) as usize);
                        let height = rows as f32 * (ITEM_H + item_gap) - item_gap;
                        egui::ScrollArea::vertical()
                            .id_salt("xcmd-palette-list")
                            .min_scrolled_height(height)
                            .max_height(height)
                            .auto_shrink([false, true])
                            .show_autoscroll(ui, |ui| {
                                for (row, (ci, positions)) in matches.iter().enumerate() {
                                    let cmd = all[*ci];
                                    let selected = row == self.selected;
                                    let resp = item(ui, theme, selected, cmd.title, positions, cmd.keys);
                                    if selected && follow {
                                        resp.scroll_to_me(None);
                                    }
                                    if resp.clicked() {
                                        outcome = Some(Outcome::Run(cmd.id));
                                    }
                                }
                            });
                    });
            });

        // Clicking outside closes the palette.
        let clicked_outside = ctx.input(|i| {
            i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !area.response.rect.contains(p))
        });
        if clicked_outside || outcome.is_some() {
            self.close();
        }
        outcome
    }
}

/// One palette row.
fn item(
    ui: &mut egui::Ui,
    theme: &Theme,
    selected: bool,
    title: &str,
    matched: &[usize],
    keys: &str,
) -> egui::Response {
    let sense = Sense::CLICK;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), ITEM_H), sense);
    let painter = ui.painter_at(rect);
    if selected {
        theme.fill(&painter, rect, 6.0, theme.selection);
    } else if resp.hovered() {
        painter.rect_filled(rect, 6.0, theme.hover);
    }

    let font = FontId::proportional(14.0);
    let mut job = LayoutJob::default();
    let mut buf = [0u8; 4];
    for (i, ch) in title.chars().enumerate() {
        let color = if matched.contains(&i) { theme.accent } else { theme.text };
        job.append(ch.encode_utf8(&mut buf), 0.0, TextFormat { font_id: font.clone(), color, ..Default::default() });
    }
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    painter.galley(egui::pos2(rect.left() + 10.0, rect.center().y - galley.size().y / 2.0), galley, theme.text);

    if !keys.is_empty() {
        painter.text(
            egui::pos2(rect.right() - 10.0, rect.center().y),
            Align2::RIGHT_CENTER,
            keys,
            FontId::proportional(12.0),
            theme.muted,
        );
    }
    resp
}

/// Subsequence fuzzy match. Returns a score (higher is better) and the
/// matched character positions, or `None` if `query` does not match.
pub fn fuzzy(query: &str, text: &str) -> Option<(i32, Vec<usize>)> {
    let q: Vec<char> = query.chars().filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase).collect();
    if q.is_empty() {
        return Some((0, Vec::new()));
    }
    let chars: Vec<char> = text.chars().collect();
    let mut positions = Vec::with_capacity(q.len());
    let mut score = 0;
    let mut qi = 0;
    let mut prev: Option<usize> = None;
    for (i, ch) in chars.iter().enumerate() {
        if qi == q.len() {
            break;
        }
        if ch.to_lowercase().eq(std::iter::once(q[qi])) {
            score += 10;
            if i == 0 || !chars[i - 1].is_alphanumeric() {
                score += 15; // start of a word
            }
            if prev == Some(i.wrapping_sub(1)) {
                score += 8; // consecutive
            }
            if let Some(p) = prev {
                score -= (i - p - 1).min(5) as i32;
            }
            positions.push(i);
            prev = Some(i);
            qi += 1;
        }
    }
    (qi == q.len()).then_some((score, positions))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shown_keys_are_the_keymaps_then_the_hints() {
        let command = |id| COMMANDS.iter().find(|c| c.id == id).unwrap();
        let ctrl = if cfg!(target_os = "macos") { "Cmd" } else { "Ctrl" };
        let keymap = Keymap::default();
        assert_eq!(command(CommandId::Copy).shown_keys(&keymap), "F5");
        assert_eq!(command(CommandId::Back).shown_keys(&keymap), "Alt+←, Mouse back");
        assert_eq!(command(CommandId::Search).shown_keys(&keymap), format!("{ctrl}+S, or start typing"));
        assert_eq!(command(CommandId::Paste).shown_keys(&keymap), format!("{ctrl}+V"));
        assert_eq!(command(CommandId::GoHome).shown_keys(&keymap), "");
        let user = [("edit".to_owned(), vec!["F4".to_owned(), "Ctrl+E".to_owned()]), ("search".to_owned(), Vec::new())].into();
        let (keymap, _) = Keymap::new(&user);
        assert_eq!(command(CommandId::Edit).shown_keys(&keymap), format!("F4, {ctrl}+E"));
        assert_eq!(command(CommandId::Search).shown_keys(&keymap), "or start typing");
    }

    #[test]
    fn command_names_round_trip_and_are_unique() {
        let mut ids: Vec<CommandId> = NAMED.to_vec();
        ids.extend(COMMANDS.iter().map(|c| c.id));
        ids.extend((1..=9).map(CommandId::GoToTab));
        for id in ids {
            let Some(name) = id.name() else { continue };
            assert_eq!(CommandId::from_name(&name), Some(id), "{name}");
            assert!(!name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'), "{name}");
        }
        let all: Vec<String> = NAMED.iter().map(|c| c.name().unwrap().into_owned()).collect();
        let unique: std::collections::HashSet<&String> = all.iter().collect();
        assert_eq!(unique.len(), all.len(), "duplicate names");
        // Every command in the palette has a name, except those about
        // something made at run time.
        for c in COMMANDS {
            assert!(c.id.name().is_some(), "{:?} has no name", c.id);
        }
    }

    #[test]
    fn command_names_are_fixed() {
        // Saved in settings: changing one loses users' keys.
        for (id, name) in [
            (CommandId::Copy, "copy"),
            (CommandId::CopyToClipboard, "copy-to-clipboard"),
            (CommandId::ToggleHidden, "toggle-hidden"),
            (CommandId::ShowPalette, "show-palette"),
            (CommandId::GoToTab(3), "go-to-tab-3"),
            (CommandId::SetTheme(ThemeMode::Dark), "set-theme-dark"),
        ] {
            assert_eq!(id.name().as_deref(), Some(name));
        }
        assert_eq!(CommandId::SortBy(2).name(), None);
        assert_eq!(CommandId::GoToBookmark(0).name(), None);
        for bad in ["", "Copy", "go-to-tab-0", "go-to-tab-10", "go-to-tab-03", "go-to-tab-+3", "set-theme-Dark", "set-theme-", "sort-by"] {
            assert_eq!(CommandId::from_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn update_actions_can_be_chosen_by_search() {
        let ctx = egui::Context::default();
        for (query, expected) in [
            ("download update", CommandId::DownloadUpdate),
            ("install update", CommandId::InstallUpdate),
            ("automatically install", CommandId::ToggleAutoRestartUpdates),
        ] {
            let mut palette = Palette::new();
            palette.open_commands();
            palette.query = query.into();
            let mut outcome = None;
            ctx.run_ui(egui::RawInput {
                events: vec![egui::Event::Key {
                    key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE,
                }],
                ..Default::default()
            }, |_| outcome = palette.show(&ctx, &Theme::dark(), &Keymap::default(), &[])).drop_without_applying_deltas();
            assert!(matches!(outcome, Some(Outcome::Run(command)) if command == expected), "{query}");
            assert!(!palette.is_open());
        }
    }

    #[test]
    fn the_middle_button_scrolls_the_command_list() {
        let ctx = egui::Context::default();
        let mut palette = Palette::new();
        palette.open_commands();
        let theme = Theme::dark();
        // The commands' names and where they are.
        let mut frame = |events: Vec<egui::Event>| {
            let mut raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 700.0))),
                events,
                ..Default::default()
            };
            crate::autoscroll::filter_input(&ctx, &mut raw);
            let out = ctx.run_ui(raw, |ui| {
                palette.show(&ctx, &theme, &Keymap::default(), &[]);
                crate::autoscroll::finish(ui.ctx(), &theme);
            });
            let texts: Vec<(String, egui::Pos2, egui::Rect)> = out
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some((t.galley.text().to_owned(), t.pos, s.clip_rect)),
                    _ => None,
                })
                .collect();
            out.drop_without_applying_deltas();
            texts
        };
        frame(vec![]);
        let texts = frame(vec![]);
        // The first command shown: the list's top.
        let first = COMMANDS.iter().map(|c| c.title).find(|l| texts.iter().any(|(t, ..)| t == l)).unwrap();
        let (_, top, clip) = texts.iter().find(|(t, ..)| t == first).unwrap().clone();
        let at = egui::pos2(clip.center().x, clip.center().y);
        let middle = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Middle, pressed, modifiers: Modifiers::NONE };
        frame(vec![egui::Event::PointerMoved(at)]);
        frame(vec![middle(true)]);
        for _ in 0..10 {
            frame(vec![egui::Event::PointerMoved(at + egui::vec2(0.0, 80.0))]);
        }
        frame(vec![middle(false)]);
        let after = frame(vec![]);
        assert!(palette.is_open(), "the middle button must not close the palette");
        let moved = after.iter().find(|(t, ..)| t == first).map(|(_, p, _)| p.y);
        assert!(moved.is_none_or(|y| y < top.y - 40.0), "the list should have scrolled down: {top:?} -> {moved:?}");
    }

    #[test]
    fn fuzzy_matching() {
        assert!(fuzzy("xyz", "Refresh").is_none());
        let (word_start, _) = fuzzy("th", "Toggle hidden files").unwrap();
        let (inner, _) = fuzzy("th", "Switch to other panel").unwrap();
        assert!(word_start > inner);
        assert_eq!(fuzzy("ref", "Refresh").unwrap().1, vec![0, 1, 2]);
    }
}
