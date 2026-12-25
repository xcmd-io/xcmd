//! `xcmd <path>`: shows a folder, or a file in its folder with the cursor
//! on it, in the active panel. Other tabs stay as they were saved.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::{XcmdApp, LOCAL};

/// The path given on the command line, if one is (`args`: with the
/// program's name first). Options (`--…`) are xcmd's own.
pub fn path_argument(args: &[OsString]) -> Option<PathBuf> {
    let arg = args.get(1).filter(|arg| !arg.is_empty())?;
    let text = arg.to_string_lossy();
    if text.starts_with("--") {
        return None;
    }
    // `"C:\Some folder\"`: Windows takes `\"` for a quote in the path.
    if cfg!(windows) {
        if let Some(folder) = text.strip_suffix('"') {
            return Some(PathBuf::from(format!("{folder}\\")));
        }
    }
    Some(PathBuf::from(arg))
}

/// The folder to show for `path`, and the name to put the cursor on.
fn place(path: &Path) -> Result<(String, Option<String>), String> {
    let shown = path.display();
    let path = std::path::absolute(path).map_err(|e| format!("“{shown}” can't be opened: {e}"))?;
    let text = |path: &Path| path.to_str().map(str::to_owned).ok_or_else(|| format!("“{shown}” isn't a name xcmd can show"));
    if path.is_dir() {
        return Ok((text(&path)?, None));
    }
    // (A link that leads nowhere is still an item of its folder.)
    std::fs::symlink_metadata(&path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("“{shown}” doesn't exist"),
        _ => format!("“{shown}” can't be opened: {e}"),
    })?;
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => Ok((text(dir)?, Some(text(Path::new(name))?))),
        _ => Err(format!("“{shown}” can't be opened")),
    }
}

impl XcmdApp {
    /// Shows `path` (see above), once the local files plugin has started.
    pub fn open_path(&mut self, path: PathBuf) {
        self.to_open = Some(path);
        if self.hosts[LOCAL].is_some() {
            self.open_waiting_path();
        }
    }

    pub(super) fn open_waiting_path(&mut self) {
        let Some(path) = self.to_open.take() else { return };
        let (dir, name) = match place(&path) {
            Ok(place) => place,
            Err(message) => return self.toast(message),
        };
        let side = self.active;
        // In the tab that shows the folder already, else in the current one.
        let shown = self.sides[side].tabs.iter().position(|tab| tab.plugin == LOCAL && tab.listing.path == dir && !tab.in_search());
        if let Some(tab) = shown {
            self.activate_tab(side, tab);
        }
        let tab = self.sides[side].current;
        self.navigate_plugin(side, tab, LOCAL, dir, None, name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_a_path_but_not_an_option() {
        let args = |given: &[&str]| -> Vec<OsString> { std::iter::once("xcmd").chain(given.iter().copied()).map(OsString::from).collect() };
        assert_eq!(path_argument(&args(&[])), None);
        assert_eq!(path_argument(&args(&[""])), None);
        assert_eq!(path_argument(&args(&["--xcmd-update-result", "x"])), None);
        assert_eq!(path_argument(&args(&["some folder"])), Some("some folder".into()));
        if cfg!(windows) {
            assert_eq!(path_argument(&args(&["C:\\Some folder\""])), Some("C:\\Some folder\\".into()));
        }
    }

    #[test]
    fn a_file_is_shown_in_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "a").unwrap();
        let text = dir.path().to_str().unwrap().to_owned();
        assert_eq!(place(dir.path()), Ok((text.clone(), None)));
        assert_eq!(place(&file), Ok((text, Some("a.txt".into()))));
        assert!(place(&dir.path().join("gone.txt")).unwrap_err().ends_with("gone.txt” doesn't exist"));
        // Relative to where xcmd was started.
        let here = std::env::current_dir().unwrap().to_str().unwrap().to_owned();
        assert_eq!(place(Path::new(".")).unwrap().0.trim_end_matches(std::path::MAIN_SEPARATOR), here.trim_end_matches(std::path::MAIN_SEPARATOR));
    }
}
