//! User settings, stored as `key = value` lines in `settings.ini`:
//!
//! * Windows: `%APPDATA%\xcmd\settings.ini`
//! * macOS:   `~/Library/Application Support/xcmd/settings.ini`
//! * Linux:   `$XDG_CONFIG_HOME/xcmd/settings.ini` (default `~/.config/xcmd/`)
//!
//! Unknown keys and malformed lines are ignored; a missing file means
//! defaults. Saving is best effort — failing to write settings never stops
//! the app.

use std::path::PathBuf;

use crate::placement::WindowGeometry;
use crate::theme::ThemeMode;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub theme: ThemeMode,
    pub show_hidden: bool,
    /// UI scale (Ctrl+Plus / Ctrl+Minus / Ctrl+0), 1.0 = 100 %.
    pub zoom: f32,
    /// Last normal (not maximized) window geometry.
    pub window: Option<WindowGeometry>,
    pub maximized: bool,
    /// Open tabs (folder paths) of the left and right panel.
    pub tabs: [Vec<String>; 2],
    /// Current tab of each panel.
    pub current_tab: [usize; 2],
    /// Which panel has the focus (0 = left).
    pub active_panel: usize,
    /// Left panel's share of the width between the panels (0.5 = equal).
    pub split: f32,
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
            zoom: 1.0,
            window: None,
            maximized: false,
            tabs: [Vec::new(), Vec::new()],
            current_tab: [0, 0],
            active_panel: 0,
            split: DEFAULT_SPLIT,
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
                "window" => s.window = WindowGeometry::parse(value),
                "maximized" => s.maximized = matches!(value, "true" | "1" | "yes"),
                // One line per tab, in order.
                "left_tab" => s.tabs[0].push(value.to_owned()),
                "right_tab" => s.tabs[1].push(value.to_owned()),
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
            "# Cross Commander settings\n# theme = system | light | dark\ntheme = {}\nshow_hidden = {}\nzoom = {:.2}\n",
            self.theme.as_str(),
            self.show_hidden,
            self.zoom
        );
        if let Some(w) = &self.window {
            s.push_str("# window = x,y,width,height,inner width,inner height,scale (physical pixels)\n");
            s.push_str(&format!("window = {}\n", w.to_setting()));
        }
        s.push_str(&format!("maximized = {}\n", self.maximized));
        s.push_str("# tabs: one line per tab, in order\n");
        for (side, key) in [(0, "left"), (1, "right")] {
            for t in &self.tabs[side] {
                s.push_str(&format!("{key}_tab = {t}\n"));
            }
            s.push_str(&format!("{key}_current_tab = {}\n", self.current_tab[side]));
        }
        s.push_str(&format!("active_panel = {}\n", if self.active_panel == 1 { "right" } else { "left" }));
        s.push_str("# split = left panel's share of the width (0.5 = equal)\n");
        s.push_str(&format!("split = {:.4}\n", self.split));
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
            zoom: 1.25,
            window,
            maximized: true,
            tabs: [vec!["C:\\Users\\me".into(), "D:\\".into()], vec!["/home/me/my files".into()]],
            current_tab: [1, 0],
            active_panel: 1,
            split: 0.3125,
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
    }
}
