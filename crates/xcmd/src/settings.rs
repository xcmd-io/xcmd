//! User settings, stored as `key = value` lines in `settings.ini`:
//!
//! * Windows: `%APPDATA%\xcmd\settings.ini`
//! * macOS:   `~/Library/Application Support/xcmd/settings.ini`
//! * Linux:   `$XDG_CONFIG_HOME/xcmd/settings.ini` (default `~/.config/xcmd/`)
//!
//! Unknown keys and malformed lines are ignored; a missing file means
//! defaults. Saving is best effort — failing to write settings never stops
//! the app.

use std::collections::BTreeMap;
use std::path::PathBuf;

use xcmd_core::columns::ColumnPrefs;
use xcmd_core::listing::Sort;

use crate::placement::WindowGeometry;
use crate::theme::ThemeMode;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub theme: ThemeMode,
    pub show_hidden: bool,
    pub show_terminal: bool,
    /// UI scale (Ctrl+Plus / Ctrl+Minus / Ctrl+0), 1.0 = 100 %.
    pub zoom: f32,
    /// Last normal (not maximized) window geometry.
    pub window: Option<WindowGeometry>,
    pub maximized: bool,
    /// Open tabs of the left and right panel.
    pub tabs: [Vec<SavedTab>; 2],
    /// Current tab of each panel.
    pub current_tab: [usize; 2],
    /// Which panel has the focus (0 = left).
    pub active_panel: usize,
    /// Left panel's share of the width between the panels (0.5 = equal).
    pub split: f32,
    /// Column settings of each plugin, by plugin id (`local`, `s3`, `zip`):
    /// `columns_local = name ext size:84 -version`. A plugin without a line
    /// shows its own columns.
    pub columns: BTreeMap<String, ColumnPrefs>,
}

/// One open tab: its folder and sort order.
#[derive(Clone, Debug, PartialEq)]
pub struct SavedTab {
    pub path: String,
    pub sort: Sort,
    pub plugin: String,
}

impl SavedTab {
    pub fn new(path: impl Into<String>, sort: Sort) -> Self {
        SavedTab { path: path.into(), sort, plugin: "local".into() }
    }

    pub fn with_plugin(mut self, plugin: &str) -> Self {
        self.plugin = plugin.to_owned();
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

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: ThemeMode::System,
            show_hidden: false,
            show_terminal: true,
            zoom: 1.0,
            window: None,
            maximized: false,
            tabs: [Vec::new(), Vec::new()],
            current_tab: [0, 0],
            active_panel: 0,
            split: DEFAULT_SPLIT,
            columns: BTreeMap::new(),
        }
    }
}

impl Settings {
    pub fn load() -> Settings {
        match config_file().and_then(|p| std::fs::read_to_string(p).ok()) {
            Some(text) => Settings::parse(&text),
            None => Settings::default(),
        }
    }

    pub fn save(&self) {
        let Some(path) = config_file() else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = std::fs::write(&path, self.to_text()) {
            eprintln!("xcmd: cannot save settings to {}: {e}", path.display());
        }
    }

    fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else { continue };
            let value = value.trim();
            match key.trim() {
                "theme" => s.theme = ThemeMode::parse(value).unwrap_or(s.theme),
                "show_hidden" => s.show_hidden = matches!(value, "true" | "1" | "yes"),
                "show_terminal" => s.show_terminal = matches!(value, "true" | "1" | "yes"),
                "window" => s.window = WindowGeometry::parse(value),
                "maximized" => s.maximized = matches!(value, "true" | "1" | "yes"),
                // One line per tab, in order, each optionally followed by
                // its sort order.
                "left_tab" => s.tabs[0].push(SavedTab::new(value, Sort::default())),
                "right_tab" => s.tabs[1].push(SavedTab::new(value, Sort::default())),
                "left_tab_plugin" | "right_tab_plugin" => {
                    let side = usize::from(key.trim() == "right_tab_plugin");
                    if let Some(tab) = s.tabs[side].last_mut() {
                        tab.plugin = value.to_owned();
                    }
                }
                "left_tab_sort" | "right_tab_sort" => {
                    let side = usize::from(key.trim() == "right_tab_sort");
                    if let (Some(tab), Some(sort)) = (s.tabs[side].last_mut(), parse_sort(value)) {
                        tab.sort = sort;
                    }
                }
                "left_current_tab" => s.current_tab[0] = value.parse().unwrap_or(0),
                "right_current_tab" => s.current_tab[1] = value.parse().unwrap_or(0),
                "active_panel" => s.active_panel = usize::from(value == "right"),
                "split" => {
                    if let Ok(v) = value.parse::<f32>() {
                        if v.is_finite() {
                            s.split = v.clamp(MIN_SPLIT, MAX_SPLIT);
                        }
                    }
                }
                k if k.starts_with("columns_") => {
                    let id = &k["columns_".len()..];
                    let prefs = ColumnPrefs::parse(value);
                    if !id.is_empty() && !prefs.is_empty() {
                        s.columns.insert(id.to_owned(), prefs);
                    }
                }
                "zoom" => {
                    if let Ok(z) = value.parse::<f32>() {
                        if z.is_finite() {
                            s.zoom = z.clamp(MIN_ZOOM, MAX_ZOOM);
                        }
                    }
                }
                _ => {}
            }
        }
        s
    }

    fn to_text(&self) -> String {
        let mut s = format!(
            "# Cross Commander settings\n# theme = system | light | dark\ntheme = {}\nshow_hidden = {}\nshow_terminal = {}\nzoom = {:.2}\n",
            self.theme.as_str(),
            self.show_hidden,
            self.show_terminal,
            self.zoom
        );
        if let Some(w) = &self.window {
            s.push_str("# window = x,y,width,height,inner width,inner height,scale (physical pixels)\n");
            s.push_str(&format!("window = {}\n", w.to_setting()));
        }
        s.push_str(&format!("maximized = {}\n", self.maximized));
        s.push_str("# tabs: one line per tab, in order; each tab's sort order (column asc|desc) below it\n");
        for (side, key) in [(0, "left"), (1, "right")] {
            for t in &self.tabs[side] {
                s.push_str(&format!("{key}_tab = {}\n", t.path));
                s.push_str(&format!("{key}_tab_plugin = {}\n", t.plugin));
                s.push_str(&format!("{key}_tab_sort = {}\n", sort_to_setting(&t.sort)));
            }
            s.push_str(&format!("{key}_current_tab = {}\n", self.current_tab[side]));
        }
        s.push_str(&format!("active_panel = {}\n", if self.active_panel == 1 { "right" } else { "left" }));
        s.push_str("# split = left panel's share of the width (0.5 = equal)\n");
        s.push_str(&format!("split = {:.4}\n", self.split));
        let columns: Vec<_> = self.columns.iter().filter(|(_, p)| !p.is_empty()).collect();
        if !columns.is_empty() {
            s.push_str("# columns_<plugin> = column keys in display order; -key = hidden; key:width = width set by you\n");
        }
        for (id, prefs) in columns {
            s.push_str(&format!("columns_{id} = {}\n", prefs.to_setting()));
        }
        s
    }
}

/// Where the settings are stored (shown in the settings popup).
pub fn config_file() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let base = if cfg!(windows) {
        env("APPDATA")
    } else if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library").join("Application Support"))
    } else {
        env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config")))
    }?;
    Some(base.join("xcmd").join("settings.ini"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_tolerance() {
        let window = WindowGeometry::parse("10,20,1216,799,1200,760,1.5");
        assert!(window.is_some());
        let s = Settings {
            theme: ThemeMode::Light,
            show_hidden: true,
            show_terminal: false,
            zoom: 1.25,
            window,
            maximized: true,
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
                ("local".to_owned(), ColumnPrefs::parse("name ext size:84 modified:140 -version")),
                ("s3".to_owned(), ColumnPrefs::parse("size name -ext modified")),
            ]
            .into(),
        };
        assert_eq!(Settings::parse(&s.to_text()), s);
        let messy = "garbage\n theme =  DARK \n; comment\nshow_hidden=no\nfuture_key = 1\nzoom = 99\n";
        assert_eq!(
            Settings::parse(messy),
            Settings { theme: ThemeMode::Dark, show_hidden: false, zoom: MAX_ZOOM, ..Settings::default() }
        );
        assert_eq!(Settings::parse("window = 1,2,nonsense").window, None);
        assert_eq!(Settings::parse("zoom = NaN").zoom, 1.0);
        assert_eq!(Settings::parse("split = 2").split, MAX_SPLIT);
        assert_eq!(Settings::parse("split = inf").split, DEFAULT_SPLIT);
        assert_eq!(Settings::parse("theme = purple"), Settings::default());
        // Empty column lines, and lines for no plugin, are no settings.
        assert_eq!(Settings::parse("columns_local =\ncolumns_ = name\n"), Settings::default());
    }

    #[test]
    fn tab_sort_orders() {
        let s = Settings::parse(
            "left_tab_sort = size desc\nleft_tab = /a\nleft_tab = /b\nleft_tab_sort = ext desc\n\
             right_tab = /c\nright_tab_sort = size sideways\nright_tab = /d\nright_tab_sort = version\n",
        );
        let sort = |c: &str, d: bool| Sort { column: c.into(), descending: d };
        // A sort line before any tab is ignored; one belongs to the tab above it.
        assert_eq!(s.tabs[0], [SavedTab::new("/a", Sort::default()), SavedTab::new("/b", sort("ext", true))]);
        // Malformed: default; direction left out: ascending.
        assert_eq!(s.tabs[1], [SavedTab::new("/c", Sort::default()), SavedTab::new("/d", sort("version", false))]);
        // Files from before sort orders were saved still load.
        assert_eq!(Settings::parse("left_tab = /x\n").tabs[0], [SavedTab::new("/x", Sort::default())]);
    }

    #[test]
    fn saves_plugin_for_each_tab_and_defaults_old_tabs_to_local() {
        let mut settings = Settings::parse("left_tab = /bucket/prefix\nleft_tab_plugin = s3\nright_tab = /home/me\n");
        assert_eq!(settings.tabs[0][0].plugin, "s3");
        assert_eq!(settings.tabs[1][0].plugin, "local");
        settings.tabs[1].push(SavedTab::new("/another", Sort::default()).with_plugin("s3"));
        assert_eq!(Settings::parse(&settings.to_text()).tabs, settings.tabs);
    }
}
