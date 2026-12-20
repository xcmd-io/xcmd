// No console window for release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod autoscroll;
mod bookmark_dlg;
mod containers;
mod crumbs;
mod menu_keys;
mod container_rewrite;
mod caret;
mod cross_transfer;
mod extract;
mod local_move;
mod container_writeback;
mod op_dlg;
mod plugin_form;
#[cfg(unix)]
mod os_clip;
mod os_drag;
mod os_open;
mod os_context_menu;
mod dialog;
mod editors;
mod drives;
mod find_dlg;
mod fmt;
mod fonts;
mod grid;
mod multi_rename;
mod highlight;
mod keymap;
mod palette;
mod panel;
mod picture;
mod owner;
mod placement;
mod prompt;
mod properties;
mod remote_edit;
mod scratch;
mod unpack;
mod settings;
mod settings_dlg;
mod status;
mod system;
mod tabs;
mod terminal;
mod theme;
mod theme_editor;
mod themes_dir;
mod viewer;
mod release;
mod updater;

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
    // plugin process, the one plugin built in. The app uses this when the
    // standalone `xcmd-plugin-local` executable is not next to it.
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    // Portable mode (`xcmd.portable` next to xcmd), before anything reads
    // a setting or starts a plugin. The update helper runs from a copy of
    // xcmd elsewhere: it goes by the xcmd it updates.
    let helping = args.get(1).is_some_and(|arg| arg == "--xcmd-update-helper");
    let exe = match args.get(3) {
        Some(updated) if helping => Some(std::path::PathBuf::from(updated)),
        _ => std::env::current_exe().ok(),
    };
    if let Some(exe) = exe {
        xcmd_core::config::init_portable(&exe);
    }
    if args.get(1).is_some_and(|arg| arg == "--xcmd-update-helper") {
        let relaunch = args.get(4).is_none_or(|arg| arg != updater::NO_RELAUNCH);
        let result = match (&args.get(2), &args.get(3), args.len()) {
            (Some(stage), Some(exe), 4 | 5) => updater::helper(std::path::Path::new(stage), std::path::Path::new(exe), relaunch),
            _ => Err("Invalid update helper arguments".into()),
        };
        if let Err(message) = result {
            eprintln!("xcmd: {message}");
            return eframe::run_native("xcmd update failed", eframe::NativeOptions::default(),
                Box::new(move |_| Ok(Box::new(UpdateError { message }))));
        }
        return Ok(());
    }
    if args.get(1).is_some_and(|arg| arg == "--plugin") {
        match args.get(2).and_then(|arg| arg.to_str()) {
            Some("local") => xcmd_plugin_local::run(),
            other => eprintln!("xcmd: unknown built-in plugin {other:?}"),
        }
        return Ok(());
    }

    let update_message = if args.get(1).is_some_and(|arg| arg == "--xcmd-update-result") {
        args.get(2).map(|arg| arg.to_string_lossy().to_string())
    } else { None };
    if update_message.is_some() {
        if let Some(stage) = args.get(3) { updater::clean_after_restart(stage.into()); }
    }
    updater::clean_plugins();
    // An update installed when xcmd was last closed: said the same way.
    let update_message = update_message.or_else(|| {
        let (message, stage) = updater::take_quiet_result()?;
        if let Some(stage) = stage { updater::clean_after_restart(stage); }
        Some(message)
    });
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
        Box::new(move |cc| {
            let mut app = app::XcmdApp::new(cc, settings, restorer);
            if let Some(message) = update_message { app.report_update(message); }
            Ok(Box::new(app))
        }),
    )
}

struct UpdateError { message: String }

impl eframe::App for UpdateError {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        ui.label(&self.message);
    }
}
