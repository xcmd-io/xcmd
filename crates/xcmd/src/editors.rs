//! The text editors installed on this computer, for the Editor setting's
//! menu: each with the command line that opens a file in it (the file goes
//! last, see `remote_edit`). Looked for once, in the background, the first
//! time they are asked for.

use std::path::PathBuf;
use std::sync::{Once, OnceLock};

/// An installed editor: its name, and the Editor setting that opens files
/// in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Editor {
    pub name: String,
    pub command: String,
}

static FOUND: OnceLock<Vec<Editor>> = OnceLock::new();
static START: Once = Once::new();

/// The installed editors, or `None` while they are still being looked for
/// (the first call starts that).
pub fn installed() -> Option<&'static [Editor]> {
    START.call_once(|| {
        std::thread::spawn(|| {
            let _ = FOUND.set(find());
        });
    });
    FOUND.get().map(Vec::as_slice)
}

/// `program`, quoted if it has spaces (see `remote_edit::split_command`).
#[cfg_attr(all(unix, not(target_os = "macos")), allow(dead_code))]
fn quoted(program: &str) -> String {
    if program.contains(char::is_whitespace) {
        format!("\"{program}\"")
    } else {
        program.to_owned()
    }
}

/// The first directory on the `PATH` with the file `name`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|p| p.is_file())
}

fn find() -> Vec<Editor> {
    let mut found: Vec<Editor> = platform_editors();
    // One of each, by name.
    let mut seen = std::collections::HashSet::new();
    found.retain(|e| seen.insert(e.name.clone()));
    found
}

#[cfg(windows)]
fn platform_editors() -> Vec<Editor> {
    // Name, program file, and where it is usually installed: under Program
    // Files (either), or under the user's own programs folder.
    const EDITORS: &[(&str, &str, &[&str])] = &[
        ("Visual Studio Code", "Code.exe", &["Microsoft VS Code"]),
        ("VSCodium", "VSCodium.exe", &["VSCodium"]),
        ("Cursor", "Cursor.exe", &["cursor"]),
        ("Zed", "Zed.exe", &["Zed"]),
        ("Notepad++", "notepad++.exe", &["Notepad++"]),
        ("Notepad3", "Notepad3.exe", &["Notepad3"]),
        ("Sublime Text", "sublime_text.exe", &["Sublime Text", "Sublime Text 3"]),
        ("EmEditor", "EmEditor.exe", &["EmEditor"]),
        ("Geany", "geany.exe", &["Geany\\bin"]),
    ];
    let mut roots: Vec<PathBuf> = ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"]
        .iter()
        .filter_map(|v| std::env::var_os(v).map(PathBuf::from))
        .collect();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        roots.push(PathBuf::from(local).join("Programs"));
    }
    let mut out = Vec::new();
    for (name, exe, dirs) in EDITORS {
        let path = app_path(exe)
            .or_else(|| {
                roots.iter().flat_map(|root| dirs.iter().map(move |d| root.join(d).join(exe))).find(|p| p.is_file())
            })
            .or_else(|| on_path(exe));
        if let Some(path) = path {
            out.push(Editor { name: (*name).to_owned(), command: quoted(&path.to_string_lossy()) });
        }
    }
    out
}

/// Where Windows' list of installed programs ("App Paths") says `exe` is.
#[cfg(windows)]
fn app_path(exe: &str) -> Option<PathBuf> {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    use winreg::RegKey;
    let key = format!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths\\{exe}");
    [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE].into_iter().find_map(|root| {
        let value: String = RegKey::predef(root).open_subkey(&key).ok()?.get_value("").ok()?;
        let path = PathBuf::from(value.trim().trim_matches('"'));
        path.is_file().then_some(path)
    })
}

#[cfg(target_os = "macos")]
fn platform_editors() -> Vec<Editor> {
    // Name, and its app's name: opened with `open -a`.
    const EDITORS: &[(&str, &str)] = &[
        ("Visual Studio Code", "Visual Studio Code"),
        ("VSCodium", "VSCodium"),
        ("Cursor", "Cursor"),
        ("Zed", "Zed"),
        ("Sublime Text", "Sublime Text"),
        ("BBEdit", "BBEdit"),
        ("CotEditor", "CotEditor"),
        ("Nova", "Nova"),
        ("TextMate", "TextMate"),
    ];
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let dirs: Vec<PathBuf> =
        std::iter::once(PathBuf::from("/Applications")).chain(home.map(|h| h.join("Applications"))).collect();
    EDITORS
        .iter()
        .filter(|(_, app)| dirs.iter().any(|d| d.join(format!("{app}.app")).is_dir()))
        .map(|(name, app)| Editor { name: (*name).to_owned(), command: format!("open -a {}", quoted(app)) })
        .collect()
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_editors() -> Vec<Editor> {
    // Name, and the programs it may be on the PATH as.
    const EDITORS: &[(&str, &[&str])] = &[
        ("Visual Studio Code", &["code"]),
        ("VSCodium", &["codium"]),
        ("Cursor", &["cursor"]),
        ("Zed", &["zeditor", "zed"]),
        ("Sublime Text", &["subl"]),
        ("Kate", &["kate"]),
        ("KWrite", &["kwrite"]),
        ("GNOME Text Editor", &["gnome-text-editor"]),
        ("gedit", &["gedit"]),
        ("Mousepad", &["mousepad"]),
        ("Xed", &["xed"]),
        ("Pluma", &["pluma"]),
        ("FeatherPad", &["featherpad"]),
        ("Geany", &["geany"]),
    ];
    EDITORS
        .iter()
        .filter_map(|(name, programs)| {
            let program = programs.iter().find(|p| on_path(p).is_some())?;
            Some(Editor { name: (*name).to_owned(), command: (*program).to_owned() })
        })
        .collect()
}

#[cfg(not(any(windows, unix)))]
fn platform_editors() -> Vec<Editor> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_with_spaces_are_quoted_as_the_setting_splits_them() {
        let line = quoted(r"C:\Program Files\Notepad++\notepad++.exe");
        assert_eq!(crate::remote_edit::split_command(&line), vec![r"C:\Program Files\Notepad++\notepad++.exe".to_owned()]);
        assert_eq!(quoted("code"), "code");
    }

    #[test]
    fn looking_for_editors_finishes() {
        let found = find();
        let mut names: Vec<_> = found.iter().map(|e| &e.name).collect();
        names.dedup();
        assert_eq!(names.len(), found.len(), "one of each");
    }
}
