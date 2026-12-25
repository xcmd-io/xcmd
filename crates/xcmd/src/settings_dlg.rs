//! The Settings window: a window of its own, not modal (the panels keep
//! working while it is open, and changes apply at once). A sidebar with a
//! search box and the sections; the chosen section, or what the search
//! found in all of them, on the right.

use crate::autoscroll::Area as _;
use std::path::PathBuf;

use eframe::egui::{
    self, accesskit, pos2, vec2, Align, Align2, Color32, Context, FontId, Id, Key, Layout, Margin, Modifiers, Rect,
    Response, RichText, Sense, Stroke, Ui, UiBuilder, Vec2,
};

use crate::dialog::{focus_ring, DialogWindow, WindowEnv};
use crate::keymap::{Chord, Keymap};
use crate::own_commands::OwnCommand;
use crate::palette::{CommandId, COMMANDS};
use std::borrow::Cow;
use crate::theme::{Theme, ThemeChoice, ThemeId, ThemeMode, ThemeSource};

/// A theme's tile in the Theme setting: its miniature, and its name below.
const TILE_W: f32 = 100.0;
const TILE_MINI_H: f32 = 56.0;
const TILE_H: f32 = TILE_MINI_H + 21.0;
const TILE_GAP: f32 = 10.0;
/// Egui memory: theme files are being dragged over the Settings window.
const DROPPING: &str = "xcmd-settings-dropping-themes";
/// Egui memory: one of the Theme setting's groups has the keyboard this frame.
const GROUP_FOCUSED: &str = "xcmd-settings-theme-group-focused";

/// Room around a row's previews for their focus ring and outline.
const STRIP_PAD: f32 = 5.0;

/// Size the window opens at, and the smallest it can be made.
pub const SIZE: Vec2 = Vec2::new(860.0, 580.0);
pub const MIN_SIZE: Vec2 = Vec2::new(560.0, 380.0);
const SIDEBAR_W: f32 = 200.0;
const SECTION_H: f32 = 30.0;
const SHORTCUT_H: f32 = 30.0;
/// Room right of a row's keys (and of what an open row has there).
const KEYS_PAD: f32 = 4.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Section {
    General,
    Appearance,
    Text,
    Panels,
    Keyboard,
    Commands,
    Plugins,
    About,
}

impl Section {
    pub const ALL: [Section; 8] = [
        Section::General,
        Section::Appearance,
        Section::Text,
        Section::Panels,
        Section::Keyboard,
        Section::Commands,
        Section::Plugins,
        Section::About,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Section::General => "General",
            Section::Appearance => "Appearance",
            Section::Text => "Text",
            Section::Panels => "Panels",
            Section::Keyboard => "Keyboard",
            Section::Commands => "Commands",
            Section::Plugins => "Plugins",
            Section::About => "About",
        }
    }

    fn blurb(self) -> &'static str {
        match self {
            Section::General | Section::Appearance | Section::Text | Section::Panels => "",
            Section::Keyboard => {
                if cfg!(target_os = "macos") {
                    "The shortcut of every command. All commands are also in the command palette (Cmd+Shift+P)."
                } else {
                    "The shortcut of every command. All commands are also in the command palette (Ctrl+Shift+P)."
                }
            }
            Section::Commands => "Your own commands: programs run on what the panels show, from the command palette, a key or the context menu.",
            Section::Plugins => "Plugins give the panels their files: each one is a program of its own.",
            Section::About => "",
        }
    }
}

/// A plugin, as the Plugins section shows it.
pub struct PluginView {
    pub name: String,
    pub icon: crate::tabs::RootIcon,
    /// Its own version, if it says.
    pub version: Option<String>,
    /// It can't change anything.
    pub read_only: bool,
    pub status: PluginStatus,
    /// When it failed: Restart (the plugin's key) for one xcmd starts
    /// itself; else Check again (an archive plugin).
    pub restart: Option<String>,
    /// Its key, for its switch; `None`: always on (Local files).
    pub switch: Option<String>,
}

/// A plugin package found, as Settings → Plugins lists it: its plugins'
/// cards under it (or, for one plugin, its card with its package's).
pub struct PackageView {
    pub id: String,
    /// Its plugins' keys.
    pub keys: Vec<String>,
    pub name: String,
    pub version: Option<String>,
    /// Where it was found ("installed", "next to xcmd"…).
    pub origin: &'static str,
    /// Installed here, so Remove can take it.
    pub removable: bool,
    /// Being removed.
    pub busy: bool,
    pub note: Option<String>,
}

/// Portable xcmd's saved passwords, as Settings → Plugins shows them.
pub struct SavedPasswordsView {
    pub state: xcmd_core::secrets::State,
    /// The master password was given this session.
    pub unlocked: bool,
}

/// What Settings → Plugins can do about the saved passwords.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SavedPasswordsAction {
    Change,
    Forget,
    Lock,
    /// Save passwords after all (they were turned off).
    TurnOn,
}

/// A package the channel's release offers that isn't installed.
pub struct AvailableView {
    pub id: String,
    pub name: String,
    pub description: String,
    pub action: AvailableAction,
}

/// What Settings → Plugins can do about a package offered.
pub enum AvailableAction {
    /// Install it now.
    Install,
    /// Install it with the update to this version (the release is of
    /// another version than this xcmd).
    InstallWithUpdate(String),
    Installing,
    /// It comes with the update.
    WithUpdate,
    /// Not here (a build of one's own; the note says why).
    Unavailable,
}

/// Whether a plugin can be used.
pub enum PluginStatus {
    Ready,
    Starting,
    /// Not there: where its file goes.
    NotInstalled(String),
    /// It didn't start, or stopped: why.
    Failed(String),
    /// Not known yet (the archive plugins are being asked).
    Checking,
    /// Turned off here.
    Disabled,
}

/// What the Columns setting shows: one plugin's columns, in one of its
/// column sets.
pub struct ColumnsView {
    /// Every plugin: its id, its name, why its columns can't be set up, if
    /// so ("isn't installed", "didn't start"), and its icon.
    pub plugins: Vec<(String, String, Option<String>, crate::tabs::RootIcon)>,
    /// The id of the plugin shown.
    pub plugin: String,
    /// Its named column sets, as menus list them.
    pub sets: Vec<String>,
    /// The set shown (None: the default set), unless `layout`.
    pub set: Option<String>,
    /// The plugin's other sets of columns, by key and label: its top
    /// level's ("Top level") and its layouts ("Tables"), offered first in
    /// the menu, before its sets.
    pub layouts: Vec<(String, String)>,
    /// The one of those shown (by key), not the set's.
    pub layout: Option<String>,
    /// Its columns in that set, in display order: key, label, shown, can be
    /// hidden. None while they aren't known (the plugin isn't running).
    pub columns: Option<Vec<(String, String, bool, bool)>>,
    /// The set differs from the plugin's own columns (Reset has something
    /// to do).
    pub customized: bool,
}

/// A change made in the Columns setting, to the plugin and set it shows.
pub enum ColumnsAction {
    /// Show this plugin's columns (by id), in its default set.
    Plugin(String),
    /// Show this column set (None: the default set).
    Set(Option<String>),
    /// Show the columns of the plugin's top level or one of its layouts
    /// (by key).
    Layout(String),
    /// Show the column with this key if hidden, hide it if shown.
    Toggle(String),
    /// Move the column with this key by this many places.
    Move(String, isize),
    /// The plugin's own columns again, in this set.
    Reset,
    /// Ask for the name of a new set, a copy of this one.
    NewSet,
    RenameSet,
    DeleteSet,
}

/// What the window shows, from the app.
pub struct SettingsView<'a> {
    pub theme_mode: ThemeMode,
    /// The More contrast setting (the variant always).
    pub more_contrast: bool,
    pub dark_theme: &'a ThemeChoice,
    pub light_theme: &'a ThemeChoice,
    pub custom_themes: &'a [ThemeChoice],
    pub theme_error: Option<&'a str>,
    /// Files in the themes folder that aren't themes, and why.
    pub theme_file_errors: &'a [(PathBuf, String)],
    /// The system is dark now (what System shows).
    pub system_dark: bool,
    pub font_families: &'a [String],
    /// The families with a fixed-width face.
    pub monospace_fonts: &'a std::collections::BTreeSet<String>,
    pub file_font_family: &'a str,
    pub file_font_size: f32,
    /// The file lists' font, for the preview.
    pub file_font: &'a FontId,
    /// The font highlighted in the font menu, loaded to preview it.
    pub preview_font: Option<FontId>,
    pub font_error: Option<&'a str>,
    pub show_hidden: bool,
    pub show_terminal: bool,
    pub interactive_terminal: bool,
    pub auto_restart_updates: bool,
    /// Plugins turned off (by key).
    pub disabled_plugins: &'a [String],
    pub zoom: f32,
    pub config_file: Option<PathBuf>,
    /// The Editor setting (F4).
    pub editor: &'a str,
    pub plugins: Vec<PluginView>,
    /// The packages found, those offered, and why none can be installed.
    pub packages: Vec<PackageView>,
    pub available: Vec<AvailableView>,
    pub packages_note: Option<String>,
    /// Portable only.
    pub saved_passwords: Option<SavedPasswordsView>,
    pub columns: ColumnsView,
    pub update: &'a crate::updater::Updater,
    /// What keys do (the Keyboard section lists them).
    pub keymap: &'a Keymap,
    /// The user has keys of their own (Reset all keys is offered).
    pub custom_keys: bool,
    pub own_commands: &'a [OwnCommand],
}

/// What Settings → Commands can do with the user's own commands (by number).
pub enum OwnCommandsAction {
    /// The form of a new one, starting from this.
    Add(OwnCommand),
    Edit(usize),
    Duplicate(usize),
    /// True: up.
    Move(usize, bool),
    Delete(usize),
}

pub enum SettingsAction {
    Run(CommandId),
    OwnCommands(OwnCommandsAction),
    /// Give this command these keys (its default keys: none of the user's).
    SetKeys(CommandId, Vec<Chord>),
    /// Every command back to its default keys.
    ResetAllKeys,
    /// Make this the theme of its kind (the mode stays).
    SelectTheme(ThemeChoice),
    /// The More contrast setting was changed to this.
    SetMoreContrast(bool),
    /// A new theme: a copy of the one the app shows now, in the themes
    /// folder, chosen and opened in the theme editor (where Based on can
    /// make it light or dark).
    NewTheme,
    /// Move this theme file to the trash (asking first).
    DeleteTheme(PathBuf),
    /// Edit this theme (a file) in the theme editor.
    EditTheme(ThemeChoice),
    /// Show this file in the active panel: its folder, the cursor on it.
    ShowFile(PathBuf),
    /// Turn this plugin (by key) on or off.
    SetPluginEnabled(String, bool),
    /// Start this plugin (by key) again: it failed.
    RestartPlugin(String),
    /// Install this package (by id) from the channel's release.
    InstallPlugin(String),
    /// Remove this installed package (by id).
    RemovePlugin(String),
    SavedPasswords(SavedPasswordsAction),
    /// Show the themes folder in the active panel (made if needed).
    ShowThemesFolder,
    /// Copy these files (dropped on the window) into the themes folder.
    AddThemeFiles(Vec<PathBuf>),
    SetFileFont(String, f32),
    /// Preview this font family (highlighted in the font menu) in the
    /// file-list preview; None: the chosen one again.
    PreviewFont(Option<String>),
    /// Set the zoom to this factor (1.0: 100 %).
    SetZoom(f32),
    Columns(ColumnsAction),
    /// The Editor setting was changed to this.
    SetEditor(String),
    SetInteractiveTerminal(bool),
    UpdateChannel(crate::updater::Channel),
    UpdateCheck,
    /// Stop the update download in progress.
    UpdateCancel,
    UpdateReplaceUnknown(bool),
    /// Copy the version, system and architecture, for a bug report.
    CopyVersion,
}

/// One thing the search can find.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Item {
    SettingsFile,
    Editor,
    ThemesFolder,
    Theme,
    Contrast,
    FileFont,
    Zoom,
    Hidden,
    Terminal,
    InteractiveTerminal,
    Columns,
    /// Index into `COMMANDS`.
    Shortcut(usize),
    OwnCommands,
    Plugin,
    About,
    Updates,
    Links,
}

struct Entry {
    item: Item,
    section: Section,
    title: &'static str,
    /// More words it is found by.
    words: Cow<'static, str>,
}

fn entries(keymap: &Keymap) -> Vec<Entry> {
    let mut v = vec![
        Entry {
            item: Item::SettingsFile,
            section: Section::General,
            title: "Settings file",
            words: Cow::Borrowed("config ini saved location folder path"),
        },
        Entry {
            item: Item::Editor,
            section: Section::General,
            title: "Editor",
            words: Cow::Borrowed("edit f4 text program notepad command open"),
        },
        Entry {
            item: Item::ThemesFolder,
            section: Section::Appearance,
            title: "Themes folder",
            words: Cow::Borrowed("custom theme files toml location folder path backup"),
        },
        Entry {
            item: Item::Theme,
            section: Section::Appearance,
            title: "Theme",
            words: Cow::Borrowed("dark light system colour color mode palette custom file toml folder editor midnight graphite forest norton commander daylight sand mint"),
        },
        Entry {
            item: Item::Contrast,
            section: Section::Appearance,
            title: "More contrast",
            words: Cow::Borrowed("high contrast increase accessibility readable stronger borders text aaa system"),
        },
        Entry {
            item: Item::Zoom,
            section: Section::Text,
            title: "Zoom",
            words: Cow::Borrowed("scale size text font larger smaller everything"),
        },
        Entry {
            item: Item::FileFont,
            section: Section::Text,
            title: "File-list font",
            words: Cow::Borrowed("font family size files filename panel list text monospace preview"),
        },
        Entry { item: Item::Hidden, section: Section::Panels, title: "Show hidden files", words: Cow::Borrowed("dot files system") },
        Entry { item: Item::Terminal, section: Section::Panels, title: "Show terminal line", words: Cow::Borrowed("shell console command prompt") },
        Entry { item: Item::InteractiveTerminal, section: Section::Panels, title: "Interactive terminal line", words: Cow::Borrowed("shell command input buffered non-interactive") },
        Entry {
            item: Item::Columns,
            section: Section::Panels,
            title: "Columns",
            words: Cow::Borrowed("column show hide order move width resize reset set view name ext extension size modified date version"),
        },
    ];
    // By group (see `palette::SHORTCUT_GROUPS`), in the palette's order
    // within each.
    // Every command keys can be given (with keys or not).
    let mut shortcuts: Vec<(usize, String)> =
        COMMANDS.iter().enumerate().filter(|(_, c)| c.id.name().is_some()).map(|(k, c)| (k, c.shown_keys(keymap))).collect();
    shortcuts.sort_by_key(|&(k, _)| COMMANDS[k].group());
    for (k, keys) in shortcuts {
        v.push(Entry { item: Item::Shortcut(k), section: Section::Keyboard, title: COMMANDS[k].title, words: Cow::Owned(keys) });
    }
    v.push(Entry {
        item: Item::Plugin,
        section: Section::Plugins,
        title: "Plugins",
        words: Cow::Borrowed("local file system s3 sftp sql server archives cloud plugin package install remove columns protocol password master saved lock"),
    });
    v.push(Entry {
        item: Item::About,
        section: Section::About,
        title: "Cross Commander",
        words: Cow::Borrowed("about version copy bug report portable"),
    });
    v.push(Entry {
        item: Item::OwnCommands,
        section: Section::Commands,
        title: "Your own commands",
        words: Cow::Borrowed("custom user tool external program run launch command line placeholder script"),
    });
    v.push(Entry {
        item: Item::Updates,
        section: Section::About,
        title: "Updates",
        words: Cow::Borrowed("update check release prerelease channel new version download install automatic automatically restart"),
    });
    v.push(Entry {
        item: Item::Links,
        section: Section::About,
        title: "Website and licenses",
        words: Cow::Borrowed("website github licence license third-party open source"),
    });
    v
}

/// Every word of `query` appears in the entry (letter case ignored).
fn matches(e: &Entry, query: &str) -> bool {
    let hay = format!("{} {} {}", e.title, e.words, e.section.label()).to_lowercase();
    query.to_lowercase().split_whitespace().all(|w| hay.contains(w))
}

pub struct SettingsWindow {
    pub win: DialogWindow,
    state: State,
}

struct State {
    section: Section,
    query: String,
    /// Put the keyboard in the search box on the next frame.
    focus_search: bool,
    /// A field of the window has the keyboard (matters when it is drawn
    /// inside the main window).
    has_focus: bool,
    /// The app icon, for About.
    icon: Option<egui::TextureHandle>,
    /// Changing a command's keys in the Keyboard section.
    keys: KeyEdit,
}

/// The Keyboard section's changing of a command's keys.
#[derive(Default)]
struct KeyEdit {
    /// The command whose keys are open under its row.
    open: Option<CommandId>,
    /// Waiting for a key to add to it.
    recording: bool,
    /// The key pressed while recording, for the open row to take.
    pressed: Option<Chord>,
    /// A key another command has, and that command: asks before taking it.
    conflict: Option<(Chord, CommandId)>,
    /// Why the key pressed can't be used.
    message: Option<String>,
    /// Asking before every command goes back to its default keys.
    confirm_reset_all: bool,
}

impl KeyEdit {
    /// Opens `cmd`'s keys, or closes them if open.
    fn toggle(&mut self, cmd: CommandId) {
        let open = (self.open != Some(cmd)).then_some(cmd);
        *self = KeyEdit { open, ..KeyEdit::default() };
    }

    /// The key pressed while recording, for the open command (see
    /// [`KeyEdit::record`]).
    fn take_pressed(&mut self, keymap: &Keymap) -> Option<SettingsAction> {
        let (cmd, chord) = (self.open?, self.pressed.take()?);
        let current: Vec<Chord> = keymap.keys_of(cmd).collect();
        self.record(keymap, cmd, &current, chord)
    }

    fn stop_recording(&mut self) {
        self.recording = false;
        self.pressed = None;
        self.message = None;
    }

    /// `chord` was pressed while recording a key for `cmd`, which has
    /// `current`: what to do. A key that can't be used is said, and the
    /// recording goes on; one another command has is asked about first.
    fn record(&mut self, keymap: &Keymap, cmd: CommandId, current: &[Chord], chord: Chord) -> Option<SettingsAction> {
        if let Some(why) = crate::keymap::why_not(chord) {
            self.message = Some(format!("{} {why}.", chord.label()));
            return None;
        }
        self.stop_recording();
        if current.contains(&chord) {
            return None;
        }
        match keymap.command_of(chord) {
            Some(other) if other != cmd => {
                self.conflict = Some((chord, other));
                None
            }
            _ => Some(SettingsAction::SetKeys(cmd, current.iter().copied().chain([chord]).collect())),
        }
    }
}

/// Takes this frame's keys from everything else, for the recorder: the
/// first key pressed, with its modifiers. Modifier keys pressed alone
/// (egui reports them as keys too) aren't it: they wait for their key.
/// (Typed text and egui's clipboard events go too.)
pub(crate) fn take_key(ui: &Ui) -> Option<Chord> {
    ui.input_mut(|i| {
        let mut first = None;
        i.events.retain(|e| match e {
            egui::Event::Key { key, pressed, modifiers, .. } => {
                if *pressed && first.is_none() && !crate::keymap::is_modifier(*key) {
                    first = Some(Chord::from_event(*key, *modifiers));
                }
                false
            }
            egui::Event::Text(_) | egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_) => false,
            _ => true,
        });
        first
    })
}

/// A command's name as the Keyboard section shows it.
pub(crate) fn command_title(keymap: &Keymap, cmd: CommandId) -> String {
    match COMMANDS.iter().find(|c| c.id == cmd) {
        Some(c) => c.title.trim_end_matches('…').to_owned(),
        None => match cmd {
            CommandId::GoToTab(n) => format!("Go to tab {n}"),
            CommandId::ShowPalette => "Command palette".to_owned(),
            CommandId::OwnCommand(i) => keymap.own_name(i).map_or_else(|| "a command of yours".to_owned(), |n| format!("“{n}”")),
            _ => cmd.name().map_or_else(|| format!("{cmd:?}"), |n| n.into_owned()),
        },
    }
}

impl SettingsWindow {
    pub fn new(win: DialogWindow, section: Section) -> Self {
        let state = State { section, query: String::new(), focus_search: true, has_focus: false, icon: None, keys: KeyEdit::default() };
        SettingsWindow { win, state }
    }

    /// Shows `section` (and brings the window to the front).
    pub fn go_to(&mut self, ctx: &Context, section: Section) {
        self.state.section = section;
        self.state.query.clear();
        self.state.focus_search = true;
        self.win.focus(ctx);
    }

    /// A field of the window has the keyboard.
    pub fn has_focus(&self) -> bool {
        self.state.has_focus
    }

    /// Shows the window for this frame. Returns what was changed in it, and
    /// whether it is to close.
    pub fn show(&mut self, ctx: &Context, env: &WindowEnv<'_>, v: &SettingsView<'_>) -> (Vec<SettingsAction>, bool) {
        let theme = env.theme;
        let mut actions = Vec::new();
        let mut close = false;
        let state = &mut self.state;
        if state.icon.is_none() {
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [env.icon.width as usize, env.icon.height as usize],
                &env.icon.rgba,
            );
            state.icon = Some(ctx.load_texture("xcmd-about-icon", img, egui::TextureOptions::LINEAR));
        }
        let shown = self.win.show(ctx, env, |ui, own_window| {
            let size = if own_window { ui.available_size() } else { SIZE - vec2(32.0, 64.0) };
            let (full, _) = ui.allocate_exact_size(size, Sense::hover());
            // Theme files dragged over the window's own viewport (in the main
            // window, the panels take drops): the themes folder's tile shows
            // it takes them.
            let dropping = own_window && ui.input(|i| !i.raw.hovered_files.is_empty());
            ui.data_mut(|d| d.insert_temp(Id::unique(DROPPING), dropping));
            if dropping {
                ui.ctx().request_repaint(); // the pointer moves without telling us
            }
            if own_window {
                let dropped: Vec<PathBuf> = ui.input(|i| {
                    i.raw.dropped_files.iter().map(|f| f.path().to_owned())
                        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("toml"))).collect()
                });
                if !dropped.is_empty() {
                    actions.push(SettingsAction::AddThemeFiles(dropped));
                }
            }
            state.contents(ui, theme, v, full, &mut actions, &mut close);
        });
        (actions, close || shown.close_requested)
    }
}

impl State {
    fn contents(
        &mut self,
        ui: &mut Ui,
        theme: &Theme,
        v: &SettingsView<'_>,
        full: Rect,
        actions: &mut Vec<SettingsAction>,
        close: &mut bool,
    ) {
        let ctx = ui.ctx().clone();
        let entries = entries(v.keymap);
        let query = self.query.trim().to_owned();
        let found: Vec<&Entry> =
            if query.is_empty() { Vec::new() } else { entries.iter().filter(|e| matches(e, &query)).collect() };

        // Sidebar.
        // Narrower when the window is small in points (zoomed in: the window
        // keeps its size, so its contents adapt), the body keeping most room.
        let side_w = SIDEBAR_W.min((full.width() * 0.32).max(110.0));
        let side = Rect::from_min_max(full.min, pos2(full.left() + side_w, full.bottom()));
        ui.painter().rect_filled(side, 0.0, theme.panel);
        ui.painter().vline(side.right(), side.y_range(), Stroke::new(1.0_f32, theme.border));
        let mut search_focused = false;
        ui.scope_builder(UiBuilder::new().max_rect(side.shrink2(vec2(10.0, 12.0))), |ui| {
            let search_id = ui.make_persistent_id("xcmd-settings-search");
            let search = crate::dialog::boxed_edit(
                ui,
                theme,
                search_id,
                Margin::symmetric(8, 6),
                egui::TextEdit::singleline(&mut self.query).hint_text("Search settings").desired_width(f32::INFINITY),
            );
            ctx.accesskit_node_builder(search.id, |b| b.set_label("Search settings"));
            if std::mem::take(&mut self.focus_search) {
                search.request_focus();
            }
            search_focused = search.has_focus();
            ui.add_space(10.0);

            let list_id = Id::unique("xcmd-settings-sections");
            ctx.accesskit_node_builder(list_id, |b| {
                b.set_role(accesskit::Role::TabList);
                b.set_label("Settings sections");
            });
            ui.spacing_mut().item_spacing.y = 2.0;
            // Scrolls when the sections don't fit (zoomed in a lot). In a
            // frame of the sidebar's color, which egui fades the edges to.
            egui::Frame::NONE.fill(theme.panel).show(ui, |ui| {
                egui::ScrollArea::vertical().id_salt("xcmd-settings-sections").auto_shrink([false, false]).show_autoscroll(ui, |ui| {
                    ui.scope_builder(UiBuilder::new().accessibility_parent(list_id), |ui| {
                        for (i, s) in Section::ALL.into_iter().enumerate() {
                            let hits = found.iter().filter(|e| e.section == s).count();
                            let selected = query.is_empty() && self.section == s;
                            let dim = !query.is_empty() && hits == 0;
                            let resp = section_row(
                                ui,
                                theme,
                                s.label(),
                                selected,
                                dim,
                                (!query.is_empty() && hits > 0).then_some(hits),
                            );
                            ctx.accesskit_node_builder(resp.id, |b| {
                                b.set_role(accesskit::Role::Tab);
                                b.set_label(if query.is_empty() {
                                    s.label().to_owned()
                                } else {
                                    format!("{}, {}", s.label(), crate::fmt::plural(hits, "result", "results"))
                                });
                                b.set_selected(selected);
                                b.set_position_in_set(i + 1);
                                b.set_size_of_set(Section::ALL.len());
                                b.add_action(accesskit::Action::Click);
                            });
                            if resp.clicked() {
                                self.section = s;
                                self.query.clear();
                            }
                        }
                    });
                });
            });
        });

        // Recording a key: the next key pressed is it (Esc stops), before
        // anything here takes keys (Esc closes the window).
        if self.keys.recording {
            match take_key(ui) {
                Some(c) if c.key == Key::Escape => self.keys.stop_recording(),
                Some(c) => self.keys.pressed = Some(c),
                None => {}
            }
        }

        // Escape clears the search first, then closes the window; an open
        // popup (the font menu) takes it itself, to close.
        if !egui::Popup::is_any_open(&ctx) && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            if !self.query.is_empty() {
                self.query.clear();
                self.focus_search = true;
            } else {
                *close = true;
            }
        }

        // The section, or the search results.
        let body = Rect::from_min_max(pos2(side.right() + 1.0, full.top()), full.max);
        ui.scope_builder(UiBuilder::new().max_rect(body), |ui| {
            egui::ScrollArea::vertical().id_salt("xcmd-settings-body").auto_shrink([false, false]).show_autoscroll(ui, |ui| {
                egui::Frame::NONE.inner_margin(Margin { left: 26, right: 26, top: 20, bottom: 20 }).show(
                    ui,
                    |ui| {
                        ui.set_width(ui.available_width());
                        if query.is_empty() {
                            let s = self.section;
                            if s != Section::About {
                                ui.label(RichText::new(s.label()).size(20.0).strong().color(theme.text));
                                if !s.blurb().is_empty() {
                                    ui.add_space(2.0);
                                    ui.add(egui::Label::new(RichText::new(s.blurb()).size(12.5).color(theme.muted)).wrap());
                                }
                                ui.add_space(12.0);
                            }
                            if s == Section::Keyboard {
                                reset_all_keys(ui, theme, v, &mut self.keys, actions);
                            }
                            let items: Vec<&Entry> = entries.iter().filter(|e| e.section == s).collect();
                            draw_items(ui, theme, v, &items, self.icon.as_ref(), &mut self.keys, actions);
                        } else if found.is_empty() {
                            ui.label(RichText::new(format!("Nothing matches “{query}”")).size(15.0).color(theme.text));
                            ui.add_space(4.0);
                            ui.label(RichText::new("Try another word, or fewer words.").color(theme.muted));
                        } else {
                            let n = crate::fmt::plural(found.len(), "result", "results");
                            ui.label(RichText::new(format!("{n} for “{query}”")).size(15.0).strong().color(theme.text));
                            ui.add_space(8.0);
                            for s in Section::ALL {
                                let items: Vec<&Entry> = found.iter().copied().filter(|e| e.section == s).collect();
                                if items.is_empty() {
                                    continue;
                                }
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(s.label().to_uppercase()).size(11.0).strong().color(theme.muted),
                                );
                                ui.add_space(4.0);
                                draw_items(ui, theme, v, &items, self.icon.as_ref(), &mut self.keys, actions);
                                ui.add_space(8.0);
                            }
                        }
                    },
                );
            });
        });
        // Something in this window has the keyboard (not, say, the panel's
        // cursor row when the window is drawn inside the main window).
        // A theme group first: re-reading its response on the mouse release
        // that gave it the keyboard would surrender it again (egui takes the
        // release as a click elsewhere, the group itself not being hovered).
        let group_focused = ctx.data_mut(|d| d.remove_temp::<bool>(Id::unique(GROUP_FOCUSED))).unwrap_or(false);
        self.has_focus = search_focused
            || self.keys.recording
            || group_focused
            || ctx.memory(|m| m.focused()).and_then(|id| ctx.read_response(id))
                .is_some_and(|r| full.contains(r.rect.center()));
    }
}

/// A row of the sidebar.
fn section_row(ui: &mut Ui, theme: &Theme, label: &str, selected: bool, dim: bool, hits: Option<usize>) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), SECTION_H), Sense::click());
    let p = ui.painter();
    if selected {
        theme.fill(p, rect, 6.0, theme.selection);
        let bar = Rect::from_min_size(pos2(rect.left(), rect.top() + 7.0), vec2(3.0, rect.height() - 14.0));
        p.rect_filled(bar, 1.5, theme.accent);
    } else if resp.hovered() {
        p.rect_filled(rect, 6.0, theme.hover);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let color = if dim { theme.faint } else { theme.text };
    p.text(pos2(rect.left() + 12.0, rect.center().y), Align2::LEFT_CENTER, label, FontId::proportional(13.5), color);
    if let Some(n) = hits {
        p.text(
            pos2(rect.right() - 10.0, rect.center().y),
            Align2::RIGHT_CENTER,
            n.to_string(),
            FontId::proportional(12.0),
            theme.muted,
        );
    }
    if resp.has_focus() {
        p.rect_stroke(rect.shrink(1.0), 6.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
    }
    resp
}

// ------------------------------------------------------------ themes --

/// The Theme setting: the mode as three radio buttons, one above the other,
/// each with its row of previews: System one split down the middle (the
/// light theme left, the dark one right), Light and Dark their themes.
/// Choosing a theme never changes the mode.
fn theme_setting(ui: &mut Ui, theme: &Theme, v: &SettingsView<'_>, first: bool, actions: &mut Vec<SettingsAction>) {
    // Under the themes folder, with no line between them: it would cost
    // height the section doesn't have.
    let _ = first;
    // A contrast theme takes the place of all of these while it is on.
    if theme.high_contrast.is_some() {
        ui.add_space(8.0);
        let note = "A Windows contrast theme is on: xcmd uses its colors, not the themes below.";
        ui.add(egui::Label::new(RichText::new(note).size(12.0).color(theme.text)).wrap());
        ui.add_space(4.0);
    }
    let lights = theme_choices(v, false);
    let darks = theme_choices(v, true);
    let modes = [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark];
    let ids = [
        ui.make_persistent_id("xcmd-theme-mode"),
        ui.make_persistent_id("xcmd-theme-light"),
        ui.make_persistent_id("xcmd-theme-dark"),
    ];
    let focused = ids.map(|id| ui.memory(|m| m.has_focus(id)));
    let current_mode = modes.iter().position(|m| *m == v.theme_mode).unwrap_or(0);
    let current_light = lights.iter().position(|c| c.source == v.light_theme.source);
    let current_dark = darks.iter().position(|c| c.source == v.dark_theme.source);
    let (mode_cursor, choose_mode) = group_keys(ui, ids[0], modes.len(), current_mode, false);
    let (light_cursor, choose_light) = group_keys(ui, ids[1], lights.len(), current_light.unwrap_or(0), true);
    let (dark_cursor, choose_dark) = group_keys(ui, ids[2], darks.len(), current_dark.unwrap_or(0), true);
    // Where the focus ring shows: not after a click until a key is used
    // (see `group_ring`; after the keys, which can bring it back).
    let ring = ids.map(|id| group_ring(ui, id));
    if choose_mode && mode_cursor != current_mode {
        actions.push(SettingsAction::Run(CommandId::SetTheme(modes[mode_cursor])));
    }
    for (choose, cursor, choices, current) in
        [(choose_light, light_cursor, &lights, current_light), (choose_dark, dark_cursor, &darks, current_dark)]
    {
        if choose && current != Some(cursor) {
            if let Some(choice) = choices.get(cursor) {
                actions.push(SettingsAction::SelectTheme(choice.clone()));
            }
        }
    }

    // On your own theme under the keyboard's cursor: F4 edits it, Delete
    // (or Shift+Delete, as for files) moves it to the trash.
    for (k, cursor, choices) in [(1, light_cursor, &lights), (2, dark_cursor, &darks)] {
        let Some(choice) = choices.get(cursor).filter(|c| focused[k] && matches!(c.source, ThemeSource::File(_))) else {
            continue;
        };
        let ThemeSource::File(path) = &choice.source else { continue };
        let (edit, delete, shift_delete) = ui.input_mut(|i| {
            // On Windows, egui gets Shift+Delete as Cut (the old shortcut
            // for it), as the panels allow for too.
            let cut = i.modifiers.shift
                && !i.modifiers.command
                && i.events.iter().any(|e| matches!(e, egui::Event::Cut));
            if cut {
                i.events.retain(|e| !matches!(e, egui::Event::Cut));
            }
            (
                i.consume_key(Modifiers::NONE, Key::F4),
                i.consume_key(Modifiers::NONE, Key::Delete),
                i.consume_key(Modifiers::SHIFT, Key::Delete) || cut,
            )
        });
        if edit {
            actions.push(SettingsAction::EditTheme(choice.clone()));
        }
        if delete || shift_delete {
            actions.push(SettingsAction::DeleteTheme(path.clone()));
        }
    }

    for (i, mode) in modes.into_iter().enumerate() {
        let chosen = v.theme_mode == mode;
        let fill = if chosen { theme.hover } else { Color32::TRANSPARENT };
        egui::Frame::NONE.fill(fill).corner_radius(8).inner_margin(Margin { left: 8, right: 8, top: 8, bottom: 5 }).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical(|ui| {
                let (label, note) = match mode {
                    ThemeMode::System => ("System", Some(if v.system_dark { "now dark" } else { "now light" })),
                    ThemeMode::Light => ("Light", None),
                    ThemeMode::Dark => ("Dark", None),
                };
                // The radio button on its own line; its previews below, the
                // whole width, wrapping.
                let radio = ui
                    .scope_builder(UiBuilder::new().accessibility_parent(ids[0]), |ui| {
                        radio_row(ui, theme, label, note, chosen, ring[0] && mode_cursor == i)
                    })
                    .inner;
                let mut take_mode = radio.clicked();
                if radio.clicked() {
                    group_clicked(ui, ids[0], i);
                }
                if radio.clicked() && !chosen {
                    actions.push(SettingsAction::Run(CommandId::SetTheme(mode)));
                }
                match mode {
                    ThemeMode::System => {
                        // The mode group's Tab stop, first of the setting's.
                        group_focus(ui, ids[0], radio.rect, "Mode", false, false);
                        // Its one preview, and in the room it leaves a new theme
                        // (which shows that theme files dropped on the window are
                        // taken).
                        ui.add_space(STRIP_PAD);
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = TILE_GAP;
                            ui.add_space(STRIP_PAD); // in line with the rows' first previews
                            let r = system_preview(ui, theme, v);
                            if r.clicked() {
                                take_mode = true;
                                group_clicked(ui, ids[0], i);
                                if !chosen {
                                    actions.push(SettingsAction::Run(CommandId::SetTheme(ThemeMode::System)));
                                }
                            }
                            let dropping = ui.data(|d| d.get_temp::<bool>(Id::unique(DROPPING))).unwrap_or(false);
                            let new = new_tile(ui, theme, dropping).on_hover_text(
                                "A copy of the theme shown now, to change in the theme editor (where Based on makes it light or dark). \
                                 Theme files (.toml) dropped on this window are added too.",
                            );
                            if new.clicked() {
                                actions.push(SettingsAction::NewTheme);
                            }
                        });
                    }
                    ThemeMode::Light | ThemeMode::Dark => {
                        let dark = mode == ThemeMode::Dark;
                        let k = if dark { 2 } else { 1 };
                        let (choices, current, cursor) =
                            if dark { (&darks, current_dark, dark_cursor) } else { (&lights, current_light, light_cursor) };
                        let cursor = ring[k].then_some(cursor);
                        let (clicked, rect) = theme_row(ui, theme, choices, current, cursor, ids[k], crate::theme::more_contrast(v.more_contrast), actions);
                        group_focus(ui, ids[k], rect, if dark { "Dark theme" } else { "Light theme" }, clicked, true);
                    }
                }
                if take_mode {
                    // After the group's own Tab stop was drawn (with System),
                    // so not through `group_focus`.
                    group_take(ui, ids[0]);
                }
            });
        });
        ui.add_space(2.0);
    }
    // Theme files that aren't themes, each with a way to it.
    for (path, error) in v.theme_file_errors {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(error).size(12.5).color(theme.error));
            if ui.link("Show").on_hover_text(path.display().to_string()).clicked() {
                actions.push(SettingsAction::ShowFile(path.clone()));
            }
        });
    }
    if let Some(error) = v.theme_error {
        ui.add(egui::Label::new(RichText::new(error).size(12.5).color(theme.error)).wrap());
    }
    ui.add_space(8.0);
}

/// More contrast: a switch for the themes' more-contrast variant, always.
/// While the system asks for it (macOS Increase contrast, the Linux
/// desktop's setting), it is on anyway: then the switch shows on, locked,
/// and says why.
fn contrast_setting(ui: &mut Ui, theme: &Theme, v: &SettingsView<'_>, first: bool, e: &Entry, actions: &mut Vec<SettingsAction>) {
    let about = if theme.high_contrast.is_some() {
        "A Windows contrast theme is on, and comes first."
    } else {
        "Stronger text, borders and outlines in every theme."
    };
    row(ui, theme, first, e.title, about, 40.0, |ui| {
        if crate::system::more_contrast() {
            let why = if cfg!(target_os = "macos") {
                "On while Increase contrast is on in System Settings"
            } else {
                "On while the desktop's high-contrast setting is on"
            };
            locked_switch_sensing(ui, theme, &format!("{}, on as the system asks", e.title), why, Sense::hover());
        } else if switch(ui, theme, v.more_contrast, e.title).clicked() {
            actions.push(SettingsAction::SetMoreContrast(!v.more_contrast));
        }
    });
}

/// The themes of one kind: the built-in ones, then the custom ones by name.
fn theme_choices(v: &SettingsView<'_>, dark: bool) -> Vec<ThemeChoice> {
    let mut customs: Vec<ThemeChoice> = v.custom_themes.iter().filter(|c| c.palette.dark == dark).cloned().collect();
    customs.sort_by_key(|c| c.name.to_lowercase());
    ThemeId::ALL.into_iter().filter(|id| id.is_dark() == dark).map(ThemeChoice::builtin).chain(customs).collect()
}

/// A radio button and its label (and a note after it), the width of the
/// row. Not focusable itself: its group is (see [`group_keys`]).
fn radio_row(ui: &mut Ui, theme: &Theme, label: &str, note: Option<&str>, on: bool, cursor: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::CLICK);
    let p = ui.painter();
    let c = pos2(rect.left() + 8.0, rect.top() + 11.0);
    p.circle_stroke(c, 7.0, Stroke::new(1.5_f32, if on { theme.accent } else { theme.muted }));
    if on {
        p.circle_filled(c, 3.5, theme.accent);
    }
    let text = p.text(pos2(c.x + 14.0, c.y), Align2::LEFT_CENTER, label, FontId::proportional(13.5), theme.text);
    let mut right = text.right();
    if let Some(note) = note {
        right = p.text(pos2(right + 8.0, c.y), Align2::LEFT_CENTER, note, FontId::proportional(12.0), theme.muted).right();
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if cursor {
        let ring = Rect::from_min_max(pos2(rect.left() - 3.0, rect.top()), pos2(right + 6.0, rect.bottom()));
        p.rect_stroke(ring, 6.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
    }
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(accesskit::Role::RadioButton);
        b.set_label(match note {
            Some(note) => format!("{label}, {note}"),
            None => label.to_owned(),
        });
        b.set_toggled(if on { accesskit::Toggled::True } else { accesskit::Toggled::False });
        b.add_action(accesskit::Action::Click);
    });
    resp
}

/// System's preview: the light theme's miniature on the left half, the
/// dark theme's on the right.
fn system_preview(ui: &mut Ui, theme: &Theme, v: &SettingsView<'_>) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(TILE_W, TILE_H), Sense::CLICK);
    let mini = Rect::from_min_size(rect.min, vec2(TILE_W, TILE_MINI_H));
    let p = ui.painter();
    let mid = mini.center().x.round();
    let more = crate::theme::more_contrast(v.more_contrast);
    draw_mini(&p.with_clip_rect(Rect::from_min_max(mini.min, pos2(mid, mini.bottom()))), mini, &v.light_theme.palette.contrasted(more));
    draw_mini(&p.with_clip_rect(Rect::from_min_max(pos2(mid, mini.top()), mini.max)), mini, &v.dark_theme.palette.contrasted(more));
    let name = format!("{} / {}", v.light_theme.name, v.dark_theme.name);
    finish_tile(ui, theme, &resp, rect, mini, &name, false, false); // its tooltip has the names
    resp.on_hover_text(name)
}

/// A row of theme previews, wrapping (in their more-contrast variants when
/// `more`); `current` is ringed and checked,
/// `cursor` (while the group has the keyboard) has the focus ring. Returns
/// whether one was clicked, and where the row is.
#[allow(clippy::too_many_arguments)]
fn theme_row(
    ui: &mut Ui,
    theme: &Theme,
    choices: &[ThemeChoice],
    current: Option<usize>,
    cursor: Option<usize>,
    group: Id,
    more: bool,
    actions: &mut Vec<SettingsAction>,
) -> (bool, Rect) {
    let mut clicked = false;
    let rect = ui
        .scope_builder(UiBuilder::new().accessibility_parent(group), |ui| {
            // Room around the previews for their focus ring and outline.
            egui::Frame::NONE
                .inner_margin(Margin { left: STRIP_PAD as i8, right: STRIP_PAD as i8, top: STRIP_PAD as i8, bottom: 0 })
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(TILE_GAP, TILE_GAP);
                        for (i, choice) in choices.iter().enumerate() {
                            let on = current == Some(i);
                            let (rect, resp) = ui.allocate_exact_size(vec2(TILE_W, TILE_H), Sense::CLICK);
                            let mini = Rect::from_min_size(rect.min, vec2(TILE_W, TILE_MINI_H));
                            // As it will be shown: in its more-contrast variant, when that's on.
                            draw_mini(ui.painter(), mini, &choice.palette.contrasted(more));
                            let elided = finish_tile(ui, theme, &resp, rect, mini, &choice.name, on, cursor == Some(i));
                            ui.ctx().accesskit_node_builder(resp.id, |b| {
                                b.set_role(accesskit::Role::RadioButton);
                                b.set_label(choice.name.as_str());
                                b.set_toggled(if on { accesskit::Toggled::True } else { accesskit::Toggled::False });
                                b.set_position_in_set(i + 1);
                                b.set_size_of_set(choices.len());
                                b.add_action(accesskit::Action::Click);
                            });
                            if resp.clicked() {
                                clicked = true;
                                group_clicked(ui, group, i);
                                if !on {
                                    actions.push(SettingsAction::SelectTheme(choice.clone()));
                                }
                            }
                            // Your own themes: double-click edits; a menu to edit or
                            // delete. (The first click chose it.)
                            // A shortened name in full in the tooltip.
                            let resp = if elided { resp.on_hover_text(choice.name.as_str()) } else { resp };
                            if let ThemeSource::File(path) = &choice.source {
                                if resp.double_clicked() {
                                    actions.push(SettingsAction::EditTheme(choice.clone()));
                                }
                                resp.context_menu(|ui| crate::menu_keys::keyboard(ui, |ui| theme_menu(ui, choice, path, actions)));
                                // The pencil: it can be edited, and a click on it does.
                                if edit_badge(ui, theme, resp.id, mini, &choice.name).clicked() {
                                    actions.push(SettingsAction::EditTheme(choice.clone()));
                                }
                                // The ×, while the pointer or the keyboard is on it.
                                let shown = ui.rect_contains_pointer(mini) || cursor == Some(i);
                                if shown && delete_badge(ui, theme, resp.id, mini, &choice.name).clicked() {
                                    actions.push(SettingsAction::DeleteTheme(path.clone()));
                                }
                            }
                        }
                    });
                })
                .response
                .rect
        })
        .inner;
    (clicked, rect)
}

/// The right-click menu of one of your own themes: Edit (the default, as
/// double-click), Show file (in the themes folder, in the active panel: to
/// back it up or send it), Delete.
fn theme_menu(ui: &mut Ui, choice: &ThemeChoice, path: &std::path::Path, actions: &mut Vec<SettingsAction>) {
    if ui.button(RichText::new("Edit theme").strong()).clicked() {
        actions.push(SettingsAction::EditTheme(choice.clone()));
        ui.close();
    }
    if ui.button("Show file").clicked() {
        actions.push(SettingsAction::ShowFile(path.to_owned()));
        ui.close();
    }
    if ui.button("Delete").clicked() {
        actions.push(SettingsAction::DeleteTheme(path.to_owned()));
        ui.close();
    }
}

/// The keys of a group of options with one Tab stop (`id`), laid out in a
/// row (`horizontal`) or a column: while it has the keyboard, the arrows
/// along it, Home and End move its cursor (from `current`), and Enter or
/// Space choose. The other arrows are left to egui, which moves the keyboard
/// to whatever is that way (the row above or below, say). Returns the cursor,
/// and whether it was chosen.
fn group_keys(ui: &mut Ui, id: Id, len: usize, current: usize, horizontal: bool) -> (usize, bool) {
    let key = id.with("cursor");
    if len == 0 || !ui.memory(|m| m.has_focus(id)) {
        ui.data_mut(|d| {
            d.remove::<usize>(key);
            d.remove::<bool>(id.with(BY_POINTER));
        });
        return (current.min(len.saturating_sub(1)), false);
    }
    let mut cursor = ui.data(|d| d.get_temp::<usize>(key)).unwrap_or(current).min(len - 1);
    let (back_key, forward_key) = if horizontal { (Key::ArrowLeft, Key::ArrowRight) } else { (Key::ArrowUp, Key::ArrowDown) };
    let (back, forward, home, end, choose) = ui.input_mut(|i| {
        let back = i.count_and_consume_key(Modifiers::NONE, back_key);
        let forward = i.count_and_consume_key(Modifiers::NONE, forward_key);
        let home = i.consume_key(Modifiers::NONE, Key::Home);
        let end = i.consume_key(Modifiers::NONE, Key::End);
        let enter = i.consume_key(Modifiers::NONE, Key::Enter);
        let space = i.consume_key(Modifiers::NONE, Key::Space);
        (back, forward, home, end, enter || space)
    });
    // The keyboard in use: its ring shows again (see `group_ring`).
    if back + forward > 0 || home || end || choose {
        ui.data_mut(|d| d.remove::<bool>(id.with(BY_POINTER)));
    }
    if home {
        cursor = 0;
    } else if end {
        cursor = len - 1;
    } else {
        cursor = (cursor + forward).saturating_sub(back).min(len - 1);
    }
    // The arrows used here don't also move the keyboard elsewhere: egui saw
    // them at the start of the frame, and only skips them from the frame
    // after the group got the keyboard (see `group_focus`).
    if back + forward > 0 {
        ui.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
    }
    ui.data_mut(|d| d.insert_temp(key, cursor));
    (cursor, choose)
}

/// Option `i` of group `id` was clicked: the keyboard's place in the group
/// (where [`group_keys`] draws the focus ring) moves there too. Else, with
/// the group already holding the keyboard, the ring would stay on the
/// option before.
///
/// The focus ring then stays hidden until a key is used in the group (see
/// [`group_ring`]): after a click it would only repeat what the click
/// already shows.
fn group_clicked(ui: &Ui, id: Id, i: usize) {
    ui.data_mut(|d| {
        d.insert_temp(id.with("cursor"), i);
        d.insert_temp(id.with(BY_POINTER), true);
    });
}

/// Whether group `id` shows its focus ring: it has the keyboard, which
/// reached it by Tab or was used in it since the last click (as browsers'
/// `:focus-visible`).
fn group_ring(ui: &Ui, id: Id) -> bool {
    ui.memory(|m| m.has_focus(id)) && !ui.data(|d| d.get_temp::<bool>(id.with(BY_POINTER))).unwrap_or(false)
}

/// The data key, under a group's id, marking that it got the keyboard by a
/// click (no focus ring until a key is used).
const BY_POINTER: &str = "by-pointer";

/// After a group's options are drawn: its one Tab stop, over `rect` (the
/// group's accessible node), taking the keyboard when `take` (one of its
/// options was clicked). While it has it, the arrows along it (see
/// [`group_keys`]) stay in it; the others move the keyboard away.
fn group_focus(ui: &mut Ui, id: Id, rect: Rect, label: &str, take: bool, horizontal: bool) {
    group_focus_as(ui, id, rect, label, take, horizontal, accesskit::Role::RadioGroup);
}

/// Group `id` takes the keyboard (one of its options was clicked). Always
/// through here: it also tells the window it has the keyboard this frame
/// (see `GROUP_FOCUSED`), or the click's release would take it back.
fn group_take(ui: &Ui, id: Id) {
    ui.memory_mut(|m| m.request_focus(id));
    ui.data_mut(|d| d.insert_temp(Id::unique(GROUP_FOCUSED), true));
    // egui locks the arrows in from the frame after: have one now, so the
    // first arrow pressed already moves along the group.
    ui.ctx().request_repaint();
}

/// The same, with the group's accessible `role` (a list, say).
fn group_focus_as(ui: &mut Ui, id: Id, rect: Rect, label: &str, take: bool, horizontal: bool, role: accesskit::Role) {
    if !rect.is_positive() {
        return;
    }
    let r = ui.interact(rect, id, Sense::FOCUSABLE);
    if take {
        group_take(ui, id);
    }
    ui.ctx().accesskit_node_builder(id, |b| {
        b.set_role(role);
        b.set_label(label);
    });
    if r.has_focus() || take {
        ui.data_mut(|d| d.insert_temp(Id::unique(GROUP_FOCUSED), true));
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                id,
                egui::EventFilter { tab: false, horizontal_arrows: horizontal, vertical_arrows: !horizontal, escape: false },
            )
        });
    }
}

/// A miniature of the app in `pal`, filling `mini`: two panels with rows
/// of an icon and a name, the left one active with its cursor row.
pub fn draw_mini(p: &egui::Painter, mini: Rect, pal: &Theme) {
    p.rect_filled(mini, 6.0, pal.bg);
    let inner = mini.shrink(6.0);
    let half = (inner.width() - 4.0) / 2.0;
    let rows = (((inner.height() - 4.0) / 8.0).floor() as usize).clamp(1, 8);
    for side in 0..2usize {
        let left = inner.left() + side as f32 * (half + 4.0);
        let panel = Rect::from_min_size(pos2(left, inner.top()), vec2(half, inner.height()));
        let edge = if side == 0 { pal.border_active } else { pal.border };
        p.rect(panel, 3.0, pal.panel, Stroke::new(1.0_f32, edge), egui::StrokeKind::Inside);
        for k in 0..rows {
            let y = panel.top() + 7.0 + k as f32 * 8.0;
            let cursor = side == 0 && k == 1;
            if cursor {
                let row = Rect::from_min_max(pos2(panel.left() + 2.0, y - 3.5), pos2(panel.right() - 2.0, y + 3.5));
                p.rect_filled(row, 1.5, pal.selection);
            }
            let icon = if k < 2 { pal.folder } else { pal.file_icon };
            p.rect_filled(Rect::from_center_size(pos2(panel.left() + 7.0, y), vec2(4.0, 4.0)), 1.0, icon);
            let len = [0.62, 0.45, 0.7, 0.38, 0.55][(k + side * 2) % 5] * (half - 16.0).min(60.0);
            let color = if cursor { pal.selected_text } else if k + 1 == rows { pal.muted } else { pal.text };
            p.rect_filled(Rect::from_min_size(pos2(panel.left() + 12.0, y - 1.0), vec2(len, 2.0)), 1.0, color);
        }
    }
}

/// A preview's name, centered under its miniature, using the gaps beside it
/// too; a name too long even for that ends in "…" (and true is returned).
fn tile_name(ui: &Ui, rect: Rect, mini: Rect, name: &str, color: Color32) -> bool {
    let mut job = egui::text::LayoutJob::simple_singleline(name.to_owned(), FontId::proportional(12.5), color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() + TILE_GAP - 2.0);
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    let at = pos2(rect.center().x - galley.size().x / 2.0, mini.bottom() + 3.0);
    let elided = galley.elided;
    ui.painter().galley(at, galley, color);
    elided
}

/// The pencil in the bottom-right corner of one of your own themes'
/// miniature: it can be edited. A click on it opens it in the theme editor
/// (over the preview, so the preview isn't chosen by that click).
fn edit_badge(ui: &Ui, theme: &Theme, tile: Id, mini: Rect, name: &str) -> Response {
    let c = pos2(mini.right() - 10.0, mini.bottom() - 10.0);
    let rect = Rect::from_center_size(c, vec2(18.0, 18.0));
    let resp = ui.interact(rect, tile.with("edit"), Sense::CLICK).on_hover_text("Edit");
    let hot = resp.hovered();
    let p = ui.painter();
    p.circle(c, 8.0, if hot { theme.panel } else { theme.raised }, Stroke::new(1.0_f32, if hot { theme.muted } else { theme.border }));
    let ink = if hot { theme.text } else { theme.muted };
    // A pencil, its point down to the left.
    p.line_segment([c + vec2(-1.6, 1.6), c + vec2(3.0, -3.0)], Stroke::new(2.4_f32, ink));
    p.add(egui::Shape::convex_polygon(
        vec![c + vec2(-3.8, 3.8), c + vec2(-3.2, 1.5), c + vec2(-1.5, 3.2)],
        ink,
        Stroke::NONE,
    ));
    if hot {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(accesskit::Role::Button);
        b.set_label(format!("Edit {name}"));
        b.add_action(accesskit::Action::Click);
    });
    resp
}

/// "New theme", after System's preview: a dashed outline with a plus, the
/// size of a preview, "New theme" below. While theme files are dragged
/// over the window, the outline is the accent and it says "Drop to add":
/// the window takes them.
fn new_tile(ui: &mut Ui, theme: &Theme, dropping: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(TILE_W, TILE_H), Sense::click());
    let mini = Rect::from_min_size(rect.min, vec2(TILE_W, TILE_MINI_H));
    let hot = resp.hovered();
    let color = if dropping { theme.accent } else if hot { theme.text } else { theme.muted };
    let p = ui.painter();
    if hot || dropping {
        p.rect_filled(mini, 6.0, theme.hover);
    }
    if hot {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let r = mini.shrink(0.5);
    let corners = [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom(), r.left_top()];
    let (edge, width) = if dropping { (theme.accent, 1.5_f32) } else if hot { (theme.muted, 1.0) } else { (theme.border, 1.0) };
    p.extend(egui::Shape::dashed_line(&corners, Stroke::new(width, edge), 4.0, 3.0));
    let c = mini.center();
    let stroke = Stroke::new(1.6_f32, color);
    p.line_segment([c - vec2(7.0, 0.0), c + vec2(7.0, 0.0)], stroke);
    p.line_segment([c - vec2(0.0, 7.0), c + vec2(0.0, 7.0)], stroke);
    tile_name(ui, rect, mini, if dropping { "Drop to add" } else { "New theme" }, color);
    if resp.has_focus() {
        p.rect_stroke(mini.expand(3.5), 8.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
    }
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(accesskit::Role::Button);
        b.set_label("New theme");
        b.add_action(accesskit::Action::Click);
    });
    resp
}

/// The × in the top-right corner of one of your own themes' miniature: a
/// click asks to move it to the trash (over the preview, so the preview
/// isn't chosen by that click).
fn delete_badge(ui: &Ui, theme: &Theme, tile: Id, mini: Rect, name: &str) -> Response {
    let c = pos2(mini.right() - 10.0, mini.top() + 10.0);
    let rect = Rect::from_center_size(c, vec2(18.0, 18.0));
    let resp = ui.interact(rect, tile.with("delete"), Sense::CLICK).on_hover_text("Delete");
    let hot = resp.hovered();
    let p = ui.painter();
    let (fill, edge, ink) = if hot {
        (theme.error, theme.error, theme.raised)
    } else {
        (theme.raised, theme.border, theme.muted)
    };
    p.circle(c, 8.0, fill, Stroke::new(1.0_f32, edge));
    let s = Stroke::new(1.6_f32, ink);
    p.line_segment([c + vec2(-3.0, -3.0), c + vec2(3.0, 3.0)], s);
    p.line_segment([c + vec2(-3.0, 3.0), c + vec2(3.0, -3.0)], s);
    if hot {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(accesskit::Role::Button);
        b.set_label(format!("Delete {name}"));
        b.add_action(accesskit::Action::Click);
    });
    resp
}

/// What a preview has around its miniature: its outline (the accent, and a
/// check in the top-left corner, when `on`), its name below, the pointer, and the focus ring when
/// `cursor`.
#[allow(clippy::too_many_arguments)]
fn finish_tile(ui: &Ui, theme: &Theme, resp: &Response, rect: Rect, mini: Rect, name: &str, on: bool, cursor: bool) -> bool {
    let p = ui.painter();
    let (ring, width) = if on {
        (theme.accent, 2.0)
    } else if resp.hovered() {
        (theme.muted, 1.0)
    } else {
        (theme.border, 1.0)
    };
    p.rect_stroke(mini, 6.0, Stroke::new(width, ring), egui::StrokeKind::Outside);
    if on {
        let c = pos2(mini.left() + 9.0, mini.top() + 9.0);
        p.circle(c, 7.0, theme.accent, Stroke::new(1.5_f32, theme.raised));
        let ink = Stroke::new(1.6_f32, theme.raised);
        p.line_segment([c + vec2(-3.2, 0.2), c + vec2(-0.9, 2.5)], ink);
        p.line_segment([c + vec2(-0.9, 2.5), c + vec2(3.3, -2.3)], ink);
    }
    let elided = tile_name(ui, rect, mini, name, if on { theme.text } else { theme.muted });
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if cursor {
        p.rect_stroke(mini.expand(3.5), 8.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
    }
    elided
}

fn draw_items(
    ui: &mut Ui,
    theme: &Theme,
    v: &SettingsView<'_>,
    items: &[&Entry],
    icon: Option<&egui::TextureHandle>,
    keys: &mut KeyEdit,
    actions: &mut Vec<SettingsAction>,
) {
    // A key pressed while recording, for the open row, before any row is
    // drawn: it may add a line under it.
    actions.extend(keys.take_pressed(v.keymap));
    let mut first = true;
    let mut group = None;
    for e in items {
        if let Item::Shortcut(k) = e.item {
            // A heading where a group starts; no line above its first row.
            let g = COMMANDS[k].group();
            if group != Some(g) {
                shortcut_heading(ui, theme, crate::palette::SHORTCUT_GROUPS[g], first);
                group = Some(g);
                first = true;
            }
            let c = &COMMANDS[k];
            let open = keys.open == Some(c.id);
            let below = open && (keys.conflict.is_some() || keys.message.is_some());
            let row = shortcut_row(ui, theme, c, &c.shown_keys(v.keymap), first, open, below);
            if row.clicked() {
                keys.toggle(c.id);
            } else if open {
                key_editor(ui, theme, v.keymap, keys, c, row.rect, actions);
            }
        } else {
            item(ui, theme, v, e, first, icon, actions);
        }
        first = false;
    }
}

/// A setting: its name and what it does on the left, its control on the right.
/// ▾ at the Editor field's right end (`rect`, inside its box), where the
/// app's dropdowns have theirs: it opens the editors found on this computer
/// (and System default). Returns the command line of the one picked.
fn editor_menu(ui: &mut Ui, theme: &Theme, current: &str, rect: Rect) -> Option<String> {
    let id = ui.make_persistent_id("xcmd-settings-editor-menu");
    let state = crate::dialog::pointer_state(ui, id);
    let button = ui.interact(rect, id, Sense::click());
    let open = egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&button));
    let fill = if open { theme.hover } else { crate::dialog::plain_fill(theme, state) };
    let p = ui.painter();
    // Around the arrow (where the app's dropdowns have it), not the whole
    // click area: else it sits off-center in the fill.
    let arrow = pos2(rect.right() - 11.0, rect.center().y);
    p.rect_filled(Rect::from_center_size(arrow, vec2(18.0, rect.height() - 8.0)), 4.0, fill);
    let ink = if button.hovered() || open { theme.text } else { theme.muted };
    crate::panel::triangle(ui.painter(), arrow, true, ink);
    if button.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    focus_ring(ui, &button, theme);
    ui.ctx().accesskit_node_builder(button.id, |b| {
        b.set_role(accesskit::Role::Button);
        b.set_label("Installed editors");
        b.add_action(accesskit::Action::Click);
    });
    let button = button.on_hover_text("Installed editors");
    let mut picked = None;
    egui::Popup::menu(&button).align(egui::RectAlign::BOTTOM_END).show(|ui| crate::menu_keys::keyboard(ui, |ui| {
        ui.set_min_width(200.0);
        let mut item = |ui: &mut Ui, name: &str, command: &str| {
            if ui.selectable_label(current.trim() == command, name).clicked() {
                picked = Some(command.to_owned());
                ui.close();
            }
        };
        item(ui, "System default", "");
        match crate::editors::installed() {
            Some(found) => {
                for e in found {
                    item(ui, &e.name, &e.command);
                }
                if found.is_empty() {
                    ui.label(RichText::new("No other editors found").size(12.5).color(theme.muted));
                }
            }
            None => {
                ui.label(RichText::new("Looking for editors…").size(12.5).color(theme.muted));
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
    }));
    picked.filter(|p| p != current)
}

/// A file or folder's path as the dialogs show what they act on ("Create
/// in"): its icon and the path, which can be selected, in a box; then a
/// borderless button with a folder's outline that shows it in the active panel
/// (`name` for screen readers). True when it is clicked.
fn path_box(ui: &mut Ui, theme: &Theme, path: &std::path::Path, is_dir: bool, name: &str) -> bool {
    // The box's height with one line of path: the button is as tall.
    const BUTTON: f32 = 34.0;
    // Close to the box (its hover fill is inset 3 more).
    let gap = 2.0;
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        let w = (ui.available_width() - BUTTON - gap).max(120.0);
        ui.allocate_ui_with_layout(vec2(w, 0.0), Layout::top_down(Align::Min), |ui| {
            ui.set_width(w);
            crate::dialog::context_box(ui, theme, &path.display().to_string(), is_dir);
        });
        let id = ui.next_auto_id();
        let state = crate::dialog::pointer_state(ui, id);
        let (rect, resp) = ui.allocate_exact_size(vec2(BUTTON, BUTTON), Sense::click());
        let p = ui.painter();
        // Borderless, as the app's other icon buttons (it is secondary):
        // a fill under the pointer only.
        p.rect_filled(rect.shrink(3.0), 5.0, crate::dialog::plain_fill(theme, state));
        // A folder's outline.
        let ink = Stroke::new(1.3_f32, if resp.hovered() { theme.text } else { theme.muted });
        let c = rect.center();
        let body = Rect::from_center_size(c + vec2(0.0, 1.0), vec2(16.0, 11.0));
        let tab_w = 6.5;
        let top = body.top() - 2.5;
        p.add(egui::Shape::closed_line(
            vec![
                body.left_bottom(),
                pos2(body.left(), top),
                pos2(body.left() + tab_w, top),
                pos2(body.left() + tab_w + 2.0, body.top()),
                body.right_top(),
                body.right_bottom(),
            ],
            ink,
        ));
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        focus_ring(ui, &resp, theme);
        ui.ctx().accesskit_node_builder(resp.id, |b| {
            b.set_role(accesskit::Role::Button);
            b.set_label(name);
            b.add_action(accesskit::Action::Click);
        });
        resp.on_hover_text("Show in the active panel").clicked()
    })
    .inner
}

fn row(
    ui: &mut Ui,
    theme: &Theme,
    first: bool,
    title: &str,
    about: &str,
    control_w: f32,
    control: impl FnOnce(&mut Ui),
) {
    row_colored(ui, theme, first, title, about, theme.muted, control_w, control);
}

/// [`row`] with its description in `about_color` (an error's, say).
#[allow(clippy::too_many_arguments)]
fn row_colored(
    ui: &mut Ui,
    theme: &Theme,
    first: bool,
    title: &str,
    about: &str,
    about_color: Color32,
    control_w: f32,
    control: impl FnOnce(&mut Ui),
) {
    if !first {
        let y = ui.cursor().top();
        ui.painter().hline(ui.max_rect().x_range(), y, Stroke::new(1.0_f32, theme.border));
    }
    ui.add_space(12.0);
    let w = ui.available_width();
    // The control ends at the right edge. `control_w` is a first guess: the
    // width its widgets took last frame, measured below, is used after.
    let measured_id = ui.make_persistent_id(("xcmd-settings-row-control", title));
    let measured: Option<f32> = ui.data(|d| d.get_temp(measured_id));
    let control_w = if control_w > 0.0 { measured.unwrap_or(control_w) } else { 0.0 };
    let gap = 16.0;
    // Too narrow for the text beside the control: the control goes under
    // the text instead of past the window's edge.
    if control_w > 0.0 && w - control_w - gap < 160.0 {
        ui.label(RichText::new(title).size(13.5).color(theme.text));
        if !about.is_empty() {
            ui.add_space(1.0);
            ui.add(egui::Label::new(RichText::new(about).size(12.0).color(about_color)).wrap());
        }
        ui.add_space(8.0);
        // Not measured here: the width it takes beside the text is what
        // decides when it fits there again.
        ui.allocate_ui_with_layout(vec2(w, 30.0), Layout::left_to_right(Align::Center), control);
        ui.add_space(12.0);
        return;
    }
    let text_w = w - control_w - gap;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.vertical(|ui| {
            ui.set_width(text_w);
            ui.label(RichText::new(title).size(13.5).color(theme.text));
            if !about.is_empty() {
                ui.add_space(1.0);
                ui.add(egui::Label::new(RichText::new(about).size(12.0).color(about_color)).wrap());
            }
        });
        if control_w > 0.0 {
            ui.add_space(gap);
            let used = ui
                .allocate_ui_with_layout(vec2(control_w, 30.0), Layout::left_to_right(Align::Center), control)
                .response
                .rect
                .width();
            if measured.is_none_or(|m| (m - used).abs() > 0.5) {
                ui.data_mut(|d| d.insert_temp(measured_id, used));
                ui.ctx().request_repaint(); // laid out again at that width
            }
        }
    });
    ui.add_space(12.0);
}

/// A setting whose controls get a line of their own under the title and
/// description, left-aligned, so something shown only at times (a reset
/// button) can follow them without moving anything.
fn stacked_row(ui: &mut Ui, theme: &Theme, first: bool, title: &str, about: &str, control: impl FnOnce(&mut Ui)) {
    if !first {
        let y = ui.cursor().top();
        ui.painter().hline(ui.max_rect().x_range(), y, Stroke::new(1.0_f32, theme.border));
    }
    ui.add_space(12.0);
    ui.label(RichText::new(title).size(13.5).color(theme.text));
    if !about.is_empty() {
        ui.add_space(1.0);
        ui.add(egui::Label::new(RichText::new(about).size(12.0).color(theme.muted)).wrap());
    }
    ui.add_space(8.0);
    ui.allocate_ui_with_layout(vec2(ui.available_width(), FIELD_H), Layout::left_to_right(Align::Center), control);
    ui.add_space(12.0);
}

fn item(
    ui: &mut Ui,
    theme: &Theme,
    v: &SettingsView<'_>,
    e: &Entry,
    first: bool,
    icon: Option<&egui::TextureHandle>,
    actions: &mut Vec<SettingsAction>,
) {
    match e.item {
        Item::SettingsFile => {
            // As a dialog shows what it acts on: a caption, the path's box.
            ui.add_space(4.0);
            // The dialogs' spacing: nothing between the caption and the box
            // but the caption's own.
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                crate::dialog::caption(ui, theme, e.title);
                match &v.config_file {
                    Some(file) => {
                        if path_box(ui, theme, file, false, "Show the settings file") {
                            actions.push(SettingsAction::ShowFile(file.clone()));
                        }
                    }
                    None => crate::dialog::context_text_box(ui, theme, "Not available on this system"),
                }
            });
            ui.add_space(16.0);
        }
        Item::OwnCommands => own_commands_setting(ui, theme, v, actions),
        Item::ThemesFolder => {
            ui.add_space(4.0);
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                crate::dialog::caption(ui, theme, e.title);
                if let Some(dir) = v.config_file.as_ref().and_then(|f| f.parent()).map(|d| d.join("themes")) {
                    if path_box(ui, theme, &dir, true, "Show the themes folder") {
                        actions.push(SettingsAction::ShowThemesFolder);
                    }
                } else {
                    crate::dialog::context_text_box(ui, theme, "Not available on this system");
                }
            });
            ui.add_space(10.0);
        }
        Item::Editor => {
            row(
                ui,
                theme,
                first,
                e.title,
                "The program F4 opens files in. In its command line, %f stands for the file; without it, the file goes last.",
                0.0,
                |_| {},
            );
            let mut text = v.editor.to_owned();
            // An editable combo box: the field, and ▾ inside its right end
            // (the text stops before it). As tall as the app's other fields
            // (Find's, the theme editor's Name), in their font.
            let margin = crate::dialog::FIELD;
            let menu_w = 30.0;
            let field = crate::dialog::boxed_edit(
                ui,
                theme,
                ui.make_persistent_id("xcmd-settings-editor"),
                Margin { right: margin.right + menu_w as i8, ..margin },
                egui::TextEdit::singleline(&mut text)
                    .hint_text("System default")
                    .desired_width(f32::INFINITY),
            );
            ctx_name(ui, &field, "Editor");
            if field.changed() {
                actions.push(SettingsAction::SetEditor(text.clone()));
            }
            let outer = field.rect.expand2(vec2(0.0, f32::from(margin.top)));
            let right = outer.right() + f32::from(margin.right) + menu_w;
            let menu_rect = Rect::from_min_max(pos2(right - menu_w, outer.top()), pos2(right, outer.bottom()));
            if let Some(command) = editor_menu(ui, theme, &text, menu_rect) {
                actions.push(SettingsAction::SetEditor(command));
            }
            ui.add_space(12.0);
        }
        Item::Theme => theme_setting(ui, theme, v, first, actions),
        Item::Contrast => contrast_setting(ui, theme, v, first, e, actions),
        Item::FileFont => {
            let mut family = v.file_font_family.to_owned();
            let mut size = v.file_font_size;
            stacked_row(ui, theme, first, e.title, "Only the file lists, on top of the zoom.", |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                // The menu gives way where the line is narrow: the size
                // stepper (about 150) and ↺ keep their room.
                let picker_w = (ui.available_width() - 150.0 - 8.0 - 8.0 - 22.0).clamp(120.0, FONT_PICKER_W);
                font_picker(ui, theme, v, &mut family, picker_w, actions);
                let range = crate::fonts::MIN_FILE_SIZE..=crate::fonts::MAX_FILE_SIZE;
                if let Some(new) = stepper(ui, theme, "xcmd-file-font-size", size, 0.5, range, " pt", 1, "File-list font size", &[]) {
                    size = new;
                }
                // Both, the font and its size, back to the default.
                let default = crate::fonts::DEFAULT_FILE_SIZE;
                let changed = !family.is_empty() || (size - default).abs() > 1e-3;
                let id = ui.make_persistent_id("xcmd-file-font-reset");
                let tip = format!("Back to System default, {default} pt");
                if crate::dialog::reset_button(ui, theme, id, changed, "Reset the file-list font", &tip) {
                    family.clear();
                    size = default;
                }
            });
            if family != v.file_font_family || size != v.file_font_size {
                actions.push(SettingsAction::SetFileFont(family, size));
            }
            if let Some(error) = v.font_error {
                ui.add(egui::Label::new(RichText::new(error).color(theme.error)).wrap());
                ui.add_space(4.0);
            }
            // The font highlighted in the menu while it is open, else the
            // file lists' own.
            let font = v.preview_font.clone().unwrap_or_else(|| v.file_font.clone());
            // A caption, as dialogs label their boxes: it looks like a real
            // file list, and isn't one.
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                crate::dialog::caption(ui, theme, "Preview");
                font_preview(ui, theme, &font);
            });
            ui.add_space(12.0);
        }
        Item::Zoom => stacked_row(
            ui,
            theme,
            first,
            e.title,
            "Everything: the panels, menus and dialogs. Ctrl++, Ctrl+- or Ctrl+wheel; Ctrl+0 resets.",
            |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let (min, max) = (crate::settings::MIN_ZOOM * 100.0, crate::settings::MAX_ZOOM * 100.0);
                let pct = (v.zoom * 100.0).round();
                let presets = [80.0, 90.0, 100.0, 110.0, 125.0, 150.0, 175.0, 200.0];
                if let Some(new) = stepper(ui, theme, "xcmd-zoom", pct, 10.0, min..=max, " %", 0, "Zoom", &presets) {
                    actions.push(SettingsAction::SetZoom(new / 100.0));
                }
                let changed = (v.zoom - 1.0).abs() > 0.001;
                let id = ui.make_persistent_id("xcmd-zoom-reset");
                if crate::dialog::reset_button(ui, theme, id, changed, "Reset zoom", "Back to 100 %") {
                    actions.push(SettingsAction::Run(CommandId::ZoomReset));
                }
            },
        ),
        Item::Hidden => row(
            ui,
            theme,
            first,
            e.title,
            if cfg!(target_os = "macos") {
                "Also list files and folders marked hidden. Cmd+Shift+. or Alt+."
            } else {
                "Also list files and folders marked hidden. Ctrl+H or Alt+."
            },
            40.0,
            |ui| {
                if switch(ui, theme, v.show_hidden, e.title).clicked() {
                    actions.push(SettingsAction::Run(CommandId::ToggleHidden));
                }
            },
        ),
        Item::Terminal => row(
            ui, theme, first, e.title, "Show the shell below the panels. Ctrl+O expands or collapses it.", 40.0,
            |ui| {
                if switch(ui, theme, v.show_terminal, e.title).clicked() {
                    actions.push(SettingsAction::Run(CommandId::ToggleTerminal));
                }
            },
        ),
        Item::InteractiveTerminal => row(
            ui, theme, first, e.title, "Type directly into the shell. Off: edit commands in a separate input and send them with Enter.", 40.0,
            |ui| {
                if switch(ui, theme, v.interactive_terminal, e.title).clicked() {
                    actions.push(SettingsAction::SetInteractiveTerminal(!v.interactive_terminal));
                }
            },
        ),
        Item::Columns => columns_setting(ui, theme, v, e, first, actions),
        Item::Shortcut(_) => {}
        Item::Plugin => {
            // The plugins, by package: each package where its first plugin
            // is in the list.
            let archives = archive_plugins(ui, v.disabled_plugins);
            let cards: Vec<&PluginView> = v.plugins.iter().chain(archives.iter()).collect();
            let package_of = |c: &PluginView| {
                let key = c.restart.as_ref().or(c.switch.as_ref())?;
                v.packages.iter().position(|p| p.keys.contains(key))
            };
            let mut drawn = Vec::new();
            for card in &cards {
                match package_of(card) {
                    None => plugin_card(ui, theme, card, None, actions),
                    Some(i) if drawn.contains(&i) => {}
                    Some(i) => {
                        drawn.push(i);
                        let mine: Vec<&PluginView> = cards.iter().copied().filter(|c| package_of(c) == Some(i)).collect();
                        package_group(ui, theme, &v.packages[i], &mine, actions);
                    }
                }
            }
            // Packages none of whose plugins is listed (only data, say).
            for (_, package) in v.packages.iter().enumerate().filter(|(i, _)| !drawn.contains(i)) {
                package_group(ui, theme, package, &[], actions);
            }
            available_list(ui, theme, v, actions);
            if let Some(saved) = &v.saved_passwords {
                saved_passwords_card(ui, theme, saved, actions);
            }
        }
        Item::About => {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if let Some(icon) = icon {
                    ui.add(egui::Image::new((icon.id(), vec2(56.0, 56.0))));
                }
                ui.add_space(8.0);
                ui.vertical(|ui| {
                    ui.label(RichText::new("Cross Commander").size(22.0).strong().color(theme.text));
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        // Selectable, to copy by hand; or all of it, with the copy icon.
                        ui.add(egui::Label::new(RichText::new(format!("Version {}", shown_version())).color(theme.muted)).selectable(true));
                        if copy_button(ui, theme, "Copy version info").clicked() {
                            actions.push(SettingsAction::CopyVersion);
                        }
                    });
                });
            });
            ui.add_space(14.0);
            ui.add(
                egui::Label::new(
                    RichText::new("A modern, cross-platform, open-source dual-pane file manager.").size(13.5).color(theme.text),
                )
                .wrap(),
            );
            // Portable: everything is kept in xcmd's folder.
            if let Some(portable) = xcmd_core::config::portable() {
                ui.add_space(6.0);
                let read_only = if portable.read_only() { " (read-only: nothing is saved)" } else { "" };
                let text = format!("Portable: {}{read_only}", portable.dir.display());
                ui.add(egui::Label::new(RichText::new(text).size(12.5).color(theme.muted)).wrap().selectable(true));
            }
            ui.add_space(12.0);
        }
        Item::Updates => updates_setting(ui, theme, v, first, actions),
        Item::Links => {
            if !first {
                let y = ui.cursor().top();
                ui.painter().hline(ui.max_rect().x_range(), y, Stroke::new(1.0_f32, theme.border));
            }
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.hyperlink_to("Website", "https://xcmd.io");
                ui.label(RichText::new("·").color(theme.faint));
                // The files every release has next to xcmd; else the project's.
                let beside = |name: &str| {
                    std::env::current_exe().ok().and_then(|exe| exe.parent().map(|d| d.join(name))).filter(|p| p.is_file())
                };
                let license = format!("License ({})", env!("CARGO_PKG_LICENSE"));
                match beside("LICENSE") {
                    Some(file) => {
                        if ui.link(license).on_hover_text("Show in the active panel").clicked() {
                            actions.push(SettingsAction::ShowFile(file));
                        }
                    }
                    None => {
                        ui.hyperlink_to(license, "https://github.com/xcmd-io/xcmd/blob/main/LICENSE");
                    }
                }
                if let Some(file) = beside("THIRD-PARTY-LICENSES.txt") {
                    ui.label(RichText::new("·").color(theme.faint));
                    if ui.link("Third-party licenses").on_hover_text("Show in the active panel").clicked() {
                        actions.push(SettingsAction::ShowFile(file));
                    }
                }
            });
            ui.add_space(12.0);
        }
    }
}

/// xcmd's version, as releases name it.
pub(crate) fn version() -> &'static str {
    option_env!("XCMD_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

/// The version as About shows it: a build of one's own (no version from
/// CI) says so, as it always finds an update.
pub(crate) fn shown_version() -> String {
    match option_env!("XCMD_BUILD_VERSION") {
        Some(version) => version.to_owned(),
        None => format!("{} (local build)", env!("CARGO_PKG_VERSION")),
    }
}

/// What Copy version info copies: the version, channel, system and
/// architecture.
pub(crate) fn version_info(channel: &str) -> String {
    let portable = if xcmd_core::config::portable().is_some() { ", portable" } else { "" };
    format!("Cross Commander {} ({channel}{portable}), {} {}", shown_version(), std::env::consts::OS, std::env::consts::ARCH)
}

/// A borderless copy icon (two overlapping pages), 22 points square: a fill
/// under the pointer; `tip` on hover and for screen readers.
fn copy_button(ui: &mut Ui, theme: &Theme, tip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::click());
    let hot = resp.hovered();
    let p = ui.painter();
    if hot {
        p.rect_filled(rect, 5.0, theme.hover);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let ink = Stroke::new(1.3_f32, if hot { theme.text } else { theme.muted });
    let c = rect.center();
    // The front page whole, the one behind only where it shows.
    let back = Rect::from_min_size(c + vec2(-5.0, -5.5), vec2(8.0, 9.0));
    let front = back.translate(vec2(3.0, 3.0));
    p.add(egui::Shape::line(
        vec![
            pos2(front.left(), back.bottom()),
            back.left_bottom(),
            back.left_top(),
            back.right_top(),
            pos2(back.right(), front.top()),
        ],
        ink,
    ));
    p.rect_stroke(front, 1.5, ink, egui::StrokeKind::Middle);
    focus_ring(ui, &resp, theme);
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(accesskit::Role::Button);
        b.set_label(tip);
        b.add_action(accesskit::Action::Click);
    });
    resp.on_hover_text(tip)
}

/// About's updates, as settings rows: the **Channel**; **Updates**, what
/// there is (and when it last checked) with the one action that fits at
/// the row's end (Check now, Download, a bar and Cancel, Restart, Try
/// again); then automatic installing.
fn updates_setting(ui: &mut Ui, theme: &Theme, v: &SettingsView<'_>, first: bool, actions: &mut Vec<SettingsAction>) {
    let u = v.update;
    if !u.enabled() {
        row(ui, theme, first, "Updates", &u.status, 0.0, |_| {});
        return;
    }
    row(
        ui,
        theme,
        first,
        "Channel",
        "Release: tested versions. Prerelease: every build, sooner.",
        2.0 * 92.0,
        |ui| {
            let release = u.channel == crate::updater::Channel::Release;
            ui.add_enabled_ui(!u.busy, |ui| {
                if let Some(first) = crate::theme_editor::segmented(ui, theme, release, ["Release", "Prerelease"], 92.0) {
                    let channel = if first { crate::updater::Channel::Release } else { crate::updater::Channel::Prerelease };
                    actions.push(SettingsAction::UpdateChannel(channel));
                }
            });
        },
    );

    // What there is, and what to do about it.
    let version = u.release_version().unwrap_or_default();
    let checked = u.last_checked().map(|when| format!(" Last checked {}.", ago(when))).unwrap_or_default();
    if let Some(d) = u.download_task() {
        let about = match (d.verifying, d.total) {
            (true, _) => format!("Verifying version {version}…"),
            (false, Some(total)) => format!("Downloading version {version}: {} of {}", crate::fmt::size(d.received), crate::fmt::size(total)),
            (false, None) => format!("Downloading version {version}: {}", crate::fmt::size(d.received)),
        };
        let done = if d.verifying { Some(1.0) } else { d.total.map(|t| d.received as f32 / t.max(1) as f32) };
        row(ui, theme, false, "Updates", &about, 220.0, |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let (bar, _) = ui.allocate_exact_size(vec2(120.0, 6.0), Sense::hover());
            let p = ui.painter();
            p.rect_filled(bar, 3.0, theme.border);
            let to = done.unwrap_or(0.0).clamp(0.0, 1.0);
            p.rect_filled(Rect::from_min_size(bar.min, vec2(bar.width() * to, bar.height())), 3.0, theme.accent);
            if crate::dialog::plain_button(ui, theme, "Cancel", !d.verifying, FIELD_H).clicked() {
                actions.push(SettingsAction::UpdateCancel);
            }
        });
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
    } else if u.downloaded() {
        let about = format!("Version {version} is downloaded and verified. It is installed when xcmd closes, or now with Restart.");
        row(ui, theme, false, "Updates", &about, 90.0, |ui| {
            if primary_button(ui, theme, "Restart").on_hover_text("Install it and restart xcmd").clicked() {
                actions.push(SettingsAction::Run(CommandId::InstallUpdate));
            }
        });
    } else if let Some(why) = &u.failure {
        row_colored(ui, theme, false, "Updates", why, theme.error, 90.0, |ui| {
            if crate::dialog::plain_button(ui, theme, "Try again", true, FIELD_H).clicked() {
                actions.push(SettingsAction::Run(CommandId::DownloadUpdate));
            }
        });
    } else if u.checking() {
        row(ui, theme, false, "Updates", "Checking for updates…", 0.0, |_| {});
    } else if u.available() {
        let about = format!("Version {version} is available.{checked}");
        row(ui, theme, false, "Updates", &about, 90.0, |ui| {
            // As the status bar's button says it: the same action.
            if primary_button(ui, theme, "Update").on_hover_text(format!("Download version {version}, then Restart installs it")).clicked() {
                actions.push(SettingsAction::Run(CommandId::DownloadUpdate));
            }
        });
    } else {
        // Up to date, or the last check failed: its words.
        let failed = u.status.contains("failed") || u.status.starts_with("Cannot");
        let none_yet = u.status.starts_with(crate::updater::NO_RELEASES);
        let (about, color) = if failed {
            (u.status.clone(), theme.error)
        } else if none_yet {
            // Nothing to be behind of: said as it is, not as an error.
            (format!("{}{checked}", u.status), theme.muted)
        } else {
            (format!("Up to date.{checked}"), theme.muted)
        };
        row_colored(ui, theme, false, "Updates", &about, color, 100.0, |ui| {
            if crate::dialog::plain_button(ui, theme, "Check now", true, FIELD_H).clicked() {
                actions.push(SettingsAction::UpdateCheck);
            }
        });
    }

    // Plugin executables next to xcmd that no release put there as they
    // are: kept, overriding the packages, unless removed.
    if u.downloaded() && !u.conflicts.is_empty() {
        egui::Frame::NONE.fill(theme.hover).corner_radius(8).inner_margin(Margin::same(10)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let n = u.conflicts.len();
            let text = format!(
                "{} next to xcmd {} installed with it: {}. Plugins now come as packages; updating keeps {} as {}.",
                crate::fmt::plural(n, "plugin", "plugins"),
                if n == 1 { "wasn't" } else { "weren't" },
                u.conflicts.join(", "),
                if n == 1 { "it" } else { "them" },
                if n == 1 { "an override" } else { "overrides" },
            );
            ui.add(egui::Label::new(RichText::new(text).size(12.5).color(theme.text)).wrap());
            ui.add_space(6.0);
            let remove = if n == 1 { "Remove it" } else { "Remove them" };
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                if switch(ui, theme, u.replace_unknown, remove).clicked() {
                    actions.push(SettingsAction::UpdateReplaceUnknown(!u.replace_unknown));
                }
                ui.label(RichText::new(remove).size(13.0).color(theme.text));
            });
        });
        ui.add_space(12.0);
    }

    row(
        ui,
        theme,
        false,
        "Install updates automatically",
        "Once a download is verified, xcmd installs it and restarts.",
        40.0,
        |ui| {
            if switch(ui, theme, v.auto_restart_updates, "Install updates automatically").clicked() {
                actions.push(SettingsAction::Run(CommandId::ToggleAutoRestartUpdates));
            }
        },
    );
}

/// A filled button in the accent, as the dialogs' main action.
fn primary_button(ui: &mut Ui, theme: &Theme, label: &str) -> Response {
    let state = crate::dialog::pointer_state(ui, ui.next_auto_id());
    let on_fill = theme.on_strong();
    // As the dialogs' primary buttons.
    let b = egui::Button::new(RichText::new(label).color(on_fill).strong())
        .fill(crate::dialog::filled(theme, theme.strong_fill(theme.accent), state))
        .stroke(crate::dialog::strong_stroke(theme, state))
        .corner_radius(6)
        .min_size(vec2(64.0, FIELD_H));
    let r = ui.add(b);
    focus_ring(ui, &r, theme);
    r
}

/// How long ago `secs` (since 1970) was: "just now", "10 minutes ago"…
fn ago(secs: u64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let d = now.saturating_sub(secs);
    match d {
        0..60 => "just now".to_owned(),
        60..3600 => format!("{} ago", crate::fmt::plural((d / 60) as usize, "minute", "minutes")),
        3600..86400 => format!("{} ago", crate::fmt::plural((d / 3600) as usize, "hour", "hours")),
        _ => format!("{} ago", crate::fmt::plural((d / 86400) as usize, "day", "days")),
    }
}

/// Which columns the active panel shows, in what order: a switch to show or
/// hide each, and buttons to move it.
fn columns_setting(ui: &mut Ui, theme: &Theme, v: &SettingsView<'_>, e: &Entry, first: bool, actions: &mut Vec<SettingsAction>) {
    let c = &v.columns;
    let act = |actions: &mut Vec<SettingsAction>, a: ColumnsAction| actions.push(SettingsAction::Columns(a));
    // The page's width before anything here: egui widens a column's room
    // when a line in it runs over, and the box below goes by this instead.
    let page_w = ui.max_rect().width();
    let about = "Which columns each plugin's tabs show. A tab picks its column set in the column header's right-click menu.";
    row(ui, theme, first, e.title, about, 0.0, |_| {});
    let picker_label = |ui: &mut Ui, text: &str| {
        let (r, _) = ui.allocate_exact_size(vec2(84.0, FIELD_H), Sense::hover());
        ui.painter().text(r.left_center(), Align2::LEFT_CENTER, text, egui::FontId::proportional(13.0), theme.text);
    };
    // Whose columns.
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        picker_label(ui, "Plugin");
        let names: Vec<(usize, &str)> = c.plugins.iter().enumerate().map(|(i, (_, name, ..))| (i, name.as_str())).collect();
        let current = c.plugins.iter().position(|(id, ..)| *id == c.plugin).unwrap_or(0);
        let mut pick = current;
        // Each with its icon, as the drive menu and the bookmark form show them.
        let icon_of = |i: usize| c.plugins.get(i).map_or(crate::tabs::RootIcon::Drive, |p| p.3);
        let id = ui.make_persistent_id("xcmd-settings-column-plugin");
        // After the label: the room left on the line.
        let menu_w = ui.available_width().clamp(140.0, 220.0);
        let r = crate::find_dlg::icon_dropdown(ui, theme, id, &mut pick, &names, &icon_of, menu_w, FIELD_H);
        let name = names.get(current).map_or("", |(_, n)| *n);
        ui.ctx().accesskit_node_builder(r.id, |b| b.set_label(format!("Plugin, {name}")));
        if pick != current {
            if let Some((id, ..)) = c.plugins.get(pick) {
                act(actions, ColumnsAction::Plugin(id.clone()));
            }
        }
    });
    ui.add_space(6.0);
    let Some(columns) = &c.columns else {
        // Its columns aren't known: no sets to pick from, nothing to show.
        let (name, why) = c
            .plugins
            .iter()
            .find(|(id, ..)| *id == c.plugin)
            .map_or((c.plugin.as_str(), "isn't running"), |(_, name, why, _)| (name.as_str(), why.as_deref().unwrap_or("isn't running")));
        let text = format!("{name} {why}. Its columns are known once it runs.");
        ui.add(egui::Label::new(RichText::new(text).size(12.5).color(theme.muted)).wrap());
        ui.add_space(12.0);
        return;
    };
    // Which set (or the top level), and making one, in the menu; renaming
    // and deleting it, and its columns back to the plugin's own, after it.
    // As wide as the Plugin menu above it. Where the buttons don't fit on
    // its line, they go on the next, under the menu.
    let menu_w = (ui.available_width() - 92.0).clamp(140.0, 220.0);
    let one_line = ui.available_width() >= 92.0 + menu_w + 8.0 + 200.0;
    let buttons = |ui: &mut Ui, actions: &mut Vec<SettingsAction>| {
        let named = c.set.is_some() && c.layout.is_none();
        let why = if c.layout.is_some() { "These columns have no column sets" } else { "The default column set can't be renamed or deleted" };
        for (text, name, a) in [
            ("Rename…", "Rename the column set", ColumnsAction::RenameSet),
            ("Delete", "Delete the column set", ColumnsAction::DeleteSet),
        ] {
            let b = crate::dialog::plain_button(ui, theme, text, named, FIELD_H);
            ctx_name(ui, &b, name);
            if b.on_disabled_hover_text(why).clicked() {
                act(actions, a);
            }
        }
        let id = ui.make_persistent_id("xcmd-settings-columns-reset");
        let tip = if c.layout.is_some() { "Back to the plugin's own columns here" } else { "Back to the plugin's own columns in this set" };
        if crate::dialog::reset_button(ui, theme, id, c.customized, "Reset the columns", tip) {
            act(actions, ColumnsAction::Reset);
        }
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        picker_label(ui, "Column set");
        // The top level and layouts (if it has columns of their own), a
        // line, Default, the named sets, New column set….
        use crate::find_dlg::DropItem;
        // Layouts are numbered after the sets.
        let first_layout = c.sets.len() + 1;
        let mut items = Vec::new();
        items.extend(c.layouts.iter().enumerate().map(|(i, (_, label))| DropItem::Option(first_layout + i, label.as_str())));
        if !c.layouts.is_empty() {
            items.push(DropItem::Separator);
        }
        items.push(DropItem::Option(0, "Default"));
        items.extend(c.sets.iter().enumerate().map(|(i, s)| DropItem::Option(i + 1, s.as_str())));
        items.push(DropItem::Command("New column set…"));
        let current = match &c.layout {
            Some(layout) => c.layouts.iter().position(|(k, _)| k == layout).map_or(0, |i| first_layout + i),
            None => c.set.as_ref().and_then(|s| c.sets.iter().position(|n| n == s)).map_or(0, |i| i + 1),
        };
        let mut pick = current;
        let (r, command) = crate::find_dlg::dropdown_items(ui, theme, ui.make_persistent_id("xcmd-settings-column-set"), &mut pick, &items, menu_w);
        let shown = match &c.layout {
            Some(layout) => c.layouts.iter().find(|(k, _)| k == layout).map_or(layout.as_str(), |(_, label)| label.as_str()),
            None => c.set.as_deref().unwrap_or("Default"),
        };
        ui.ctx().accesskit_node_builder(r.id, |b| b.set_label(format!("Column set, {shown}")));
        if command.is_some() {
            act(actions, ColumnsAction::NewSet);
        } else if pick != current {
            if pick >= first_layout {
                if let Some((key, _)) = c.layouts.get(pick - first_layout) {
                    act(actions, ColumnsAction::Layout(key.clone()));
                }
            } else if pick == 0 {
                act(actions, ColumnsAction::Set(None));
            } else if let Some(name) = c.sets.get(pick - 1) {
                act(actions, ColumnsAction::Set(Some(name.clone())));
            }
        }
        if one_line {
            buttons(ui, actions);
        }
    });
    if !one_line {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            // Under the menu, where there's room for them all there (with
            // ↺'s); else from the left edge, so they don't run over it.
            if ui.available_width() >= 92.0 + 200.0 {
                ui.add_space(92.0);
            }
            buttons(ui, actions);
        });
    }
    ui.add_space(10.0);
    column_list(ui, theme, columns, page_w, actions);
    ui.add_space(6.0);
    ui.add(
        egui::Label::new(
            RichText::new(
                "Drag a row or press Alt+↑ / Alt+↓ to move a column.",
            )
            .size(12.0)
            .color(theme.muted),
        )
        .wrap(),
    );
    ui.add_space(12.0);
}

/// A column being dragged to another place in the Columns list (as a tab
/// in its strip): it follows the pointer, and the other rows slide aside.
#[derive(Clone)]
struct RowDrag {
    key: String,
    /// Pointer y minus the row's top where the drag started.
    grab_dy: f32,
    /// Esc pressed: it goes back, ignored until the button is released.
    cancelled: bool,
}

/// A row of the Columns list, as tall as the panels' rows.
const COLUMN_ROW_H: f32 = 32.0;

/// A set's columns in a box, one row each: dots that say it can be dragged,
/// a switch to show or hide the column (locked on for one that is always
/// shown), its name, and ↑ ↓ at the right end to move it one place.
///
/// A row is dragged (from anywhere but its switch and arrows) as a tab is:
/// it follows the pointer, the others slide aside to show where it will
/// go, and Esc puts it back.
///
/// The list is one Tab stop (as the theme groups): ↑ ↓ (Home, End) move
/// its cursor between the rows, Space or Enter shows or hides that column,
/// and Alt+↑ / Alt+↓ move it, the cursor going along. A click on a row
/// gives the list the keyboard, on that row.
fn column_list(ui: &mut Ui, theme: &Theme, columns: &[(String, String, bool, bool)], page_w: f32, actions: &mut Vec<SettingsAction>) {
    let act = |actions: &mut Vec<SettingsAction>, a: ColumnsAction| actions.push(SettingsAction::Columns(a));
    let n = columns.len();
    if n == 0 {
        return;
    }
    let gid = ui.make_persistent_id("xcmd-settings-column-list");
    let cursor_key = gid.with("cursor");
    let drag_key = gid.with("dragging");
    let gen_key = gid.with("generation");
    let focused = ui.memory(|m| m.has_focus(gid));

    // Alt+↑ / Alt+↓ move the cursor's column, before `group_keys` takes
    // the plain arrows.
    let mut cursor = ui.data(|d| d.get_temp::<usize>(cursor_key)).unwrap_or(0).min(n - 1);
    if focused {
        let (up, down) =
            ui.input_mut(|i| (i.consume_key(Modifiers::ALT, Key::ArrowUp), i.consume_key(Modifiers::ALT, Key::ArrowDown)));
        let key = &columns[cursor].0;
        if up && cursor > 0 {
            act(actions, ColumnsAction::Move(key.clone(), -1));
            cursor -= 1;
        } else if down && cursor + 1 < n {
            act(actions, ColumnsAction::Move(key.clone(), 1));
            cursor += 1;
        }
        ui.data_mut(|d| d.insert_temp(cursor_key, cursor));
    }
    let (cursor, choose) = group_keys(ui, gid, n, cursor, false);
    if choose && columns[cursor].3 {
        act(actions, ColumnsAction::Toggle(columns[cursor].0.clone()));
    }

    let mut drag: Option<RowDrag> = ui.data(|d| d.get_temp(drag_key));
    if let Some(d) = drag.as_mut().filter(|d| !d.cancelled) {
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            d.cancelled = true;
            let d = d.clone();
            ui.data_mut(|m| m.insert_temp(drag_key, d));
        }
    }
    let from = drag.as_ref().filter(|d| !d.cancelled).and_then(|d| columns.iter().position(|c| c.0 == d.key));
    // How many times each column was dropped by dragging: its glide starts
    // afresh where it landed (its previous height is no longer where it is).
    let mut drops: std::collections::HashMap<String, u64> = ui.data(|d| d.get_temp(gen_key)).unwrap_or_default();
    let pointer = ui.ctx().pointer_latest_pos();
    let mut take = false; // a row was clicked: the list takes the keyboard
    let mut start: Option<(usize, f32)> = None; // a row's drag began (its top)
    let mut drop_to: Option<usize> = None;

    // As wide as the lines between the settings (`page_w`), not whatever
    // room a line above that ran over may have left.
    let outer_w = page_w;
    let frame = egui::Frame::NONE
        .fill(theme.panel)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(6)
        .inner_margin(Margin::symmetric(6, 4))
        .show(ui, |ui| {
            ui.set_width((outer_w - 12.0).max(0.0));
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            // The rows' places; while one is dragged they are drawn shifted
            // from them, and it follows the pointer.
            let w = ui.available_width();
            let slots: Vec<Rect> = (0..n).map(|_| ui.allocate_exact_size(vec2(w, COLUMN_ROW_H), Sense::hover()).0).collect();
            let top = slots[0].top();
            let bottom = slots[n - 1].bottom();
            let mut shift = vec![0.0; n];
            let mut floating: Option<Rect> = None;
            if let (Some(f), Some(p), Some(d)) = (from, pointer, drag.as_ref()) {
                let y = (p.y - d.grab_dy).clamp(top, bottom - COLUMN_ROW_H);
                let heights = vec![COLUMN_ROW_H; n];
                let to = crate::tabs::drop_index_gap(&heights, Some(f), COLUMN_ROW_H, y + COLUMN_ROW_H / 2.0 - top, 0.0);
                shift = crate::tabs::shifts_gap(&heights, Some(f), Some(to), COLUMN_ROW_H, 0.0);
                drop_to = Some(to);
                floating = Some(Rect::from_min_size(pos2(slots[0].left(), y), vec2(w, COLUMN_ROW_H)));
            } else {
                // Hairlines between the rows (not while they move).
                for r in &slots[..n - 1] {
                    ui.painter().hline(r.x_range(), r.bottom(), Stroke::new(1.0_f32, if theme.high_contrast.is_some() { theme.border } else { theme.border.gamma_multiply(0.5) }));
                }
            }
            for i in (0..n).filter(|&i| Some(i) != from).chain(from) {
                // Each column glides to its place, also when it was moved
                // (by the arrows or Alt+↑ / Alt+↓) and when others make room
                // for a dragged one: its height below the list's top is
                // animated (not its place on screen, which moves when the
                // page scrolls). The dragged one follows the pointer; once
                // dropped it starts afresh where it landed (`drops`).
                let rect = match floating.filter(|_| Some(i) == from) {
                    Some(r) => r,
                    None => {
                        let key = &columns[i].0;
                        let id = gid.with(("y", key, drops.get(key).copied().unwrap_or(0)));
                        let y = slots[i].top() - top + shift[i];
                        let y = ui.ctx().animate_value_with_time(id, y, crate::system::motion(crate::tabs::SLIDE_TIME));
                        Rect::from_min_size(pos2(slots[i].left(), top + y), slots[i].size())
                    }
                };
                let lifted = Some(i) == from;
                let ring = focused && i == cursor && from.is_none();
                let (row, clicked) = column_row(ui, theme, gid, rect, i, n, &columns[i], ring, lifted, actions);
                if clicked {
                    take = true;
                    ui.data_mut(|d| d.insert_temp(cursor_key, i));
                }
                if drag.is_none() && row.drag_started_by(egui::PointerButton::Primary) {
                    start = Some((i, rect.top()));
                }
            }
        });

    // Drag bookkeeping: start, drop, cancel.
    if let (Some((i, row_top)), Some(p)) = (start, pointer) {
        let d = RowDrag { key: columns[i].0.clone(), grab_dy: p.y - row_top, cancelled: false };
        ui.data_mut(|m| {
            m.insert_temp(drag_key, d);
            m.insert_temp(cursor_key, i);
        });
        take = true;
    } else if let Some(d) = drag.as_ref() {
        if ui.input(|i| i.pointer.any_down()) {
            ui.ctx().set_cursor_icon(if d.cancelled { egui::CursorIcon::Default } else { egui::CursorIcon::Grabbing });
            ui.ctx().request_repaint();
        } else {
            ui.data_mut(|m| m.remove::<RowDrag>(drag_key));
            if let (Some(f), Some(to)) = (from, drop_to) {
                if to != f {
                    act(actions, ColumnsAction::Move(d.key.clone(), to as isize - f as isize));
                    *drops.entry(d.key.clone()).or_insert(0) += 1;
                    ui.data_mut(|m| {
                        m.insert_temp(cursor_key, to);
                        m.insert_temp(gen_key, drops);
                    });
                }
            }
        }
    }

    let (label, shown) = (&columns[cursor].1, columns[cursor].2);
    let name = format!(
        "Columns: {label}, {}, {} of {n}. Space shows or hides it, Alt+Up and Alt+Down move it",
        if shown { "shown" } else { "hidden" },
        cursor + 1
    );
    group_focus_as(ui, gid, frame.response.rect, &name, take, false, accesskit::Role::List);
}

/// One row of the Columns list at `rect` (`i` of `n`): the column's dots,
/// switch, name and ↑ ↓. `ring`: the list's keyboard cursor is on it;
/// `lifted`: it is being dragged (drawn as a dragged tab: the list's
/// surface with a thin outline). Returns the row's response (to drag it)
/// and whether it was clicked (switch or row).
#[allow(clippy::too_many_arguments)]
fn column_row(
    ui: &mut Ui,
    theme: &Theme,
    gid: Id,
    rect: Rect,
    i: usize,
    n: usize,
    column: &(String, String, bool, bool),
    ring: bool,
    lifted: bool,
    actions: &mut Vec<SettingsAction>,
) -> (Response, bool) {
    let act = |actions: &mut Vec<SettingsAction>, a: ColumnsAction| actions.push(SettingsAction::Columns(a));
    let (key, label, shown, hideable) = column;
    let row = ui.interact(rect, gid.with(("row", key)), Sense::CLICK.union(Sense::DRAG));
    // The arrows show only while the pointer or the keyboard is on the row
    // (a tap on a touch screen puts the keyboard's cursor there).
    let quiet = !(ring || lifted || ui.rect_contains_pointer(rect));
    let p = ui.painter();
    // The cursor, and a dragged row, as a tab's outline: one thin line.
    if lifted {
        p.rect(rect, 6.0, theme.panel, Stroke::new(1.0_f32, theme.border_active), egui::StrokeKind::Inside);
    } else if ring {
        p.rect_stroke(rect, 6.0, Stroke::new(1.0_f32, theme.border_active), egui::StrokeKind::Inside);
    }
    // Dots at the left: it can be dragged.
    let grip = Rect::from_min_size(rect.min, vec2(20.0, rect.height()));
    let ink = if lifted || row.hovered() { theme.text } else { theme.muted };
    for (dx, dy) in [(-2.5, -5.0), (2.5, -5.0), (-2.5, 0.0), (2.5, 0.0), (-2.5, 5.0), (2.5, 5.0)] {
        p.circle_filled(grip.center() + vec2(dx, dy), 1.3, ink);
    }

    let mut child = ui.new_child(
        UiBuilder::new()
            .id_salt(("xcmd-column-row", key))
            .max_rect(Rect::from_min_max(pos2(grip.right() + 4.0, rect.top()), rect.max))
            .layout(Layout::left_to_right(Align::Center)),
    );
    let ui = &mut child;
    ui.spacing_mut().item_spacing.x = 10.0;
    // Not Tab stops of their own: the list is one.
    let toggle = if *hideable {
        let r = switch_sensing(ui, theme, *shown, &format!("Show the {label} column"), Sense::CLICK);
        if r.clicked() {
            act(actions, ColumnsAction::Toggle(key.clone()));
        }
        r
    } else {
        locked_switch_sensing(ui, theme, &format!("{label} column, always shown"), "Always shown", Sense::hover())
    };
    ui.label(RichText::new(label).size(13.0).color(if *shown { theme.text } else { theme.muted }));

    // ↑ ↓ at the right end, always there (faint where the column can't go
    // that way).
    let down = Rect::from_center_size(pos2(rect.right() - 14.0, rect.center().y), vec2(22.0, 22.0));
    let up = down.translate(vec2(-24.0, 0.0));
    for (r, is_up, enabled, delta, name) in [
        (up, true, i > 0, -1, format!("Move {label} earlier")),
        (down, false, i + 1 < n, 1, format!("Move {label} later")),
    ] {
        let id = gid.with((if is_up { "up" } else { "down" }, key));
        if move_arrow(ui, theme, r, id, is_up, enabled, quiet, &name).clicked() && enabled {
            act(actions, ColumnsAction::Move(key.clone(), delta));
            ui.data_mut(|d| d.insert_temp(gid.with("cursor"), (i as isize + delta) as usize));
        }
    }
    let clicked = toggle.clicked() || row.clicked();
    (row, clicked)
}

/// A switch that is on and can't be turned off (a column always shown,
/// Local files): dimmed, `tip` on hover; `sense` as `switch_sensing`'s.
fn locked_switch_sensing(ui: &mut Ui, theme: &Theme, name: &str, tip: &str, sense: Sense) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(40.0, 22.0), sense);
    let p = ui.painter();
    if theme.high_contrast.is_some() {
        // Dimmed in the contrast theme's way: in its disabled color.
        p.rect_stroke(rect, 11.0, Stroke::new(1.5_f32, theme.disabled), egui::StrokeKind::Inside);
        p.circle_filled(pos2(rect.right() - 11.0, rect.center().y), 7.0, theme.disabled);
    } else {
        p.rect_filled(rect, 11.0, theme.accent.gamma_multiply(0.35));
        p.circle_filled(pos2(rect.right() - 11.0, rect.center().y), 8.0, theme.panel);
    }
    if resp.has_focus() {
        p.rect_stroke(rect.expand(2.5), 13.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
    }
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(accesskit::Role::Switch);
        b.set_label(name);
        b.set_toggled(accesskit::Toggled::True);
        b.set_disabled();
    });
    resp.on_hover_text(tip)
}

/// A borderless ↑ or ↓ (`up`) at `rect` (22 points square) at a column's
/// row's end: a fill under the pointer. `quiet` (its row has neither the
/// pointer nor the keyboard cursor): not drawn, its place kept (so nothing
/// shifts when it shows); otherwise as usual, the disabled one dimmed. No
/// Tab stop: the keyboard moves columns with Alt+↑ / Alt+↓.
#[allow(clippy::too_many_arguments)]
fn move_arrow(ui: &mut Ui, theme: &Theme, rect: Rect, id: Id, up: bool, enabled: bool, quiet: bool, name: &str) -> Response {
    let resp = ui.interact(rect, id, if enabled { Sense::CLICK } else { Sense::hover() });
    let hot = enabled && resp.hovered();
    if hot {
        ui.painter().rect_filled(rect, 5.0, theme.hover);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let ink = match (enabled, quiet) {
        (_, true) => None,
        (false, false) => Some(theme.disabled),
        (true, false) if hot => Some(theme.text),
        (true, false) => Some(theme.muted),
    };
    if let Some(ink) = ink {
        crate::panel::triangle(ui.painter(), rect.center(), !up, ink);
    }
    focus_ring(ui, &resp, theme);
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(accesskit::Role::Button);
        b.set_label(name);
        if enabled {
            b.add_action(accesskit::Action::Click);
        } else {
            b.set_disabled();
        }
    });
    // No tooltip: the arrows speak for themselves (and one would cover the
    // rows below while they move); screen readers have `name`.
    resp
}

// ------------------------------------------------------------- text --

/// The fields' height, as Find's (the font menu, the steppers).
const FIELD_H: f32 = crate::find_dlg::FIELD_H;

/// The font menu's width, and a stepper's (−, the value, +).
const FONT_PICKER_W: f32 = 240.0;

/// The file-list font's menu: "System default" and every installed family,
/// with a field to search them and a switch for fixed-width ones only. The
/// one under the pointer is previewed (see [`font_preview`]); a click, or
/// Enter for the first match, chooses it.
fn font_picker(ui: &mut Ui, theme: &Theme, v: &SettingsView<'_>, family: &mut String, width: f32, actions: &mut Vec<SettingsAction>) {
    let id = ui.make_persistent_id("xcmd-file-font-picker");
    let (filter_id, mono_id, open_id, sent_id) = (id.with("filter"), id.with("mono"), id.with("open"), id.with("sent"));
    let mut filter: String = ui.data(|d| d.get_temp(filter_id)).unwrap_or_default();
    let mut mono: bool = ui.data(|d| d.get_temp(mono_id)).unwrap_or(false);
    let was_open: bool = ui.data(|d| d.get_temp(open_id)).unwrap_or(false);
    let mut hovered: Option<String> = None;
    let shown = if family.is_empty() { "System default".to_owned() } else { family.clone() };
    // A field-like button, as Find's dropdowns are (and as tall as the
    // fields beside it); its menu under it.
    let (rect, button) = ui.allocate_exact_size(vec2(width, FIELD_H), Sense::click());
    let open_now = egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&button));
    {
        let p = ui.painter();
        p.rect_filled(rect, 6.0, if button.hovered() && !open_now { theme.hover } else { theme.panel });
        let focused = button.has_focus() || open_now;
        let edge = if focused { Stroke::new(1.5_f32, theme.accent) } else { Stroke::new(1.0_f32, theme.border) };
        p.rect_stroke(rect, 6.0, edge, egui::StrokeKind::Inside);
        let text_rect = Rect::from_min_max(pos2(rect.left() + 10.0, rect.top()), pos2(rect.right() - 22.0, rect.bottom()));
        p.with_clip_rect(text_rect).text(
            pos2(text_rect.left(), rect.center().y),
            Align2::LEFT_CENTER,
            &shown,
            FontId::proportional(14.0),
            theme.text,
        );
        crate::panel::triangle(p, pos2(rect.right() - 11.0, rect.center().y), true, theme.muted);
        if button.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
    }
    ui.ctx().accesskit_node_builder(button.id, |b| {
        b.set_role(accesskit::Role::ComboBox);
        b.add_action(accesskit::Action::Click);
    });
    let combo = egui::Popup::menu(&button)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        // Right under the box and exactly as wide, like a combo box's list.
        .align(egui::RectAlign::BOTTOM_START)
        // As wide as the box, but never too narrow for the search field.
        .width(width.max(220.0))
        .show(|ui| {
            ui.set_min_width(width.max(220.0));
            let field = crate::dialog::boxed_edit(
                ui,
                theme,
                id.with("search"),
                Margin::symmetric(8, 6),
                egui::TextEdit::singleline(&mut filter).hint_text("Search fonts").desired_width(f32::INFINITY),
            );
            ctx_name(ui, &field, "Search fonts");
            if !was_open {
                field.request_focus();
            }
            ui.checkbox(&mut mono, "Monospace only");
            ui.separator();
            let words = filter.trim().to_lowercase();
            let matches: Vec<&str> = std::iter::once("")
                .chain(v.font_families.iter().map(String::as_str))
                .filter(|name| {
                    let label = if name.is_empty() { "System default" } else { name };
                    (words.is_empty() || label.to_lowercase().contains(&words))
                        && (!mono || name.is_empty() || v.monospace_fonts.contains(*name))
                })
                .collect();
            if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                if let Some(first) = matches.first() {
                    *family = (*first).to_owned();
                    ui.close();
                }
            }
            egui::ScrollArea::vertical().max_height(260.0).auto_shrink([false, true]).show_autoscroll(ui, |ui| {
                if matches.is_empty() {
                    ui.label(RichText::new("No font matches").color(theme.muted));
                }
                for name in &matches {
                    let label = if name.is_empty() { "System default" } else { name };
                    let r = ui.selectable_label(family.as_str() == *name, label);
                    if r.hovered() {
                        hovered = Some((*name).to_owned());
                    }
                    if r.clicked() {
                        *family = (*name).to_owned();
                        ui.close();
                    }
                }
            });
        });
    ctx_name(ui, &button, &format!("File-list font, {shown}"));
    let open = combo.is_some();
    if !open {
        filter.clear();
    }
    ui.data_mut(|d| {
        d.insert_temp(filter_id, filter);
        d.insert_temp(mono_id, mono);
        d.insert_temp(open_id, open);
    });
    // Preview the highlighted font while the menu is open (asked for only
    // when it changes: loading a font takes a moment).
    let want = if open { hovered } else { None };
    if ui.data(|d| d.get_temp::<Option<String>>(sent_id)) != Some(want.clone()) {
        ui.data_mut(|d| d.insert_temp(sent_id, want.clone()));
        actions.push(SettingsAction::PreviewFont(want));
    }
}

/// A number in one control: − at its left end, the number (typed into;
/// Up and Down step it too), its unit, + at its right end: one box, its
/// parts set off by lines. With `presets`, the unit has ▾ after it and opens
/// a menu of common values (as Find's units do). `value` moves in `step`s within `range`, shown with `decimals`.
/// Returns the new value when it is changed.
#[allow(clippy::too_many_arguments)]
fn stepper(
    ui: &mut Ui,
    theme: &Theme,
    salt: &str,
    value: f32,
    step: f32,
    range: std::ops::RangeInclusive<f32>,
    suffix: &str,
    decimals: usize,
    name: &str,
    presets: &[f32],
) -> Option<f32> {
    const SEG: f32 = 26.0;
    const NUMBER: f32 = 46.0;
    let id = ui.make_persistent_id(salt);
    let (lo, hi) = (*range.start(), *range.end());
    let down = || (((value - 1e-3) / step).floor() * step).clamp(lo, hi);
    let up = || (((value + 1e-3) / step).ceil() * step).clamp(lo, hi);
    let mut out = None;

    let unit = suffix.trim();
    let unit_w = ui.fonts_mut(|f| f.layout_no_wrap(unit.to_owned(), FontId::proportional(13.0), theme.muted).size().x) + 14.0;
    let menu_w = if presets.is_empty() { 0.0 } else { 12.0 };
    let unit_w = unit_w + menu_w;
    let (rect, _) = ui.allocate_exact_size(vec2(SEG + NUMBER + unit_w + SEG, FIELD_H), Sense::hover());
    let at = |x: f32, w: f32| Rect::from_min_size(pos2(x, rect.top()), vec2(w, rect.height()));
    let minus_r = at(rect.left(), SEG);
    let number_r = at(minus_r.right(), NUMBER);
    let unit_r = at(number_r.right(), unit_w);
    let plus_r = at(unit_r.right(), SEG);
    ui.painter().rect_filled(rect, 6.0, theme.panel);

    // − and + (and ▾): parts of the box, not Tab stops of their own (Up and
    // Down in the number do the same).
    let segment = |ui: &mut Ui, r: Rect, salt: &str, enabled: bool, corners: egui::CornerRadius, label: &str| -> Response {
        let resp = ui.interact(r, id.with(salt), if enabled { Sense::CLICK } else { Sense::hover() });
        if enabled && resp.hovered() {
            ui.painter().rect_filled(r.shrink(1.0), corners, theme.hover);
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        ui.ctx().accesskit_node_builder(resp.id, |b| {
            b.set_role(accesskit::Role::Button);
            b.set_label(label);
            if enabled {
                b.add_action(accesskit::Action::Click);
            } else {
                b.set_disabled();
            }
        });
        resp
    };
    let left = egui::CornerRadius { nw: 6, sw: 6, ne: 0, se: 0 };
    let right = egui::CornerRadius { nw: 0, sw: 0, ne: 6, se: 6 };
    let can_down = value > lo + 1e-3;
    let can_up = value < hi - 1e-3;
    let minus = segment(ui, minus_r, "minus", can_down, left, &format!("{name}: smaller"));
    let plus = segment(ui, plus_r, "plus", can_up, right, &format!("{name}: larger"));
    let menu = (!presets.is_empty()).then(|| segment(ui, unit_r, "menu", true, egui::CornerRadius::ZERO, &format!("{name}: common values")));
    if minus.clicked() {
        out = Some(down());
    }
    if plus.clicked() {
        out = Some(up());
    }

    // The number, typed into: in a child of its own (placing it with `put`
    // would move the row's cursor back, and what follows would overlap).
    let field_id = id.with("field");
    let typing_id = id.with("typing");
    if ui.memory(|m| m.has_focus(field_id)) {
        let (dn, upk) = ui.input_mut(|i| {
            (i.count_and_consume_key(Modifiers::NONE, Key::ArrowDown), i.count_and_consume_key(Modifiers::NONE, Key::ArrowUp))
        });
        if dn + upk > 0 {
            out = Some(if upk > 0 { up() } else { down() });
            ui.data_mut(|d| d.remove::<String>(typing_id));
            // They step the number, not move the keyboard elsewhere.
            ui.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
        }
    }
    let shown = format!("{value:.decimals$}");
    let mut text: String = ui.data(|d| d.get_temp(typing_id)).unwrap_or_else(|| shown.clone());
    let inner = Rect::from_min_max(pos2(number_r.left() + 4.0, rect.top() + 4.0), pos2(number_r.right() - 4.0, rect.bottom() - 4.0));
    let mut field_ui = ui.new_child(UiBuilder::new().max_rect(inner).layout(Layout::left_to_right(Align::Center)));
    let field = field_ui.add(
        egui::TextEdit::singleline(&mut text)
            .id(field_id)
            .frame(egui::Frame::NONE)
            .margin(Margin::ZERO)
            .text_color(theme.text)
            .desired_width(inner.width())
            .align(Align2::RIGHT_CENTER),
    );
    ctx_name(ui, &field, &format!("{name}, in {}", if unit == "%" { "percent" } else { "points" }));
    if field.has_focus() {
        ui.data_mut(|d| d.insert_temp(typing_id, text.clone()));
    }
    if field.lost_focus() {
        ui.data_mut(|d| d.remove::<String>(typing_id));
        let number: String = text.chars().filter(|c| c.is_ascii_digit() || matches!(c, '.' | ',')).collect();
        if let Ok(typed) = number.replace(',', ".").parse::<f32>() {
            if typed.is_finite() && (typed - value).abs() > 1e-3 {
                out = Some(typed.clamp(lo, hi));
            }
        }
    }

    // The common values' menu, under ▾.
    if let Some(menu) = &menu {
        // Opens under ▾ with its right edge there, the numbers right-aligned
        // so their digits line up (80 under 100), as in the box above.
        egui::Popup::menu(menu).align(egui::RectAlign::BOTTOM_END).width(88.0).show(|ui| {
            for p in presets {
                let text = format!("{p:.decimals$} {unit}");
                let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::click());
                let current = (value - p).abs() < 0.5 * step;
                if resp.hovered() || resp.has_focus() {
                    ui.painter().rect_filled(r, 4.0, theme.hover);
                }
                let ink = if current { theme.accent } else { theme.text };
                let font = FontId::proportional(13.0);
                ui.painter().text(pos2(r.right() - 10.0, r.center().y), Align2::RIGHT_CENTER, &text, font, ink);
                resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::MenuItemRadio, true, current, &text));
                if resp.clicked() {
                    out = Some(*p);
                    ui.close();
                }
            }
        });
    }

    // Glyphs, lines between the parts, the unit, and the box's border.
    let p = ui.painter();
    let glyph = |enabled: bool, hot: bool| {
        if !enabled {
            theme.disabled
        } else if hot {
            theme.text
        } else {
            theme.muted
        }
    };
    let ink = Stroke::new(1.6_f32, glyph(can_down, minus.hovered()));
    let c = minus_r.center();
    p.line_segment([c - vec2(4.5, 0.0), c + vec2(4.5, 0.0)], ink);
    let ink = Stroke::new(1.6_f32, glyph(can_up, plus.hovered()));
    let c = plus_r.center();
    p.line_segment([c - vec2(4.5, 0.0), c + vec2(4.5, 0.0)], ink);
    p.line_segment([c - vec2(0.0, 4.5), c + vec2(0.0, 4.5)], ink);
    let line = Stroke::new(1.0_f32, theme.border);
    for x in [minus_r.right(), unit_r.left(), plus_r.left()] {
        p.vline(x, (rect.top() + 5.0)..=(rect.bottom() - 5.0), line);
    }
    // The unit, and right after it ▾ when it opens the common values.
    let unit_ink = if menu.as_ref().is_some_and(Response::hovered) { theme.text } else { theme.muted };
    let unit_c = pos2(unit_r.center().x - menu_w / 2.0, unit_r.center().y);
    let unit_rect = p.text(unit_c, Align2::CENTER_CENTER, unit, FontId::proportional(13.0), unit_ink);
    if menu.is_some() {
        let c = pos2(unit_rect.right() + 7.0, unit_r.center().y + 1.0);
        p.add(egui::Shape::convex_polygon(vec![c + vec2(-3.5, -2.0), c + vec2(3.5, -2.0), c + vec2(0.0, 2.5)], unit_ink, Stroke::NONE));
    }
    let edge = if field.has_focus() { Stroke::new(1.5_f32, theme.accent) } else { Stroke::new(1.0_f32, theme.border) };
    p.rect_stroke(rect, 6.0, edge, egui::StrokeKind::Inside);
    out
}

/// A few rows of a file list in `font` and the current theme: a folder and
/// two files with their sizes and dates, the middle one under the cursor.
fn font_preview(ui: &mut Ui, theme: &Theme, font: &FontId) {
    let rows = [
        ("Documents", true, "", "2026-12-03 09:14"),
        ("Annual report 2026.pdf", false, "1.2 MB", "2026-11-28 16:40"),
        ("notes.txt", false, "4 KB", "2026-12-05 11:02"),
    ];
    let row_h = (font.size * 1.6).max(20.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), row_h * rows.len() as f32 + 8.0), Sense::hover());
    let p = ui.painter_at(rect);
    p.rect(rect, 6.0, theme.panel, Stroke::new(1.0_f32, theme.border), egui::StrokeKind::Inside);
    let width_of = |text: &str| ui.fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font.clone(), theme.muted).size().x);
    let dates_w = width_of("2026-12-03 09:14");
    let sizes_w = width_of("1.2 MB");
    for (i, (name, is_dir, size, date)) in rows.into_iter().enumerate() {
        let row = Rect::from_min_size(pos2(rect.left() + 4.0, rect.top() + 4.0 + i as f32 * row_h), vec2(rect.width() - 8.0, row_h));
        let cursor = i == 1;
        if cursor {
            theme.fill(&p, row, 4.0, theme.selection);
        }
        let y = row.center().y;
        crate::panel::item_icon(&p, pos2(row.left() + 12.0, y), theme, name, is_dir);
        let ink = if cursor { theme.selected_text } else { theme.text };
        // The name ends in "…" before the size, as the panels cut a name
        // too long for its column.
        let size_right = row.right() - 8.0 - dates_w - 24.0;
        let room = (size_right - sizes_w - 16.0 - (row.left() + 26.0)).max(0.0);
        let galley = crate::panel::elide_end(ui, name, font.clone(), ink, room);
        p.galley(pos2(row.left() + 26.0, y - galley.size().y / 2.0), galley, ink);
        p.text(pos2(row.right() - 8.0, y), Align2::RIGHT_CENTER, date, font.clone(), theme.muted);
        p.text(pos2(size_right, y), Align2::RIGHT_CENTER, size, font.clone(), theme.muted);
    }
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(accesskit::Role::Image);
        b.set_label("Preview of the file-list font");
    });
}

/// The accessible name of a button whose text is a symbol.
fn ctx_name(ui: &Ui, r: &Response, name: &str) {
    ui.ctx().accesskit_node_builder(r.id, |b| b.set_label(name));
}

/// Where a plugin card's name starts (after its switch and icon): its
/// second line lines up there.
const NAME_X: f32 = 40.0 + 8.0 + 4.0 + 18.0 + 8.0;

/// Package `package` with its plugins' cards `cards`: one plugin's card
/// shows its package too; several are under a heading of the package's.
fn package_group(ui: &mut Ui, theme: &Theme, package: &PackageView, cards: &[&PluginView], actions: &mut Vec<SettingsAction>) {
    if let [card] = cards {
        if package.keys.len() <= 1 {
            return plugin_card(ui, theme, card, Some(package), actions);
        }
    }
    egui::Frame::NONE
        .fill(theme.panel)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(8)
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(RichText::new(&package.name).size(13.5).strong().color(theme.text));
                if let Some(version) = &package.version {
                    ui.label(RichText::new(version).size(12.5).color(theme.muted));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    package_extras(ui, theme, package, actions);
                });
            });
            if let Some(text) = &package.note {
                ui.add(egui::Label::new(RichText::new(text).size(12.5).color(theme.muted)).wrap());
            }
            if !cards.is_empty() {
                ui.add_space(8.0);
            }
            for card in cards {
                plugin_card(ui, theme, card, None, actions);
            }
        });
    ui.add_space(6.0);
}

/// Where a package comes from, and Remove for one installed here (right to
/// left).
fn package_extras(ui: &mut Ui, theme: &Theme, package: &PackageView, actions: &mut Vec<SettingsAction>) {
    if package.removable {
        let label = if package.busy { "Removing…" } else { "Remove" };
        let b = crate::dialog::plain_button(ui, theme, label, !package.busy, FIELD_H);
        ctx_name(ui, &b, &format!("Remove the {} plugin", package.name));
        if b.clicked() {
            actions.push(SettingsAction::RemovePlugin(package.id.clone()));
        }
    }
    ui.label(RichText::new(package.origin).size(12.5).color(theme.muted));
}

fn plugin_card(ui: &mut Ui, theme: &Theme, p: &PluginView, package: Option<&PackageView>, actions: &mut Vec<SettingsAction>) {
    egui::Frame::NONE
        .fill(theme.panel)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(8)
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                // First its switch, as Columns lists its columns; Local
                // files' is locked on.
                let on = !matches!(p.status, PluginStatus::Disabled);
                match &p.switch {
                    Some(key) => {
                        if switch(ui, theme, on, &format!("{} plugin", p.name)).clicked() {
                            actions.push(SettingsAction::SetPluginEnabled(key.clone(), !on));
                        }
                    }
                    // While the archive plugins are being asked: nothing to switch yet.
                    None if matches!(p.status, PluginStatus::Checking) => ui.add_space(40.0),
                    None => {
                        locked_switch_sensing(ui, theme, &format!("{} plugin, always on", p.name), "Always on", Sense::hover());
                    }
                }
                ui.add_space(4.0);
                let (icon, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
                let ink = if on { theme.file_icon } else { theme.disabled };
                crate::tabs::root_icon(ui.painter(), icon.center(), ink, p.icon);
                ui.label(RichText::new(&p.name).size(13.5).color(if on { theme.text } else { theme.muted }));
                if let Some(version) = &p.version {
                    ui.label(RichText::new(version).size(12.5).color(theme.muted));
                }
                if p.read_only {
                    ui.label(RichText::new("Read only").size(12.0).color(theme.muted));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (text, color) = match &p.status {
                        PluginStatus::Ready => ("Ready", theme.text),
                        PluginStatus::Starting => ("Starting…", theme.muted),
                        PluginStatus::NotInstalled(_) => ("Not installed", theme.muted),
                        PluginStatus::Failed(_) => ("Failed", theme.error),
                        PluginStatus::Checking => ("Checking…", theme.muted),
                        PluginStatus::Disabled => ("Disabled", theme.muted),
                    };
                    ui.label(RichText::new(text).size(12.5).color(color));
                    if matches!(p.status, PluginStatus::Ready) {
                        let (dot, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                        ui.painter().circle_filled(dot.center(), 3.5, theme.added);
                    }
                    if let Some(package) = package {
                        ui.add_space(8.0);
                        package_extras(ui, theme, package, actions);
                    }
                });
            });
            if let Some(text) = package.and_then(|p| p.note.as_ref()) {
                ui.horizontal(|ui| {
                    ui.add_space(NAME_X);
                    ui.add(egui::Label::new(RichText::new(text).size(12.5).color(theme.muted)).wrap());
                });
            }
            // Why it failed, or where it goes.
            let note = match &p.status {
                PluginStatus::Failed(why) => Some((why.as_str(), theme.error)),
                PluginStatus::NotInstalled(how) => Some((how.as_str(), theme.muted)),
                _ => None,
            };
            if let Some((text, color)) = note {
                ui.horizontal(|ui| {
                    ui.add_space(NAME_X); // under the name
                    ui.add(egui::Label::new(RichText::new(text).size(12.5).color(color)).wrap());
                });
            }
            // A failed plugin: try it again.
            if matches!(p.status, PluginStatus::Failed(_)) {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add_space(NAME_X);
                    let label = if p.restart.is_some() { "Restart" } else { "Check again" };
                    let b = crate::dialog::plain_button(ui, theme, label, true, FIELD_H);
                    ctx_name(ui, &b, &format!("{label} {}", p.name));
                    if b.clicked() {
                        match &p.restart {
                            Some(key) => actions.push(SettingsAction::RestartPlugin(key.clone())),
                            None => crate::containers::inspect_again(),
                        }
                    }
                });
            }
        });
    ui.add_space(6.0);
}

/// Portable xcmd's saved passwords: how they are, and what can be done.
fn saved_passwords_card(ui: &mut Ui, theme: &Theme, v: &SavedPasswordsView, actions: &mut Vec<SettingsAction>) {
    use xcmd_core::secrets::State;
    ui.add_space(10.0);
    ui.label(RichText::new("Saved passwords").size(12.5).strong().color(theme.muted));
    ui.add_space(4.0);
    let state = match (v.state, v.unlocked) {
        (State::Unset, _) => "None saved yet. The first plugin to save one asks for a master password, which encrypts them in this folder.",
        (State::Off, _) => "Not saved: plugins ask for passwords each time.",
        (State::On, true) => "Saved in this folder, encrypted with the master password; unlocked this session.",
        (State::On, false) => "Saved in this folder, encrypted with the master password; locked.",
    };
    egui::Frame::NONE
        .fill(theme.panel)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(8)
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(egui::Label::new(RichText::new(state).size(12.5).color(theme.text)).wrap());
            let buttons: &[(&str, SavedPasswordsAction)] = match (v.state, v.unlocked) {
                (State::On, true) => &[
                    ("Change master password", SavedPasswordsAction::Change),
                    ("Forget saved passwords", SavedPasswordsAction::Forget),
                    ("Lock now", SavedPasswordsAction::Lock),
                ],
                (State::On, false) => &[
                    ("Change master password", SavedPasswordsAction::Change),
                    ("Forget saved passwords", SavedPasswordsAction::Forget),
                ],
                (State::Off, _) => &[("Save passwords", SavedPasswordsAction::TurnOn)],
                (State::Unset, _) => &[],
            };
            if !buttons.is_empty() {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    for (label, action) in buttons {
                        if crate::dialog::plain_button(ui, theme, label, true, FIELD_H).clicked() {
                            actions.push(SettingsAction::SavedPasswords(*action));
                        }
                    }
                });
            }
        });
    ui.add_space(6.0);
}

/// The packages the channel's release offers that aren't installed
/// (Install).
fn available_list(ui: &mut Ui, theme: &Theme, v: &SettingsView, actions: &mut Vec<SettingsAction>) {
    let heading = |ui: &mut Ui, text: &str| {
        ui.add_space(10.0);
        ui.label(RichText::new(text).size(12.5).strong().color(theme.muted));
        ui.add_space(4.0);
    };
    let card = |ui: &mut Ui, add: &mut dyn FnMut(&mut Ui)| {
        egui::Frame::NONE
            .fill(theme.panel)
            .stroke(Stroke::new(1.0_f32, theme.border))
            .corner_radius(8)
            .inner_margin(Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                add(ui);
            });
        ui.add_space(6.0);
    };
    let note = |ui: &mut Ui, text: &str| {
        ui.add(egui::Label::new(RichText::new(text).size(12.5).color(theme.muted)).wrap());
    };
    if v.available.is_empty() && v.packages_note.is_none() {
        return;
    }
    heading(ui, "Available");
    if let Some(text) = &v.packages_note {
        note(ui, text);
        ui.add_space(6.0);
    }
    for a in &v.available {
        card(ui, &mut |ui: &mut Ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(RichText::new(&a.name).size(13.5).color(theme.text));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let (label, enabled) = match &a.action {
                        AvailableAction::Install => ("Install".to_owned(), true),
                        AvailableAction::InstallWithUpdate(version) => (format!("Update to {version} and install"), true),
                        AvailableAction::Installing => ("Installing…".to_owned(), false),
                        AvailableAction::WithUpdate => ("Comes with the update".to_owned(), false),
                        AvailableAction::Unavailable => return,
                    };
                    let b = crate::dialog::plain_button(ui, theme, &label, enabled, FIELD_H);
                    ctx_name(ui, &b, &format!("Install the {} plugin", a.name));
                    if b.clicked() {
                        actions.push(SettingsAction::InstallPlugin(a.id.clone()));
                    }
                });
            });
            if !a.description.is_empty() {
                note(ui, &a.description);
            }
        });
    }
}

/// The archive plugins, as Settings lists them: asked once what they are
/// (see `containers::inspected`); one "Checking…" card until they answer.
fn archive_plugins(ui: &Ui, disabled: &[String]) -> Vec<PluginView> {
    // Turned off: not asked; listed by their own names, off.
    let off = crate::containers::BUNDLED.iter().filter(|k| disabled.iter().any(|d| d == *k)).map(|k| PluginView {
        name: crate::containers::bundled_name(k),
        icon: crate::tabs::RootIcon::Archive,
        version: None,
        read_only: false,
        status: PluginStatus::Disabled,
        restart: None,
        switch: Some((*k).to_owned()),
    });
    let off: Vec<PluginView> = off.collect();
    let Some(found) = crate::containers::inspected() else {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
        return vec![PluginView {
            name: "Archives".into(),
            icon: crate::tabs::RootIcon::Archive,
            version: None,
            read_only: false,
            status: PluginStatus::Checking,
            restart: None,
            switch: None,
        }]
        .into_iter()
        .chain(off)
        .collect();
    };
    found
        .iter()
        .map(|p| match &p.result {
            Ok(about) => PluginView {
                name: about.name.clone(),
                icon: crate::tabs::RootIcon::Archive,
                version: about.version.clone(),
                read_only: about.read_only.unwrap_or(false),
                status: PluginStatus::Ready,
                restart: None,
                switch: Some(p.key.clone()),
            },
            Err(why) => PluginView {
                name: p.key.rsplit('.').next().unwrap_or(&p.key).to_uppercase(),
                icon: crate::tabs::RootIcon::Archive,
                version: None,
                read_only: false,
                status: PluginStatus::Failed(why.clone()),
                restart: None,
                switch: Some(p.key.clone()),
            },
        })
        .chain(off)
        .collect()
}

/// A command and its keys: each key in a cap of its own (`[Ctrl] [T]`),
/// "or" between alternatives, and what isn't a key (the mouse, typing) as
/// plain text after.
/// A command's row in the Keyboard section: its title and keys. Clicked (or
/// Enter on it), it opens for its keys to be changed (`open`): `key_editor`
/// draws them in it, with a line `below` it when there is something to say.
fn shortcut_row(
    ui: &mut Ui,
    theme: &Theme,
    c: &crate::palette::Command,
    keys: &str,
    first: bool,
    open: bool,
    below: bool,
) -> Response {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), SHORTCUT_H), Sense::hover());
    // Its own id: rows keep the keyboard when one opens above them.
    let resp = ui.interact(rect, ui.make_persistent_id(("xcmd-shortcut", c.title)), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let p = ui.painter();
    // The line between rows goes in the middle of the space between them,
    // so a row's contents are centered between its lines.
    let gap = ui.spacing().item_spacing.y;
    // From line to line, and a little wider than the row, so the text keeps
    // its place; with a line below, it runs on into it (`key_editor`).
    if resp.hovered() || open {
        let corners = if below { egui::CornerRadius { nw: 4, ne: 4, sw: 0, se: 0 } } else { egui::CornerRadius::same(4) };
        p.rect_filled(rect.expand2(vec2(6.0, gap / 2.0)), corners, theme.hover);
    }
    if !first {
        p.hline(rect.x_range(), rect.top() - gap / 2.0, Stroke::new(1.0_f32, theme.border));
    }
    // The "opens a dialog" dots mean nothing in a list of keys.
    let title = c.title.trim_end_matches('…');
    p.text(pos2(rect.left(), rect.center().y), Align2::LEFT_CENTER, title, FontId::proportional(13.0), theme.text);
    let font = FontId::proportional(11.5);
    let text_font = FontId::proportional(12.0);
    // Laid out from the right: alternatives last to first, each's parts
    // last to first.
    let mut x = rect.right() - KEYS_PAD;
    // Open, `key_editor` draws the keys here, to be changed.
    if keys.is_empty() && !open {
        p.text(pos2(x, rect.center().y), Align2::RIGHT_CENTER, "No keys", text_font.clone(), theme.muted);
    }
    let alternatives: Vec<&str> = if open { Vec::new() } else { keys.split(", ").filter(|k| !k.is_empty()).collect() };
    for (n, alternative) in alternatives.iter().rev().enumerate() {
        if n > 0 {
            let g = ui.fonts_mut(|f| f.layout_no_wrap("or".to_owned(), text_font.clone(), theme.muted));
            x -= g.size().x + 6.0;
            p.galley(pos2(x, rect.center().y - g.size().y / 2.0), g, theme.muted);
            x -= 6.0;
        }
        let alternative = alternative.strip_prefix("or ").unwrap_or(alternative);
        for (k, part) in key_parts(alternative).iter().rev().enumerate() {
            if k > 0 {
                x -= 3.0;
            }
            if is_key(part) {
                let g = ui.fonts_mut(|f| f.layout_no_wrap(part.clone(), font.clone(), theme.text));
                let w = (g.size().x + 12.0).max(20.0);
                let cap = Rect::from_min_size(pos2(x - w, rect.center().y - 10.0), vec2(w, 20.0));
                p.rect(cap, 4.0, theme.raised, Stroke::new(1.0_f32, theme.border), egui::StrokeKind::Middle);
                p.galley(pos2(cap.center().x - g.size().x / 2.0, rect.center().y - g.size().y / 2.0), g, theme.text);
                x = cap.left();
            } else {
                let g = ui.fonts_mut(|f| f.layout_no_wrap(part.clone(), text_font.clone(), theme.muted));
                x -= g.size().x + 2.0;
                p.galley(pos2(x, rect.center().y - g.size().y / 2.0), g, theme.muted);
            }
        }
    }
    focus_ring(ui, &resp, theme);
    // One readable line for a screen reader.
    let spoken = if keys.is_empty() { "no keys".to_owned() } else { keys.replace(", or ", " or ").replace(", ", " or ") };
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(accesskit::Role::Button);
        b.set_label(format!("{title}: {spoken}"));
        b.set_expanded(open);
    });
    resp
}

/// An open row's keys, in the row where its caps are (`row`): its keys as
/// caps that remove them when clicked, its hints (which can't be changed),
/// New key (records the next key pressed), and ↺ when they aren't its
/// defaults. Under the row, on its highlight: a key
/// another command has (asking first), or why a key can't be used.
fn key_editor(
    ui: &mut Ui,
    theme: &Theme,
    keymap: &Keymap,
    keys: &mut KeyEdit,
    c: &crate::palette::Command,
    row: Rect,
    actions: &mut Vec<SettingsAction>,
) {
    let cmd = c.id;
    let current: Vec<Chord> = keymap.keys_of(cmd).collect();
    let defaults: Vec<Chord> = Keymap::default().keys_of(cmd).collect();
    let layout = egui::Layout::right_to_left(egui::Align::Center);
    let keys_rect = row.with_max_x(row.right() - KEYS_PAD);
    let mut inline = ui.new_child(UiBuilder::new().id_salt(("xcmd-keys", c.title)).max_rect(keys_rect).layout(layout));
    inline.spacing_mut().item_spacing.x = 6.0;
    // From the right: Reset (only when there is something to reset: the
    // rest stays flush right, as the closed rows' caps), New key, the
    // hints, the keys.
    let was = if defaults.is_empty() {
        "no keys".to_owned()
    } else {
        defaults.iter().map(Chord::label).collect::<Vec<_>>().join(", ")
    };
    let reset_id = inline.make_persistent_id(("xcmd-keys-reset", c.title));
    if current != defaults && crate::dialog::reset_button(&mut inline, theme, reset_id, true, "Reset keys", &format!("Back to {was}")) {
        actions.push(SettingsAction::SetKeys(cmd, defaults.clone()));
        keys.stop_recording();
        keys.conflict = None;
    }
    if keys.recording {
        recording_chip(&mut inline, theme);
    } else if new_key_button(&mut inline, theme).clicked() {
        *keys = KeyEdit { open: Some(cmd), recording: true, ..KeyEdit::default() };
    }
    // As the closed row has them: after the keys, "or …".
    if !c.hints.is_empty() {
        let hints = c.shown_hints();
        let hints = hints.strip_prefix("or ").unwrap_or(&hints);
        let text = if current.is_empty() { hints.to_owned() } else { format!("or {hints}") };
        inline.label(RichText::new(text).size(12.0).color(theme.muted));
    }
    for &k in current.iter().rev() {
        if key_chip(&mut inline, theme, &k.label()).clicked() {
            actions.push(SettingsAction::SetKeys(cmd, current.iter().copied().filter(|c| *c != k).collect()));
        }
    }

    if keys.conflict.is_none() && keys.message.is_none() {
        return;
    }
    // The row's highlight goes on behind the line under it, from where the
    // row's ends (its highlight is translucent: no overlap, which would show
    // as a darker line) down to the next row's line.
    let background = ui.painter().add(egui::Shape::Noop);
    let top = row.bottom() + ui.spacing().item_spacing.y / 2.0;
    // One line high: right to left, centered, a layout takes all the
    // height it is given.
    ui.allocate_ui_with_layout(vec2(keys_rect.width(), 20.0), layout, |ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        if let Some((chord, other)) = keys.conflict {
            if link_button(ui, theme, "Cancel", "Keep the keys as they are").clicked() {
                keys.conflict = None;
            }
            if link_button(ui, theme, "Replace", &format!("Take {} from {}", chord.label(), command_title(keymap, other))).clicked() {
                actions.push(SettingsAction::SetKeys(cmd, current.iter().copied().chain([chord]).collect()));
                keys.conflict = None;
            }
            let text = format!("{} is used by {}.", chord.label(), command_title(keymap, other));
            ui.label(RichText::new(text).size(12.5).color(theme.text));
        } else if let Some(message) = &keys.message {
            ui.label(RichText::new(message).size(12.5).color(theme.error));
        }
    });
    ui.add_space(2.0);
    let bottom = ui.cursor().top() - ui.spacing().item_spacing.y / 2.0;
    let rect = Rect::from_x_y_ranges(row.x_range(), top..=bottom).expand2(vec2(6.0, 0.0));
    let corners = egui::CornerRadius { nw: 0, ne: 0, sw: 4, se: 4 };
    ui.painter().set(background, egui::Shape::rect_filled(rect, corners, theme.hover));
}

/// New key: a plus and its name in the accent color, in a plain outline
/// (no fill, which the key caps have), accent too under the pointer.
pub(crate) fn new_key_button(ui: &mut Ui, theme: &Theme) -> Response {
    const PLUS: f32 = 8.0;
    let text = ui.fonts_mut(|f| f.layout_no_wrap("New key".to_owned(), FontId::proportional(12.0), theme.accent));
    let size = vec2(7.0 + PLUS + 5.0 + text.size().x + 8.0, 20.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hot = resp.hovered() || resp.has_focus();
    let color = theme.accent;
    let p = ui.painter();
    let edge = if hot { theme.accent } else { theme.border };
    p.rect_stroke(rect, 4.0, Stroke::new(1.0_f32, edge), egui::StrokeKind::Middle);
    let c = pos2(rect.left() + 7.0 + PLUS / 2.0, rect.center().y);
    let stroke = Stroke::new(1.4_f32, color);
    p.line_segment([c - vec2(PLUS / 2.0, 0.0), c + vec2(PLUS / 2.0, 0.0)], stroke);
    p.line_segment([c - vec2(0.0, PLUS / 2.0), c + vec2(0.0, PLUS / 2.0)], stroke);
    let at = pos2(rect.left() + 7.0 + PLUS + 5.0, rect.center().y - text.size().y / 2.0);
    p.galley_with_override_text_color(at, text, color);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let resp = resp.on_hover_text("Record a key for this command");
    focus_ring(ui, &resp, theme);
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(accesskit::Role::Button);
        b.set_label("New key");
    });
    resp
}

/// A key under an open row, as the row shows it (a cap, as high, its text
/// placed as there), then a divider and ×, faint so the key reads alone
/// ("Ctrl+I", not "Ctrl+I ×"): clicked, the key is removed. Under the
/// pointer, × and the outline turn the error color, as other removing
/// controls do (a theme's ×, Danger buttons); with the keyboard on it, the
/// × does, inside the usual accent focus ring.
pub(crate) fn key_chip(ui: &mut Ui, theme: &Theme, label: &str) -> Response {
    const CROSS: f32 = 6.0;
    let key = ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), FontId::proportional(11.5), theme.text));
    let size = vec2(6.0 + key.size().x + 6.0 + 1.0 + 6.0 + CROSS + 6.0, 20.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hovered = resp.hovered();
    let hot = hovered || resp.has_focus();
    let p = ui.painter();
    let stroke = Stroke::new(1.0_f32, if hovered { theme.error } else { theme.border });
    p.rect(rect, 4.0, theme.raised, stroke, egui::StrokeKind::Middle);
    p.galley(pos2(rect.left() + 6.0, rect.center().y - key.size().y / 2.0), key, theme.text);
    let divider = rect.right() - 6.0 - CROSS - 6.0 - 0.5;
    p.vline(divider, rect.y_range().shrink(4.0), Stroke::new(1.0_f32, theme.border));
    // × as two strokes, centered exactly (a glyph sits by its font's metrics).
    let c = pos2(rect.right() - 6.0 - CROSS / 2.0, rect.center().y);
    let ink = Stroke::new(1.1_f32, if hot { theme.error } else { theme.disabled });
    let d = CROSS / 2.0;
    p.line_segment([c + vec2(-d, -d), c + vec2(d, d)], ink);
    p.line_segment([c + vec2(-d, d), c + vec2(d, -d)], ink);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let resp = resp.on_hover_text(format!("Remove {label}"));
    focus_ring(ui, &resp, theme);
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(accesskit::Role::Button);
        b.set_label(format!("Remove {label}"));
    });
    resp
}

/// Where the next key goes while recording: a cap in the accent color.
/// With modifiers held, it shows them, waiting for their key ("Ctrl+…").
pub(crate) fn recording_chip(ui: &mut Ui, theme: &Theme) {
    let held = ui.input(|i| i.modifiers);
    let mut text: String = [
        (cfg!(target_os = "macos") && held.ctrl, "Ctrl+"),
        (held.command, if cfg!(target_os = "macos") { "Cmd+" } else { "Ctrl+" }),
        (held.alt, "Alt+"),
        (held.shift, "Shift+"),
    ]
    .iter()
    .filter(|(on, _)| *on)
    .map(|(_, m)| *m)
    .collect();
    if text.is_empty() {
        text = "Press the keys…  Esc stops".to_owned();
    } else {
        text += "…";
    }
    let g = ui.fonts_mut(|f| f.layout_no_wrap(text.to_owned(), FontId::proportional(12.0), theme.accent));
    let (rect, resp) = ui.allocate_exact_size(vec2(g.size().x + 16.0, 20.0), Sense::hover());
    let p = ui.painter();
    p.rect(rect, 4.0, theme.raised, Stroke::new(1.5_f32, theme.accent), egui::StrokeKind::Middle);
    p.galley(pos2(rect.left() + 8.0, rect.center().y - g.size().y / 2.0), g, theme.accent);
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(accesskit::Role::Label);
        b.set_label("Press the new keys; Escape stops");
    });
}

/// A small action in text (Add key, Reset), in the accent color.
pub(crate) fn link_button(ui: &mut Ui, theme: &Theme, text: &str, tip: &str) -> Response {
    let button = egui::Button::new(RichText::new(text).size(12.5).color(theme.accent)).frame(false).min_size(vec2(0.0, 20.0));
    let resp = ui.add(button).on_hover_text(tip);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    focus_ring(ui, &resp, theme);
    resp
}

/// Above the Keyboard section's list, once the user has keys of their own:
/// every command back to its default keys, asking first.
fn reset_all_keys(ui: &mut Ui, theme: &Theme, v: &SettingsView<'_>, keys: &mut KeyEdit, actions: &mut Vec<SettingsAction>) {
    use crate::dialog::plain_button;
    if !v.custom_keys {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        if keys.confirm_reset_all {
            ui.label(RichText::new("Give every command its default keys again?").color(theme.text));
            if plain_button(ui, theme, "Reset all", true, 24.0).clicked() {
                actions.push(SettingsAction::ResetAllKeys);
                *keys = KeyEdit::default();
            }
            if plain_button(ui, theme, "Cancel", true, 24.0).clicked() {
                keys.confirm_reset_all = false;
            }
        } else if plain_button(ui, theme, "Reset all keys…", true, 24.0).clicked() {
            keys.confirm_reset_all = true;
        }
    });
    ui.add_space(10.0);
}

const OWN_COMMAND_H: f32 = 46.0;

/// The user's own commands: a row each, which opens its form, with a menu
/// (⋯) of what else can be done with it.
fn own_commands_setting(ui: &mut Ui, theme: &Theme, v: &SettingsView<'_>, actions: &mut Vec<SettingsAction>) {
    use crate::dialog::plain_button;
    let act = |actions: &mut Vec<SettingsAction>, a: OwnCommandsAction| actions.push(SettingsAction::OwnCommands(a));
    let id = Id::unique("xcmd-own-commands");
    let list = v.own_commands;
    // Asking whether to delete this one (by its command: the list may change).
    let mut deleting: Option<OwnCommand> = ui.data(|d| d.get_temp(id));
    if plain_button(ui, theme, "New command…", true, 28.0).clicked() {
        act(actions, OwnCommandsAction::Add(OwnCommand::new("", "")));
    }
    ui.add_space(8.0);
    if list.is_empty() {
        ui.label(RichText::new("No commands yet. Start from one of these, or from an empty one:").size(12.5).color(theme.muted));
        ui.add_space(4.0);
        for example in crate::own_commands::examples() {
            if link_button(ui, theme, &example.name, &example.run).clicked() {
                act(actions, OwnCommandsAction::Add(example));
            }
        }
        return;
    }
    let row_id = |i: usize| id.with(("row", i));
    for (i, c) in list.iter().enumerate() {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), OWN_COMMAND_H), Sense::hover());
        let gap = ui.spacing().item_spacing.y;
        if i > 0 {
            ui.painter().hline(rect.x_range(), rect.top() - gap / 2.0, Stroke::new(1.0_f32, theme.border));
        }
        if deleting.as_ref() == Some(c) {
            let mut row = ui.new_child(UiBuilder::new().id_salt(("xcmd-own-delete", i)).max_rect(rect).layout(Layout::left_to_right(Align::Center)));
            row.spacing_mut().item_spacing.x = 8.0;
            let yes = plain_button(&mut row, theme, "Delete", true, 24.0);
            let no = plain_button(&mut row, theme, "Cancel", true, 24.0);
            row.add(egui::Label::new(RichText::new(format!("Delete “{}”?", c.name)).size(13.0).color(theme.text)).truncate());
            if yes.clicked() {
                act(actions, OwnCommandsAction::Delete(i));
            }
            if yes.clicked() || no.clicked() {
                deleting = None;
            }
            continue;
        }
        let row = ui.interact(rect, row_id(i), Sense::click());
        if row.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            ui.painter().rect_filled(rect.expand2(vec2(6.0, gap / 2.0)), 4.0, theme.hover);
        }
        focus_ring(ui, &row, theme);
        if row.clicked() {
            act(actions, OwnCommandsAction::Edit(i));
        }
        if row.has_focus() {
            let (up, down, delete) = ui.input_mut(|input| {
                (input.consume_key(Modifiers::ALT, Key::ArrowUp), input.consume_key(Modifiers::ALT, Key::ArrowDown), input.consume_key(Modifiers::NONE, Key::Delete))
            });
            if up && i > 0 {
                act(actions, OwnCommandsAction::Move(i, true));
                ui.memory_mut(|m| m.request_focus(row_id(i - 1)));
            } else if down && i + 1 < list.len() {
                act(actions, OwnCommandsAction::Move(i, false));
                ui.memory_mut(|m| m.request_focus(row_id(i + 1)));
            } else if delete {
                deleting = Some(c.clone());
            }
        }

        // ⋯ at the right end, then the keys, then the name over its line.
        let button_rect = Rect::from_center_size(pos2(rect.right() - 13.0, rect.center().y), vec2(26.0, 26.0));
        let button = ui.interact(button_rect, id.with(("more", i)), Sense::click());
        let open = egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&button));
        let ink = if button.hovered() || open { theme.text } else { theme.muted };
        if button.hovered() || open {
            ui.painter().rect_filled(button_rect, 5.0, if row.hovered() { theme.raised } else { theme.hover });
        }
        for dx in [-5.0, 0.0, 5.0] {
            ui.painter().circle_filled(button_rect.center() + vec2(dx, 0.0), 1.5, ink);
        }
        focus_ring(ui, &button, theme);
        let more = format!("More for {}", c.name);
        ctx_name(ui, &button, &more);
        egui::Popup::menu(&button).align(egui::RectAlign::BOTTOM_END).show(|ui| crate::menu_keys::keyboard(ui, |ui| {
            ui.set_min_width(150.0);
            let entry = |ui: &mut Ui, label: &str, enabled: bool| {
                let clicked = ui.add_enabled(enabled, egui::Button::new(label)).clicked();
                if clicked {
                    ui.close();
                }
                clicked
            };
            if entry(ui, "Edit…", true) {
                act(actions, OwnCommandsAction::Edit(i));
            }
            if entry(ui, "Duplicate…", true) {
                act(actions, OwnCommandsAction::Duplicate(i));
            }
            if entry(ui, "Move up", i > 0) {
                act(actions, OwnCommandsAction::Move(i, true));
            }
            if entry(ui, "Move down", i + 1 < list.len()) {
                act(actions, OwnCommandsAction::Move(i, false));
            }
            ui.separator();
            if entry(ui, "Delete…", true) {
                deleting = Some(c.clone());
            }
        }));

        let keys = v.keymap.keys_of(CommandId::OwnCommand(i)).map(|k| k.label()).collect::<Vec<_>>().join(" or ");
        let p = ui.painter();
        let mut right = button_rect.left() - 10.0;
        if !keys.is_empty() {
            let shown = p.text(pos2(right, rect.center().y), Align2::RIGHT_CENTER, &keys, FontId::proportional(12.0), theme.muted);
            right = shown.left() - 12.0;
        }
        let p = p.with_clip_rect(Rect::from_min_max(rect.min, pos2(right, rect.bottom())).intersect(ui.clip_rect()));
        p.text(pos2(rect.left(), rect.top() + 14.0), Align2::LEFT_CENTER, &c.name, FontId::proportional(13.5), theme.text);
        p.text(pos2(rect.left(), rect.top() + 32.0), Align2::LEFT_CENTER, &c.run, FontId::monospace(11.5), theme.muted);
        let spoken = if keys.is_empty() { String::new() } else { format!(", {keys}") };
        ui.ctx().accesskit_node_builder(row.id, |b| {
            b.set_role(accesskit::Role::Button);
            b.set_label(format!("{}{spoken}: {}. Alt+Up and Alt+Down move it, Delete deletes it", c.name, c.run));
            b.set_position_in_set(i + 1);
            b.set_size_of_set(list.len());
        });
    }
    ui.data_mut(|d| match deleting.filter(|c| list.contains(c)) {
        Some(c) => {
            d.insert_temp(id, c);
        }
        None => d.remove::<OwnCommand>(id),
    });
}

/// The parts of one shortcut: its keys (`Ctrl++` is Ctrl and +; the
/// mouse's buttons and wheel count as keys) and anything else as it is
/// ("start typing").
fn key_parts(shortcut: &str) -> Vec<String> {
    if shortcut.contains(' ') && !shortcut.contains('+') {
        return vec![shortcut.to_owned()];
    }
    let mut parts = Vec::new();
    let mut part = String::new();
    for c in shortcut.chars() {
        if c == '+' && !part.is_empty() {
            parts.push(std::mem::take(&mut part));
        } else {
            part.push(c);
        }
    }
    if !part.is_empty() {
        parts.push(part);
    }
    parts
}

/// A part of a shortcut that is pressed (in a cap): a key, or a mouse
/// button or the wheel; not words such as "start typing".
fn is_key(part: &str) -> bool {
    !part.contains(' ') || part.starts_with("Mouse ")
}

/// A group's heading in the Keyboard section.
fn shortcut_heading(ui: &mut Ui, theme: &Theme, name: &str, first: bool) {
    if !first {
        ui.add_space(14.0);
    }
    ui.label(RichText::new(name).size(12.5).strong().color(theme.muted));
    ui.add_space(2.0);
}

/// An on/off switch.
pub(crate) fn switch(ui: &mut Ui, theme: &Theme, on: bool, name: &str) -> Response {
    switch_sensing(ui, theme, on, name, Sense::click())
}

/// A switch with the given `sense` (without `FOCUSABLE` inside a group
/// that is one Tab stop).
fn switch_sensing(ui: &mut Ui, theme: &Theme, on: bool, name: &str, sense: Sense) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(40.0, 22.0), sense);
    let p = ui.painter();
    let track = if on { theme.strong_fill(theme.accent) } else { theme.border };
    p.rect_filled(rect, 11.0, track);
    let t = ui.ctx().animate_bool_with_time(resp.id, on, crate::system::motion(0.12));
    let knob = pos2(egui::lerp(rect.left() + 11.0..=rect.right() - 11.0, t), rect.center().y);
    // On: as the text on the track; off: white, or under High Contrast the
    // window color (on a track in the text color).
    let knob_fill = if on { theme.on_strong() } else if theme.high_contrast.is_some() { theme.panel } else { Color32::WHITE };
    p.circle_filled(knob, 8.0, knob_fill);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if resp.has_focus() {
        p.rect_stroke(rect.expand(2.5), 13.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
    }
    ui.ctx().accesskit_node_builder(resp.id, |b| {
        b.set_role(accesskit::Role::Switch);
        b.set_label(name);
        b.set_toggled(if on { accesskit::Toggled::True } else { accesskit::Toggled::False });
        b.add_action(accesskit::Action::Click);
    });
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord(s: &str) -> Chord {
        Chord::parse(s).unwrap()
    }

    #[test]
    fn a_recorded_key_is_added_asked_about_or_refused() {
        let keymap = Keymap::default();
        let current = [chord("F4")];
        let recording = || KeyEdit { open: Some(CommandId::Edit), recording: true, ..KeyEdit::default() };

        let mut keys = recording();
        let added = keys.record(&keymap, CommandId::Edit, &current, chord("Ctrl+K"));
        assert!(matches!(added, Some(SettingsAction::SetKeys(CommandId::Edit, ref k)) if *k == [chord("F4"), chord("Ctrl+K")]));
        assert!(!keys.recording);

        // Another command's: asked first.
        let mut keys = recording();
        assert!(keys.record(&keymap, CommandId::Edit, &current, chord("Ctrl+D")).is_none());
        assert_eq!(keys.conflict, Some((chord("Ctrl+D"), CommandId::Bookmarks)));
        assert_eq!(command_title(&keymap, CommandId::Bookmarks), "Bookmarks");

        // Can't be used: said, and it goes on recording.
        let mut keys = recording();
        assert!(keys.record(&keymap, CommandId::Edit, &current, chord("A")).is_none());
        assert!(keys.recording && keys.message.as_deref().is_some_and(|m| m.contains("quick search")), "{:?}", keys.message);
        assert!(keys.record(&keymap, CommandId::Edit, &current, chord("Ctrl+V")).is_none());
        assert!(keys.recording && keys.message.as_deref().is_some_and(|m| m.contains("clipboard")), "{:?}", keys.message);

        // Already its own: nothing to do.
        let mut keys = recording();
        assert!(keys.record(&keymap, CommandId::Edit, &current, chord("F4")).is_none());
        assert!(!keys.recording && keys.conflict.is_none());
    }

    #[test]
    fn a_key_pressed_goes_to_the_open_command() {
        // Not the first command in the list (the key was lost there).
        let keymap = Keymap::default();
        let mut keys = KeyEdit { open: Some(CommandId::NewFolder), recording: true, ..KeyEdit::default() };
        keys.pressed = Some(chord("Ctrl+K"));
        let action = keys.take_pressed(&keymap);
        assert!(matches!(action, Some(SettingsAction::SetKeys(CommandId::NewFolder, ref k)) if *k == [chord("F7"), chord("Ctrl+K")]));
        assert!(keys.pressed.is_none() && !keys.recording);
        // A second key, after the first was added.
        let (keymap, _) = Keymap::new(&[("new-folder".to_owned(), vec!["F7".to_owned(), "Ctrl+K".to_owned()])].into());
        keys.recording = true;
        keys.pressed = Some(chord("Ctrl+J"));
        let action = keys.take_pressed(&keymap);
        assert!(matches!(action, Some(SettingsAction::SetKeys(CommandId::NewFolder, ref k)) if *k == [chord("F7"), chord("Ctrl+K"), chord("Ctrl+J")]));
    }

    #[test]
    fn the_line_under_an_open_row_is_one_line() {
        let ctx = egui::Context::default();
        let keymap = Keymap::default();
        let c = COMMANDS.iter().find(|c| c.id == CommandId::Open).unwrap();
        let mut height = f32::INFINITY;
        ctx.run_ui(egui::RawInput::default(), |ui| {
            let row = Rect::from_min_size(ui.cursor().min, vec2(600.0, SHORTCUT_H));
            ui.allocate_rect(row, Sense::hover());
            let mut keys = KeyEdit { open: Some(c.id), conflict: Some((chord("Ctrl+PgUp"), CommandId::GoUp)), ..KeyEdit::default() };
            let top = ui.cursor().top();
            key_editor(ui, &Theme::dark(), &keymap, &mut keys, c, row, &mut Vec::new());
            height = ui.cursor().top() - top;
        })
        .drop_without_applying_deltas();
        assert!(height < 40.0, "the line under the row is {height} high");
    }

    #[test]
    fn the_recorder_takes_the_key_from_everything_else() {
        let ctx = egui::Context::default();
        let key = |key, pressed| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Modifiers::COMMAND };
        let events = vec![key(Key::K, true), egui::Event::Text("k".into()), key(Key::K, false), egui::Event::Copy];
        let (mut taken, mut left) = (None, usize::MAX);
        ctx.run_ui(egui::RawInput { events, ..Default::default() }, |ui| {
            taken = take_key(ui);
            left = ui.input(|i| i.events.len());
        })
        .drop_without_applying_deltas();
        assert_eq!(taken, Some(chord("Ctrl+K")));
        assert_eq!(left, 0);

        // Ctrl pressed first (a key in egui too): it waits for its key.
        let ctrl = egui::Event::Key { key: Key::ControlLeft, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::COMMAND };
        for (events, expected) in [(vec![ctrl.clone()], None), (vec![ctrl, key(Key::K, true)], Some(chord("Ctrl+K")))] {
            let mut taken = None;
            ctx.run_ui(egui::RawInput { events, ..Default::default() }, |ui| taken = take_key(ui)).drop_without_applying_deltas();
            assert_eq!(taken, expected);
        }
    }

    #[test]
    fn shortcuts_split_into_keys_and_words() {
        assert_eq!(key_parts("Ctrl+Shift+PgUp"), ["Ctrl", "Shift", "PgUp"]);
        assert_eq!(key_parts("Ctrl++"), ["Ctrl", "+"]);
        assert_eq!(key_parts("+"), ["+"]);
        assert_eq!(key_parts("Alt+."), ["Alt", "."]);
        assert_eq!(key_parts("Mouse back"), ["Mouse back"]);
        assert_eq!(key_parts("Ctrl+Mouse wheel"), ["Ctrl", "Mouse wheel"]);
        assert_eq!(key_parts("start typing"), ["start typing"]);
        assert!(is_key("PgUp") && is_key("+") && is_key("Mouse wheel") && !is_key("start typing"));
    }

    #[test]
    fn only_the_window_s_own_shortcuts_fall_under_window() {
        // A command given keys but no group would land under Window.
        let window: Vec<&str> = COMMANDS
            .iter()
            .filter(|c| !c.shown_keys(&Keymap::default()).is_empty() && crate::palette::SHORTCUT_GROUPS[c.group()] == "Window")
            .map(|c| c.title)
            .collect();
        for title in &window {
            assert!(
                title.starts_with("Zoom") || title.starts_with("Reset zoom") || title.starts_with("Settings")
                    || title.starts_with("Quit") || title.contains("palette") || title.contains("Palette"),
                "{title} has keys but no group: add it to Command::group"
            );
        }
    }
}
