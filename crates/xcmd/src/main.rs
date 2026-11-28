// No console window for release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod containers;
mod container_rewrite;
mod caret;
mod cross_transfer;
mod local_move;
mod container_writeback;
mod op_dlg;
mod plugin_form;
mod os_drag;
mod os_open;
mod dialog;
mod drives;
mod find_bar;
mod fmt;
mod fonts;
mod palette;
mod panel;
mod picture;
mod owner;
mod placement;
mod prompt;
mod remote_edit;
mod settings;
mod settings_dlg;
mod status;
mod tabs;
mod terminal;
mod theme;
mod viewer;

use eframe::egui;

/// Window / taskbar icon: the diskette from `assets/icon.svg`, stored as raw
/// 128×128 RGBA so no image decoder is needed (`assets/` has every format).
fn app_icon() -> egui::IconData {
    const SIZE: u32 = 128;
    let rgba = include_bytes!("../../../assets/icon-128.rgba").to_vec();
    debug_assert_eq!(rgba.len(), (SIZE * SIZE * 4) as usize);
    egui::IconData { rgba, width: SIZE, height: SIZE }
}

fn main() -> Result<(), eframe::Error> {
    // `xcmd --plugin local` turns this executable into the local file system
    // plugin process. The app uses this when the standalone
    // `xcmd-plugin-local` executable is not installed next to it.
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if args.get(1).is_some_and(|arg| arg == "--plugin") {
        match args.get(2).and_then(|arg| arg.to_str()) {
            Some("local") => xcmd_plugin_local::run(),
            Some("zip") => {
                match args.get(3) {
                    Some(path) if args.len() == 4 => {
                        let result = if path == "--describe-container" {
                            xcmd_plugin_zip::describe()
                        } else if path == "--range" {
                            xcmd_plugin_zip::run_ranges()
                        } else {
                            xcmd_plugin_zip::run(std::path::Path::new(path))
                        };
                        if let Err(error) = result {
                            eprintln!("xcmd: cannot open ZIP snapshot: {error}");
                            std::process::exit(1);
                        }
                    }
                    _ => {
                        eprintln!("xcmd: ZIP plugin requires one snapshot path");
                        std::process::exit(1);
                    }
                }
            }
            other => eprintln!("xcmd: unknown built-in plugin {other:?}"),
        }
        return Ok(());
    }

    let settings = settings::Settings::load();
    // Saved geometry, checked against the monitors connected now.
    let geometry = placement::restored(settings.window);
    let builder = egui::ViewportBuilder::default()
        .with_title("Cross Commander")
        .with_icon(app_icon())
        .with_app_id("xcmd")
        .with_inner_size([1200.0, 760.0])
        .with_min_inner_size([placement::MIN_W as f32, placement::MIN_H as f32]);
    let options = eframe::NativeOptions {
        viewport: placement::apply(builder, geometry, settings.maximized),
        ..Default::default()
    };
    let restorer = placement::Restorer::new(geometry, settings.maximized);
    eframe::run_native(
        "Cross Commander",
        options,
        Box::new(move |cc| Ok(Box::new(app::XcmdApp::new(cc, settings, restorer)))),
    )
}
