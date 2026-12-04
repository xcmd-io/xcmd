//! The Settings window: a window of its own, not modal (the panels keep
//! working while it is open, and changes apply at once). A sidebar with a
//! search box and the sections; the chosen section, or what the search
//! found in all of them, on the right.

use std::path::PathBuf;

use eframe::egui::{
    self, accesskit, pos2, vec2, Align, Align2, Color32, Context, FontId, Id, Key, Layout, Margin, Modifiers, Rect,
    Response, RichText, Sense, Stroke, Ui, UiBuilder, Vec2,
};

use crate::dialog::{focus_ring, DialogWindow, WindowEnv};
use crate::palette::{CommandId, COMMANDS};
use crate::theme::{Theme, ThemeChoice, ThemeId, ThemeMode, ThemeSource};

/// Size the window opens at, and the smallest it can be made.
pub const SIZE: Vec2 = Vec2::new(780.0, 680.0);
pub const MIN_SIZE: Vec2 = Vec2::new(560.0, 380.0);
const SIDEBAR_W: f32 = 200.0;
const SECTION_H: f32 = 30.0;
const SHORTCUT_H: f32 = 30.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Section {
    General,
    Appearance,
    Panels,
    Bookmarks,
    Keyboard,
    Plugins,
    Updates,
    About,
}

impl Section {
    pub const ALL: [Section; 8] = [
        Section::General,
        Section::Appearance,
        Section::Panels,
        Section::Bookmarks,
        Section::Keyboard,
        Section::Plugins,
        Section::Updates,
        Section::About,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Section::General => "General",
            Section::Appearance => "Appearance",
            Section::Panels => "Panels",
            Section::Bookmarks => "Bookmarks",
            Section::Keyboard => "Keyboard",
            Section::Plugins => "Plugins",
            Section::Updates => "Updates",
            Section::About => "About",
        }
    }

    fn blurb(self) -> &'static str {
        match self {
            Section::General => "Where your settings are kept, and the editor files open in.",
            Section::Appearance => "Colours and the size of everything.",
            Section::Panels => "What the file panels show.",
            Section::Bookmarks => "Folders to go to from the drive menu (Ctrl+D), in its order.",
            Section::Keyboard => {
                "The shortcut of every command. All commands are also in the command palette (Ctrl+Shift+P)."
            }
            Section::Plugins => "Plugins give the panels their files: each one is a program of its own.",
            Section::Updates => "Which version this is, and getting new ones.",
            Section::About => "",
        }
    }
}

/// The plugin, as the Plugins section shows it.
pub struct PluginView<'a> {
    pub name: &'a str,
    pub protocol: Option<i64>,
    pub columns: Vec<&'a str>,
    pub ops: &'a [String],
    pub error: Option<&'a str>,
}

/// What the Columns setting shows: one plugin's columns, in one of its
/// column sets.
pub struct ColumnsView {
    /// Every plugin: its id, its name, and why its columns can't be set up,
    /// if so ("isn't installed", "didn't start").
    pub plugins: Vec<(String, String, Option<String>)>,
    /// The id of the plugin shown.
    pub plugin: String,
    /// Its named column sets, as menus list them.
    pub sets: Vec<String>,
    /// The set shown (None: the default set).
    pub set: Option<String>,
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
    pub dark_theme: &'a ThemeChoice,
    pub light_theme: &'a ThemeChoice,
    pub custom_themes: &'a [ThemeChoice],
    pub theme_preview: Option<&'a ThemeChoice>,
    pub theme_error: Option<&'a str>,
    pub font_families: &'a [String],
    pub file_font_family: &'a str,
    pub file_font_size: f32,
    pub font_error: Option<&'a str>,
    pub show_hidden: bool,
    pub show_terminal: bool,
    pub auto_restart_updates: bool,
    pub zoom: f32,
    pub config_file: Option<PathBuf>,
    /// The Editor setting (F4).
    pub editor: &'a str,
    pub plugins: Vec<PluginView<'a>>,
    pub columns: ColumnsView,
    /// The bookmarks: name, where it is, and why it can't be opened (its
    /// plugin isn't available).
    pub bookmarks: Vec<(String, String, Option<String>)>,
    pub update: &'a crate::updater::Updater,
}

/// A change to bookmark number `n`.
pub enum BookmarkAction {
    /// Ask for a new name.
    Rename(usize),
    /// Move it this many places.
    Move(usize, isize),
    Remove(usize),
}

pub enum SettingsAction {
    Run(CommandId),
    PreviewTheme(ThemeChoice),
    SelectTheme(ThemeChoice),
    LoadThemeFile(String),
    CancelTheme,
    SetFileFont(String, f32),
    Columns(ColumnsAction),
    /// The Editor setting was changed to this.
    SetEditor(String),
    Bookmark(BookmarkAction),
    UpdateChannel(crate::updater::Channel),
    UpdateCheck,
    /// Stop the update download in progress.
    UpdateCancel,
    UpdateReplaceUnknown(bool),
}

/// One thing the search can find.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Item {
    SettingsFile,
    Editor,
    Theme,
    FileFont,
    Zoom,
    Hidden,
    Terminal,
    Columns,
    Bookmarks,
    /// Index into `COMMANDS`.
    Shortcut(usize),
    Plugin,
    Version,
    AutoRestartUpdates,
    About,
}

struct Entry {
    item: Item,
    section: Section,
    title: &'static str,
    /// More words it is found by.
    words: &'static str,
}

fn entries() -> Vec<Entry> {
    let mut v = vec![
        Entry {
            item: Item::SettingsFile,
            section: Section::General,
            title: "Settings file",
            words: "config ini saved location folder path",
        },
        Entry {
            item: Item::Editor,
            section: Section::General,
            title: "Editor",
            words: "edit f4 text program notepad command open",
        },
        Entry {
            item: Item::Theme,
            section: Section::Appearance,
            title: "Theme",
            words: "dark light system colour color mode preview custom file toml midnight graphite forest norton commander daylight sand mint",
        },
        Entry {
            item: Item::FileFont,
            section: Section::Appearance,
            title: "File-list font",
            words: "font family size files filename panel list text",
        },
        Entry {
            item: Item::Zoom,
            section: Section::Appearance,
            title: "Zoom",
            words: "scale size text font larger smaller",
        },
        Entry { item: Item::Hidden, section: Section::Panels, title: "Show hidden files", words: "dot files system" },
        Entry { item: Item::Terminal, section: Section::Panels, title: "Show terminal line", words: "shell console command prompt" },
        Entry {
            item: Item::Columns,
            section: Section::Panels,
            title: "Columns",
            words: "column show hide order move width resize reset set view name ext extension size modified date version",
        },
        Entry {
            item: Item::Bookmarks,
            section: Section::Bookmarks,
            title: "Bookmarks",
            words: "favorites favourites hotlist places folders ctrl+d",
        },
    ];
    for (k, c) in COMMANDS.iter().enumerate() {
        if !c.keys.is_empty() {
            v.push(Entry { item: Item::Shortcut(k), section: Section::Keyboard, title: c.title, words: c.keys });
        }
    }
    v.push(Entry {
        item: Item::Plugin,
        section: Section::Plugins,
        title: "Plugins",
        words: "local file system s3 cloud plugin columns protocol",
    });
    v.push(Entry {
        item: Item::Version,
        section: Section::Updates,
        title: "Version",
        words: "update check release new",
    });
    v.push(Entry {
        item: Item::AutoRestartUpdates,
        section: Section::Updates,
        title: "Automatically restart after downloading an update",
        words: "automatic install updates restart",
    });
    v.push(Entry {
        item: Item::About,
        section: Section::About,
        title: "Cross Commander",
        words: "about licence license version",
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
    theme_picker: ThemePicker,
    /// Put the keyboard in the search box on the next frame.
    focus_search: bool,
    /// A field of the window has the keyboard (matters when it is drawn
    /// inside the main window).
    has_focus: bool,
    /// The app icon, for About.
    icon: Option<egui::TextureHandle>,
}

impl SettingsWindow {
    pub fn new(win: DialogWindow, section: Section) -> Self {
        let state = State { section, query: String::new(), theme_picker: ThemePicker::default(), focus_search: true, has_focus: false, icon: None };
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
        let entries = entries();
        let query = self.query.trim().to_owned();
        let found: Vec<&Entry> =
            if query.is_empty() { Vec::new() } else { entries.iter().filter(|e| matches(e, &query)).collect() };
        let showing_themes = if query.is_empty() {
            self.section == Section::Appearance
        } else {
            found.iter().any(|e| e.item == Item::Theme)
        };
        if !showing_themes {
            self.theme_picker.cursor = None;
            if v.theme_preview.is_some() {
                actions.push(SettingsAction::CancelTheme);
            }
        }
        self.theme_picker.has_focus = false;

        // Sidebar.
        // Narrower when the window is small in points (zoomed in: the window
        // keeps its size, so its contents adapt), the body keeping most room.
        let side_w = SIDEBAR_W.min((full.width() * 0.32).max(110.0));
        let side = Rect::from_min_max(full.min, pos2(full.left() + side_w, full.bottom()));
        ui.painter().rect_filled(side, 0.0, theme.panel);
        ui.painter().vline(side.right(), side.y_range(), Stroke::new(1.0_f32, theme.border));
        let mut search_focused = false;
        ui.scope_builder(UiBuilder::new().max_rect(side.shrink2(vec2(10.0, 12.0))), |ui| {
            let search = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text("Search settings")
                    .desired_width(ui.available_width())
                    .margin(Margin::symmetric(8, 5)),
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
            // frame of the sidebar's colour, which egui fades the edges to.
            egui::Frame::NONE.fill(theme.panel).show(ui, |ui| {
                egui::ScrollArea::vertical().id_salt("xcmd-settings-sections").auto_shrink([false, false]).show(ui, |ui| {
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

        // Escape clears the search first, then closes the window.
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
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
            egui::ScrollArea::vertical().id_salt("xcmd-settings-body").auto_shrink([false, false]).show(ui, |ui| {
                egui::Frame::NONE.inner_margin(Margin { left: 26, right: 26, top: 20, bottom: 20 }).show(
                    ui,
                    |ui| {
                        ui.set_width(ui.available_width());
                        if query.is_empty() {
                            let s = self.section;
                            if s != Section::About {
                                ui.label(RichText::new(s.label()).size(20.0).strong().color(theme.text));
                                ui.add_space(2.0);
                                ui.add(egui::Label::new(RichText::new(s.blurb()).size(12.5).color(theme.muted)).wrap());
                                ui.add_space(12.0);
                            }
                            let items: Vec<&Entry> = entries.iter().filter(|e| e.section == s).collect();
                            draw_items(ui, theme, v, &items, self.icon.as_ref(), &mut self.theme_picker, actions);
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
                                draw_items(ui, theme, v, &items, self.icon.as_ref(), &mut self.theme_picker, actions);
                                ui.add_space(8.0);
                            }
                        }
                    },
                );
            });
        });
        // Something in this window has the keyboard (not, say, the panel's
        // cursor row when the window is drawn inside the main window).
        // Re-reading the list response on a row's mouse release can surrender its focus.
        self.has_focus = search_focused || self.theme_picker.has_focus
            || ctx.memory(|m| m.focused()).and_then(|id| ctx.read_response(id))
                .is_some_and(|r| full.contains(r.rect.center()));
    }
}

/// A row of the sidebar.
fn section_row(ui: &mut Ui, theme: &Theme, label: &str, selected: bool, dim: bool, hits: Option<usize>) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), SECTION_H), Sense::click());
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 6.0, theme.selection);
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

#[derive(Default)]
struct ThemePicker {
    file: String,
    cursor: Option<ThemeSource>,
    preview: Option<ThemeSource>,
    has_focus: bool,
}

fn theme_list(
    ui: &mut Ui,
    theme: &Theme,
    v: &SettingsView<'_>,
    picker: &mut ThemePicker,
    actions: &mut Vec<SettingsAction>,
) {
    let mut choices: Vec<_> = ThemeId::ALL.into_iter().map(ThemeChoice::builtin)
        .chain(v.custom_themes.iter().cloned()).collect();
    choices.sort_by_key(|choice| choice.palette.dark);
    let preview_source = v.theme_preview.map(|choice| &choice.source);
    let follow = preview_source.is_some() && preview_source != picker.preview.as_ref();
    if follow {
        picker.cursor = preview_source.cloned();
    }
    picker.preview = preview_source.cloned();
    let active = if theme.dark { v.dark_theme } else { v.light_theme };
    let source = picker.cursor.as_ref().unwrap_or(&active.source);
    let mut index = choices.iter().position(|choice| &choice.source == source).unwrap_or(0);
    let list_id = ui.make_persistent_id("xcmd-theme-list");
    let focused = ui.memory(|m| m.has_focus(list_id));
    let (up, down, home, end, enter) = if focused {
        ui.input_mut(|input| (
            input.count_and_consume_key(Modifiers::NONE, Key::ArrowUp),
            input.count_and_consume_key(Modifiers::NONE, Key::ArrowDown),
            input.consume_key(Modifiers::NONE, Key::Home),
            input.consume_key(Modifiers::NONE, Key::End),
            input.consume_key(Modifiers::NONE, Key::Enter),
        ))
    } else {
        (0, 0, false, false, false)
    };
    let navigating = up + down > 0 || home || end;
    if home { index = 0; }
    else if end { index = choices.len() - 1; }
    else { index = (index + down).saturating_sub(up).min(choices.len() - 1); }
    if navigating { picker.cursor = Some(choices[index].source.clone()); }
    let mut preview = None;
    let mut select = None;
    let mut focus_list = follow;
    ui.ctx().accesskit_node_builder(list_id, |b| {
        b.set_role(accesskit::Role::ListBox);
        b.set_label("Themes");
    });
    let list = egui::ScrollArea::vertical().id_salt(list_id).max_height(300.0).auto_shrink([false, true]).show(ui, |ui| {
        ui.scope_builder(UiBuilder::new().accessibility_parent(list_id), |ui| {
            let displayed = index;
            let mut group = None;
            for (i, choice) in choices.iter().enumerate() {
                if group != Some(choice.palette.dark) {
                    if group.is_some() { ui.add_space(6.0); }
                    ui.label(RichText::new(format!("{} themes", choice.kind())).color(theme.muted).strong());
                    group = Some(choice.palette.dark);
                }
                let saved = if choice.palette.dark { v.dark_theme } else { v.light_theme };
                let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), SECTION_H), Sense::hover());
                let status = Rect::from_min_max(
                    pos2(rect.right() - 84.0, rect.top() + 3.0),
                    pos2(rect.right() - 8.0, rect.bottom() - 3.0),
                );
                let name_rect = Rect::from_min_max(rect.min, pos2(status.left() - 6.0, rect.bottom()));
                let r = ui.interact(name_rect, ui.make_persistent_id(("theme", i)), Sense::CLICK);
                if displayed == i {
                    ui.painter().rect_filled(rect, 6.0, theme.selection);
                    let bar = Rect::from_min_size(pos2(rect.left(), rect.top() + 7.0), vec2(3.0, rect.height() - 14.0));
                    ui.painter().rect_filled(bar, 1.5, theme.accent);
                } else if r.hovered() {
                    ui.painter().rect_filled(rect, 6.0, theme.hover);
                }
                ui.painter().with_clip_rect(name_rect).text(
                    pos2(rect.left() + 12.0, rect.center().y), Align2::LEFT_CENTER,
                    &choice.name, FontId::proportional(13.5), theme.text,
                );
                if preview_source == Some(&choice.source) {
                    if ui.put(status, egui::Button::new("Select")).clicked() {
                        select = Some(i);
                        focus_list = true;
                    }
                } else if saved.source == choice.source {
                    ui.painter().text(status.right_center(), Align2::RIGHT_CENTER, "Selected",
                        FontId::proportional(12.0), theme.muted);
                }
                let r = if let ThemeSource::File(path) = &choice.source {
                    r.on_hover_text(path.display().to_string())
                } else { r };
                if r.clicked() {
                    focus_list = true;
                    picker.cursor = Some(choice.source.clone());
                    preview = Some(i);
                }
                if (navigating || follow) && index == i {
                    r.scroll_to_me(Some(Align::Center));
                }
                ui.ctx().accesskit_node_builder(r.id, |b| {
                    b.set_role(accesskit::Role::ListBoxOption);
                    b.set_label(&choice.name);
                    b.set_selected(displayed == i);
                    b.set_position_in_set(i + 1);
                    b.set_size_of_set(choices.len());
                    b.add_action(accesskit::Action::Click);
                });
            }
        });
    });
    let response = ui.interact(list.inner_rect, list_id, Sense::FOCUSABLE);
    if focus_list { response.request_focus(); }
    picker.has_focus = response.has_focus() || focus_list;
    if response.has_focus() || focus_list {
        ui.memory_mut(|m| m.set_focus_lock_filter(list_id, egui::EventFilter {
            tab: false, horizontal_arrows: false, vertical_arrows: true, escape: false,
        }));
        focus_ring(ui, &response, theme);
    }
    if enter { preview = Some(index); }
    if let Some(i) = select {
        actions.push(SettingsAction::SelectTheme(choices[i].clone()));
    } else if let Some(i) = preview {
        if v.theme_preview.is_none_or(|choice| choice.source != choices[i].source) {
            actions.push(SettingsAction::PreviewTheme(choices[i].clone()));
        }
    }
}

fn draw_items(
    ui: &mut Ui,
    theme: &Theme,
    v: &SettingsView<'_>,
    items: &[&Entry],
    icon: Option<&egui::TextureHandle>,
    theme_picker: &mut ThemePicker,
    actions: &mut Vec<SettingsAction>,
) {
    let mut first = true;
    for e in items {
        if let Item::Shortcut(k) = e.item {
            shortcut_row(ui, theme, &COMMANDS[k], first);
        } else {
            item(ui, theme, v, e, first, icon, theme_picker, actions);
        }
        first = false;
    }
}

/// A setting: its name and what it does on the left, its control on the right.
fn row(
    ui: &mut Ui,
    theme: &Theme,
    first: bool,
    title: &str,
    about: &str,
    control_w: f32,
    control: impl FnOnce(&mut Ui),
) {
    if !first {
        let y = ui.cursor().top();
        ui.painter().hline(ui.max_rect().x_range(), y, Stroke::new(1.0_f32, theme.border));
    }
    ui.add_space(12.0);
    let w = ui.available_width();
    // The control takes exactly `control_w` at the right edge.
    let gap = 16.0;
    let text_w = (w - control_w - gap).max(160.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.vertical(|ui| {
            ui.set_width(text_w);
            ui.label(RichText::new(title).size(13.5).color(theme.text));
            if !about.is_empty() {
                ui.add_space(1.0);
                ui.add(egui::Label::new(RichText::new(about).size(12.0).color(theme.muted)).wrap());
            }
        });
        if control_w > 0.0 {
            ui.add_space(gap);
            ui.allocate_ui_with_layout(vec2(control_w, 30.0), Layout::left_to_right(Align::Center), control);
        }
    });
    ui.add_space(12.0);
}

fn item(
    ui: &mut Ui,
    theme: &Theme,
    v: &SettingsView<'_>,
    e: &Entry,
    first: bool,
    icon: Option<&egui::TextureHandle>,
    theme_picker: &mut ThemePicker,
    actions: &mut Vec<SettingsAction>,
) {
    match e.item {
        Item::SettingsFile => {
            let path = v
                .config_file
                .as_ref()
                .map_or_else(|| "Not available on this system".to_owned(), |p| p.display().to_string());
            row(ui, theme, first, e.title, "Every change is saved there automatically.", 0.0, |_| {});
            ui.add(
                egui::Label::new(RichText::new(path).size(12.5).color(theme.text).monospace()).wrap().selectable(true),
            );
            ui.add_space(12.0);
        }
        Item::Editor => {
            row(
                ui,
                theme,
                first,
                e.title,
                "The program F4 opens files in: a command line, in which %f stands for the file (without it, the file goes \
                 last). Empty: the system's text editor.",
                0.0,
                |_| {},
            );
            let mut text = v.editor.to_owned();
            let field = ui.add(
                egui::TextEdit::singleline(&mut text)
                    .hint_text(crate::remote_edit::default_editor().join(" "))
                    .font(egui::TextStyle::Monospace)
                    .desired_width(ui.available_width())
                    .margin(Margin::symmetric(8, 5)),
            );
            ctx_name(ui, &field, "Editor");
            if field.changed() {
                actions.push(SettingsAction::SetEditor(text));
            }
            ui.add_space(12.0);
        }
        Item::Theme => {
            row(
                ui,
                theme,
                first,
                e.title,
                "Follow the system, or always light or dark.",
                3.0 * 66.0 + 2.0 * 4.0,
                |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for (mode, name) in
                        [(ThemeMode::System, "System"), (ThemeMode::Light, "Light"), (ThemeMode::Dark, "Dark")]
                    {
                        let resp = segment(ui, theme, name, v.theme_mode == mode);
                        if resp.clicked() && (v.theme_mode != mode || v.theme_preview.is_some()) {
                            theme_picker.cursor = None;
                            actions.push(SettingsAction::Run(CommandId::SetTheme(mode)));
                        }
                    }
                },
            );
            theme_list(ui, theme, v, theme_picker, actions);
            ui.add_space(8.0);
            ui.add(egui::Label::new(
                RichText::new("Click a theme or press Enter to preview it, then use Select to save. Selecting the opposite kind switches Light/Dark mode.")
                    .size(12.0).color(theme.muted),
            ).wrap());
            ui.add_space(8.0);
            ui.label(RichText::new("Custom theme file (.toml)").color(theme.text));
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 112.0).max(80.0);
                let field = ui.add(egui::TextEdit::singleline(&mut theme_picker.file)
                    .hint_text("Absolute path to a theme file").desired_width(width));
                ctx_name(ui, &field, "Custom theme file");
                if ui.add_enabled(!theme_picker.file.trim().is_empty(), egui::Button::new("Load file")).clicked() {
                    actions.push(SettingsAction::LoadThemeFile(theme_picker.file.clone()));
                }
            });
            if let Some(error) = v.theme_error {
                ui.add(egui::Label::new(RichText::new(error).color(theme.error)).wrap());
            }
        }
        Item::FileFont => {
            row(ui, theme, first, e.title, "Applied and saved immediately; only affects the file lists.", 0.0, |_| {});
            let mut family = v.file_font_family.to_owned();
            let mut size = v.file_font_size;
            ui.horizontal_wrapped(|ui| {
                egui::ComboBox::from_id_salt("file-font-family")
                    .width(210.0)
                    .selected_text(if family.is_empty() { "System default" } else { &family })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut family, String::new(), "System default");
                        for name in v.font_families {
                            ui.selectable_value(&mut family, name.clone(), name);
                        }
                    });
                ui.label("Size");
                let response = ui.add(egui::DragValue::new(&mut size).speed(0.5).min_decimals(1).max_decimals(1)
                    .range(crate::fonts::MIN_FILE_SIZE..=crate::fonts::MAX_FILE_SIZE).suffix(" pt"));
                ctx_name(ui, &response, "File-list font size");
            });
            if family != v.file_font_family || size != v.file_font_size {
                actions.push(SettingsAction::SetFileFont(family, size));
            }
            if let Some(error) = v.font_error {
                ui.add(egui::Label::new(RichText::new(error).color(theme.error)).wrap());
            }
        }
        Item::Zoom => row(
            ui,
            theme,
            first,
            e.title,
            "Ctrl++ and Ctrl+- or Ctrl+mouse wheel; Ctrl+0 resets.",
            30.0 + 52.0 + 30.0 + 56.0 + 3.0 * 6.0,
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let out = ui.add_enabled(
                    v.zoom > crate::settings::MIN_ZOOM + 0.001,
                    egui::Button::new(" − ").min_size(vec2(30.0, 26.0)),
                );
                ctx_name(ui, &out, "Zoom out");
                focus_ring(ui, &out, theme);
                if out.clicked() {
                    actions.push(SettingsAction::Run(CommandId::ZoomOut));
                }
                let pct = format!("{:.0} %", v.zoom * 100.0);
                ui.add_sized(vec2(52.0, 26.0), egui::Label::new(RichText::new(pct).color(theme.text)));
                let inn = ui.add_enabled(
                    v.zoom < crate::settings::MAX_ZOOM - 0.001,
                    egui::Button::new(" + ").min_size(vec2(30.0, 26.0)),
                );
                ctx_name(ui, &inn, "Zoom in");
                focus_ring(ui, &inn, theme);
                if inn.clicked() {
                    actions.push(SettingsAction::Run(CommandId::ZoomIn));
                }
                let reset =
                    ui.add_enabled((v.zoom - 1.0).abs() > 0.001, egui::Button::new("Reset").min_size(vec2(56.0, 26.0)));
                focus_ring(ui, &reset, theme);
                if reset.clicked() {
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
                "Also list files and folders marked hidden, such as those whose name starts with a dot. Cmd+Shift+. or Alt+."
            } else {
                "Also list files and folders marked hidden, such as those whose name starts with a dot. Ctrl+H or Alt+."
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
        Item::Columns => columns_setting(ui, theme, v, e, first, actions),
        Item::Bookmarks => bookmarks_setting(ui, theme, v, e, first, actions),
        Item::Shortcut(_) => {}
        Item::Plugin => {
            for plugin in &v.plugins {
                plugin_card(ui, theme, plugin);
            }
            ui.add(
                egui::Label::new(RichText::new("Build the S3 plugin next to xcmd to enable it.").size(12.0).color(theme.muted))
                    .wrap(),
            );
        }
        Item::Version => {
            let version = format!("Cross Commander {}", option_env!("XCMD_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")));
            row(
                ui,
                theme,
                first,
                &version,
                "Checks at startup and every 24 hours. Downloads require your approval.",
                0.0,
                |_| {},
            );
            ui.horizontal(|ui| {
                ui.label("Channel:");
                for channel in [crate::updater::Channel::Release, crate::updater::Channel::Prerelease] {
                    if ui.add_enabled(!v.update.busy, egui::Button::selectable(v.update.channel == channel, channel.label())).clicked() {
                        actions.push(SettingsAction::UpdateChannel(channel));
                    }
                }
                if ui.add_enabled(!v.update.busy, egui::Button::new("Check now")).clicked() {
                    actions.push(SettingsAction::UpdateCheck);
                }
            });
            ui.add_space(8.0);
            ui.label(RichText::new(&v.update.status).color(theme.text));
            if let Some(d) = v.update.download_task() {
                ui.horizontal(|ui| {
                    let done = match (d.verifying, d.total) {
                        (true, _) => "Verifying".to_owned(),
                        (false, Some(total)) => format!("{} of {}", crate::fmt::size(d.received), crate::fmt::size(total)),
                        (false, None) => crate::fmt::size(d.received),
                    };
                    ui.label(RichText::new(done).color(theme.muted));
                    if ui.button("Cancel download").clicked() {
                        actions.push(SettingsAction::UpdateCancel);
                    }
                });
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
            }
            if v.update.available() && !v.update.downloaded() {
                if ui.add_enabled(!v.update.busy, egui::Button::new("Download update")).clicked() {
                    actions.push(SettingsAction::Run(CommandId::DownloadUpdate));
                }
            }
            if v.update.downloaded() {
                if !v.update.conflicts.is_empty() {
                    ui.add(egui::Label::new("These existing plugins are not recognized as bundled files and will be kept unless you choose to replace them:").wrap());
                    ui.label(v.update.conflicts.join(", "));
                    let mut replace = v.update.replace_unknown;
                    if ui.checkbox(&mut replace, "Replace these unrecognized plugins").changed() {
                        actions.push(SettingsAction::UpdateReplaceUnknown(replace));
                    }
                }
                if ui.button("Install and restart").clicked() {
                    actions.push(SettingsAction::Run(CommandId::InstallUpdate));
                }
            }
        }
        Item::AutoRestartUpdates => row(
            ui, theme, first, e.title,
            "After a download is verified, install the update and restart xcmd automatically. Off by default.",
            40.0,
            |ui| {
                if switch(ui, theme, v.auto_restart_updates, e.title).clicked() {
                    actions.push(SettingsAction::Run(CommandId::ToggleAutoRestartUpdates));
                }
            },
        ),
        Item::About => {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if let Some(icon) = icon {
                    ui.add(egui::Image::new((icon.id(), vec2(56.0, 56.0))));
                }
                ui.add_space(8.0);
                ui.vertical(|ui| {
                    ui.label(RichText::new("Cross Commander").size(22.0).strong().color(theme.text));
                    ui.label(RichText::new(format!("Version {}", option_env!("XCMD_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")))).color(theme.muted));
                });
            });
            ui.add_space(14.0);
            ui.add(
                egui::Label::new(
                    RichText::new("A modern, cross-platform, open-source dual-pane file manager.")
                        .size(13.5)
                        .color(theme.text),
                )
                .wrap(),
            );
            ui.add_space(6.0);
            ui.label(RichText::new(format!("Licence: {}", env!("CARGO_PKG_LICENSE"))).color(theme.muted));
        }
    }
}

/// Which columns the active panel shows, in what order: a switch to show or
/// hide each, and buttons to move it.
fn columns_setting(ui: &mut Ui, theme: &Theme, v: &SettingsView<'_>, e: &Entry, first: bool, actions: &mut Vec<SettingsAction>) {
    let c = &v.columns;
    let act = |actions: &mut Vec<SettingsAction>, a: ColumnsAction| actions.push(SettingsAction::Columns(a));
    let about = "Which columns each plugin's tabs show, in each of its column sets. Tabs pick a set in \
        the column header's right-click menu. In the panel, drag a column's header to move it and the gap \
        beside the header to resize it.";
    row(ui, theme, first, e.title, about, 74.0, |ui| {
        let reset = ui.add_enabled(c.customized, egui::Button::new("Reset").min_size(vec2(70.0, 26.0)));
        ctx_name(ui, &reset, "Reset columns");
        focus_ring(ui, &reset, theme);
        if reset.clicked() {
            act(actions, ColumnsAction::Reset);
        }
    });
    let picker_label = |ui: &mut Ui, text: &str| {
        let (r, _) = ui.allocate_exact_size(vec2(84.0, 20.0), Sense::hover());
        ui.painter().text(r.left_center(), Align2::LEFT_CENTER, text, egui::FontId::proportional(13.0), theme.text);
    };
    // Whose columns.
    ui.horizontal(|ui| {
        ui.set_min_height(34.0);
        ui.spacing_mut().item_spacing.x = 8.0;
        picker_label(ui, "Plugin");
        let name = c.plugins.iter().find(|(id, ..)| *id == c.plugin).map_or(c.plugin.as_str(), |(_, n, _)| n.as_str());
        let combo = egui::ComboBox::from_id_salt("xcmd-settings-column-plugin").selected_text(name).width(220.0).show_ui(ui, |ui| {
            for (id, name, why) in &c.plugins {
                let current = *id == c.plugin;
                // Dimmed when its columns can't be set up; the note below says why.
                let text = RichText::new(name).color(if why.is_some() { theme.muted } else { theme.text });
                if ui.selectable_label(current, text).clicked() && !current {
                    act(actions, ColumnsAction::Plugin(id.clone()));
                }
            }
        });
        ctx_name(ui, &combo.response, &format!("Plugin, {name}"));
    });
    // Which set, and making, renaming and deleting sets.
    ui.horizontal(|ui| {
        ui.set_min_height(34.0);
        ui.spacing_mut().item_spacing.x = 8.0;
        picker_label(ui, "Column set");
        let shown = c.set.as_deref().unwrap_or("Default");
        let known = c.columns.is_some();
        ui.add_enabled_ui(known, |ui| {
            let combo = egui::ComboBox::from_id_salt("xcmd-settings-column-set").selected_text(shown).width(220.0).show_ui(ui, |ui| {
                for name in std::iter::once(None).chain(c.sets.iter().map(Some)) {
                    let current = c.set.as_ref() == name;
                    if ui.selectable_label(current, name.map_or("Default", String::as_str)).clicked() && !current {
                        act(actions, ColumnsAction::Set(name.cloned()));
                    }
                }
            });
            ctx_name(ui, &combo.response, &format!("Column set, {shown}"));
        });
        let named = c.set.is_some();
        for (text, name, a, enabled) in [
            ("New…", "New column set", ColumnsAction::NewSet, known),
            ("Rename…", "Rename the column set", ColumnsAction::RenameSet, known && named),
            ("Delete", "Delete the column set", ColumnsAction::DeleteSet, known && named),
        ] {
            let b = ui.add_enabled(enabled, egui::Button::new(text).min_size(vec2(0.0, 26.0)));
            ctx_name(ui, &b, name);
            focus_ring(ui, &b, theme);
            if b.clicked() {
                act(actions, a);
            }
        }
    });
    let Some(columns) = &c.columns else {
        let (name, why) = c
            .plugins
            .iter()
            .find(|(id, ..)| *id == c.plugin)
            .map_or((c.plugin.as_str(), "isn't running"), |(_, name, why)| (name.as_str(), why.as_deref().unwrap_or("isn't running")));
        ui.add_space(6.0);
        let text = format!("{name} {why}. Its columns are known once it runs.");
        ui.add(egui::Label::new(RichText::new(text).size(12.5).color(theme.muted)).wrap());
        ui.add_space(12.0);
        return;
    };
    let n = columns.len();
    for (i, (key, label, shown, hideable)) in columns.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.set_min_height(32.0);
            ui.spacing_mut().item_spacing.x = 0.0;
            if *hideable {
                if switch(ui, theme, *shown, &format!("Show the {label} column")).clicked() {
                    act(actions, ColumnsAction::Toggle(key.clone()));
                }
            } else {
                ui.add_space(40.0);
            }
            ui.add_space(12.0);
            ui.label(RichText::new(label).size(13.0).color(if *shown { theme.text } else { theme.muted }));
            if !*hideable {
                ui.add_space(8.0);
                ui.label(RichText::new("always shown").size(12.0).color(theme.faint));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let down = ui.add_enabled(i + 1 < n, egui::Button::new("↓").min_size(vec2(30.0, 26.0)));
                ctx_name(ui, &down, &format!("Move {label} later"));
                focus_ring(ui, &down, theme);
                if down.clicked() {
                    act(actions, ColumnsAction::Move(key.clone(), 1));
                }
                let up = ui.add_enabled(i > 0, egui::Button::new("↑").min_size(vec2(30.0, 26.0)));
                ctx_name(ui, &up, &format!("Move {label} earlier"));
                focus_ring(ui, &up, theme);
                if up.clicked() {
                    act(actions, ColumnsAction::Move(key.clone(), -1));
                }
            });
        });
    }
    ui.add_space(12.0);
}

/// The bookmarks: each with its place, and buttons to move, rename and
/// remove it.
fn bookmarks_setting(ui: &mut Ui, theme: &Theme, v: &SettingsView<'_>, e: &Entry, first: bool, actions: &mut Vec<SettingsAction>) {
    let about = "Add one with Ctrl+Shift+D in a folder, or with Bookmark this folder in the drive menu (Ctrl+D). \
        In that menu, F2 renames the lit bookmark, Delete removes it, and Alt+↑ / Alt+↓ move it.";
    row(ui, theme, first, e.title, about, 0.0, |_| {});
    if v.bookmarks.is_empty() {
        ui.label(RichText::new("No bookmarks yet.").size(12.5).color(theme.faint));
        ui.add_space(12.0);
        return;
    }
    let act = |actions: &mut Vec<SettingsAction>, a: BookmarkAction| actions.push(SettingsAction::Bookmark(a));
    let n = v.bookmarks.len();
    for (i, (name, label, unavailable)) in v.bookmarks.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.set_min_height(32.0);
            ui.spacing_mut().item_spacing.x = 4.0;
            // The buttons at the right; the name and place in what is left.
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let remove = ui.add(egui::Button::new("Remove").min_size(vec2(0.0, 26.0)));
                ctx_name(ui, &remove, &format!("Remove bookmark {name}"));
                focus_ring(ui, &remove, theme);
                if remove.clicked() {
                    act(actions, BookmarkAction::Remove(i));
                }
                let rename = ui.add(egui::Button::new("Rename…").min_size(vec2(0.0, 26.0)));
                ctx_name(ui, &rename, &format!("Rename bookmark {name}"));
                focus_ring(ui, &rename, theme);
                if rename.clicked() {
                    act(actions, BookmarkAction::Rename(i));
                }
                let down = ui.add_enabled(i + 1 < n, egui::Button::new("↓").min_size(vec2(30.0, 26.0)));
                ctx_name(ui, &down, &format!("Move {name} later"));
                focus_ring(ui, &down, theme);
                if down.clicked() {
                    act(actions, BookmarkAction::Move(i, 1));
                }
                let up = ui.add_enabled(i > 0, egui::Button::new("↑").min_size(vec2(30.0, 26.0)));
                ctx_name(ui, &up, &format!("Move {name} earlier"));
                focus_ring(ui, &up, theme);
                if up.clicked() {
                    act(actions, BookmarkAction::Move(i, -1));
                }
                ui.add_space(8.0);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let color = if unavailable.is_some() { theme.muted } else { theme.text };
                    ui.add(egui::Label::new(RichText::new(name).size(13.0).color(color)).truncate());
                    ui.add_space(8.0);
                    let place = ui.add(egui::Label::new(RichText::new(label).size(12.0).color(theme.muted)).truncate());
                    if let Some(why) = unavailable {
                        place.on_hover_text(why.as_str());
                    }
                });
            });
        });
    }
    ui.add_space(12.0);
}

/// The accessible name of a button whose text is a symbol.
fn ctx_name(ui: &Ui, r: &Response, name: &str) {
    ui.ctx().accesskit_node_builder(r.id, |b| b.set_label(name));
}

fn plugin_card(ui: &mut Ui, theme: &Theme, p: &PluginView<'_>) {
    egui::Frame::NONE
        .fill(theme.panel)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(8)
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(p.name).size(14.0).strong().color(theme.text));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let (text, color) = match (p.protocol, p.error) {
                        (_, Some(_)) => ("Not working", theme.error),
                        (Some(_), None) => ("Running", theme.accent),
                        (None, None) => ("Not running", theme.muted),
                    };
                    ui.label(RichText::new(text).size(12.0).strong().color(color));
                });
            });
            ui.add_space(4.0);
            if let Some(err) = p.error {
                ui.add(egui::Label::new(RichText::new(err).size(12.5).color(theme.error)).wrap());
                ui.add_space(4.0);
            }
            if let Some(protocol) = p.protocol {
                let line = |ui: &mut Ui, what: &str, text: String| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(what).size(12.5).color(theme.muted));
                        ui.label(RichText::new(text).size(12.5).color(theme.text));
                    });
                };
                line(ui, "Protocol version", protocol.to_string());
                line(ui, "Columns", p.columns.join(", "));
                let ops = if p.ops.is_empty() { "none (read only)".to_owned() } else { p.ops.join(", ") };
                line(ui, "Operations", ops);
            }
        });
    ui.add_space(10.0);
}

/// A command and its keys, as key caps.
fn shortcut_row(ui: &mut Ui, theme: &Theme, c: &crate::palette::Command, first: bool) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), SHORTCUT_H), Sense::hover());
    let p = ui.painter();
    if !first {
        p.hline(rect.x_range(), rect.top(), Stroke::new(1.0_f32, theme.border));
    }
    p.text(pos2(rect.left(), rect.center().y), Align2::LEFT_CENTER, c.title, FontId::proportional(13.0), theme.text);
    let font = FontId::proportional(11.5);
    let mut x = rect.right();
    for (n, keys) in c.keys.split(", ").collect::<Vec<_>>().into_iter().rev().enumerate() {
        if n > 0 {
            let g = ui.fonts_mut(|f| f.layout_no_wrap("or".to_owned(), font.clone(), theme.muted));
            x -= g.size().x + 6.0;
            p.galley(pos2(x, rect.center().y - g.size().y / 2.0), g, theme.muted);
            x -= 6.0;
        }
        let g = ui.fonts_mut(|f| f.layout_no_wrap(keys.to_owned(), font.clone(), theme.text));
        let cap =
            Rect::from_min_size(pos2(x - g.size().x - 12.0, rect.center().y - 10.0), vec2(g.size().x + 12.0, 20.0));
        p.rect(cap, 4.0, theme.raised, Stroke::new(1.0_f32, theme.border), egui::StrokeKind::Middle);
        p.galley(pos2(cap.left() + 6.0, rect.center().y - g.size().y / 2.0), g, theme.text);
        x = cap.left();
    }
    // One readable line for a screen reader.
    let id = Id::unique(("xcmd-shortcut", c.title));
    ui.ctx().accesskit_node_builder(id, |b| {
        b.set_role(accesskit::Role::Label);
        b.set_label(format!("{}: {}", c.title, c.keys.replace(", ", " or ")));
    });
}

/// One choice of a segmented control.
fn segment(ui: &mut Ui, theme: &Theme, label: &str, on: bool) -> Response {
    let text =
        if on { RichText::new(label).color(theme.text).strong() } else { RichText::new(label).color(theme.text) };
    let state = crate::dialog::pointer_state(ui, ui.next_auto_id());
    let fill = if on { theme.selection } else { crate::dialog::plain_fill(theme, state) };
    let stroke = if on { Stroke::new(1.0_f32, theme.accent) } else { Stroke::new(1.0_f32, theme.border) };
    let r = ui.add(egui::Button::new(text).fill(fill).stroke(stroke).corner_radius(6).min_size(vec2(66.0, 26.0)));
    ui.ctx().accesskit_node_builder(r.id, |b| {
        b.set_role(accesskit::Role::RadioButton);
        b.set_toggled(if on { accesskit::Toggled::True } else { accesskit::Toggled::False });
    });
    focus_ring(ui, &r, theme);
    r
}

/// An on/off switch.
fn switch(ui: &mut Ui, theme: &Theme, on: bool, name: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(40.0, 22.0), Sense::click());
    let p = ui.painter();
    let track = if on { theme.accent } else { theme.border };
    p.rect_filled(rect, 11.0, track);
    let t = ui.ctx().animate_bool_with_time(resp.id, on, 0.12);
    let knob = pos2(egui::lerp(rect.left() + 11.0..=rect.right() - 11.0, t), rect.center().y);
    let knob_fill = if on && theme.dark { Color32::from_rgb(0x0b, 0x12, 0x20) } else { Color32::WHITE };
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
