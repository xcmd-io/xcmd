//! Light and dark colour palettes, and the user's theme preference.
//!
//! Both palettes are installed into egui up front (`set_style_of`), and egui
//! picks the active one from the preference: Light, Dark, or System — which
//! follows the OS setting, including changes while xcmd is running. Each frame
//! the app asks egui which theme is in effect and paints with the matching
//! [`Theme`] palette.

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

/// Colours used for custom painting.
///
/// Contrast (WCAG 2.2 AA) is checked for every pair actually drawn: text
/// colours (`text`, `muted`, `faint`, `error`, `accent`) reach 4.5:1 on
/// `panel`, `bg` and on a selected row; `border_active` and `accent` (cursor
/// outline) reach 3:1 as non-text indicators, and so do icons (the light
/// folder through its `folder_edge`).
#[derive(Clone)]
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

    fn of(theme: egui::Theme) -> Self {
        match theme {
            egui::Theme::Dark => Theme::dark(),
            egui::Theme::Light => Theme::light(),
        }
    }

    /// Installs both palettes into egui and applies the preference.
    pub fn install(ctx: &egui::Context, mode: ThemeMode) {
        for t in [egui::Theme::Dark, egui::Theme::Light] {
            ctx.set_style_of(t, Theme::of(t).style(t));
        }
        ctx.set_theme(mode.preference());
    }

    /// The palette for the theme egui is currently using.
    pub fn current(ctx: &egui::Context) -> Self {
        Theme::of(ctx.theme())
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
    use super::ThemeMode;

    #[test]
    fn mode_roundtrip() {
        for m in [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark] {
            assert_eq!(ThemeMode::parse(m.as_str()), Some(m));
        }
        assert_eq!(ThemeMode::parse(" Dark "), Some(ThemeMode::Dark));
        assert_eq!(ThemeMode::parse("blue"), None);
    }
}
