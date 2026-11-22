use eframe::egui::{self, FontData, FontDefinitions, FontFamily};
use fontdb::{Database, Family, Query};

pub fn install(ctx: &egui::Context) {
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
    ctx.set_fonts(fonts);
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
            skrifa::FontRef::from_index(bytes, index).ok()?;
            let mut font = FontData::from_owned(bytes.to_vec());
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

#[cfg(test)]
mod tests {
    use super::*;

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
