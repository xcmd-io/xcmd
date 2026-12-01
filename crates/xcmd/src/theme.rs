//! Built-in and file-based colour palettes and the user's light/dark mode preference.
//!
//! The chosen light and dark palettes are installed into egui up front, and egui
//! picks the active one from the preference: Light, Dark, or System — which
//! follows the OS setting, including changes while xcmd is running. Each frame
//! the app asks egui which theme is in effect and paints with the matching
//! [`Theme`] palette.

use std::io::Read;
use std::path::{Path, PathBuf};

use eframe::egui::{self, Color32, FontId, CornerRadius, Stroke, Style, TextStyle, ThemePreference};

/// What the user chose. Stored in the settings file.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ThemeMode::System => "system",
            ThemeMode::Light => "light",
            ThemeMode::Dark => "dark",
        }
    }

    pub fn parse(s: &str) -> Option<ThemeMode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "system" | "auto" => Some(ThemeMode::System),
            "light" => Some(ThemeMode::Light),
            "dark" => Some(ThemeMode::Dark),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ThemeMode::System => "Theme: follow system",
            ThemeMode::Light => "Theme: light",
            ThemeMode::Dark => "Theme: dark",
        }
    }

    fn preference(self) -> ThemePreference {
        match self {
            ThemeMode::System => ThemePreference::System,
            ThemeMode::Light => ThemePreference::Light,
            ThemeMode::Dark => ThemePreference::Dark,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThemeId {
    Midnight,
    Graphite,
    Forest,
    NortonCommander,
    Daylight,
    Sand,
    Mint,
}

impl ThemeId {
    pub const ALL: [Self; 7] = [
        Self::Midnight, Self::Graphite, Self::Forest, Self::NortonCommander,
        Self::Daylight, Self::Sand, Self::Mint,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Midnight => "midnight",
            Self::Graphite => "graphite",
            Self::Forest => "forest",
            Self::NortonCommander => "norton-commander",
            Self::Daylight => "daylight",
            Self::Sand => "sand",
            Self::Mint => "mint",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|id| id.as_str().eq_ignore_ascii_case(value.trim()))
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Midnight => "Midnight",
            Self::Graphite => "Graphite",
            Self::Forest => "Forest",
            Self::NortonCommander => "Norton Commander",
            Self::Daylight => "Daylight",
            Self::Sand => "Sand",
            Self::Mint => "Mint",
        }
    }

    pub fn is_dark(self) -> bool {
        matches!(self, Self::Midnight | Self::Graphite | Self::Forest | Self::NortonCommander)
    }

    pub fn kind(self) -> &'static str {
        if self.is_dark() { "Dark" } else { "Light" }
    }

    pub fn palette(self) -> Theme {
        let mut theme = if self.is_dark() { Theme::dark() } else { Theme::light() };
        match self {
            Self::Midnight | Self::Daylight => {}
            Self::Graphite => {
                theme.bg = Color32::from_rgb(0x16, 0x16, 0x16);
                theme.panel = Color32::from_rgb(0x20, 0x20, 0x20);
                theme.raised = Color32::from_rgb(0x29, 0x29, 0x29);
                theme.border = Color32::from_rgb(0x3a, 0x3a, 0x3a);
                theme.border_active = Color32::from_rgb(0x8e, 0x72, 0xb8);
                theme.accent = Color32::from_rgb(0xc6, 0xa5, 0xff);
                theme.selected_text = Color32::from_rgb(0xd7, 0xc2, 0xff);
                theme.selection = Color32::from_rgb(0x30, 0x29, 0x36);
            }
            Self::Forest => {
                theme.bg = Color32::from_rgb(0x10, 0x1b, 0x16);
                theme.panel = Color32::from_rgb(0x16, 0x23, 0x1c);
                theme.raised = Color32::from_rgb(0x1d, 0x2c, 0x24);
                theme.border = Color32::from_rgb(0x2b, 0x41, 0x33);
                theme.border_active = Color32::from_rgb(0x4d, 0x9d, 0x70);
                theme.accent = Color32::from_rgb(0x72, 0xd6, 0xa0);
                theme.selected_text = Color32::from_rgb(0x92, 0xe8, 0xba);
                theme.selection = Color32::from_rgb(0x20, 0x37, 0x2b);
            }
            Self::NortonCommander => {
                theme.bg = Color32::from_rgb(0x00, 0x00, 0x80);
                theme.panel = Color32::from_rgb(0x00, 0x00, 0xaa);
                theme.raised = theme.bg;
                theme.border = Color32::from_rgb(0x00, 0xaa, 0xaa);
                theme.border_active = Color32::from_rgb(0x55, 0xff, 0xff);
                theme.text = Color32::WHITE;
                theme.muted = Color32::from_rgb(0xbf, 0xbf, 0xbf);
                theme.faint = theme.muted;
                theme.accent = Color32::from_rgb(0xff, 0xff, 0x55);
                theme.selected_text = Color32::WHITE;
                theme.selection = Color32::from_rgb(0x00, 0x40, 0x60);
                theme.hover = Color32::from_rgba_unmultiplied(0x55, 0xff, 0xff, 0x18);
                theme.folder = theme.accent;
                theme.file_icon = theme.border_active;
                theme.error = Color32::from_rgb(0xff, 0xaa, 0xaa);
                theme.added = Color32::from_rgb(0x55, 0xff, 0x55);
                theme.removed = theme.error;
                theme.changed = theme.accent;
            }
            Self::Sand => {
                theme.bg = Color32::from_rgb(0xf2, 0xed, 0xe4);
                theme.panel = Color32::from_rgb(0xff, 0xfc, 0xf5);
                theme.raised = theme.panel;
                theme.border = Color32::from_rgb(0xde, 0xd3, 0xc0);
                theme.border_active = Color32::from_rgb(0x9b, 0x68, 0x29);
                theme.accent = Color32::from_rgb(0x85, 0x40, 0x0a);
                theme.selected_text = Color32::from_rgb(0x71, 0x35, 0x06);
                theme.selection = Color32::from_rgb(0xf7, 0xe9, 0xd5);
            }
            Self::Mint => {
                theme.bg = Color32::from_rgb(0xe8, 0xf0, 0xed);
                theme.panel = Color32::from_rgb(0xf7, 0xff, 0xfb);
                theme.raised = theme.panel;
                theme.border = Color32::from_rgb(0xce, 0xdf, 0xd6);
                theme.border_active = Color32::from_rgb(0x33, 0x83, 0x6a);
                theme.accent = Color32::from_rgb(0x08, 0x60, 0x44);
                theme.selected_text = Color32::from_rgb(0x06, 0x4e, 0x38);
                theme.selection = Color32::from_rgb(0xd3, 0xee, 0xe2);
            }
        }
        theme
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThemeSource {
    BuiltIn(ThemeId),
    File(PathBuf),
}

#[derive(Clone, Debug)]
pub struct ThemeChoice {
    pub source: ThemeSource,
    pub name: String,
    pub palette: Theme,
}

impl ThemeChoice {
    pub fn builtin(id: ThemeId) -> Self {
        Self { source: ThemeSource::BuiltIn(id), name: id.label().into(), palette: id.palette() }
    }

    pub fn kind(&self) -> &'static str {
        if self.palette.dark { "Dark" } else { "Light" }
    }

    pub fn configured(id: ThemeId, file: Option<&Path>) -> Result<Self, String> {
        let Some(file) = file else { return Ok(Self::builtin(id)) };
        let choice = Self::load(file)?;
        if choice.palette.dark != id.is_dark() {
            return Err(format!("{} is a {} theme, not a {} theme", file.display(), choice.kind(), id.kind()));
        }
        Ok(choice)
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        if !path.is_absolute() {
            return Err("Enter an absolute path to a theme file".into());
        }
        const MAX_BYTES: u64 = 64 * 1024;
        let read = || -> Result<Self, String> {
            let mut text = String::new();
            std::fs::File::open(path).map_err(|e| e.to_string())?
                .take(MAX_BYTES + 1).read_to_string(&mut text).map_err(|e| e.to_string())?;
            if text.len() as u64 > MAX_BYTES {
                return Err("Theme files must not exceed 64 KiB".into());
            }
            Self::parse(path, &text)
        };
        read().map_err(|error| format!("{}: {error}", path.display()))
    }

    fn parse(path: &Path, text: &str) -> Result<Self, String> {
        let table: toml::Table = toml::from_str(text).map_err(|e| format!("Invalid theme TOML: {e}"))?;
        for key in table.keys() {
            if !matches!(key.as_str(), "name" | "dark" | "base" | "colors") {
                return Err(format!("Unknown theme property: {key}"));
            }
        }
        let name = table.get("name").and_then(toml::Value::as_str).map(str::trim).filter(|s| !s.is_empty())
            .ok_or("Theme requires a non-empty name")?;
        let dark = table.get("dark").and_then(toml::Value::as_bool).ok_or("Theme requires dark = true or false")?;
        let base = match table.get("base") {
            Some(value) => value.as_str().and_then(ThemeId::parse).ok_or("base must name a built-in theme")?,
            None => if dark { ThemeId::Midnight } else { ThemeId::Daylight },
        };
        if base.is_dark() != dark {
            return Err("The base theme must have the same light/dark classification".into());
        }
        let mut palette = base.palette();
        if let Some(colors) = table.get("colors") {
            let colors = colors.as_table().ok_or("colors must be a table")?;
            for (key, value) in colors {
                if key == "folder_edge" && value.as_str() == Some("none") {
                    palette.folder_edge = None;
                    continue;
                }
                let hex = value.as_str().filter(|s| s.starts_with('#') && matches!(s.len(), 7 | 9))
                    .ok_or_else(|| format!("colors.{key} must be #RRGGBB or #RRGGBBAA"))?;
                let color = Color32::from_hex(hex).map_err(|_| format!("colors.{key} contains invalid hexadecimal digits"))?;
                if key == "folder_edge" {
                    palette.folder_edge = Some(color);
                    continue;
                }
                let slot = match key.as_str() {
                    "bg" => &mut palette.bg,
                    "panel" => &mut palette.panel,
                    "raised" => &mut palette.raised,
                    "border" => &mut palette.border,
                    "border_active" => &mut palette.border_active,
                    "disabled" => &mut palette.disabled,
                    "text" => &mut palette.text,
                    "muted" => &mut palette.muted,
                    "faint" => &mut palette.faint,
                    "accent" => &mut palette.accent,
                    "selection" => &mut palette.selection,
                    "selection_inactive" => &mut palette.selection_inactive,
                    "selected_text" => &mut palette.selected_text,
                    "hover" => &mut palette.hover,
                    "folder" => &mut palette.folder,
                    "file_icon" => &mut palette.file_icon,
                    "error" => &mut palette.error,
                    "added" => &mut palette.added,
                    "removed" => &mut palette.removed,
                    "changed" => &mut palette.changed,
                    _ => return Err(format!("Unknown theme color: {key}")),
                };
                *slot = color;
            }
        }
        Ok(Self { source: ThemeSource::File(path.to_owned()), name: name.into(), palette })
    }
}

/// Colours used for custom painting.
///
/// Built-in palette contrast (WCAG 2.2 AA) is checked for drawn pairs: text
/// colours (`text`, `muted`, `faint`, `error`, `accent`) reach 4.5:1 on
/// `panel`, `bg` and on a selected row; `border_active` and `accent` (cursor
/// outline) reach 3:1 as non-text indicators, and so do icons (the light
/// folder through its `folder_edge`).
#[derive(Clone, Debug)]
pub struct Theme {
    pub dark: bool,
    /// Window background (around the panels).
    pub bg: Color32,
    /// Panel surface.
    pub panel: Color32,
    /// Popups such as the command palette.
    pub raised: Color32,
    pub border: Color32,
    pub border_active: Color32,
    /// Icons of disabled controls (WCAG exempts them from contrast rules;
    /// ~2:1 keeps them visible but clearly unavailable).
    pub disabled: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub faint: Color32,
    pub accent: Color32,
    pub selection: Color32,
    pub selection_inactive: Color32,
    /// Names of selected items: the accent, a little lighter (dark) or
    /// darker (light), so it keeps 4.5:1 also on the cursor's fills.
    pub selected_text: Color32,
    pub hover: Color32,
    pub folder: Color32,
    /// Optional darker edge around the folder icon. Used in the light theme,
    /// where the bright amber alone is only 2.4:1 against white; the edge
    /// brings the icon's outline to 3.7:1 without changing its look.
    pub folder_edge: Option<Color32>,
    pub file_icon: Color32,
    pub error: Color32,
    /// Compare mode: new items, deleted items, and the cells that changed
    /// (markers in these colours reach 3:1; rows and cells get light tints).
    pub added: Color32,
    pub removed: Color32,
    pub changed: Color32,
}

impl Theme {
    pub fn dark() -> Self {
        Theme {
            dark: true,
            bg: Color32::from_rgb(0x12, 0x14, 0x18),
            panel: Color32::from_rgb(0x1a, 0x1d, 0x23),
            raised: Color32::from_rgb(0x22, 0x26, 0x2e),
            border: Color32::from_rgb(0x2a, 0x2e, 0x37),
            border_active: Color32::from_rgb(0x42, 0x67, 0xab),
            disabled: Color32::from_rgb(0x4a, 0x4f, 0x5a),
            text: Color32::from_rgb(0xdc, 0xdf, 0xe5),
            muted: Color32::from_rgb(0xa1, 0xa5, 0xaf),
            faint: Color32::from_rgb(0x97, 0x9c, 0xa8),
            accent: Color32::from_rgb(0x5b, 0x9b, 0xff),
            selection: Color32::from_rgba_unmultiplied(0x5b, 0x9b, 0xff, 0x30),
            selection_inactive: Color32::from_rgba_unmultiplied(0xff, 0xff, 0xff, 0x12),
            selected_text: Color32::from_rgb(0x84, 0xb4, 0xff),
            hover: Color32::from_rgba_unmultiplied(0xff, 0xff, 0xff, 0x0a),
            folder: Color32::from_rgb(0xe8, 0xb3, 0x4b),
            folder_edge: None,
            file_icon: Color32::from_rgb(0x8b, 0x91, 0x9d),
            error: Color32::from_rgb(0xff, 0x6d, 0x6d),
            added: Color32::from_rgb(0x4c, 0xc3, 0x8a),
            removed: Color32::from_rgb(0xff, 0x6d, 0x6d),
            changed: Color32::from_rgb(0xe5, 0xb4, 0x54),
        }
    }

    pub fn light() -> Self {
        Theme {
            dark: false,
            bg: Color32::from_rgb(0xe9, 0xec, 0xf0),
            panel: Color32::from_rgb(0xff, 0xff, 0xff),
            raised: Color32::from_rgb(0xff, 0xff, 0xff),
            border: Color32::from_rgb(0xd6, 0xda, 0xe1),
            border_active: Color32::from_rgb(0x4d, 0x86, 0xe5),
            disabled: Color32::from_rgb(0xb4, 0xba, 0xc4),
            text: Color32::from_rgb(0x1f, 0x23, 0x2b),
            muted: Color32::from_rgb(0x5f, 0x66, 0x72),
            faint: Color32::from_rgb(0x61, 0x68, 0x73),
            accent: Color32::from_rgb(0x0e, 0x5e, 0xf3),
            // Opaque blue (hue 225°) rather than a translucent accent over
            // white, which came out as a pale cyan. Only drawn on white
            // surfaces (panel, palette), so opaque is equivalent.
            selection: Color32::from_rgb(0xdf, 0xe7, 0xfe),
            selection_inactive: Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x0d),
            selected_text: Color32::from_rgb(0x0b, 0x56, 0xe1),
            hover: Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x08),
            folder: Color32::from_rgb(0xd9, 0x9a, 0x1e),
            folder_edge: Some(Color32::from_rgb(0xae, 0x7b, 0x18)),
            file_icon: Color32::from_rgb(0x5f, 0x66, 0x72),
            error: Color32::from_rgb(0xc7, 0x28, 0x28),
            added: Color32::from_rgb(0x1a, 0x7f, 0x37),
            removed: Color32::from_rgb(0xc7, 0x28, 0x28),
            changed: Color32::from_rgb(0x9a, 0x67, 0x00),
        }
    }

    fn of(theme: egui::Theme, dark: &Theme, light: &Theme) -> Self {
        match theme {
            egui::Theme::Dark => dark.clone(),
            egui::Theme::Light => light.clone(),
        }
    }

    /// Installs both palettes into egui and applies the preference.
    pub fn install(ctx: &egui::Context, mode: ThemeMode, dark: &Theme, light: &Theme) {
        for t in [egui::Theme::Dark, egui::Theme::Light] {
            ctx.set_style_of(t, Theme::of(t, dark, light).style(t));
        }
        ctx.set_theme(mode.preference());
    }

    /// The palette for the theme egui is currently using.
    pub fn current(ctx: &egui::Context, dark: &Theme, light: &Theme) -> Self {
        Theme::of(ctx.theme(), dark, light)
    }

    fn style(&self, theme: egui::Theme) -> Style {
        let mut style = theme.default_style();
        let v = &mut style.visuals;
        v.panel_fill = self.bg;
        v.window_fill = self.raised;
        v.extreme_bg_color = self.panel;
        v.faint_bg_color = self.panel;
        v.window_stroke = Stroke::new(1.0_f32, self.border);
        v.window_corner_radius = CornerRadius::same(10);
        v.menu_corner_radius = CornerRadius::same(8);
        v.selection.bg_fill = self.selection;
        v.selection.stroke = Stroke::new(1.0_f32, self.text);
        v.widgets.noninteractive.fg_stroke.color = self.text;
        v.widgets.noninteractive.bg_stroke.color = self.border;
        v.widgets.inactive.fg_stroke.color = self.text;

        style.text_styles.insert(TextStyle::Body, FontId::proportional(14.0));
        style.text_styles.insert(TextStyle::Button, FontId::proportional(14.0));
        style.text_styles.insert(TextStyle::Small, FontId::proportional(11.5));
        style.spacing.item_spacing = egui::vec2(8.0, 4.0);
        crate::caret::style(&mut style);
        style
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_files_inherit_colors_and_support_alpha() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ocean.toml");
        std::fs::write(&path, "name = 'Ocean'\ndark = true\nbase = 'forest'\n[colors]\n\
            bg = '#071119'\nselection = '#4299cc40'\nfolder_edge = '#ffffff'\n").unwrap();
        let choice = ThemeChoice::load(&path).unwrap();
        assert_eq!(choice.name, "Ocean");
        assert!(choice.palette.dark);
        assert_eq!(choice.source, ThemeSource::File(path.clone()));
        assert_eq!(choice.palette.bg, Color32::from_rgb(7, 17, 25));
        assert_eq!(choice.palette.selection, Color32::from_rgba_unmultiplied(0x42, 0x99, 0xcc, 0x40));
        assert_eq!(choice.palette.folder_edge, Some(Color32::WHITE));
        assert_eq!(choice.palette.accent, ThemeId::Forest.palette().accent);
        assert!(ThemeChoice::configured(ThemeId::Daylight, Some(&path)).unwrap_err().contains("not a Light theme"));
        let light = ThemeChoice::parse(&path, "name = 'Paper'\ndark = false\n[colors]\nfolder_edge = 'none'").unwrap();
        assert!(!light.palette.dark);
        assert_eq!(light.palette.text, Theme::light().text);
        assert_eq!(light.palette.folder_edge, None);
    }

    #[test]
    fn malformed_custom_files_are_rejected_with_a_reason() {
        let header = "name = 'Ocean'\ndark = true\n";
        for (text, reason) in [
            ("name = 'Ocean'", "dark = true or false"),
            ("name = ' '\ndark = false", "non-empty name"),
            ("name = 'Ocean'\ndark = 'dark'", "dark = true or false"),
            ("invalid TOML", "Invalid theme TOML"),
        ] {
            assert!(ThemeChoice::parse(Path::new("test.toml"), text).unwrap_err().contains(reason));
        }
        for (suffix, reason) in [
            ("base = 'sand'", "same light/dark classification"),
            ("base = 'missing'", "base must name a built-in"),
            ("colour = '#ffffff'", "Unknown theme property"),
            ("colors = 'wrong'", "colors must be a table"),
            ("[colors]\nbg = 4", "colors.bg must be"),
            ("[colors]\nbg = '#xyzxyz'", "invalid hexadecimal"),
            ("[colors]\nbg = '#fff'", "colors.bg must be"),
            ("[colors]\nacccent = '#ffffff'", "Unknown theme color"),
        ] {
            let error = ThemeChoice::parse(Path::new("test.toml"), &format!("{header}{suffix}")).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.toml");
        std::fs::write(&path, " ".repeat(64 * 1024 + 1)).unwrap();
        assert!(ThemeChoice::load(&path).unwrap_err().contains("64 KiB"));
        assert!(ThemeChoice::load(&dir.path().join("missing.toml")).unwrap_err().contains("missing.toml"));
    }

    #[test]
    fn system_changes_use_the_selected_palettes_and_styles() {
        let ctx = egui::Context::default();
        Theme::install(&ctx, ThemeMode::System, &ThemeId::Forest.palette(), &ThemeId::Sand.palette());
        for id in [ThemeId::Sand, ThemeId::Forest, ThemeId::Sand] {
            let system = if id.is_dark() { egui::Theme::Dark } else { egui::Theme::Light };
            ctx.run_ui(egui::RawInput { system_theme: Some(system), ..Default::default() }, |_| {})
                .drop_without_applying_deltas();
            let current = Theme::current(&ctx, &ThemeId::Forest.palette(), &ThemeId::Sand.palette());
            assert_eq!(current.bg, id.palette().bg);
            assert_eq!(current.dark, id.is_dark());
            assert_eq!(ctx.style_of(ctx.theme()).visuals.panel_fill, current.bg);
            assert_eq!(ctx.style_of(ctx.theme()).visuals.dark_mode, current.dark);
        }
    }

    #[test]
    fn additional_palettes_preserve_accessible_contrast() {
        fn luminance(color: Color32) -> f64 {
            let linear = |channel: u8| {
                let c = f64::from(channel) / 255.0;
                if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * linear(color.r()) + 0.7152 * linear(color.g()) + 0.0722 * linear(color.b())
        }
        let contrast = |a, b| {
            let (a, b) = (luminance(a), luminance(b));
            (a.max(b) + 0.05) / (a.min(b) + 0.05)
        };
        for id in [ThemeId::Graphite, ThemeId::Forest, ThemeId::NortonCommander, ThemeId::Sand, ThemeId::Mint] {
            let t = id.palette();
            for (surface, bg) in [("background", t.bg), ("panel", t.panel), ("popup", t.raised), ("selection", t.selection)] {
                for (role, fg) in [
                    ("text", t.text), ("muted", t.muted), ("faint", t.faint),
                    ("accent", t.accent), ("selected text", t.selected_text), ("error", t.error),
                ] {
                    let ratio = contrast(fg, bg);
                    assert!(ratio >= 4.5, "{id:?}: {role} on {surface}: {ratio:.2}");
                }
                for (role, fg) in [
                    ("active border", t.border_active), ("file icon", t.file_icon),
                    ("folder outline", t.folder_edge.unwrap_or(t.folder)),
                    ("added", t.added), ("removed", t.removed), ("changed", t.changed),
                ] {
                    let ratio = contrast(fg, bg);
                    assert!(ratio >= 3.0, "{id:?}: {role} on {surface}: {ratio:.2}");
                }
            }
        }
    }

    #[test]
    fn mode_roundtrip() {
        for m in [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark] {
            assert_eq!(ThemeMode::parse(m.as_str()), Some(m));
        }
        assert_eq!(ThemeMode::parse(" Dark "), Some(ThemeMode::Dark));
        assert_eq!(ThemeMode::parse("blue"), None);
    }
}
