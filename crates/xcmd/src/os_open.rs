//! Opening files with the app the system uses for them (the default app),
//! as Explorer, Finder or the desktop's file manager do on a double-click.
//!
//! Opening can take a moment: the system may start a program, wake a
//! network drive or ask which app to use. So each file is opened on a
//! thread of its own and xcmd goes on. Failures come back as messages to
//! show; a file the user chose not to open (the "Open with" window closed)
//! is no failure.
//!
//! * Windows: `ShellExecuteExW` with the default verb, as Explorer does, so
//!   programs run and files without an app get the "How do you want to
//!   open this file?" window.
//! * macOS: `open`.
//! * Linux and other Unix systems: `xdg-open`, or else `gio open`.

use std::sync::mpsc::{channel, Receiver, Sender};

use eframe::egui;

pub struct Opener {
    ctx: egui::Context,
    tx: Sender<String>,
    rx: Receiver<String>,
}

impl Opener {
    pub fn new(ctx: egui::Context) -> Self {
        let (tx, rx) = channel();
        Opener { ctx, tx, rx }
    }

    /// Opens the file at `path` (a full path in the local file system) with
    /// its default app, with `dir`, its folder, as the working folder.
    /// `name` is how messages call it. `window`: the main window's handle,
    /// which owns any window the system shows.
    pub fn open(&self, window: Option<isize>, path: String, dir: String, name: String) {
        let (tx, ctx, label) = (self.tx.clone(), self.ctx.clone(), name.clone());
        let started = std::thread::Builder::new().name("open file".into()).spawn(move || {
            if let Err(e) = imp::open(window, &path, &dir) {
                let _ = tx.send(failure(&name, &e));
                ctx.request_repaint();
            }
        });
        if let Err(e) = started {
            let _ = self.tx.send(failure(&label, &describe(&e)));
        }
    }

    /// Messages about files that could not be opened, since last asked.
    pub fn failures(&self) -> Vec<String> {
        self.rx.try_iter().collect()
    }
}

/// Windows: opens the system's Properties window of the item at `path`,
/// on its page `page` (`"Security"`), as Explorer's Properties command
/// does. The window runs on its own; this returns at once. Elsewhere there
/// is no such window: an error.
pub fn system_properties(window: Option<isize>, path: &str, page: Option<&str>) -> Result<(), String> {
    imp::properties(window, path, page)
}

fn failure(name: &str, why: &str) -> String {
    format!("Error: could not open “{name}”: {why}")
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    /// SHELLEXECUTEINFOW.
    #[repr(C)]
    struct ShellExecuteInfo {
        size: u32,
        mask: u32,
        hwnd: isize,
        verb: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show: i32,
        inst_app: isize,
        id_list: *mut c_void,
        class: *const u16,
        hkey_class: isize,
        hot_key: u32,
        icon_or_monitor: isize,
        process: isize,
    }

    /// Finish before returning: the thread ends right after.
    const SEE_MASK_NOASYNC: u32 = 0x0000_0100;
    const SW_SHOWNORMAL: i32 = 1;
    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    /// The user closed the "Open with" window, or refused to run the file.
    const ERROR_CANCELLED: i32 = 1223;

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteExW(info: *mut ShellExecuteInfo) -> i32;
        fn SHObjectProperties(hwnd: isize, kind: u32, name: *const u16, page: *const u16) -> i32;
    }

    /// SHOP_FILEPATH: `name` is a file or folder path.
    const SHOP_FILEPATH: u32 = 0x2;

    pub fn properties(window: Option<isize>, path: &str, page: Option<&str>) -> Result<(), String> {
        let name = wide(path);
        let page = page.map(wide);
        // SAFETY: the strings are NUL-terminated and outlive the call; the
        // property sheet copies what it needs and runs on its own thread.
        let ok = unsafe { SHObjectProperties(window.unwrap_or(0), SHOP_FILEPATH, name.as_ptr(), page.as_ref().map_or(null(), |p| p.as_ptr())) } != 0;
        if ok {
            Ok(())
        } else {
            Err(super::describe(&std::io::Error::last_os_error()))
        }
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> i32;
        fn CoUninitialize();
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn open(window: Option<isize>, path: &str, dir: &str) -> Result<(), String> {
        let (file, dir) = (wide(path), wide(dir));
        // Shell extensions that handle the file may use COM, which wants a
        // single-threaded apartment (as the shell's documentation asks).
        // SAFETY: plain call; balanced by CoUninitialize below if it worked.
        let com = unsafe { CoInitializeEx(null_mut(), COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) } >= 0;
        let mut info = ShellExecuteInfo {
            size: std::mem::size_of::<ShellExecuteInfo>() as u32,
            mask: SEE_MASK_NOASYNC,
            hwnd: window.unwrap_or(0),
            verb: null(), // the default verb, usually "open"
            file: file.as_ptr(),
            parameters: null(),
            directory: dir.as_ptr(),
            show: SW_SHOWNORMAL,
            inst_app: 0,
            id_list: null_mut(),
            class: null(),
            hkey_class: 0,
            hot_key: 0,
            icon_or_monitor: 0,
            process: 0,
        };
        // SAFETY: `info` is fully initialized and its strings, NUL-terminated,
        // outlive the call.
        let ok = unsafe { ShellExecuteExW(&mut info) } != 0;
        let err = (!ok).then(std::io::Error::last_os_error);
        if com {
            // SAFETY: balances the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
        match err {
            None => Ok(()),
            Some(e) if e.raw_os_error() == Some(ERROR_CANCELLED) => Ok(()),
            Some(e) => Err(super::describe(&e)),
        }
    }
}

#[cfg(unix)]
mod imp {
    use std::io::ErrorKind;
    use std::path::Path;
    use std::process::{Command, Stdio};

    /// Programs that open a file with its default app, tried in order.
    #[cfg(target_os = "macos")]
    const OPENERS: &[&[&str]] = &[&["open"]];
    #[cfg(not(target_os = "macos"))]
    const OPENERS: &[&[&str]] = &[&["xdg-open"], &["gio", "open"]];

    pub fn properties(_window: Option<isize>, _path: &str, _page: Option<&str>) -> Result<(), String> {
        Err("this system has no Properties window to open".into())
    }

    pub fn open(_window: Option<isize>, path: &str, dir: &str) -> Result<(), String> {
        for argv in OPENERS {
            let mut cmd = Command::new(argv[0]);
            cmd.args(&argv[1..]).arg(path).stdin(Stdio::null()).stdout(Stdio::null());
            // Not piped: the app may inherit it and keep it open for as long
            // as it runs.
            cmd.stderr(Stdio::null());
            if Path::new(dir).is_dir() {
                cmd.current_dir(dir);
            }
            let status = match cmd.status() {
                Ok(s) => s,
                Err(e) if e.kind() == ErrorKind::NotFound => continue, // try the next one
                Err(e) => return Err(super::describe(&e)),
            };
            return match status.code() {
                Some(0) => Ok(()),
                // xdg-open: 2 the file is missing, 3 a tool it needs is
                // missing, 4 the action failed (no app, or the app failed).
                Some(2) if argv[0] == "xdg-open" => Err("it does not exist".into()),
                _ if !Path::new(path).exists() => Err("it does not exist".into()),
                _ => Err("no app could open it (is one set for this kind of file?)".into()),
            };
        }
        Err(format!("there is no program to open files with ({} not found)", OPENERS[0][0]))
    }
}

#[cfg(not(any(windows, unix)))]
mod imp {
    pub fn properties(_window: Option<isize>, _path: &str, _page: Option<&str>) -> Result<(), String> {
        Err("this system has no Properties window to open".into())
    }

    pub fn open(_window: Option<isize>, _path: &str, _dir: &str) -> Result<(), String> {
        Err("opening files is not supported on this system".into())
    }
}

/// An OS error as a sentence part: the system's text, without the
/// "(os error 2)" Rust adds.
fn describe(e: &std::io::Error) -> String {
    let s = e.to_string();
    let s = s.split(" (os error").next().unwrap_or(&s).trim().trim_end_matches('.');
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_lowercase().chain(chars).collect(),
        None => "unknown error".into(),
    }
}
