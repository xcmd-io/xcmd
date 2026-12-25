//! Built-in and file-based color palettes and the user's light/dark mode preference.
//!
//! The chosen light and dark palettes are installed into egui up front, and egui
//! picks the active one from the preference: Light, Dark, or System — which
//! follows the OS setting, including changes while xcmd is running. Each frame
//! the app asks egui which theme is in effect and paints with the matching
//! [`Theme`] palette.

use std::io::Read;
use std::path::{Path, PathBuf};

use eframe::egui::{self, Color32, FontId, CornerRadius, Stroke, Style, TextStyle, ThemePreference};

use crate::system::Contrast;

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
            "system" => Some(ThemeMode::System),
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

/// Whether the themes are shown in their more-contrast variant
/// ([`Theme::with_more_contrast`]): always, when the More contrast setting
/// (`always`) is on; and while the system asks for it (macOS Increase
/// contrast, the Linux desktop's setting).
pub fn more_contrast(always: bool) -> bool {
    always || crate::system::more_contrast()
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
    /// A file's `base`, when it names one.
    pub base: Option<ThemeId>,
}

impl ThemeChoice {
    pub fn builtin(id: ThemeId) -> Self {
        Self { source: ThemeSource::BuiltIn(id), name: id.label().into(), palette: id.palette(), base: None }
    }

    pub fn kind(&self) -> &'static str {
        if self.palette.dark { "Dark" } else { "Light" }
    }

    /// The built-in theme it is (or is based on, for a file).
    pub fn base(&self) -> ThemeId {
        match &self.source {
            ThemeSource::BuiltIn(id) => *id,
            ThemeSource::File(_) => self.base.unwrap_or(if self.palette.dark { ThemeId::Midnight } else { ThemeId::Daylight }),
        }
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

    pub fn parse(path: &Path, text: &str) -> Result<Self, String> {
        let table: toml::Table = toml::from_str(text).map_err(|e| format!("Invalid theme TOML: {e}"))?;
        for key in table.keys() {
            if !matches!(key.as_str(), "name" | "dark" | "base" | "colors") {
                return Err(format!("Unknown theme property: {key}"));
            }
        }
        let name = table.get("name").and_then(toml::Value::as_str).map(str::trim).filter(|s| !s.is_empty())
            .ok_or("Theme requires a non-empty name")?;
        let dark = table.get("dark").and_then(toml::Value::as_bool).ok_or("Theme requires dark = true or false")?;
        let named = match table.get("base") {
            Some(value) => Some(value.as_str().and_then(ThemeId::parse).ok_or("base must name a built-in theme")?),
            None => None,
        };
        let base = named.unwrap_or(if dark { ThemeId::Midnight } else { ThemeId::Daylight });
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
                let slot = palette.color_mut(key).ok_or_else(|| format!("Unknown theme color: {key}"))?;
                *slot = color;
            }
        }
        Ok(Self { source: ThemeSource::File(path.to_owned()), name: name.into(), palette, base: named })
    }

    /// The theme as a theme file: its name, kind and base, and the colors
    /// that differ from the base's.
    pub fn to_toml(&self, base: ThemeId) -> String {
        let mut out = format!("name = {}\ndark = {}\nbase = \"{}\"\n", toml::Value::from(self.name.as_str()), self.palette.dark, base.as_str());
        let from = base.palette();
        let mut colors = String::new();
        for key in COLOR_KEYS {
            if *key == "folder_edge" {
                if self.palette.folder_edge != from.folder_edge {
                    let value = self.palette.folder_edge.map_or_else(|| "none".to_owned(), hex);
                    colors.push_str(&format!("folder_edge = \"{value}\"\n"));
                }
                continue;
            }
            let (Some(mine), Some(theirs)) = (self.palette.color(key), from.color(key)) else { continue };
            if mine != theirs {
                colors.push_str(&format!("{key} = \"{}\"\n", hex(mine)));
            }
        }
        if !colors.is_empty() {
            out.push_str("\n[colors]\n");
            out.push_str(&colors);
        }
        out
    }
}

/// `#rrggbb`, or `#rrggbbaa` when not opaque.
pub fn hex(c: Color32) -> String {
    let [r, g, b, a] = c.to_srgba_unmultiplied();
    if a == 255 { format!("#{r:02x}{g:02x}{b:02x}") } else { format!("#{r:02x}{g:02x}{b:02x}{a:02x}") }
}

/// Every color key of a theme file, in the order the editor groups them.
pub const COLOR_KEYS: &[&str] = &[
    "bg", "panel", "raised", "border", "border_active",
    "text", "muted", "faint", "disabled",
    "accent", "selection", "selection_inactive", "selected_text", "hover",
    "folder", "folder_edge", "file_icon",
    "added", "removed", "changed", "error",
];

/// The editor's groups of color keys.
pub const COLOR_GROUPS: &[(&str, &[&str])] = &[
    ("Surfaces", &["bg", "panel", "raised", "border", "border_active"]),
    ("Text", &["text", "muted", "faint", "disabled"]),
    ("Accent and selection", &["accent", "selection", "selection_inactive", "selected_text", "hover"]),
    ("Icons", &["folder", "folder_edge", "file_icon"]),
    ("Compare and errors", &["added", "removed", "changed", "error"]),
];

/// A color key's name in the editor.
pub fn color_label(key: &str) -> &'static str {
    match key {
        "bg" => "Background",
        "panel" => "Panel",
        "raised" => "Popups",
        "border" => "Border",
        "border_active" => "Active panel border",
        "text" => "Text",
        "muted" => "Muted text",
        "faint" => "Faint text",
        "disabled" => "Disabled",
        "accent" => "Accent",
        "selection" => "Selection",
        "selection_inactive" => "Selection, inactive panel",
        "selected_text" => "Selected text",
        "hover" => "Hover",
        "folder" => "Folder icon",
        "folder_edge" => "Folder icon outline",
        "file_icon" => "File icon",
        "added" => "Added",
        "removed" => "Removed",
        "changed" => "Changed",
        "error" => "Error",
        _ => "",
    }
}

// ------------------------------------------------- contrast and OKLab --

/// Relative luminance (WCAG).
pub fn luminance(c: Color32) -> f32 {
    let f = |v: u8| {
        let v = f32::from(v) / 255.0;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * f(c.r()) + 0.7152 * f(c.g()) + 0.0722 * f(c.b())
}

/// Contrast ratio (WCAG), 1 to 21.
pub fn contrast(a: Color32, b: Color32) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// `top` painted over the opaque `under`.
pub fn over(top: Color32, under: Color32) -> Color32 {
    if top.a() == 255 {
        return top;
    }
    let k = 1.0 - f32::from(top.a()) / 255.0;
    // Premultiplied: top's channels already carry its alpha.
    let mix = |t: u8, u: u8| (f32::from(t) + f32::from(u) * k).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgb(mix(top.r(), under.r()), mix(top.g(), under.g()), mix(top.b(), under.b()))
}

/// A color in OKLab: `l` lightness 0–1, `a` and `b` its hue and chroma.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Lab {
    pub l: f32,
    pub a: f32,
    pub b: f32,
}

fn linear(v: u8) -> f32 {
    let c = f32::from(v) / 255.0;
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

fn gamma(x: f32) -> u8 {
    let x = x.clamp(0.0, 1.0);
    let v = if x <= 0.003_130_8 { 12.92 * x } else { 1.055 * x.powf(1.0 / 2.4) - 0.055 };
    (v * 255.0).round().clamp(0.0, 255.0) as u8
}

/// The color (its alpha ignored) in OKLab.
pub fn to_lab(c: Color32) -> Lab {
    let [r, g, b, _] = c.to_srgba_unmultiplied();
    let (r, g, b) = (linear(r), linear(g), linear(b));
    let l = (0.412_221_47 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
    let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
    let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
    Lab {
        l: 0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
        a: 1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        b: 0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
    }
}

/// The OKLab color as sRGB, with `alpha`; out-of-gamut channels clamped.
pub fn from_lab(c: Lab, alpha: u8) -> Color32 {
    let [r, g, b] = linear_rgb(c);
    Color32::from_rgba_unmultiplied(gamma(r), gamma(g), gamma(b), alpha)
}

/// The OKLab color in linear sRGB, unclamped.
fn linear_rgb(c: Lab) -> [f32; 3] {
    let l = (c.l + 0.396_337_78 * c.a + 0.215_803_76 * c.b).powi(3);
    let m = (c.l - 0.105_561_346 * c.a - 0.063_854_17 * c.b).powi(3);
    let s = (c.l - 0.089_484_18 * c.a - 1.291_485_5 * c.b).powi(3);
    [
        4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s,
        -1.268_438 * l + 2.609_757_4 * m - 0.341_319_38 * s,
        -0.004_196_086_3 * l - 0.703_418_6 * m + 1.707_614_7 * s,
    ]
}

/// The color with OKLab lightness `l` and its hue, its chroma lowered as
/// far as needed to stay inside sRGB. (`with_lightness` clips instead,
/// which can turn a saturated color's hue: Midnight's blue accent, made
/// light, went cyan.)
pub fn with_lightness_in_gamut(c: Color32, l: f32) -> Color32 {
    let lab = to_lab(c);
    let alpha = c.to_srgba_unmultiplied()[3];
    let at = |k: f32| Lab { l: l.clamp(0.0, 1.0), a: lab.a * k, b: lab.b * k };
    let inside = |k: f32| linear_rgb(at(k)).iter().all(|v| (-1e-4..=1.0 + 1e-4).contains(v));
    if inside(1.0) {
        return from_lab(at(1.0), alpha);
    }
    // Grey (no chroma) is always inside.
    let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
    for _ in 0..16 {
        let mid = (lo + hi) / 2.0;
        if inside(mid) { lo = mid } else { hi = mid }
    }
    from_lab(at(lo), alpha)
}

/// The color with OKLab lightness `l`, its hue kept.
pub fn with_lightness(c: Color32, l: f32) -> Color32 {
    let lab = to_lab(c);
    from_lab(Lab { l: l.clamp(0.0, 1.0), ..lab }, c.to_srgba_unmultiplied()[3])
}

/// `a` moved towards `b` by `t` (0–1) in OKLab; opaque.
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let (x, y) = (to_lab(a), to_lab(b));
    from_lab(Lab { l: x.l + (y.l - x.l) * t, a: x.a + (y.a - x.a) * t, b: x.b + (y.b - x.b) * t }, 255)
}

/// How far apart two colors look (OKLab distance).
pub fn distance(a: Color32, b: Color32) -> f32 {
    let (x, y) = (to_lab(a), to_lab(b));
    ((x.l - y.l).powi(2) + (x.a - y.a).powi(2) + (x.b - y.b).powi(2)).sqrt()
}

/// `fg` made just light or dark enough (away from `bg`, its hue kept) to
/// reach `target` contrast on `bg`; as it is if it does already, and as
/// close as it gets if it can't.
pub fn fix_contrast(fg: Color32, bg: Color32, target: f32) -> Color32 {
    let up = to_lab(bg).l < 0.5;
    let mut l = to_lab(fg).l;
    let mut c = fg;
    while contrast(c, bg) < target && (0.0..=1.0).contains(&l) {
        l += if up { 0.005 } else { -0.005 };
        c = with_lightness(fg, l);
    }
    c
}

/// `fg` made to reach `target` contrast on each of `surfaces` (all on one
/// side of it in lightness, as a theme's are): moved away from them, its
/// hue kept.
pub fn reach(fg: Color32, target: f32, surfaces: &[Color32]) -> Color32 {
    let mut c = fg;
    // Twice round: a later surface can move it past an earlier one's
    // target, never back under it, but the loop is cheap and makes sure.
    for _ in 0..2 {
        for &s in surfaces {
            let up = to_lab(s).l < 0.5;
            let mut l = to_lab(c).l;
            while contrast(c, s) < target && (0.0..=1.0).contains(&l) {
                l += if up { 0.005 } else { -0.005 };
                // Always from `fg`: its chroma, lowered only as each
                // lightness needs.
                c = with_lightness_in_gamut(fg, l);
            }
        }
    }
    c
}

/// A see-through color `k` times as opaque (at most fully); an opaque one
/// as it is.
fn stronger(c: Color32, k: f32) -> Color32 {
    let [r, g, b, a] = c.to_srgba_unmultiplied();
    Color32::from_rgba_unmultiplied(r, g, b, (f32::from(a) * k).round().min(255.0) as u8)
}

/// Simple editing: `base` with a new accent and background, and the colors
/// that go with them worked out (tuned against the built-in themes).
pub fn derive(base: &Theme, accent: Color32, bg: Color32) -> Theme {
    let dark = base.dark;
    let g = to_lab(bg);
    let shift = |dl: f32, chroma: f32| from_lab(Lab { l: (g.l + dl).clamp(0.0, 1.0), a: g.a * chroma, b: g.b * chroma }, 255);
    let mut t = base.clone();
    t.bg = bg;
    t.panel = shift(0.045, 1.0);
    t.raised = if dark { shift(0.08, 1.0) } else { t.panel };
    t.border = if dark { shift(0.15, 1.2) } else { shift(-0.08, 1.4) };
    t.accent = accent;
    t.selection = mix(t.panel, accent, if dark { 0.13 } else { 0.10 });
    let al = to_lab(accent).l;
    t.selected_text = fix_contrast(with_lightness(accent, al + if dark { 0.06 } else { -0.06 }), t.selection, 4.6);
    t.border_active = fix_contrast(with_lightness(accent, al + if dark { -0.12 } else { 0.10 }), bg, 3.0);
    t
}

/// What a contrast check found: `fg` (a color key) on `bg` (one) reaches
/// `ratio`, short of `needed`.
#[derive(Clone, Debug, PartialEq)]
pub struct Shortfall {
    pub fg: &'static str,
    pub bg: &'static str,
    pub ratio: f32,
    pub needed: f32,
}

/// The contrast rules the built-in themes meet: text colors 4.5:1 and
/// indicators 3:1 on the background, the panel and the selection.
/// Translucent colors are left out.
pub fn shortfalls(t: &Theme) -> Vec<Shortfall> {
    let surfaces: [(&'static str, Color32); 3] =
        [("bg", t.bg), ("panel", t.panel), ("selection", over(t.selection, t.panel))];
    // The active panel's border goes around the panel, never on the
    // selection: that pair is never seen.
    let rules: [(&'static str, f32); 9] = [
        ("text", 4.5), ("muted", 4.5), ("faint", 4.5), ("accent", 4.5), ("selected_text", 4.5), ("error", 4.5),
        ("border_active", 3.0), ("file_icon", 3.0), ("folder", 3.0),
    ];
    let mut out = Vec::new();
    for (fg, needed) in rules {
        let color = if fg == "folder" { t.folder_edge.unwrap_or(t.folder) } else { t.color(fg).unwrap_or(t.text) };
        if color.a() != 255 {
            continue;
        }
        for (bg, surface) in surfaces {
            if surface.a() != 255 || (fg == "border_active" && bg == "selection") {
                continue;
            }
            let ratio = contrast(color, surface);
            if ratio < needed {
                out.push(Shortfall { fg, bg, ratio, needed });
            }
        }
    }
    out
}

/// Colors used for custom painting.
///
/// Built-in palette contrast (WCAG 2.2 AA) is checked for drawn pairs: text
/// colors (`text`, `muted`, `faint`, `error`, `accent`) reach 4.5:1 on
/// `panel`, `bg` and on a selected row; `border_active` and `accent` (cursor
/// outline) reach 3:1 as non-text indicators, and so do icons (the light
/// folder through its `folder_edge`).
#[derive(Clone, Debug, PartialEq)]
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
    /// (markers in these colors reach 3:1; rows and cells get light tints).
    pub added: Color32,
    pub removed: Color32,
    pub changed: Color32,
    /// The contrast theme (Windows High Contrast) this palette was made
    /// from, when it was: painting then keeps to its colors.
    pub high_contrast: Option<Contrast>,
    /// This is a theme's more-contrast variant: painting makes its tints
    /// stronger and its outlines wider.
    pub more_contrast: bool,
}

impl Theme {
    pub fn dark() -> Self {
        Theme {
            dark: true,
            bg: Color32::from_rgb(0x12, 0x14, 0x18),
            panel: Color32::from_rgb(0x1a, 0x1d, 0x23),
            raised: Color32::from_rgb(0x22, 0x26, 0x2e),
            border: Color32::from_rgb(0x2a, 0x2e, 0x37),
            // A touch lighter than the original #4267ab, for 3:1 on popups.
            border_active: Color32::from_rgb(0x49, 0x6f, 0xb3),
            disabled: Color32::from_rgb(0x4a, 0x4f, 0x5a),
            text: Color32::from_rgb(0xdc, 0xdf, 0xe5),
            muted: Color32::from_rgb(0xa1, 0xa5, 0xaf),
            faint: Color32::from_rgb(0x97, 0x9c, 0xa8),
            // A touch lighter than the original #5b9bff, for 4.5:1 on the
            // selection (as the other themes have).
            accent: Color32::from_rgb(0x5d, 0x9d, 0xff),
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
            high_contrast: None,
            more_contrast: false,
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
            // A touch darker than the original #0e5ef3, for 4.5:1 on the
            // selection (as the other themes have).
            accent: Color32::from_rgb(0x08, 0x5a, 0xef),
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
            high_contrast: None,
            more_contrast: false,
        }
    }

    /// The palette of a contrast theme: its colors only, with no tints,
    /// no see-through colors and no shades in between.
    pub fn high_contrast(c: &Contrast) -> Self {
        let text = c.window_text;
        Theme {
            dark: contrast(c.window, Color32::BLACK) < contrast(c.window, Color32::WHITE),
            bg: c.window,
            panel: c.window,
            raised: c.window,
            border: text,
            border_active: c.highlight,
            disabled: c.gray_text,
            text,
            muted: text,
            faint: text,
            accent: c.hot_light,
            selection: c.highlight,
            selection_inactive: c.gray_text,
            selected_text: c.highlight,
            hover: Color32::TRANSPARENT,
            folder: text,
            folder_edge: None,
            file_icon: text,
            // Errors are worded and compare markers are symbols, so neither
            // needs a color of its own (a contrast theme has none to give).
            error: text,
            added: text,
            removed: text,
            changed: text,
            high_contrast: Some(*c),
            more_contrast: false,
        }
    }

    /// The theme's more-contrast variant, for those who ask for more
    /// contrast than the standard themes' WCAG AA. Its surfaces stay as
    /// they are, so it still looks like itself; every other color moves
    /// only in lightness (OKLab, its hue kept), away from the surfaces it
    /// is drawn on, just far enough:
    ///
    /// - text, selected text, errors and the accent: 7:1 (WCAG AAA) on the
    ///   background, the panel and the selection; muted and faint text
    ///   6:1, a step below text;
    /// - borders 3:1, the active panel's border 4.5:1, disabled 3:1;
    /// - icons and the compare colors 4.5:1 (the folder through an edge);
    /// - the selection opaque, its lightness half as far again from the
    ///   panel's, and the see-through hover and inactive selection twice
    ///   as strong.
    ///
    /// A variant, or a contrast theme's palette, is returned as it is.
    pub fn with_more_contrast(&self) -> Theme {
        if self.more_contrast || self.high_contrast.is_some() {
            return self.clone();
        }
        let mut t = self.clone();
        t.more_contrast = true;
        // Its lightness 1.5 times as far from the panel's, its hue kept.
        let selection = over(t.selection, t.panel);
        let (lp, ls) = (to_lab(t.panel).l, to_lab(selection).l);
        t.selection = with_lightness_in_gamut(selection, lp + (ls - lp) * 1.5);
        t.selection_inactive = stronger(t.selection_inactive, 2.0);
        t.hover = stronger(t.hover, 2.0);
        let text_on = [t.bg, t.panel, t.selection];
        let around = [t.bg, t.panel];
        for (c, target) in [
            (&mut t.text, 7.0),
            (&mut t.selected_text, 7.0),
            (&mut t.error, 7.0),
            (&mut t.accent, 7.0),
            (&mut t.muted, 6.0),
            (&mut t.faint, 6.0),
            (&mut t.file_icon, 4.5),
        ] {
            *c = reach(*c, target, &text_on);
        }
        for (c, target) in [
            (&mut t.border, 3.0),
            (&mut t.border_active, 4.5),
            (&mut t.added, 4.5),
            (&mut t.removed, 4.5),
            (&mut t.changed, 4.5),
        ] {
            *c = reach(*c, target, &around);
        }
        t.disabled = reach(t.disabled, 3.0, &[t.panel]);
        // The folder keeps its color; an edge, made or made darker (or
        // lighter), gives its outline the contrast.
        let edge = reach(t.folder_edge.unwrap_or(t.folder), 4.5, &text_on);
        if edge != t.folder {
            t.folder_edge = Some(edge);
        }
        t
    }

    /// The theme as shown: its more-contrast variant when `more`. Worked out
    /// once and remembered, as it is asked for every frame (Settings'
    /// previews).
    pub fn contrasted(&self, more: bool) -> Theme {
        use std::cell::RefCell;
        thread_local! {
            static MADE: RefCell<Vec<(Theme, Theme)>> = const { RefCell::new(Vec::new()) };
        }
        if !more {
            return self.clone();
        }
        MADE.with_borrow_mut(|made| {
            if let Some((_, variant)) = made.iter().find(|(from, _)| from == self) {
                return variant.clone();
            }
            let variant = self.with_more_contrast();
            if made.len() >= 32 {
                made.remove(0);
            }
            made.push((self.clone(), variant.clone()));
            variant
        })
    }

    /// A state's fill (the selection, the cursor, a menu's current item,
    /// hover): a fill, or under High Contrast a 2 px outline in `color`, as
    /// the text on it keeps its own color. Transparent paints nothing.
    pub fn fill(&self, painter: &egui::Painter, rect: egui::Rect, radius: impl Into<CornerRadius>, color: Color32) {
        if color == Color32::TRANSPARENT {
            return;
        }
        if self.high_contrast.is_some() {
            painter.rect_stroke(rect, radius, Stroke::new(2.0_f32, color), egui::StrokeKind::Inside);
        } else {
            painter.rect_filled(rect, radius, color);
        }
    }

    /// A see-through tint of `color`, `k` strong: none under High Contrast,
    /// where what it marks is also shown another way (an outline, a bar, a
    /// symbol or a word).
    /// In a more-contrast variant, half as strong again.
    pub fn tint(&self, color: Color32, k: f32) -> Color32 {
        if self.high_contrast.is_some() {
            Color32::TRANSPARENT
        } else if self.more_contrast {
            color.gamma_multiply((k * 1.5).min(1.0))
        } else {
            color.gamma_multiply(k)
        }
    }

    /// A filled control's color (a Primary or Danger button, a switch that
    /// is on, a ticked box): `color`, or under High Contrast the highlight,
    /// as Windows draws default buttons.
    pub fn strong_fill(&self, color: Color32) -> Color32 {
        self.high_contrast.map_or(color, |c| c.highlight)
    }

    /// Ink on a [`strong_fill`](Self::strong_fill): dark on the dark
    /// themes' light accents, white on the light themes' deep ones
    /// (≥ 4.5:1), or the contrast theme's highlight text.
    pub fn on_strong(&self) -> Color32 {
        match self.high_contrast {
            Some(c) => c.highlight_text,
            None if self.dark => Color32::from_rgb(0x0b, 0x12, 0x20),
            None => Color32::WHITE,
        }
    }

    /// Marks a run of text (a selection, a match): a fill behind it, or
    /// under High Contrast a 2 px line under it, which leaves the text on
    /// the window color it is readable on.
    pub fn text_band(&self, painter: &egui::Painter, rect: egui::Rect, radius: impl Into<CornerRadius>, color: Color32) {
        if self.high_contrast.is_none() {
            painter.rect_filled(rect, radius, color);
        } else if color != Color32::TRANSPARENT {
            let line = egui::Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - 2.0), rect.max);
            painter.rect_filled(line, 0.0, color);
        }
    }

    /// The color of a theme file's key (`folder_edge`: when it has one).
    pub fn color(&self, key: &str) -> Option<Color32> {
        if key == "folder_edge" {
            return self.folder_edge;
        }
        Some(match key {
            "bg" => self.bg,
            "panel" => self.panel,
            "raised" => self.raised,
            "border" => self.border,
            "border_active" => self.border_active,
            "disabled" => self.disabled,
            "text" => self.text,
            "muted" => self.muted,
            "faint" => self.faint,
            "accent" => self.accent,
            "selection" => self.selection,
            "selection_inactive" => self.selection_inactive,
            "selected_text" => self.selected_text,
            "hover" => self.hover,
            "folder" => self.folder,
            "file_icon" => self.file_icon,
            "error" => self.error,
            "added" => self.added,
            "removed" => self.removed,
            "changed" => self.changed,
            _ => return None,
        })
    }

    /// The color of a theme file's key, to change (not `folder_edge`,
    /// which is optional).
    pub fn color_mut(&mut self, key: &str) -> Option<&mut Color32> {
        Some(match key {
            "bg" => &mut self.bg,
            "panel" => &mut self.panel,
            "raised" => &mut self.raised,
            "border" => &mut self.border,
            "border_active" => &mut self.border_active,
            "disabled" => &mut self.disabled,
            "text" => &mut self.text,
            "muted" => &mut self.muted,
            "faint" => &mut self.faint,
            "accent" => &mut self.accent,
            "selection" => &mut self.selection,
            "selection_inactive" => &mut self.selection_inactive,
            "selected_text" => &mut self.selected_text,
            "hover" => &mut self.hover,
            "folder" => &mut self.folder,
            "file_icon" => &mut self.file_icon,
            "error" => &mut self.error,
            "added" => &mut self.added,
            "removed" => &mut self.removed,
            "changed" => &mut self.changed,
            _ => return None,
        })
    }

    fn of(theme: egui::Theme, dark: &Theme, light: &Theme) -> Self {
        match theme {
            egui::Theme::Dark => dark.clone(),
            egui::Theme::Light => light.clone(),
        }
    }

    /// Installs both palettes into egui and applies the preference.
    /// A contrast theme, while one is on, takes the place of both.
    pub fn install(ctx: &egui::Context, mode: ThemeMode, dark: &Theme, light: &Theme) {
        if let Some(c) = crate::system::high_contrast() {
            let hc = Theme::high_contrast(&c);
            let kind = if hc.dark { egui::Theme::Dark } else { egui::Theme::Light };
            for t in [egui::Theme::Dark, egui::Theme::Light] {
                ctx.set_style_of(t, hc.style(kind));
            }
        } else {
            for t in [egui::Theme::Dark, egui::Theme::Light] {
                ctx.set_style_of(t, Theme::of(t, dark, light).style(t));
            }
        }
        ctx.set_theme(mode.preference());
    }

    /// The palette for the theme egui is currently using: the contrast
    /// theme's, while one is on.
    pub fn current(ctx: &egui::Context, dark: &Theme, light: &Theme) -> Self {
        match crate::system::high_contrast() {
            Some(c) => Theme::high_contrast(&c),
            None => Theme::of(ctx.theme(), dark, light),
        }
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
        // Links (a Fix, a Reset them) in the theme's accent, not egui's blue.
        v.hyperlink_color = self.accent;
        v.selection.stroke = Stroke::new(1.0_f32, self.text);
        v.widgets.noninteractive.fg_stroke.color = self.text;
        v.widgets.noninteractive.bg_stroke.color = self.border;
        v.widgets.inactive.fg_stroke.color = self.text;
        // egui's own buttons, menus and combo boxes as the dialogs' plain
        // buttons are (`dialog::plain_fill`): no fill but under the pointer,
        // the theme's border, its text. (`bg_fill` stays: scroll bars use it.)
        let border = Stroke::new(1.0_f32, self.border);
        let pressed = self.hover.lerp_to_gamma(self.text, 0.12);
        v.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
        v.widgets.inactive.bg_stroke = border;
        for (w, fill) in [
            (&mut v.widgets.hovered, self.hover),
            (&mut v.widgets.open, self.hover),
            (&mut v.widgets.active, pressed),
        ] {
            w.weak_bg_fill = fill;
            w.bg_stroke = border;
            w.fg_stroke.color = self.text;
        }

        style.text_styles.insert(TextStyle::Body, FontId::proportional(14.0));
        style.text_styles.insert(TextStyle::Button, FontId::proportional(14.0));
        style.text_styles.insert(TextStyle::Small, FontId::proportional(11.5));
        style.spacing.item_spacing = egui::vec2(8.0, 4.0);
        if let Some(c) = &self.high_contrast {
            high_contrast_style(&mut style, c);
        }
        if self.more_contrast {
            // Outlines (at the variant's stronger border) do their job.
            style.visuals.window_shadow = egui::Shadow::NONE;
            style.visuals.popup_shadow = egui::Shadow::NONE;
        }
        if crate::system::reduce_motion() {
            style.animation_time = 0.0;
            style.scroll_animation = egui::style::ScrollAnimation::none();
        }
        crate::caret::style(&mut style);
        style
    }
}

/// egui's own widgets in a contrast theme's colors: no fills but the
/// selection's, outlines in the text color (the link color under the
/// pointer, the highlight when pressed or open), solid scroll bars, no
/// shadows.
fn high_contrast_style(style: &mut Style, c: &Contrast) {
    let line = |color: Color32| Stroke::new(1.0_f32, color);
    let v = &mut style.visuals;
    v.weak_text_color = Some(c.window_text);
    v.hyperlink_color = c.hot_light;
    // egui draws selected text in `selection.stroke`'s color.
    v.selection.bg_fill = c.highlight;
    v.selection.stroke = line(c.highlight_text);
    v.text_edit_bg_color = Some(c.window);
    v.code.bg_color = c.window;
    v.code.stroke = line(c.window_text);
    v.code.text_color = Some(c.window_text);
    v.warn_fg_color = c.window_text;
    v.error_fg_color = c.window_text;
    v.window_shadow = egui::Shadow::NONE;
    v.popup_shadow = egui::Shadow::NONE;
    v.window_stroke = line(c.window_text);
    v.text_cursor.stroke.color = c.window_text;
    for (w, edge) in [
        (&mut v.widgets.noninteractive, c.window_text),
        (&mut v.widgets.inactive, c.window_text),
        (&mut v.widgets.hovered, c.hot_light),
        (&mut v.widgets.active, c.highlight),
        (&mut v.widgets.open, c.highlight),
    ] {
        w.bg_fill = c.window;
        w.weak_bg_fill = Color32::TRANSPARENT;
        w.bg_stroke = line(edge);
        w.fg_stroke = line(c.window_text);
    }
    // Scroll bars: the handle in the text color, always fully drawn.
    let s = &mut style.spacing.scroll;
    s.foreground_color = true;
    s.dormant_handle_opacity = 1.0;
    s.active_handle_opacity = 1.0;
    s.interact_handle_opacity = 1.0;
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
        for id in ThemeId::ALL {
            let t = id.palette();
            // The selection as drawn: over the panel (Midnight's is translucent).
            let selection = over(t.selection, t.panel);
            for (surface, bg) in [("background", t.bg), ("panel", t.panel), ("popup", t.raised), ("selection", selection)] {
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
                    // The active panel's border is never drawn on the selection.
                    if role == "active border" && surface == "selection" {
                        continue;
                    }
                    let ratio = contrast(fg, bg);
                    assert!(ratio >= 3.0, "{id:?}: {role} on {surface}: {ratio:.2}");
                }
            }
        }
    }

    #[test]
    fn simple_editing_comes_close_to_the_built_in_themes() {
        for id in ThemeId::ALL {
            let t = id.palette();
            let d = derive(&t, t.accent, t.bg);
            assert!(contrast(d.selected_text, d.selection) >= 4.5, "{id:?}: selected text");
            assert!(contrast(d.border_active, d.bg) >= 3.0, "{id:?}: active border");
            if id == ThemeId::NortonCommander {
                continue; // its cyan borders and white selection are its own
            }
            for key in ["panel", "raised", "border", "selection", "selected_text"] {
                let (mine, theirs) = (d.color(key).unwrap(), t.color(key).unwrap());
                if theirs.a() != 255 {
                    continue;
                }
                assert!(distance(mine, theirs) < 0.06, "{id:?}: {key} {} vs {}", hex(mine), hex(theirs));
            }
            assert!(distance(d.border_active, t.border_active) < 0.09, "{id:?}: border_active");
        }
    }

    #[test]
    fn oklab_round_trips_and_fixes_keep_the_hue() {
        for c in [Color32::from_rgb(0x85, 0x40, 0x0a), Color32::from_rgb(0x5b, 0x9b, 0xff), Color32::WHITE, Color32::BLACK] {
            let back = from_lab(to_lab(c), 255);
            for (a, b) in [(c.r(), back.r()), (c.g(), back.g()), (c.b(), back.b())] {
                assert!(a.abs_diff(b) <= 1, "{} vs {}", hex(c), hex(back));
            }
        }
        let bg = Color32::from_rgb(0x20, 0x37, 0x2b);
        let fg = Color32::from_rgb(0x4d, 0x9d, 0x70);
        let fixed = fix_contrast(fg, bg, 4.5);
        assert!(contrast(fixed, bg) >= 4.5);
        let (a, b) = (to_lab(fg), to_lab(fixed));
        assert!((a.a.atan2(a.b) - b.a.atan2(b.b)).abs() < 0.1, "hue kept");
        assert_eq!(fix_contrast(Color32::WHITE, bg, 4.5), Color32::WHITE, "already enough");
        assert_eq!(over(Color32::from_rgba_unmultiplied(255, 255, 255, 0), bg), bg);
    }

    #[test]
    fn theme_files_hold_only_what_differs_from_the_base() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.toml");
        let mut choice = ThemeChoice::builtin(ThemeId::Sand);
        choice.source = ThemeSource::File(path.clone());
        choice.name = "Paper \"one\"".into();
        let text = choice.to_toml(ThemeId::Sand);
        assert!(!text.contains("[colors]"), "{text}");
        choice.palette.accent = Color32::from_rgb(1, 2, 3);
        choice.palette.hover = Color32::from_rgba_unmultiplied(0, 0, 0, 0x10);
        choice.palette.folder_edge = None;
        let text = choice.to_toml(ThemeId::Sand);
        std::fs::write(&path, &text).unwrap();
        let back = ThemeChoice::load(&path).unwrap();
        assert_eq!(back.name, "Paper \"one\"");
        assert_eq!(back.base, Some(ThemeId::Sand));
        assert_eq!(back.palette, choice.palette, "{text}");
        assert_eq!(text.matches(" = \"#").count(), 2, "accent and hover only: {text}");
        assert!(text.contains("folder_edge = \"none\""), "{text}");
        assert!(shortfalls(&ThemeId::Sand.palette()).is_empty());
        let mut poor = ThemeId::Sand.palette();
        poor.muted = poor.panel;
        assert!(shortfalls(&poor).iter().any(|s| s.fg == "muted" && s.bg == "panel"));
    }

    #[test]
    fn mode_roundtrip() {
        for m in [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark] {
            assert_eq!(ThemeMode::parse(m.as_str()), Some(m));
        }
        assert_eq!(ThemeMode::parse(" Dark "), Some(ThemeMode::Dark));
        assert_eq!(ThemeMode::parse("blue"), None);
    }

    #[test]
    fn contrast_themes_use_only_their_own_colors() {
        use crate::system::stock;
        for c in stock::ALL {
            let t = Theme::high_contrast(&c);
            let own = [
                c.window, c.window_text, c.highlight, c.highlight_text, c.button_face, c.button_text,
                c.gray_text, c.hot_light, Color32::TRANSPARENT,
            ];
            for key in COLOR_KEYS {
                if let Some(color) = t.color(key) {
                    assert!(own.contains(&color), "{key} = {} is not one of the system's colors", hex(color));
                }
            }
            assert_eq!(t.folder_edge, None);
            for fg in [t.text, t.accent, t.selected_text] {
                assert!(contrast(fg, t.panel) >= 4.5, "{} on {}", hex(fg), hex(t.panel));
            }
            assert!(contrast(t.disabled, t.panel) >= 3.0);
            assert!(contrast(t.on_strong(), t.strong_fill(t.accent)) >= 4.5);
            assert_eq!(t.tint(t.accent, 0.3), Color32::TRANSPARENT);
        }
        assert!(Theme::high_contrast(&stock::NIGHT_SKY).dark);
        assert!(!Theme::high_contrast(&stock::DESERT).dark);
        // Without one: the tints and fills of before.
        let midnight = ThemeId::Midnight.palette();
        assert_eq!(midnight.tint(midnight.accent, 0.3), midnight.accent.gamma_multiply(0.3));
        assert_eq!(midnight.strong_fill(midnight.error), midnight.error);
        assert_eq!(midnight.on_strong(), Color32::from_rgb(0x0b, 0x12, 0x20));
        assert_eq!(ThemeId::Daylight.palette().on_strong(), Color32::WHITE);
    }

    #[test]
    fn a_contrast_theme_takes_the_place_of_the_chosen_ones() {
        let ctx = egui::Context::default();
        let (dark, light) = (ThemeId::Forest.palette(), ThemeId::Sand.palette());
        crate::system::set_for_test(false, Some(crate::system::stock::NIGHT_SKY));
        Theme::install(&ctx, ThemeMode::Light, &dark, &light);
        let current = Theme::current(&ctx, &dark, &light);
        assert_eq!(current, Theme::high_contrast(&crate::system::stock::NIGHT_SKY));
        for t in [egui::Theme::Dark, egui::Theme::Light] {
            let style = ctx.style_of(t);
            let v = &style.visuals;
            assert_eq!(v.panel_fill, Color32::BLACK);
            assert!(v.dark_mode);
            assert_eq!(v.selection.bg_fill, crate::system::stock::NIGHT_SKY.highlight);
            assert_eq!(v.selection.stroke.color, crate::system::stock::NIGHT_SKY.highlight_text);
            assert_eq!(v.window_shadow, egui::Shadow::NONE);
            assert_eq!(v.widgets.hovered.bg_stroke.color, crate::system::stock::NIGHT_SKY.hot_light);
            assert!(style.animation_time > 0.0, "motion is not reduced here");
        }
        // Off again: the chosen themes.
        crate::system::set_for_test(false, None);
        Theme::install(&ctx, ThemeMode::Light, &dark, &light);
        assert_eq!(ctx.style_of(egui::Theme::Light).visuals.panel_fill, light.bg);
    }

    #[test]
    fn reduced_motion_turns_off_egui_animations() {
        let ctx = egui::Context::default();
        let (dark, light) = (ThemeId::Midnight.palette(), ThemeId::Daylight.palette());
        crate::system::set_for_test(true, None);
        Theme::install(&ctx, ThemeMode::Dark, &dark, &light);
        let style = ctx.style_of(egui::Theme::Dark);
        assert_eq!(style.animation_time, 0.0);
        assert_eq!(style.scroll_animation, egui::style::ScrollAnimation::none());
        crate::system::set_for_test(false, None);
        Theme::install(&ctx, ThemeMode::Dark, &dark, &light);
        assert!(ctx.style_of(egui::Theme::Dark).animation_time > 0.0);
    }

    /// The rules of `with_more_contrast`, checked on a variant.
    fn more_contrast_shortfalls(t: &Theme) -> Vec<String> {
        let text_on = [("bg", t.bg), ("panel", t.panel), ("selection", t.selection)];
        let around = [("bg", t.bg), ("panel", t.panel)];
        let folder = t.folder_edge.unwrap_or(t.folder);
        let mut out = Vec::new();
        // A color key, its color, the contrast it needs, on what.
        type Rule<'a> = (&'a str, Color32, f32, &'a [(&'a str, Color32)]);
        let rules: [Rule<'_>; 14] = [
            ("text", t.text, 7.0, &text_on),
            ("selected_text", t.selected_text, 7.0, &text_on),
            ("error", t.error, 7.0, &text_on),
            ("accent", t.accent, 7.0, &text_on),
            ("muted", t.muted, 6.0, &text_on),
            ("faint", t.faint, 6.0, &text_on),
            ("file_icon", t.file_icon, 4.5, &text_on),
            ("folder", folder, 4.5, &text_on),
            ("border", t.border, 3.0, &around),
            ("border_active", t.border_active, 4.5, &around),
            ("added", t.added, 4.5, &around),
            ("removed", t.removed, 4.5, &around),
            ("changed", t.changed, 4.5, &around),
            ("disabled", t.disabled, 3.0, &[("panel", t.panel)]),
        ];
        for (fg, color, needed, surfaces) in rules {
            for (bg, surface) in surfaces {
                let ratio = contrast(color, *surface);
                if ratio < needed {
                    out.push(format!("{fg} on {bg}: {ratio:.2} < {needed}"));
                }
            }
        }
        out
    }

    /// The OKLab hue angle, when there is enough chroma to have one.
    fn hue(c: Color32) -> Option<f32> {
        let lab = to_lab(c);
        (lab.a.hypot(lab.b) > 0.03).then(|| lab.b.atan2(lab.a))
    }

    #[test]
    fn more_contrast_meets_its_rules_and_keeps_the_look() {
        let odd = derive(&ThemeId::Daylight.palette(), Color32::from_rgb(0xff, 0x88, 0x00), Color32::from_rgb(0xf0, 0xf8, 0xe0));
        let odd_dark = derive(&ThemeId::Midnight.palette(), Color32::from_rgb(0xff, 0x40, 0xa0), Color32::from_rgb(0x20, 0x10, 0x30));
        let themes = ThemeId::ALL.map(|id| (id.label().to_owned(), id.palette()));
        for (name, t) in themes.into_iter().chain([("orange on green".to_owned(), odd), ("pink on purple".to_owned(), odd_dark)]) {
            let more = t.with_more_contrast();
            assert!(more.more_contrast && !t.more_contrast, "{name}");
            assert_eq!(more_contrast_shortfalls(&more), Vec::<String>::new(), "{name}");
            // Its surfaces as they were; its hues too (within a few degrees).
            assert_eq!((more.bg, more.panel, more.raised), (t.bg, t.panel, t.raised), "{name}");
            for key in COLOR_KEYS {
                let (Some(a), Some(b)) = (t.color(key), more.color(key)) else { continue };
                // See-through ones are made opaque or stronger: their hue
                // is not the point.
                if a.a() < 255 {
                    continue;
                }
                if let (Some(h1), Some(h2)) = (hue(a), hue(b)) {
                    let d = (h2 - h1 + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU) - std::f32::consts::PI;
                    assert!(d.abs() < 3f32.to_radians(), "{name}: {key} turned {:.1}°", d.to_degrees());
                }
            }
            // The selection is opaque now; the see-through ones stronger.
            assert_eq!(more.selection.a(), 255, "{name}");
            assert!(more.hover.a() >= t.hover.a(), "{name}");
            // Once is enough: a variant's variant is itself.
            assert_eq!(more.with_more_contrast(), more, "{name}");
            assert_eq!(t.contrasted(true), more, "{name}");
            assert_eq!(t.contrasted(false), t, "{name}");
        }
        // Painting: stronger tints, no shadows.
        let more = ThemeId::Midnight.palette().with_more_contrast();
        assert_eq!(more.tint(more.accent, 0.2), more.accent.gamma_multiply(0.3));
        assert_eq!(more.tint(more.accent, 0.9), more.accent);
        // A contrast theme stays as it is.
        let hc = Theme::high_contrast(&crate::system::stock::NIGHT_SKY);
        assert_eq!(hc.with_more_contrast(), hc);
    }

    #[test]
    fn gamut_aware_lightness_keeps_the_hue() {
        let blue = Color32::from_rgb(0x5d, 0x9d, 0xff);
        for l in [0.2, 0.5, 0.85, 0.95] {
            let c = with_lightness_in_gamut(blue, l);
            assert!((to_lab(c).l - l).abs() < 0.01, "lightness {l}");
            if let (Some(a), Some(b)) = (hue(blue), hue(c)) {
                assert!((a - b).abs() < 2f32.to_radians(), "lightness {l}: hue moved");
            }
        }
    }

    #[test]
    fn more_contrast_when_set_or_asked_for() {
        assert!(more_contrast(true));
        assert!(!more_contrast(false));
        crate::system::set_more_contrast_for_test(true);
        assert!(more_contrast(false), "the system asks for it");
        assert!(more_contrast(true));
        crate::system::set_more_contrast_for_test(false);
    }
}
