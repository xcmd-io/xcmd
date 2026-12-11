use std::collections::BTreeSet;

use eframe::egui::{self, FontData, FontDefinitions, FontFamily, FontId, FontTweak, TextStyle};
use fontdb::{Database, Family, Query};

pub const DEFAULT_FILE_SIZE: f32 = 13.5;
pub const MIN_FILE_SIZE: f32 = 8.0;
pub const MAX_FILE_SIZE: f32 = 48.0;

pub struct SystemFonts {
    db: Database,
    definitions: FontDefinitions,
    pub families: Vec<String>,
    /// The families with a monospaced face (fixed-width).
    pub monospace: BTreeSet<String>,
    /// The family loaded as Settings' preview font, if any.
    preview: Option<String>,
}

/// The one preview font's name in egui's font definitions.
const PREVIEW: &str = "file-list-preview";

pub fn file_list_style() -> TextStyle {
    TextStyle::Name("file-list".into())
}

pub fn apply_file_list(ctx: &egui::Context, font: &FontId) {
    ctx.all_styles_mut(|style| {
        style.text_styles.insert(file_list_style(), font.clone());
    });
    ctx.request_repaint();
}

impl SystemFonts {
    pub fn file_list_font(&mut self, ctx: &egui::Context, family: &str, size: f32) -> Result<FontId, String> {
        if !size.is_finite() || !(MIN_FILE_SIZE..=MAX_FILE_SIZE).contains(&size) {
            return Err(format!("Font size must be between {MIN_FILE_SIZE} and {MAX_FILE_SIZE} points"));
        }
        if family.is_empty() {
            return Ok(FontId::proportional(size));
        }
        let name = format!("file-list:{family}");
        let font_family = FontFamily::Name(name.clone().into());
        if !self.definitions.families.contains_key(&font_family) {
            let fallback = self.definitions.families[&FontFamily::Proportional].clone();
            if !add_system_font(&self.db, &mut self.definitions, font_family.clone(), &[Family::Name(family)], &name) {
                return Err(format!("Cannot load font family: {family}"));
            }
            self.definitions.families.get_mut(&font_family).unwrap().extend(fallback);
            ctx.set_fonts(self.definitions.clone());
        }
        Ok(FontId::new(size, font_family))
    }

    /// `family` at `size`, to preview it in Settings without choosing it:
    /// the file list's font if it is loaded, else the one preview font, which
    /// replaces the one before (moving through the list doesn't keep every
    /// font in memory).
    pub fn preview_font(&mut self, ctx: &egui::Context, family: &str, size: f32) -> Result<FontId, String> {
        let size = size.clamp(MIN_FILE_SIZE, MAX_FILE_SIZE);
        if family.is_empty() {
            return Ok(FontId::proportional(size));
        }
        let loaded = FontFamily::Name(format!("file-list:{family}").into());
        if self.definitions.families.contains_key(&loaded) {
            return Ok(FontId::new(size, loaded));
        }
        let font_family = FontFamily::Name(PREVIEW.into());
        if self.preview.as_deref() != Some(family) {
            self.definitions.families.remove(&font_family);
            self.definitions.font_data.remove(PREVIEW);
            self.preview = None;
            let fallback = self.definitions.families[&FontFamily::Proportional].clone();
            if !add_system_font(&self.db, &mut self.definitions, font_family.clone(), &[Family::Name(family)], PREVIEW) {
                return Err(format!("Cannot load font family: {family}"));
            }
            self.definitions.families.get_mut(&font_family).unwrap().extend(fallback);
            self.preview = Some(family.to_owned());
            ctx.set_fonts(self.definitions.clone());
        }
        Ok(FontId::new(size, font_family))
    }
}

pub fn install(ctx: &egui::Context) -> SystemFonts {
    let mut db = Database::new();
    db.load_system_fonts();

    let mut fonts = FontDefinitions::default();
    #[cfg(target_os = "windows")]
    let proportional = &[Family::Name("Segoe UI"), Family::SansSerif][..];
    #[cfg(target_os = "macos")]
    let proportional = &[Family::Name("Helvetica Neue"), Family::Name("Arial"), Family::SansSerif][..];
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let proportional = &[
        Family::SansSerif,
        Family::Name("DejaVu Sans"),
        Family::Name("Noto Sans"),
        Family::Name("Liberation Sans"),
    ][..];

    #[cfg(target_os = "windows")]
    let monospace = &[Family::Name("Consolas"), Family::Monospace][..];
    #[cfg(target_os = "macos")]
    let monospace = &[Family::Name("Menlo"), Family::Name("Monaco"), Family::Monospace][..];
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let monospace = &[
        Family::Monospace,
        Family::Name("DejaVu Sans Mono"),
        Family::Name("Noto Sans Mono"),
        Family::Name("Liberation Mono"),
    ][..];

    for (family, candidates, name) in [
        (FontFamily::Proportional, proportional, "system-proportional"),
        (FontFamily::Monospace, monospace, "system-monospace"),
    ] {
        if !add_system_font(&db, &mut fonts, family, candidates, name) {
            eprintln!("xcmd: no usable {name} font found; using bundled fonts");
        }
    }
    ctx.set_fonts(fonts.clone());
    let mut families: Vec<_> = db.faces().flat_map(|face| face.families.iter().map(|(name, _)| name.clone())).collect();
    families.sort_by_cached_key(|name| name.to_lowercase());
    families.dedup();
    let monospace = db
        .faces()
        .filter(|face| face.monospaced)
        .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
        .collect();
    SystemFonts { db, definitions: fonts, families, monospace, preview: None }
}

fn add_system_font(
    db: &Database,
    fonts: &mut FontDefinitions,
    family: FontFamily,
    candidates: &[Family<'_>],
    name: &str,
) -> bool {
    for candidate in candidates {
        let Some(id) = db.query(&Query { families: std::slice::from_ref(candidate), ..Default::default() }) else {
            continue;
        };
        let data = db.with_face_data(id, |bytes, index| {
            let face = skrifa::FontRef::from_index(bytes, index).ok()?;
            let mut font = FontData::from_owned(bytes.to_vec()).tweak(center_capitals(&face));
            font.index = index;
            Some(font)
        });
        if let Some(Some(data)) = data {
            fonts.font_data.insert(name.to_owned(), data.into());
            fonts.families.entry(family).or_default().insert(0, name.to_owned());
            return true;
        }
        eprintln!("xcmd: cannot load system font {candidate:?}; trying the next candidate");
    }
    false
}

/// Moves a font's glyphs so that text centered by its line box has its
/// capital letters centered.
///
/// egui's line box is the font's ascent, descent and line gap (the gap all
/// below the text), and fonts place their letters in it differently:
/// Consolas sat about 3 px high in a file list row, Segoe UI a little low.
/// Shifting the glyphs in the font (not where each caller puts its text)
/// fixes every place that centers text by its box at once: galleys, the
/// `*_CENTER` alignments, egui's own buttons and fields, and the terminal's
/// rows. Only the ink moves; the box, so row heights, carets and selections,
/// stays as it was.
fn center_capitals(face: &skrifa::FontRef<'_>) -> FontTweak {
    use skrifa::{instance::{LocationRef, Size}, MetadataProvider};
    let metrics = face.metrics(Size::unscaled(), LocationRef::default());
    let em = metrics.units_per_em as f32;
    // OS/2's cap height; older fonts lack it, so then the H's own height.
    let cap_height = metrics.cap_height.filter(|h| *h > 0.0).or_else(|| {
        let h = face.charmap().map('H')?;
        let bounds = face.glyph_metrics(Size::unscaled(), LocationRef::default()).bounds(h)?;
        Some(bounds.y_max).filter(|y| *y > 0.0)
    });
    let Some(cap_height) = cap_height.filter(|_| em > 0.0) else {
        return FontTweak::default();
    };
    // From the box's middle down to the capitals' middle, in font units
    // (descent is negative).
    let box_middle = (metrics.ascent - metrics.descent + metrics.leading) / 2.0;
    let shift = box_middle - metrics.ascent + cap_height / 2.0;
    // A broken font's numbers must not throw its text out of the box.
    FontTweak { y_offset_factor: (shift / em).clamp(-0.2, 0.2), ..FontTweak::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_list_fonts_load_on_demand_with_fallbacks_and_reject_invalid_choices() {
        let ctx = egui::Context::default();
        let definitions = FontDefinitions::default();
        let fallback = definitions.families[&FontFamily::Proportional].clone();
        let mut db = Database::new();
        db.load_font_data(definitions.font_data["Ubuntu-Light"].bytes().to_vec());
        let mut fonts = SystemFonts { db, definitions, families: vec!["Ubuntu".into()], monospace: BTreeSet::new(), preview: None };
        let font = fonts.file_list_font(&ctx, "Ubuntu", 24.0).unwrap();
        let family = &fonts.definitions.families[&font.family];
        assert_eq!(family[0], "file-list:Ubuntu");
        assert_eq!(&family[1..], fallback);
        let loaded = fonts.definitions.clone();
        let larger = fonts.file_list_font(&ctx, "Ubuntu", 32.0).unwrap();
        assert_eq!(larger.family, font.family);
        assert_eq!(fonts.definitions, loaded, "changing size must not reload the font");
        assert!(fonts.file_list_font(&ctx, "Missing Font", 24.0).unwrap_err().contains("Missing Font"));
        for size in [f32::NAN, f32::INFINITY, 0.0, 1000.0] {
            assert!(fonts.file_list_font(&ctx, "Ubuntu", size).is_err());
        }
        assert_eq!(fonts.definitions, loaded);
        // A loaded family previews as itself; the system default as the
        // proportional font.
        assert_eq!(fonts.preview_font(&ctx, "Ubuntu", 20.0).unwrap(), FontId::new(20.0, font.family.clone()));
        assert_eq!(fonts.preview_font(&ctx, "", 20.0).unwrap(), FontId::proportional(20.0));
        assert!(fonts.preview_font(&ctx, "Missing Font", 20.0).is_err());
        let body = ctx.global_style().text_styles[&TextStyle::Body].clone();
        apply_file_list(&ctx, &larger);
        ctx.run_ui(Default::default(), |ui| {
            assert_eq!(ui.style().text_styles[&TextStyle::Body], body);
            ui.label(egui::RichText::new("File name").font(larger.clone()));
        }).drop_without_applying_deltas();
    }

    #[test]
    fn system_font_is_preferred_and_bundled_fonts_remain() {
        let mut fonts = FontDefinitions::default();
        let original = fonts.families[&FontFamily::Proportional].clone();
        let mut db = Database::new();
        db.load_font_data(fonts.font_data["Ubuntu-Light"].bytes().to_vec());

        assert!(add_system_font(
            &db,
            &mut fonts,
            FontFamily::Proportional,
            &[Family::Name("Missing Font"), Family::Name("Ubuntu")],
            "system-test",
        ));
        let family = &fonts.families[&FontFamily::Proportional];
        assert_eq!(family[0], "system-test");
        assert_eq!(&family[1..], original);
        assert!(fonts.font_data.contains_key("system-test"));
    }

    #[test]
    fn text_centered_by_its_box_has_its_capitals_centered() {
        let bundled = FontDefinitions::default();
        // Large, so that a wrong sign or a missed term would be pixels off.
        let size = 96.0;
        for name in ["Ubuntu-Light", "Hack"] {
            let mut db = Database::new();
            db.load_font_data(bundled.font_data[name].bytes().to_vec());
            let family = db.faces().next().unwrap().families[0].0.clone();
            let mut fonts = FontDefinitions::default();
            assert!(add_system_font(&db, &mut fonts, FontFamily::Proportional, &[Family::Name(&family)], "system-test"));
            assert_ne!(fonts.font_data["system-test"].tweak, FontTweak::default(), "{name}");
            let ctx = egui::Context::default();
            ctx.set_fonts(fonts);
            for _ in 0..2 {
                ctx.run_ui(Default::default(), |ui| {
                    let galley = ui.fonts_mut(|f| f.layout_no_wrap("H".into(), FontId::proportional(size), egui::Color32::WHITE));
                    let (ink, line_box) = (galley.mesh_bounds.center().y, galley.rect.center().y);
                    assert!((ink - line_box).abs() <= 1.0, "{name}: capitals at {ink}, box middle at {line_box}");
                }).drop_without_applying_deltas();
            }
        }
    }

    #[test]
    fn unavailable_system_font_preserves_bundled_fonts() {
        let mut fonts = FontDefinitions::default();
        let original = fonts.clone();
        assert!(!add_system_font(
            &Database::new(),
            &mut fonts,
            FontFamily::Proportional,
            &[Family::Name("Missing Font")],
            "system-test",
        ));
        assert_eq!(fonts, original);
    }
}
