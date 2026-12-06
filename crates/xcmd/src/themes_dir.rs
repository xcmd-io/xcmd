//! The themes folder: `themes` next to `settings.toml`. Each `.toml` file in
//! it is a custom theme. It is created the first time it is needed (with a
//! README on the format), read when Settings opens, and checked for changes
//! while Settings or the theme editor is open.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::theme::ThemeChoice;

/// How often the folder is checked for changes while it is watched.
const CHECK_EVERY: Duration = Duration::from_secs(1);

/// Where the folder is (whether or not it exists yet).
pub fn dir() -> Option<PathBuf> {
    crate::settings::config_file()?.parent().map(|d| d.join("themes"))
}

const README: &str = "\
Cross Commander themes
======================

Every .toml file in this folder is a theme. It shows in Settings > Appearance,
under Light or Dark, and is read again whenever it changes while Settings is
open. There, \"+ New theme\" starts one from the theme you use, and a
double-click on one of yours opens it in the theme editor.

A theme names itself, says whether it is dark, and may name the built-in
theme it starts from (its base). Colors not given are the base's:

    name = \"Ocean\"
    dark = true
    base = \"midnight\"

    [colors]
    accent = \"#4fc1e9\"

dark    true or false; the base must be of the same kind.
base    midnight, graphite, forest or norton-commander (dark);
        daylight, sand or mint (light).
        Without it: midnight or daylight.

Colors are #RRGGBB, or #RRGGBBAA with transparency. The keys:

  bg                  the window's background, around the panels
  panel               the panels
  raised              popups such as the command palette
  border              borders
  border_active       the active panel's border
  text, muted, faint  text, from strongest to faintest
  disabled            icons of disabled controls
  accent              the cursor outline, links and highlights
  selection           the cursor row and selected rows
  selection_inactive  the same, in the inactive panel
  selected_text       names of selected items
  hover               rows under the mouse (usually translucent)
  folder              the folder icon
  folder_edge         the folder icon's outline, or \"none\"
  file_icon           file icons
  added, removed, changed   compare mode's markers
  error               error messages

For readable text, keep text, muted, faint, accent, selected_text and error at
a contrast of at least 4.5:1 on bg, panel and selection; Settings' theme
editor checks this for you.
";

/// The folder, created (with its README) if it isn't there yet.
pub fn ensure() -> io::Result<PathBuf> {
    let dir = dir().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the configuration folder is unknown"))?;
    ensure_at(&dir)?;
    Ok(dir)
}

fn ensure_at(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("README.txt"), README)
}

/// Writes `text` to `path` all at once: into a temporary file beside it,
/// renamed over it.
pub fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no folder"))?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// A theme called `name`'s file name, without `.toml`: the name with the
/// characters file names can't have left out ("theme" if none are left).
pub fn file_stem(name: &str) -> String {
    let stem: String = name
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
        .collect();
    let stem = stem.trim().trim_end_matches('.').trim();
    if stem.is_empty() { "theme".to_owned() } else { stem.to_owned() }
}

/// A file in `dir` for a theme called `name` that doesn't exist yet: its
/// [`file_stem`], then " 2", " 3"…
pub fn free_path(dir: &Path, name: &str) -> PathBuf {
    let stem = file_stem(name);
    let mut path = dir.join(format!("{stem}.toml"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem} {n}.toml"));
        n += 1;
    }
    path
}

/// A name for a copy of the theme `name` that none of `taken` has:
/// "Forest copy", then "Forest copy 2"…
pub fn copy_name<'a>(name: &str, taken: impl Iterator<Item = &'a str> + Clone) -> String {
    let free = |candidate: &str| !taken.clone().any(|t| t.eq_ignore_ascii_case(candidate));
    let first = format!("{name} copy");
    if free(&first) {
        return first;
    }
    (2..).map(|n| format!("{name} copy {n}")).find(|c| free(c)).expect("some number is free")
}

/// A chosen theme's file as `settings.toml` names it (a file name in the
/// folder) as a path to load. A full path is the setting of an earlier
/// version, kept as it is if moving it in (see [`move_in`]) failed.
pub fn resolve(file: &Path) -> PathBuf {
    if file.is_absolute() {
        return file.to_owned();
    }
    dir().map_or_else(|| file.to_owned(), |d| d.join(file))
}

/// What became of a full path in `settings.toml` (earlier versions kept
/// one): the file name the setting is now, and whether the file was copied
/// into the folder.
pub struct MovedIn {
    pub setting: PathBuf,
    pub copied: bool,
}

/// An earlier version's setting `file`, a full path: one in the folder is
/// just its name; one elsewhere is copied into the folder, named after its
/// theme (the original stays). None for a setting that is a file name
/// already; an error if the file can't be read or copied.
pub fn move_in(file: &Path) -> Option<Result<MovedIn, String>> {
    if !file.is_absolute() {
        return None;
    }
    let dir = dir()?;
    if file.parent() == Some(dir.as_path()) {
        return Some(Ok(MovedIn { setting: file.file_name()?.into(), copied: false }));
    }
    let moved = || -> Result<MovedIn, String> {
        let choice = ThemeChoice::load(file)?;
        ensure_at(&dir).map_err(|e| e.to_string())?;
        let target = free_path(&dir, &choice.name);
        std::fs::copy(file, &target).map_err(|e| format!("{}: {e}", file.display()))?;
        let setting = target.file_name().map(PathBuf::from).ok_or("no file name")?;
        Ok(MovedIn { setting, copied: true })
    };
    Some(moved())
}

/// The folder's themes, as last read.
#[derive(Default)]
pub struct ThemesDir {
    /// Each `.toml` file's modification time and size, to see changes.
    seen: BTreeMap<PathBuf, (Option<SystemTime>, u64)>,
    /// Its themes, by name.
    pub themes: Vec<ThemeChoice>,
    /// The other files, and why they aren't themes ("ocean.toml: …").
    pub errors: Vec<(PathBuf, String)>,
    checked: Option<Instant>,
}

impl ThemesDir {
    /// Reads the folder again if it changed, at most once a second unless
    /// `now`. True when its themes (or errors) changed.
    pub fn refresh(&mut self, now: bool) -> bool {
        if !now && self.checked.is_some_and(|t| t.elapsed() < CHECK_EVERY) {
            return false;
        }
        self.checked = Some(Instant::now());
        match dir() {
            Some(dir) => self.refresh_in(&dir),
            None => false,
        }
    }

    fn refresh_in(&mut self, dir: &Path) -> bool {
        let mut files = BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let toml = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("toml"));
                let Ok(meta) = entry.metadata() else { continue };
                if toml && meta.is_file() {
                    files.insert(path, (meta.modified().ok(), meta.len()));
                }
            }
        }
        if files == self.seen {
            return false;
        }
        self.seen = files;
        self.themes.clear();
        self.errors.clear();
        for path in self.seen.keys() {
            match ThemeChoice::load(path) {
                Ok(choice) => self.themes.push(choice),
                Err(error) => {
                    // Its name, not its whole path.
                    let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                    self.errors.push((path.clone(), error.replacen(&path.display().to_string(), &name, 1)));
                }
            }
        }
        self.themes.sort_by_key(|c| c.name.to_lowercase());
        true
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_is_made_when_needed_and_read_when_it_changes() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("themes");
        ensure_at(&dir).unwrap();
        assert!(dir.join("README.txt").is_file(), "with its README");
        let mut themes = ThemesDir::default();
        assert!(!themes.refresh_in(&dir), "README isn't a theme");
        assert!(themes.themes.is_empty());

        std::fs::write(dir.join("ocean.toml"), "name = 'Ocean'\ndark = true\n[colors]\naccent = '#4fc1e9'\n").unwrap();
        std::fs::write(dir.join("broken.toml"), "name = 'Broken'\n").unwrap();
        assert!(themes.refresh_in(&dir));
        assert_eq!(themes.themes.len(), 1);
        assert_eq!(themes.themes[0].name, "Ocean");
        assert_eq!(themes.errors.len(), 1);
        assert_eq!(themes.errors[0].0, dir.join("broken.toml"));
        assert!(themes.errors[0].1.starts_with("broken.toml: "), "{}", themes.errors[0].1);
        assert!(!themes.refresh_in(&dir), "nothing changed");

        // A changed file (its size differs, whatever the clock's resolution).
        std::fs::write(dir.join("ocean.toml"), "name = 'Deep ocean'\ndark = true\n").unwrap();
        assert!(themes.refresh_in(&dir));
        assert_eq!(themes.themes[0].name, "Deep ocean");
        std::fs::remove_file(dir.join("broken.toml")).unwrap();
        assert!(themes.refresh_in(&dir));
        assert!(themes.errors.is_empty());
    }

    #[test]
    fn copies_get_free_names_and_files() {
        let names = ["Forest", "Forest copy", "forest COPY 2"];
        assert_eq!(copy_name("Sand", names.iter().copied()), "Sand copy");
        assert_eq!(copy_name("Forest", names.iter().copied()), "Forest copy 3");
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(free_path(dir.path(), "Mint: fresh?"), dir.path().join("Mint fresh.toml"));
        std::fs::write(dir.path().join("Mint fresh.toml"), "").unwrap();
        assert_eq!(free_path(dir.path(), "Mint: fresh?"), dir.path().join("Mint fresh 2.toml"));
        assert_eq!(free_path(dir.path(), " ... "), dir.path().join("theme.toml"));
        write_atomic(&dir.path().join("a.toml"), "x = 1").unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("a.toml")).unwrap(), "x = 1");
    }
}
