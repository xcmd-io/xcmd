//! Application settings in the shared `settings.toml`.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use xcmd_core::columns::{ColumnPrefs, ColumnSets};
use xcmd_core::listing::Sort;
use xcmd_core::rename::{Case, CaseOf, Options as RenameOptions};

use crate::placement::WindowGeometry;
use crate::theme::{ThemeId, ThemeMode};

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub theme: ThemeMode,
    /// The themes' more-contrast variant always (else only while the
    /// system asks for it).
    pub more_contrast: bool,
    pub dark_theme: ThemeId,
    pub light_theme: ThemeId,
    pub dark_theme_file: Option<PathBuf>,
    pub light_theme_file: Option<PathBuf>,
    pub file_font_family: String,
    pub file_font_size: f32,
    pub show_hidden: bool,
    pub show_terminal: bool,
    pub interactive_terminal: bool,
    pub auto_restart_updates: bool,
    /// Plugins turned off in Settings → Plugins (`disabled`): a package id
    /// turns off the whole package (`sftp`), a long key one contribution
    /// (`archives.rar`): not started, their archives not opened.
    pub disabled_plugins: Vec<String>,
    /// The terminal's height below the panels, in rows (1: one line).
    pub terminal_lines: u16,
    /// UI scale (Ctrl+Plus / Ctrl+Minus / Ctrl+0), 1.0 = 100 %.
    pub zoom: f32,
    /// Last normal (not maximized) window geometry.
    pub window: Option<WindowGeometry>,
    pub maximized: bool,
    /// The Settings window's size as last left, in points.
    pub settings_size: Option<[f32; 2]>,
    /// Open tabs of the left and right panel.
    pub tabs: [Vec<SavedTab>; 2],
    /// Current tab of each panel.
    pub current_tab: [usize; 2],
    /// Which panel has the focus (0 = left).
    pub active_panel: usize,
    /// Left panel's share of the width between the panels (0.5 = equal).
    pub split: f32,
    /// Column sets of each plugin, by long key (`local.files`, `archives.zip`): its
    /// default set and named ones. A plugin without settings shows its own
    /// columns.
    pub columns: BTreeMap<String, ColumnSets>,
    /// The editor F4 starts: a command line, `%f` standing for the file
    /// (without it the file goes last). Empty: the system's text editor.
    pub editor: String,
    /// Bookmarks, in the order the drive menu shows them (Ctrl+D).
    pub bookmarks: Vec<Bookmark>,
    /// Names searched for in Find files (Alt+F7), the latest first.
    pub find_names: Vec<String>,
    /// What comparing files ignores (the comparison's bar).
    pub diff_options: xcmd_core::view::diff::Options,
    /// Multi-rename (Ctrl+M): the fields as last used, and presets by name.
    pub multi_rename: Option<RenameOptions>,
    pub multi_rename_presets: Vec<(String, RenameOptions)>,
    /// The user's keys (`[app.keys]`), by command name: each list replaces
    /// that command's default keys (empty: no keys). Kept as written, so
    /// names this version doesn't know survive; the keymap says what it
    /// can't use.
    pub keys: BTreeMap<String, Vec<String>>,
}

/// A name for a location: a plugin (by id) and a path in it, as the
/// plugin normalized it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bookmark {
    pub name: String,
    pub plugin: String,
    pub path: String,
}

impl Bookmark {
    /// Read from a `[[app.bookmarks]]` table: without a path it is no
    /// bookmark; a missing name is the path's last part, a missing plugin
    /// the local one.
    fn from_table(t: &toml::Table) -> Option<Bookmark> {
        let path = t.get("path")?.as_str()?.to_owned();
        let plugin = t.get("plugin").and_then(toml::Value::as_str).filter(|p| !p.is_empty()).unwrap_or(LOCAL_KEY).to_owned();
        let name = t.get("name").and_then(toml::Value::as_str).map(str::trim).filter(|n| !n.is_empty())
            .map_or_else(|| default_bookmark_name(&path), str::to_owned);
        Some(Bookmark { name, plugin, path })
    }

    fn to_table(&self) -> toml::Table {
        let mut t = toml::Table::new();
        t.insert("name".into(), self.name.clone().into());
        t.insert("plugin".into(), self.plugin.clone().into());
        t.insert("path".into(), self.path.clone().into());
        t
    }
}

/// A bookmark's name when none is given: the path's last part (`dev` for
/// `C:\Home\dev`, `My server` for `/My server`), else the path itself
/// (`C:\`, `/`).
/// Multi-rename's fields as a settings table (with `name`, for a preset).
fn rename_options_to_table(o: &RenameOptions, name: Option<&str>) -> toml::Table {
    let mut t = toml::Table::new();
    if let Some(n) = name {
        t.insert("name".into(), n.into());
    }
    t.insert("name_template".into(), o.name.clone().into());
    t.insert("ext_template".into(), o.ext.clone().into());
    t.insert("find".into(), o.find.clone().into());
    t.insert("replace".into(), o.replace.clone().into());
    t.insert("regex".into(), o.regex.into());
    t.insert("match_case".into(), o.match_case.into());
    t.insert("ext_too".into(), o.ext_too.into());
    t.insert("case".into(), o.case.key().into());
    t.insert("case_of".into(), o.case_of.key().into());
    t.insert("counter_start".into(), o.counter.start.into());
    t.insert("counter_step".into(), o.counter.step.into());
    t.insert("counter_digits".into(), (o.counter.digits as i64).into());
    t
}

/// Multi-rename's fields from a settings table; missing ones as by default.
fn rename_options_from_table(t: &toml::Table) -> RenameOptions {
    let d = RenameOptions::default();
    let s = |k: &str, d: &str| t.get(k).and_then(toml::Value::as_str).unwrap_or(d).to_owned();
    let b = |k: &str, d: bool| t.get(k).and_then(toml::Value::as_bool).unwrap_or(d);
    let i = |k: &str, d: i64| t.get(k).and_then(toml::Value::as_integer).unwrap_or(d);
    RenameOptions {
        name: s("name_template", &d.name),
        ext: s("ext_template", &d.ext),
        find: s("find", ""),
        replace: s("replace", ""),
        regex: b("regex", false),
        match_case: b("match_case", false),
        ext_too: b("ext_too", false),
        case: Case::from_key(&s("case", "")),
        case_of: CaseOf::from_key(&s("case_of", "")),
        counter: xcmd_core::rename::Counter {
            start: i("counter_start", d.counter.start),
            step: i("counter_step", d.counter.step),
            digits: i("counter_digits", d.counter.digits as i64).clamp(1, 20) as usize,
        },
    }
}

pub fn default_bookmark_name(path: &str) -> String {
    let last = path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("");
    if last.is_empty() || last.ends_with(':') {
        if path.is_empty() { "Drives".to_owned() } else { path.to_owned() }
    } else {
        last.to_owned()
    }
}

/// One open tab: its folder, sort order and column set.
#[derive(Clone, Debug, PartialEq)]
pub struct SavedTab {
    pub path: String,
    pub sort: Sort,
    pub plugin: String,
    /// The named column set it shows (None: the plugin's default set).
    pub column_set: Option<String>,
    /// What its folder is drawn as, where the path doesn't tell (a
    /// database's table): see `PlaceIcon::saved`.
    pub icon: Option<String>,
    /// The places before and after it in the tab's history, the nearest
    /// last.
    pub back: Vec<SavedVisit>,
    pub forward: Vec<SavedVisit>,
}

/// A folder in a saved tab's history, with the item the cursor was on.
#[derive(Clone, Debug, PartialEq)]
pub struct SavedVisit {
    pub plugin: String,
    pub path: String,
    pub select: Option<String>,
}

fn visits_to_setting(visits: &[SavedVisit]) -> toml::Value {
    toml::Value::Array(visits.iter().map(|v| {
        let mut t = toml::Table::new();
        t.insert("path".into(), v.path.clone().into());
        if v.plugin != LOCAL_KEY {
            t.insert("plugin".into(), v.plugin.clone().into());
        }
        if let Some(item) = &v.select {
            t.insert("item".into(), item.clone().into());
        }
        toml::Value::Table(t)
    }).collect())
}

fn parse_visits(value: Option<&toml::Value>) -> Vec<SavedVisit> {
    let entries = value.and_then(toml::Value::as_array).into_iter().flatten().filter_map(toml::Value::as_table);
    entries.filter_map(|t| {
        let text = |key: &str| t.get(key).and_then(toml::Value::as_str);
        Some(SavedVisit {
            plugin: text("plugin").unwrap_or(LOCAL_KEY).to_owned(),
            path: text("path")?.to_owned(),
            select: text("item").map(str::to_owned),
        })
    }).collect()
}

impl SavedTab {
    pub fn new(path: impl Into<String>, sort: Sort) -> Self {
        SavedTab { path: path.into(), sort, plugin: LOCAL_KEY.into(), column_set: None, icon: None, back: Vec::new(), forward: Vec::new() }
    }

    pub fn with_plugin(mut self, plugin: &str) -> Self {
        self.plugin = plugin.to_owned();
        self
    }

    pub fn with_column_set(mut self, set: Option<&str>) -> Self {
        self.column_set = set.map(str::to_owned);
        self
    }

    pub fn with_history(mut self, [back, forward]: [Vec<SavedVisit>; 2]) -> Self {
        (self.back, self.forward) = (back, forward);
        self
    }

    pub fn with_icon(mut self, icon: Option<&str>) -> Self {
        self.icon = icon.map(str::to_owned);
        self
    }
}

/// `size desc`, `name asc`: the column key and the direction.
fn sort_to_setting(sort: &Sort) -> String {
    format!("{} {}", sort.column, if sort.descending { "desc" } else { "asc" })
}

fn parse_sort(value: &str) -> Option<Sort> {
    let mut parts = value.split_whitespace();
    let column = parts.next()?.to_owned();
    let descending = match parts.next() {
        None | Some("asc") => false,
        Some("desc") => true,
        Some(_) => return None,
    };
    parts.next().is_none().then_some(Sort { column, descending })
}

pub const MIN_ZOOM: f32 = 0.5;
pub const MAX_ZOOM: f32 = 4.0;
pub const DEFAULT_SPLIT: f32 = 0.5;
pub const MIN_SPLIT: f32 = 0.05;
pub const MAX_SPLIT: f32 = 0.95;
pub const MAX_TERMINAL_LINES: u16 = 500;

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: ThemeMode::System,
            more_contrast: false,
            dark_theme: ThemeId::Midnight,
            light_theme: ThemeId::Daylight,
            dark_theme_file: None,
            light_theme_file: None,
            file_font_family: String::new(),
            file_font_size: crate::fonts::DEFAULT_FILE_SIZE,
            show_hidden: false,
            show_terminal: true,
            interactive_terminal: false,
            auto_restart_updates: false,
            disabled_plugins: Vec::new(),
            terminal_lines: 1,
            zoom: 1.0,
            window: None,
            maximized: false,
            settings_size: None,
            tabs: [Vec::new(), Vec::new()],
            current_tab: [0, 0],
            active_panel: 0,
            split: DEFAULT_SPLIT,
            columns: BTreeMap::new(),
            editor: String::new(),
            bookmarks: Vec::new(),
            find_names: Vec::new(),
            diff_options: Default::default(),
            multi_rename: None,
            multi_rename_presets: Vec::new(),
            keys: BTreeMap::new(),
        }
    }
}

/// The built-in Local files plugin: its package and its file system.
pub const LOCAL_PACKAGE: &str = "local";
pub const LOCAL_KEY: &str = "local.files";

/// The table of xcmd's settings for each contribution (its columns).
const CONTRIBUTION_TABLE: &str = "contribution";
/// What xcmd keeps for a contribution; earlier versions kept it in the
/// plugin's own `[plugin.<id>]`, with the plugin's data.
const APP_OWNED: [&str; 4] = ["columns", "column_sets", "top_columns", "layout_columns"];

/// The long key of a plugin id of earlier versions (None: already a long
/// key). It is the only place the app names plugins.
pub fn legacy_key(id: &str) -> Option<String> {
    if id.contains('.') || id.is_empty() {
        return None;
    }
    Some(match id {
        "mssql" => "mssql.servers".to_owned(),
        "zip" | "tar" | "gz" | "xz" | "7z" | "rar" => format!("archives.{id}"),
        "bookmarks" => "xcmd.bookmarks".to_owned(),
        "unknown" => "xcmd.unknown".to_owned(),
        other => format!("{other}.{}", xcmd_protocol::manifest::DEFAULT_CONTRIBUTION),
    })
}

/// A disabled plugin of earlier versions: an archive plugin is now one
/// contribution of the archives package, the others whole packages.
fn legacy_disabled(id: &str) -> String {
    match id {
        "zip" | "tar" | "gz" | "xz" | "7z" | "rar" => format!("archives.{id}"),
        other => other.to_owned(),
    }
}

/// Rewrites what earlier versions wrote with short plugin ids: xcmd's
/// members of `[plugin.<id>]` move to `[contribution."<key>"]` (the
/// plugin's own stay), and tabs, bookmarks and `disabled_plugins` (now
/// `disabled`) get long keys. Does nothing to a file already migrated;
/// returns whether it changed anything.
pub fn migrate(table: &mut toml::Table) -> io::Result<bool> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid plugin configuration: expected tables and column strings");
    let mut changed = false;
    let mut moved = Vec::new();
    if let Some(plugin) = table.get_mut("plugin") {
        let plugins = plugin.as_table_mut().ok_or_else(invalid)?;
        for (id, value) in plugins.iter_mut() {
            let config = value.as_table_mut().ok_or_else(invalid)?;
            let members: toml::Table = APP_OWNED.iter()
                .filter_map(|member| config.remove(*member).map(|v| ((*member).to_owned(), v)))
                .collect();
            if !members.is_empty() {
                moved.push((legacy_key(id).unwrap_or_else(|| id.clone()), members));
            }
        }
        if !moved.is_empty() {
            plugins.retain(|_, v| v.as_table().is_none_or(|t| !t.is_empty()));
            if plugins.is_empty() {
                table.remove("plugin");
            }
        }
    }
    if !moved.is_empty() {
        changed = true;
        let contributions = table.entry(CONTRIBUTION_TABLE).or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut().ok_or_else(invalid)?;
        for (key, members) in moved {
            let config = contributions.entry(key).or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut().ok_or_else(invalid)?;
            for (member, value) in members {
                config.entry(member).or_insert(value);
            }
        }
    }
    if let Some(app) = table.get_mut("app").and_then(toml::Value::as_table_mut) {
        for list in ["left_tabs", "right_tabs", "bookmarks"] {
            let Some(items) = app.get_mut(list).and_then(toml::Value::as_array_mut) else { continue };
            for item in items.iter_mut().filter_map(toml::Value::as_table_mut) {
                let new = item.get("plugin").and_then(toml::Value::as_str).and_then(legacy_key);
                if let Some(new) = new {
                    item.insert("plugin".into(), new.into());
                    changed = true;
                }
            }
        }
        if let Some(old) = app.remove("disabled_plugins") {
            let keys: Vec<toml::Value> = old.as_array().unwrap_or(&Vec::new()).iter()
                .filter_map(toml::Value::as_str).map(|id| legacy_disabled(id).into()).collect();
            if !keys.is_empty() && !app.contains_key("disabled") {
                app.insert("disabled".into(), toml::Value::Array(keys));
            }
            changed = true;
        }
    }
    Ok(changed)
}

impl Settings {
    pub fn load() -> Settings {
        let Some(path) = config_file() else {
            eprintln!("xcmd: cannot load settings: configuration directory unavailable");
            return Settings::default();
        };
        // Short plugin ids of older versions become long keys in the file
        // too, before any plugin starts (and reads it).
        if let Ok(mut table) = xcmd_core::config::load_from(&path) {
            if migrate(&mut table).unwrap_or(false) {
                if let Err(e) = xcmd_core::config::update_at(&path, |table| migrate(table).map(|_| ())) {
                    eprintln!("xcmd: cannot update settings in {}: {e}", path.display());
                }
            }
        }
        match Self::load_at(&path) {
            Ok(settings) => settings,
            Err(e) => {
                eprintln!("xcmd: cannot load settings from {}: {e}", path.display());
                Settings::default()
            }
        }
    }

    pub fn save(&self) {
        let Some(path) = config_file() else {
            eprintln!("xcmd: cannot save settings: configuration directory unavailable");
            return;
        };
        if let Err(e) = self.save_at(&path) {
            eprintln!("xcmd: cannot save settings to {}: {e}", path.display());
        }
    }

    fn load_at(path: &Path) -> io::Result<Settings> {
        let mut table = xcmd_core::config::load_from(path)?;
        migrate(&mut table)?;
        Self::from_config(&table)
    }

    fn save_at(&self, path: &Path) -> io::Result<()> {
        xcmd_core::config::update_at(path, |table| {
            migrate(table)?;
            self.update_columns(table)?;
            let mut app = self.to_table();
            // The user's own commands are written by hand (see
            // `own_commands`): they stay as they are in the file.
            if let Some(commands) = table.get("app").and_then(|app| app.get("commands")) {
                app.insert("commands".into(), commands.clone());
            }
            table.insert("app".into(), toml::Value::Table(app));
            Ok(())
        })
    }

    fn from_config(table: &toml::Table) -> io::Result<Settings> {
        let mut settings = table.get("app").and_then(toml::Value::as_table).map(Self::from_table).unwrap_or_default();
        settings.columns = Self::read_columns(table)?;
        Ok(settings)
    }

    /// `[contribution."<key>"]`: `columns`, the default set, `column_sets`, the
    /// named ones (name = columns), `top_columns`, those of its top level,
    /// and `layout_columns`, those of its layouts (key = columns).
    fn read_columns(table: &toml::Table) -> io::Result<BTreeMap<String, ColumnSets>> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid plugin configuration: expected tables and column strings");
        let mut columns = BTreeMap::new();
        let Some(plugin) = table.get(CONTRIBUTION_TABLE) else { return Ok(columns) };
        for (id, value) in plugin.as_table().ok_or_else(invalid)? {
            let config = value.as_table().ok_or_else(invalid)?;
            let mut sets = ColumnSets::default();
            if let Some(value) = config.get("columns") {
                sets.default = ColumnPrefs::parse(value.as_str().ok_or_else(invalid)?);
            }
            if let Some(value) = config.get("top_columns") {
                sets.layouts.insert(xcmd_protocol::TOP_LAYOUT.to_owned(), ColumnPrefs::parse(value.as_str().ok_or_else(invalid)?));
            }
            if let Some(value) = config.get("layout_columns") {
                for (key, value) in value.as_table().ok_or_else(invalid)? {
                    // The top level's are `top_columns`.
                    if !key.is_empty() {
                        sets.layouts.insert(key.clone(), ColumnPrefs::parse(value.as_str().ok_or_else(invalid)?));
                    }
                }
            }
            if let Some(value) = config.get("column_sets") {
                for (name, value) in value.as_table().ok_or_else(invalid)? {
                    // A name that can't be one (edited by hand) is left out.
                    sets.insert_named(name, ColumnPrefs::parse(value.as_str().ok_or_else(invalid)?));
                }
            }
            if !id.is_empty() && !sets.is_empty() { columns.insert(id.clone(), sets); }
        }
        Ok(columns)
    }

    fn update_columns(&self, table: &mut toml::Table) -> io::Result<()> {
        // Validate before editing, so malformed plugin configuration is never replaced.
        Self::read_columns(table)?;
        let has_columns = self.columns.iter().any(|(id, sets)| !id.is_empty() && !sets.is_empty());
        if !has_columns && !table.contains_key(CONTRIBUTION_TABLE) { return Ok(()); }
        let plugins = table.entry(CONTRIBUTION_TABLE).or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut().expect("validated plugin table");
        for (_, value) in plugins.iter_mut() {
            let config = value.as_table_mut().expect("validated plugin configuration");
            for member in APP_OWNED {
                config.remove(member);
            }
        }
        for (id, sets) in self.columns.iter().filter(|(id, sets)| !id.is_empty() && !sets.is_empty()) {
            let config = plugins.entry(id.clone()).or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut().expect("validated plugin configuration");
            if !sets.default.is_empty() {
                config.insert("columns".into(), sets.default.to_setting().into());
            }
            let layouts = sets.layouts.iter().filter(|(_, prefs)| !prefs.is_empty());
            let mut others = toml::Table::new();
            for (key, prefs) in layouts {
                if key == xcmd_protocol::TOP_LAYOUT {
                    config.insert("top_columns".into(), prefs.to_setting().into());
                } else {
                    others.insert(key.clone(), prefs.to_setting().into());
                }
            }
            if !others.is_empty() {
                config.insert("layout_columns".into(), toml::Value::Table(others));
            }
            let named: toml::Table = sets.named().map(|(name, prefs)| (name.to_owned(), prefs.to_setting().into())).collect();
            if !named.is_empty() {
                config.insert("column_sets".into(), toml::Value::Table(named));
            }
        }
        plugins.retain(|_, v| v.as_table().is_none_or(|t| !t.is_empty()));
        if plugins.is_empty() {
            table.remove(CONTRIBUTION_TABLE);
        }
        Ok(())
    }

    fn from_table(app: &toml::Table) -> Settings {
        let mut s = Settings::default();
        let string = |key: &str| app.get(key).and_then(toml::Value::as_str);
        if let Some(theme) = string("theme").and_then(ThemeMode::parse) { s.theme = theme; }
        if let Some(v) = app.get("more_contrast").and_then(toml::Value::as_bool) { s.more_contrast = v; }
        if let Some(id) = string("dark_theme").and_then(ThemeId::parse).filter(|id| id.is_dark()) { s.dark_theme = id; }
        if let Some(id) = string("light_theme").and_then(ThemeId::parse).filter(|id| !id.is_dark()) { s.light_theme = id; }
        s.dark_theme_file = string("dark_theme_file").filter(|s| !s.is_empty()).map(PathBuf::from);
        s.light_theme_file = string("light_theme_file").filter(|s| !s.is_empty()).map(PathBuf::from);
        if let Some(v) = string("file_font_family") { s.file_font_family = v.to_owned(); }
        if let Some(v) = app.get("show_hidden").and_then(toml::Value::as_bool) { s.show_hidden = v; }
        let flag = |key: &str| app.get(key).and_then(toml::Value::as_bool);
        if let Some(v) = flag("diff_ignore_line_ends") { s.diff_options.ignore_line_ends = v; }
        if let Some(v) = flag("diff_ignore_whitespace") { s.diff_options.ignore_whitespace = v; }
        if let Some(v) = flag("diff_ignore_case") { s.diff_options.ignore_case = v; }
        if let Some(v) = app.get("show_terminal").and_then(toml::Value::as_bool) { s.show_terminal = v; }
        if let Some(v) = app.get("interactive_terminal").and_then(toml::Value::as_bool) { s.interactive_terminal = v; }
        if let Some(v) = app.get("auto_restart_updates").and_then(toml::Value::as_bool) { s.auto_restart_updates = v; }
        if let Some(v) = app.get("terminal_lines").and_then(toml::Value::as_integer) {
            s.terminal_lines = v.clamp(1, MAX_TERMINAL_LINES as i64) as u16;
        }
        if let Some(v) = app.get("maximized").and_then(toml::Value::as_bool) { s.maximized = v; }
        if let Some([w, h]) = app.get("settings_window").and_then(toml::Value::as_array).and_then(|a| {
            let n: Vec<f32> = a.iter().filter_map(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64))).map(|v| v as f32).collect();
            <[f32; 2]>::try_from(n).ok()
        }) {
            if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 { s.settings_size = Some([w, h]); }
        }
        if let Some(v) = string("editor") { s.editor = v.to_owned(); }
        if let Some(values) = app.get("bookmarks").and_then(toml::Value::as_array) {
            s.bookmarks = values.iter().filter_map(toml::Value::as_table).filter_map(Bookmark::from_table).collect();
        }
        if let Some(values) = app.get("disabled").and_then(toml::Value::as_array) {
            s.disabled_plugins = values.iter().filter_map(toml::Value::as_str)
                .filter(|k| *k != LOCAL_PACKAGE && *k != LOCAL_KEY).map(str::to_owned).collect();
        }
        // A command's keys: a list, or one key as a string.
        if let Some(keys) = app.get("keys").and_then(toml::Value::as_table) {
            s.keys = keys
                .iter()
                .filter_map(|(name, v)| {
                    let keys = match v {
                        toml::Value::String(k) => vec![k.clone()],
                        toml::Value::Array(a) => a.iter().filter_map(toml::Value::as_str).map(str::to_owned).collect(),
                        _ => return None,
                    };
                    Some((name.clone(), keys))
                })
                .collect();
        }
        if let Some(values) = app.get("find_names").and_then(toml::Value::as_array) {
            s.find_names = values.iter().filter_map(toml::Value::as_str).filter(|n| !n.is_empty()).map(str::to_owned).collect();
            s.find_names.truncate(crate::find_dlg::HISTORY);
        }
        s.multi_rename = app.get("multi_rename").and_then(toml::Value::as_table).map(rename_options_from_table);
        if let Some(values) = app.get("multi_rename_presets").and_then(toml::Value::as_array) {
            s.multi_rename_presets = values
                .iter()
                .filter_map(toml::Value::as_table)
                .filter_map(|t| Some((t.get("name")?.as_str().filter(|n| !n.is_empty())?.to_owned(), rename_options_from_table(t))))
                .collect();
        }
        s.window = string("window").and_then(WindowGeometry::parse);
        let number = |key: &str| app.get(key).and_then(|v| v.as_float().or_else(|| v.as_integer().map(|n| n as f64)));
        if let Some(v) = number("file_font_size").filter(|v| v.is_finite()) {
            s.file_font_size = v.clamp(crate::fonts::MIN_FILE_SIZE as f64, crate::fonts::MAX_FILE_SIZE as f64) as f32;
        }
        if let Some(v) = number("zoom").filter(|v| v.is_finite()) { s.zoom = v.clamp(MIN_ZOOM as f64, MAX_ZOOM as f64) as f32; }
        if let Some(v) = number("split").filter(|v| v.is_finite()) { s.split = v.clamp(MIN_SPLIT as f64, MAX_SPLIT as f64) as f32; }
        s.active_panel = usize::from(string("active_panel") == Some("right"));
        for (side, name) in [(0, "left"), (1, "right")] {
            let index = format!("{name}_current_tab");
            if let Some(v) = app.get(&index).and_then(toml::Value::as_integer).and_then(|n| usize::try_from(n).ok()) {
                s.current_tab[side] = v;
            }
            let tabs = format!("{name}_tabs");
            if let Some(values) = app.get(&tabs).and_then(toml::Value::as_array) {
                for tab in values.iter().filter_map(toml::Value::as_table) {
                    let Some(path) = tab.get("path").and_then(toml::Value::as_str) else { continue };
                    let sort = tab.get("sort").and_then(toml::Value::as_str).and_then(parse_sort).unwrap_or_default();
                    let plugin = tab.get("plugin").and_then(toml::Value::as_str).unwrap_or(LOCAL_KEY);
                    let set = tab.get("column_set").and_then(toml::Value::as_str).filter(|n| !n.is_empty());
                    s.tabs[side].push(SavedTab::new(path, sort).with_plugin(plugin).with_column_set(set).with_icon(tab.get("icon").and_then(toml::Value::as_str))
                        .with_history([parse_visits(tab.get("back")), parse_visits(tab.get("forward"))]));
                }
            }
        }
        s
    }

    fn to_table(&self) -> toml::Table {
        let mut app = toml::Table::new();
        app.insert("theme".into(), self.theme.as_str().into());
        app.insert("more_contrast".into(), self.more_contrast.into());
        app.insert("dark_theme".into(), self.dark_theme.as_str().into());
        app.insert("light_theme".into(), self.light_theme.as_str().into());
        if let Some(path) = &self.dark_theme_file { app.insert("dark_theme_file".into(), path.to_string_lossy().into_owned().into()); }
        if let Some(path) = &self.light_theme_file { app.insert("light_theme_file".into(), path.to_string_lossy().into_owned().into()); }
        app.insert("file_font_family".into(), self.file_font_family.clone().into());
        app.insert("file_font_size".into(), (self.file_font_size as f64).into());
        app.insert("show_hidden".into(), self.show_hidden.into());
        app.insert("diff_ignore_line_ends".into(), self.diff_options.ignore_line_ends.into());
        app.insert("diff_ignore_whitespace".into(), self.diff_options.ignore_whitespace.into());
        app.insert("diff_ignore_case".into(), self.diff_options.ignore_case.into());
        app.insert("show_terminal".into(), self.show_terminal.into());
        app.insert("interactive_terminal".into(), self.interactive_terminal.into());
        app.insert("auto_restart_updates".into(), self.auto_restart_updates.into());
        app.insert("terminal_lines".into(), i64::from(self.terminal_lines).into());
        app.insert("zoom".into(), (self.zoom as f64).into());
        if let Some(window) = self.window { app.insert("window".into(), window.to_setting().into()); }
        app.insert("maximized".into(), self.maximized.into());
        if let Some([w, h]) = self.settings_size {
            app.insert("settings_window".into(), toml::Value::Array(vec![f64::from(w.round()).into(), f64::from(h.round()).into()]));
        }
        app.insert("editor".into(), self.editor.clone().into());
        if !self.bookmarks.is_empty() {
            let bookmarks = self.bookmarks.iter().map(|b| toml::Value::Table(b.to_table())).collect();
            app.insert("bookmarks".into(), toml::Value::Array(bookmarks));
        }
        if self.disabled_plugins.is_empty() {
            app.remove("disabled");
        } else {
            let keys = self.disabled_plugins.iter().map(|k| toml::Value::from(k.as_str())).collect();
            app.insert("disabled".into(), toml::Value::Array(keys));
        }
        if !self.keys.is_empty() {
            let keys: toml::Table = self
                .keys
                .iter()
                .map(|(name, keys)| (name.clone(), toml::Value::Array(keys.iter().map(|k| k.as_str().into()).collect())))
                .collect();
            app.insert("keys".into(), toml::Value::Table(keys));
        }
        if !self.find_names.is_empty() {
            let names = self.find_names.iter().map(|n| toml::Value::from(n.as_str())).collect();
            app.insert("find_names".into(), toml::Value::Array(names));
        }
        if let Some(o) = &self.multi_rename {
            app.insert("multi_rename".into(), toml::Value::Table(rename_options_to_table(o, None)));
        }
        if !self.multi_rename_presets.is_empty() {
            let presets = self.multi_rename_presets.iter().map(|(n, o)| toml::Value::Table(rename_options_to_table(o, Some(n)))).collect();
            app.insert("multi_rename_presets".into(), toml::Value::Array(presets));
        }
        app.insert("active_panel".into(), (if self.active_panel == 1 { "right" } else { "left" }).into());
        app.insert("split".into(), (self.split as f64).into());
        for (side, name) in [(0, "left"), (1, "right")] {
            let tabs = self.tabs[side].iter().map(|tab| {
                let mut t = toml::Table::new();
                t.insert("path".into(), tab.path.clone().into());
                t.insert("plugin".into(), tab.plugin.clone().into());
                t.insert("sort".into(), sort_to_setting(&tab.sort).into());
                if let Some(set) = &tab.column_set {
                    t.insert("column_set".into(), set.clone().into());
                }
                if let Some(icon) = &tab.icon {
                    t.insert("icon".into(), icon.clone().into());
                }
                for (key, visits) in [("back", &tab.back), ("forward", &tab.forward)] {
                    if !visits.is_empty() {
                        t.insert(key.into(), visits_to_setting(visits));
                    }
                }
                toml::Value::Table(t)
            }).collect();
            app.insert(format!("{name}_tabs"), toml::Value::Array(tabs));
            app.insert(format!("{name}_current_tab"), i64::try_from(self.current_tab[side]).unwrap_or(i64::MAX).into());
        }
        app
    }
}

/// Where the settings are stored (shown in the settings popup).
pub fn config_file() -> Option<PathBuf> {
    xcmd_core::config::config_file()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_tabs_history_round_trips_and_tolerates_hand_edits() {
        use super::*;
        let visit = |plugin: &str, path: &str, select: Option<&str>| SavedVisit { plugin: plugin.into(), path: path.into(), select: select.map(str::to_owned) };
        let mut s = Settings::default();
        s.tabs[0].push(SavedTab::new("C:\\", Sort::default()).with_history([
            vec![visit(LOCAL_KEY, "C:\\a", Some("b.txt")), visit("sftp", "/srv/www", None)],
            vec![visit(LOCAL_KEY, "", None)],
        ]));
        let saved = s.to_table();
        let tab = &saved["left_tabs"][0];
        assert!(tab["back"][0].get("plugin").is_none() && tab["back"][1].get("item").is_none(), "only what is needed");
        let text = toml::to_string(&toml::Table::from_iter([("app".to_owned(), toml::Value::Table(saved))])).unwrap();
        assert_eq!(Settings::from_config(&toml::from_str(&text).unwrap()).unwrap().tabs, s.tabs);
        let edited = "[[app.left_tabs]]\npath = '/a'\nback = [1, { plugin = 'x' }, { path = '/b', item = 3 }]\nforward = 'no'\n";
        let tab = &Settings::from_config(&toml::from_str(edited).unwrap()).unwrap().tabs[0][0];
        assert_eq!((&tab.back[..], tab.forward.len()), (&[visit(LOCAL_KEY, "/b", None)][..], 0));
    }

    #[test]
    fn saving_keeps_own_commands_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.toml");
        std::fs::write(&file, "[[app.commands]]\nname = 'A'\nrun = 'a %f'\nnew = 1\n[[app.commands]]\nname = 'broken'\n").unwrap();
        let commands = || xcmd_core::config::load_from(&file).unwrap()["app"]["commands"].clone();
        let before = commands();
        super::Settings::default().save_at(&file).unwrap();
        assert_eq!(commands(), before);
    }

    #[test]
    fn bookmarks_round_trip_and_tolerate_hand_edits() {
        use super::*;
        let s = Settings {
            bookmarks: vec![
                Bookmark { name: "Projects".into(), plugin: "local.files".into(), path: r"C:\Home\dev".into() },
                Bookmark { name: "Web root".into(), plugin: "sftp.files".into(), path: "/My server/var/www".into() },
            ],
            ..Settings::default()
        };
        let mut table = toml::Table::new();
        table.insert("app".into(), s.to_table().into());
        assert_eq!(Settings::from_config(&table).unwrap().bookmarks, s.bookmarks, "kept in order");
        // None: the key is left out.
        assert!(!Settings::default().to_table().contains_key("bookmarks"));
        let edited: toml::Table = toml::from_str(
            "[[app.bookmarks]]\npath = '/srv'\n\
             [[app.bookmarks]]\nname = 'no path'\n\
             [[app.bookmarks]]\nname = '  '\nplugin = 'ftp.files'\npath = '/Box/files/'\n",
        )
        .unwrap();
        assert_eq!(
            Settings::from_config(&edited).unwrap().bookmarks,
            [
                Bookmark { name: "srv".into(), plugin: "local.files".into(), path: "/srv".into() },
                // An unknown plugin is kept (shown as unavailable).
                Bookmark { name: "files".into(), plugin: "ftp.files".into(), path: "/Box/files/".into() },
            ]
        );
    }

    #[test]
    fn diff_options_round_trip() {
        let s = Settings {
            diff_options: xcmd_core::view::diff::Options { ignore_line_ends: false, ignore_whitespace: true, ignore_case: true },
            ..Settings::default()
        };
        let mut table = toml::Table::new();
        table.insert("app".into(), s.to_table().into());
        assert_eq!(Settings::from_config(&table).unwrap().diff_options, s.diff_options);
    }

    #[test]
    fn find_names_round_trip() {
        let s = Settings { find_names: vec!["*.rs | target/".into(), "report".into()], ..Settings::default() };
        let mut table = toml::Table::new();
        table.insert("app".into(), s.to_table().into());
        assert_eq!(Settings::from_config(&table).unwrap().find_names, s.find_names);
        assert!(!Settings::default().to_table().contains_key("find_names"));
    }

    #[test]
    fn multi_rename_round_trip() {
        let o = RenameOptions {
            name: "[N]_[C:3]".into(),
            find: "IMG_".into(),
            regex: true,
            case: Case::Title,
            case_of: CaseOf::Both,
            counter: xcmd_core::rename::Counter { start: 10, step: -1, digits: 4 },
            ..RenameOptions::default()
        };
        let s = Settings { multi_rename: Some(o.clone()), multi_rename_presets: vec![("Photos".into(), o), ("Plain".into(), RenameOptions::default())], ..Settings::default() };
        let mut table = toml::Table::new();
        table.insert("app".into(), s.to_table().into());
        let back = Settings::from_config(&table).unwrap();
        assert_eq!((back.multi_rename, back.multi_rename_presets), (s.multi_rename, s.multi_rename_presets));
        assert!(!Settings::default().to_table().contains_key("multi_rename"));
    }

    #[test]
    fn default_bookmark_names() {
        use super::default_bookmark_name as name;
        assert_eq!(name(r"C:\Home\dev"), "dev");
        assert_eq!(name(r"C:\"), r"C:\");
        assert_eq!(name("/"), "/");
        assert_eq!(name("/My server"), "My server");
        assert_eq!(name("/home/me/"), "me");
        assert_eq!(name(""), "Drives");
    }

    use super::*;

    #[test]
    fn file_list_font_preferences_persist_and_tolerate_old_or_invalid_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let settings = Settings { file_font_family: "Example Font".into(), file_font_size: 22.5, ..Settings::default() };
        settings.save_at(&path).unwrap();
        assert_eq!(Settings::load_at(&path).unwrap(), settings);
        for (value, expected) in [
            ("24", 24.0), ("17.5", 17.5), ("-1", crate::fonts::MIN_FILE_SIZE),
            ("999", crate::fonts::MAX_FILE_SIZE), ("nan", crate::fonts::DEFAULT_FILE_SIZE),
            ("inf", crate::fonts::DEFAULT_FILE_SIZE), ("'invalid'", crate::fonts::DEFAULT_FILE_SIZE),
        ] {
            let table = toml::from_str(&format!("[app]\nfile_font_size = {value}")).unwrap();
            let loaded = Settings::from_config(&table).unwrap();
            assert_eq!(loaded.file_font_size, expected);
            assert!(loaded.file_font_family.is_empty());
        }
        assert_eq!(Settings::from_config(&toml::Table::new()).unwrap(), Settings::default());
    }

    #[test]
    fn theme_preferences_persist_and_validate_light_dark_classification() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let settings = Settings {
            theme: ThemeMode::System,
            dark_theme: ThemeId::Forest,
            light_theme: ThemeId::Sand,
            dark_theme_file: Some(dir.path().join("ocean.toml")),
            light_theme_file: Some(dir.path().join("paper.toml")),
            ..Settings::default()
        };
        settings.save_at(&path).unwrap();
        assert_eq!(Settings::load_at(&path).unwrap(), settings);
        for invalid in [
            "dark_theme = 'mint'\nlight_theme = 'graphite'",
            "dark_theme = 'missing'\nlight_theme = 'missing'",
            "",
        ] {
            let table: toml::Table = toml::from_str(&format!("[app]\ntheme = 'dark'\n{invalid}")).unwrap();
            let loaded = Settings::from_config(&table).unwrap();
            assert_eq!(loaded.theme, ThemeMode::Dark);
            assert_eq!(loaded.dark_theme, ThemeId::Midnight);
            assert_eq!(loaded.light_theme, ThemeId::Daylight);
        }
    }

    #[test]
    fn automatic_update_restart_is_opt_in_and_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let mut settings = Settings::load_at(&path).unwrap();
        assert!(!settings.auto_restart_updates);
        settings.auto_restart_updates = true;
        settings.save_at(&path).unwrap();
        assert!(Settings::load_at(&path).unwrap().auto_restart_updates);
        settings.auto_restart_updates = false;
        settings.save_at(&path).unwrap();
        assert!(!Settings::load_at(&path).unwrap().auto_restart_updates);
    }

    #[test]
    fn keys_are_lists_or_one_key() {
        let app: toml::Table = r#"
            [keys]
            edit = ["F4", "Ctrl+E"]
            view = "Ctrl+Shift+V"
            refresh = []
            copy = 5
        "#
        .parse()
        .unwrap();
        let s = Settings::from_table(&app);
        let expected: BTreeMap<String, Vec<String>> = [
            ("edit".to_owned(), vec!["F4".to_owned(), "Ctrl+E".to_owned()]),
            ("refresh".to_owned(), Vec::new()),
            ("view".to_owned(), vec!["Ctrl+Shift+V".to_owned()]),
        ]
        .into();
        assert_eq!(s.keys, expected, "a value that isn't a key or a list is left out");
        assert!(!Settings::default().to_table().contains_key("keys"), "nothing written without keys of the user's");
    }

    #[test]
    fn roundtrip_and_tolerance() {
        let window = WindowGeometry::parse("10,20,1216,799,1200,760,1.5");
        assert!(window.is_some());
        let s = Settings {
            theme: ThemeMode::Light,
            more_contrast: true,
            dark_theme: ThemeId::Midnight,
            light_theme: ThemeId::Daylight,
            dark_theme_file: None,
            light_theme_file: None,
            file_font_family: String::new(),
            file_font_size: crate::fonts::DEFAULT_FILE_SIZE,
            show_hidden: true,
            show_terminal: false,
            interactive_terminal: true,
            auto_restart_updates: false,
            // Tested below.
            disabled_plugins: Vec::new(),
            terminal_lines: 6,
            zoom: 1.25,
            window,
            maximized: true,
            settings_size: None,
            tabs: [
                vec![
                    SavedTab::new("C:\\Users\\me", Sort { column: "size".into(), descending: true }),
                    SavedTab::new("D:\\", Sort::default()),
                ],
                vec![SavedTab::new("/home/me/my files", Sort { column: "modified".into(), descending: false })],
            ],
            current_tab: [1, 0],
            active_panel: 1,
            split: 0.3125,
            columns: [
                ("local.files".to_owned(), ColumnSets::with_default(ColumnPrefs::parse("name ext size:84 modified:140 -version"))),
                ("s3.files".to_owned(), ColumnSets::with_default(ColumnPrefs::parse("size name -ext modified"))),
            ]
            .into(),
            editor: r#""C:\Program Files\Notepad++\notepad++.exe" -multiInst %f"#.into(),
            // Their own tests.
            bookmarks: Vec::new(),
            find_names: Vec::new(),
            diff_options: Default::default(),
            multi_rename: None,
            multi_rename_presets: Vec::new(),
            // Kept as written, a name this version doesn't know too.
            keys: [
                ("edit".to_owned(), vec!["F4".to_owned(), "Ctrl+E".to_owned()]),
                ("refresh".to_owned(), Vec::new()),
                ("not-yet-a-command".to_owned(), vec!["Ctrl+J".to_owned()]),
            ]
            .into(),
        };
        let mut table = toml::Table::new();
        table.insert("app".into(), s.to_table().into());
        s.update_columns(&mut table).unwrap();
        assert_eq!(Settings::from_config(&table).unwrap(), s);
        assert!(!table["app"].as_table().unwrap().contains_key("columns"));
        assert!(!table["app"].as_table().unwrap().contains_key("disabled"), "none off: not written");
        // Disabled plugins: kept by key; Local files can't be one.
        let off = Settings { disabled_plugins: vec!["archives.rar".into(), "sftp".into()], ..s.clone() };
        let mut table = toml::Table::new();
        table.insert("app".into(), off.to_table().into());
        assert_eq!(Settings::from_config(&table).unwrap().disabled_plugins, ["archives.rar", "sftp"]);
        table["app"].as_table_mut().unwrap().insert("disabled".into(), toml::Value::Array(vec!["local".into(), "local.files".into()]));
        assert!(Settings::from_config(&table).unwrap().disabled_plugins.is_empty());
        // Wrong types, unknown keys and out-of-range values fall back or clamp.
        let app = |text: &str| Settings::from_config(&toml::from_str::<toml::Table>(&format!("[app]\n{text}")).unwrap()).unwrap();
        assert_eq!(
            app("theme = 'dark'\nshow_hidden = 'no'\nfuture_key = 1\nzoom = 99"),
            Settings { theme: ThemeMode::Dark, zoom: MAX_ZOOM, ..Settings::default() }
        );
        assert_eq!(app("window = '1,2,nonsense'").window, None);
        assert_eq!(app("zoom = nan").zoom, 1.0);
        assert_eq!(app("split = 2").split, MAX_SPLIT);
        assert_eq!(app("split = inf").split, DEFAULT_SPLIT);
        assert_eq!(app("terminal_lines = 0").terminal_lines, 1);
        assert_eq!(app("terminal_lines = 99999").terminal_lines, MAX_TERMINAL_LINES);
        assert_eq!(app("terminal_lines = 'many'").terminal_lines, Settings::default().terminal_lines);
        assert!(!app("").interactive_terminal);
        assert!(app("interactive_terminal = true").interactive_terminal);
        assert!(!app("interactive_terminal = 'yes'").interactive_terminal);
        assert_eq!(app("theme = 'purple'"), Settings::default());
    }

    #[test]
    fn tabs_tolerate_missing_or_malformed_fields() {
        let table: toml::Table = toml::from_str(
            "[app]\nleft_tabs = [{ sort = 'ext desc' }, { path = '/a', sort = 'size sideways' }, { path = '/b', sort = 'version' }]\n\
             right_tabs = [{ path = '/c', plugin = 's3', sort = 'size desc' }, 'nonsense']\n",
        ).unwrap();
        let s = Settings::from_config(&table).unwrap();
        let sort = |c: &str, d: bool| Sort { column: c.into(), descending: d };
        // No path: no tab. Malformed sort: default; direction left out: ascending. No plugin: Local files.
        assert_eq!(s.tabs[0], [SavedTab::new("/a", Sort::default()), SavedTab::new("/b", sort("version", false))]);
        assert_eq!(s.tabs[0][0].plugin, "local.files");
        assert_eq!(s.tabs[1], [SavedTab::new("/c", sort("size", true)).with_plugin("s3")]);
    }

    #[test]
    fn invalid_toml_is_not_overwritten_and_clamps_are_applied() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("settings.toml");
        let malformed = "[plugin.sftp]\npassword = 'secret";
        std::fs::write(&path, malformed).unwrap();
        assert!(!Settings::load_at(&path).unwrap_err().to_string().contains("secret"));
        assert!(Settings::default().save_at(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), malformed);
        std::fs::write(&path, "[app]\nzoom = 99\nsplit = -2.0\n").unwrap();
        let settings = Settings::load_at(&path).unwrap();
        assert_eq!(settings.zoom, MAX_ZOOM);
        assert_eq!(settings.split, MIN_SPLIT);
    }

    #[test]
    fn plugin_configuration_alone_loads_default_settings_and_is_left_alone() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("settings.toml");
        let existing = "[plugin.sftp]\nhost = 'example'\n";
        std::fs::write(&path, existing).unwrap();
        assert_eq!(Settings::load_at(&path).unwrap(), Settings::default());
        assert_eq!(std::fs::read_to_string(path).unwrap(), existing);
    }

    #[test]
    fn top_level_columns_are_saved_apart() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("settings.toml");
        let mut settings = Settings::default();
        let mut sets = ColumnSets::with_default(ColumnPrefs::parse("name -ext"));
        sets.layouts.insert(String::new(), ColumnPrefs::parse("name -address server_key"));
        sets.layouts.insert("tables".into(), ColumnPrefs::parse("rows name"));
        settings.columns.insert("sftp.files".into(), sets);
        settings.save_at(&path).unwrap();
        let saved = xcmd_core::config::load_from(&path).unwrap();
        assert_eq!(saved["contribution"]["sftp.files"]["columns"].as_str(), Some("name -ext"));
        assert_eq!(saved["contribution"]["sftp.files"]["top_columns"].as_str(), Some("name -address server_key"));
        assert_eq!(saved["contribution"]["sftp.files"]["layout_columns"]["tables"].as_str(), Some("rows name"));
        let loaded = Settings::load_at(&path).unwrap();
        assert_eq!(loaded.columns["sftp.files"].layouts[""], ColumnPrefs::parse("name -address server_key"));
        assert_eq!(loaded.columns["sftp.files"].layouts["tables"], ColumnPrefs::parse("rows name"));
        // Only the top level's set: still saved.
        let mut settings = Settings::default();
        let mut sets = ColumnSets::default();
        sets.layouts.insert(String::new(), ColumnPrefs::parse("free name"));
        settings.columns.insert("local.files".into(), sets);
        settings.save_at(&path).unwrap();
        let loaded = Settings::load_at(&path).unwrap();
        assert_eq!(loaded.columns["local.files"].layouts[""], ColumnPrefs::parse("free name"));
        assert!(!loaded.columns["local.files"].layouts.contains_key("tables"));
    }

    #[test]
    fn clearing_columns_preserves_other_plugin_configuration() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("settings.toml");
        let original = "[plugin.local]\ncolumns = 'name size:84'\ncustom = 'keep'\n\
            [plugin.sftp]\ncolumns = 'name -ext'\n[plugin.sftp.connections.server]\nhost = 'example'\n";
        std::fs::write(&path, original).unwrap();
        let mut settings = Settings::load_at(&path).unwrap();
        assert_eq!(settings.columns["local.files"].default, ColumnPrefs::parse("name size:84"));
        assert_eq!(settings.columns["sftp.files"].default, ColumnPrefs::parse("name -ext"));
        settings.columns.remove("local.files");
        settings.columns.insert("sftp.files".into(), ColumnSets::with_default(ColumnPrefs::parse("size name")));
        settings.save_at(&path).unwrap();
        let saved = xcmd_core::config::load_from(&path).unwrap();
        assert_eq!(saved["plugin"]["local"]["custom"].as_str(), Some("keep"));
        assert!(!saved["plugin"]["local"].as_table().unwrap().contains_key("columns"));
        assert!(!saved["plugin"]["sftp"].as_table().unwrap().contains_key("columns"));
        assert_eq!(saved["contribution"]["sftp.files"]["columns"].as_str(), Some("size name"));
        assert_eq!(saved["plugin"]["sftp"]["connections"]["server"]["host"].as_str(), Some("example"));
        settings.columns.clear();
        settings.save_at(&path).unwrap();
        let cleared = xcmd_core::config::load_from(&path).unwrap();
        assert!(!cleared.contains_key("contribution"));
        assert_eq!(cleared["plugin"]["sftp"]["connections"]["server"]["host"].as_str(), Some("example"));
    }

    #[test]
    fn malformed_plugin_tables_are_not_overwritten() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("settings.toml");
        for invalid in [
            "plugin = 'secret'\n",
            "[plugin]\nsftp = 'secret'\n",
            "[plugin.sftp]\ncolumns = ['secret']\n",
            "[plugin.sftp]\ncolumn_sets = 'secret'\n",
            "[plugin.sftp.column_sets]\ncompact = ['secret']\n",
        ] {
            std::fs::write(&path, invalid).unwrap();
            let err = Settings::load_at(&path).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(!err.to_string().contains("secret"));
            assert_eq!(Settings::default().save_at(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid);
        }
    }

    #[test]
    fn named_column_sets_and_each_tabs_set() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("settings.toml");
        let original = "[plugin.local]\ncolumns = 'name size'\ncustom = 'keep'\n\
            [plugin.local.column_sets]\ncompact = 'name -ext'\nplain = ''\nDEFAULT = 'size'\n\
            [plugin.s3.column_sets]\nwide = 'name modified:200'\n\
            [[app.left_tabs]]\npath = '/a'\nplugin = 'local'\ncolumn_set = 'compact'\n\
            [[app.left_tabs]]\npath = '/b'\ncolumn_set = ''\n";
        std::fs::write(&path, original).unwrap();
        let mut settings = Settings::load_at(&path).unwrap();
        let local = &settings.columns["local.files"];
        assert_eq!(local.default, ColumnPrefs::parse("name size"));
        // A set with the plugin's own columns is kept; a name that can't be one isn't.
        assert_eq!(local.names(), ["compact", "plain"]);
        assert_eq!(local.prefs(Some("compact")), &ColumnPrefs::parse("name -ext"));
        assert!(settings.columns["s3.files"].default.is_empty());
        assert_eq!(settings.columns["s3.files"].names(), ["wide"]);
        assert_eq!(settings.tabs[0][0].column_set.as_deref(), Some("compact"));
        assert_eq!(settings.tabs[0][1].column_set, None, "an empty name is the default set");

        // Saved as loaded; other plugin configuration is kept.
        settings.columns.get_mut("local.files").unwrap().create("dlls", Some("compact")).unwrap();
        settings.tabs[1].push(SavedTab::new("/c", Sort::default()).with_column_set(Some("dlls")).with_icon(Some("table")));
        settings.save_at(&path).unwrap();
        assert_eq!(Settings::load_at(&path).unwrap(), settings);
        let saved = xcmd_core::config::load_from(&path).unwrap();
        assert_eq!(saved["plugin"]["local"]["custom"].as_str(), Some("keep"));
        assert_eq!(saved["contribution"]["local.files"]["column_sets"]["dlls"].as_str(), Some("name -ext"));
        assert_eq!(saved["contribution"]["local.files"]["column_sets"]["plain"].as_str(), Some(""));
        assert!(saved["plugin"].get("s3").is_none(), "nothing of the plugin's own: no table");
        assert_eq!(saved["app"]["left_tabs"][0]["plugin"].as_str(), Some("local.files"));

        // No sets left: nothing saved for them.
        let local = settings.columns.get_mut("local.files").unwrap();
        for name in ["compact", "plain", "dlls"] {
            assert!(local.delete(name));
        }
        settings.save_at(&path).unwrap();
        let saved = xcmd_core::config::load_from(&path).unwrap();
        assert!(!saved["contribution"]["local.files"].as_table().unwrap().contains_key("column_sets"));
        assert_eq!(saved["contribution"]["local.files"]["columns"].as_str(), Some("name size"));
    }

    #[test]
    fn earlier_short_plugin_ids_become_long_keys_once() {
        let mut table: toml::Table = toml::from_str(
            "[app]\ndisabled_plugins = ['rar', 'sftp']\n\
             left_tabs = [{ path = '/a', plugin = 'local' }, { path = '/z', plugin = 'zip' }]\n\
             right_tabs = [{ path = '/db', plugin = 'mssql' }, { path = '/x', plugin = 'ftp' }]\n\
             bookmarks = [{ name = 'B', plugin = 'bookmarks', path = '' }, { name = 'S', plugin = 'sftp', path = '/s' }]\n\
             [plugin.sftp]\ncolumns = 'name'\n[plugin.sftp.connections.web]\nhost = 'example'\n\
             [plugin.zip]\ncolumn_sets = { compact = 'name' }\n",
        ).unwrap();
        assert!(migrate(&mut table).unwrap());
        let app = &table["app"];
        assert_eq!(app["disabled"].as_array().unwrap(), &vec![toml::Value::from("archives.rar"), toml::Value::from("sftp")]);
        assert!(app.get("disabled_plugins").is_none());
        let plugin = |list: &str, i: usize| app[list][i]["plugin"].as_str().unwrap().to_owned();
        assert_eq!([plugin("left_tabs", 0), plugin("left_tabs", 1)], ["local.files", "archives.zip"]);
        assert_eq!([plugin("right_tabs", 0), plugin("right_tabs", 1)], ["mssql.servers", "ftp.files"]);
        assert_eq!([plugin("bookmarks", 0), plugin("bookmarks", 1)], ["xcmd.bookmarks", "sftp.files"]);
        assert_eq!(table["contribution"]["sftp.files"]["columns"].as_str(), Some("name"));
        assert_eq!(table["contribution"]["archives.zip"]["column_sets"]["compact"].as_str(), Some("name"));
        assert_eq!(table["plugin"]["sftp"]["connections"]["web"]["host"].as_str(), Some("example"));
        assert!(table["plugin"].get("zip").is_none());
        let once = table.clone();
        assert!(!migrate(&mut table).unwrap(), "a migrated file is left as it is");
        assert_eq!(table, once);
        assert_eq!(legacy_key("sftp.files"), None);
    }
}
