//! Shared application and plugin configuration.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use fs2::FileExt;

fn env_dir(k: &str) -> Option<PathBuf> {
    std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The folder of settings and caches when it isn't the system's: set by
/// xcmd in portable mode (`<app>/data`), for itself and every plugin it
/// starts, but not for the shells of its terminals.
pub const CONFIG_DIR_VAR: &str = "XCMD_CONFIG_DIR";

/// The file whose presence next to xcmd turns portable mode on.
pub const PORTABLE_MARKER: &str = "xcmd.portable";

/// Portable mode: xcmd's folder holds everything (`data/` its settings and
/// caches, `plugins/` its plugin packages), so it can run from a USB drive
/// or a synced folder, and be moved.
#[derive(Debug)]
pub struct Portable {
    /// xcmd's own folder, the one with `xcmd.portable`.
    pub dir: PathBuf,
    read_only: OnceLock<bool>,
}

impl Portable {
    /// The folder of settings and caches.
    pub fn data_dir(&self) -> PathBuf {
        self.dir.join("data")
    }

    /// Nothing can be written in it (a read-only drive): xcmd runs with what
    /// it can read, and saves, installs and updates nothing.
    pub fn read_only(&self) -> bool {
        *self.read_only.get_or_init(|| !writable(&self.data_dir()))
    }
}

/// A file can be made in `dir` (made first if missing).
fn writable(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    tempfile::tempfile_in(dir).is_ok()
}

static PORTABLE: OnceLock<Option<Portable>> = OnceLock::new();

/// The portable folder of program `exe`: its own, when `xcmd.portable` is
/// next to it.
pub fn portable_at(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    dir.join(PORTABLE_MARKER).is_file().then(|| dir.to_path_buf())
}

/// Turns portable mode on for this process when `exe` (xcmd, or a program
/// next to it) has `xcmd.portable` beside it: then [`CONFIG_DIR_VAR`] is
/// set, for this process and the plugins it starts. Call it first thing in
/// `main`, before any thread starts; later calls change nothing.
pub fn init_portable(exe: &Path) -> Option<&'static Portable> {
    PORTABLE
        .get_or_init(|| {
            let dir = portable_at(exe)?;
            let portable = Portable { dir, read_only: OnceLock::new() };
            std::env::set_var(CONFIG_DIR_VAR, portable.data_dir());
            // Saved passwords in the folder too, encrypted (see `secrets`).
            std::env::set_var(crate::secrets::SECRETS_VAR, "file");
            Some(portable)
        })
        .as_ref()
}

/// Portable mode, if [`init_portable`] turned it on.
pub fn portable() -> Option<&'static Portable> {
    PORTABLE.get().and_then(Option::as_ref)
}

/// The folder for caches: what loose plugin executables told about
/// themselves, the plugin catalog. Losing it costs only time.
pub fn cache_dir() -> Option<PathBuf> {
    cache_dir_with(&env_dir)
}

fn cache_dir_with(env_dir: &dyn Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    if let Some(dir) = env_dir(CONFIG_DIR_VAR) {
        return Some(dir.join("cache"));
    }
    if cfg!(windows) {
        env_dir("LOCALAPPDATA").map(|d| d.join("xcmd").join("cache"))
    } else if cfg!(target_os = "macos") {
        env_dir("HOME").map(|h| h.join("Library").join("Caches").join("xcmd"))
    } else {
        env_dir("XDG_CACHE_HOME").or_else(|| env_dir("HOME").map(|h| h.join(".cache"))).map(|d| d.join("xcmd"))
    }
}

/// The folder installed plugin packages live in, one folder per package
/// (`<id>/current.json` naming the active `<id>/<version>/`): in portable
/// mode, `plugins/` in xcmd's folder.
pub fn plugins_dir() -> Option<PathBuf> {
    if let Some(portable) = portable() {
        return Some(portable.dir.join("plugins"));
    }
    if cfg!(windows) {
        env_dir("LOCALAPPDATA").map(|d| d.join("xcmd").join("plugins"))
    } else if cfg!(target_os = "macos") {
        env_dir("HOME").map(|h| h.join("Library").join("Application Support").join("xcmd").join("plugins"))
    } else {
        env_dir("XDG_DATA_HOME").or_else(|| env_dir("HOME").map(|h| h.join(".local").join("share"))).map(|d| d.join("xcmd").join("plugins"))
    }
}

/// Location of the shared settings file.
pub fn config_file() -> Option<PathBuf> {
    config_file_with(&env_dir)
}

fn config_file_with(env: &dyn Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    if let Some(dir) = env(CONFIG_DIR_VAR) {
        return Some(dir.join("settings.toml"));
    }
    let base = if cfg!(windows) {
        env("APPDATA")
    } else if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library").join("Application Support"))
    } else {
        env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config")))
    }?;
    Some(base.join("xcmd").join("settings.toml"))
}

fn default_path() -> io::Result<PathBuf> {
    config_file().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "configuration directory unavailable"))
}

/// Read the shared configuration, returning an empty table if it does not exist.
pub fn load() -> io::Result<toml::Table> {
    load_from(&default_path()?)
}

/// Read configuration from a specific path.
pub fn load_from(path: &Path) -> io::Result<toml::Table> {
    let text = match patiently(|| fs::read_to_string(path)) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(toml::Table::new()),
        Err(e) => return Err(e),
    };
    // TOML parser errors can contain snippets of plugin credentials.
    text.parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid TOML configuration"))
}

/// Atomically edit the shared configuration under an interprocess lock.
pub fn update<F, T>(edit: F) -> io::Result<T>
where
    F: FnOnce(&mut toml::Table) -> io::Result<T>,
{
    update_at(&default_path()?, edit)
}

/// Atomically edit configuration at a specific path, using its adjacent lock file.
pub fn update_at<F, T>(path: &Path, edit: F) -> io::Result<T>
where
    F: FnOnce(&mut toml::Table) -> io::Result<T>,
{
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let mut lock_name = path.as_os_str().to_os_string();
    lock_name.push(".lock");
    let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(lock_name)?;
    lock.lock_exclusive()?;
    let mut table = load_from(path)?;
    let result = edit(&mut table)?;
    let text = toml::to_string(&table)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "cannot serialize TOML configuration"))?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(text.as_bytes())?;
    temp.flush()?;
    replace_with(temp, path)?;
    Ok(result)
}

/// Puts `temp` in place of the file at `path`. Windows refuses that while
/// anything has the file open, if only for a moment (a virus scanner, the
/// search indexer, another xcmd reading it): then it is tried again.
pub fn replace_with(temp: tempfile::NamedTempFile, path: &Path) -> io::Result<()> {
    let mut temp = Some(temp);
    patiently(|| match temp.take().expect("given back by a failure").persist(path) {
        Ok(_) => Ok(()),
        Err(e) => {
            temp = Some(e.file);
            Err(e.error)
        }
    })
}

/// Tries `attempt` again for up to a second while Windows says the file is
/// in use.
fn patiently<T>(mut attempt: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    const SHARING_VIOLATION: i32 = 32;
    let start = Instant::now();
    loop {
        match attempt() {
            Err(e) if cfg!(windows)
                && (e.kind() == io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(SHARING_VIOLATION))
                && start.elapsed() < Duration::from_secs(1) => std::thread::sleep(Duration::from_millis(10)),
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_folder_given_holds_settings_and_caches() {
        let given = |k: &str| (k == CONFIG_DIR_VAR).then(|| PathBuf::from("portable").join("data"));
        assert_eq!(config_file_with(&given), Some(PathBuf::from("portable").join("data").join("settings.toml")));
        assert_eq!(cache_dir_with(&given), Some(PathBuf::from("portable").join("data").join("cache")));
        let none = |_: &str| None;
        assert_eq!(config_file_with(&none), None, "no folder of the system's either");
    }

    /// In a process of its own: portable mode is the process's.
    #[test]
    fn portable_mode_keeps_settings_caches_and_plugins_in_xcmds_folder() {
        const CHILD: &str = "XCMD_TEST_PORTABLE_CHILD";
        let Some(dir) = std::env::var_os(CHILD).map(PathBuf::from) else {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join(PORTABLE_MARKER), "").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "config::tests::portable_mode_keeps_settings_caches_and_plugins_in_xcmds_folder", "--nocapture"])
                .env(CHILD, dir.path())
                .env_remove(CONFIG_DIR_VAR)
                .output()
                .unwrap();
            assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            return;
        };
        assert!(portable().is_none());
        let portable = init_portable(&dir.join("xcmd")).expect("on");
        assert_eq!(portable.dir, dir);
        let data = dir.join("data");
        assert_eq!(std::env::var_os(CONFIG_DIR_VAR).map(PathBuf::from), Some(data.clone()), "for the plugins it starts");
        assert_eq!(config_file(), Some(data.join("settings.toml")));
        assert_eq!(cache_dir(), Some(data.join("cache")));
        assert_eq!(plugins_dir(), Some(dir.join("plugins")));
        assert_eq!(crate::secrets::store_dir(), Some(data.join("secrets")), "saved passwords too");
        update(|table| {
            table.insert("saved".into(), true.into());
            Ok(())
        })
        .unwrap();
        assert!(data.join("settings.toml").is_file(), "saved in the folder");
    }

    #[test]
    fn portable_mode_is_turned_on_by_a_file_next_to_xcmd() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("xcmd");
        assert_eq!(portable_at(&exe), None);
        fs::write(dir.path().join(PORTABLE_MARKER), "").unwrap();
        assert_eq!(portable_at(&exe), Some(dir.path().to_path_buf()));
        let portable = Portable { dir: dir.path().to_path_buf(), read_only: OnceLock::new() };
        assert!(!portable.read_only());
        assert!(portable.data_dir().is_dir(), "made when first needed");
        assert!(!writable(&dir.path().join(PORTABLE_MARKER).join("data")), "under a file: not writable");
    }

    #[test]
    fn preserves_data_and_rejects_malformed_without_leaking_it() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("settings.toml");
        assert!(load_from(&path).unwrap().is_empty());
        fs::write(&path, "[plugin.sftp]\npassword = 'secret'\n").unwrap();
        update_at(&path, |table| {
            table.insert("app".into(), toml::Value::Table(toml::Table::new()));
            Ok(())
        }).unwrap();
        assert_eq!(load_from(&path).unwrap()["plugin"]["sftp"]["password"].as_str(), Some("secret"));
        let malformed = "[plugin.sftp]\npassword = 'secret";
        fs::write(&path, malformed).unwrap();
        let err = update_at(&path, |_| Ok(())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!err.to_string().contains("secret"));
        assert_eq!(fs::read_to_string(path).unwrap(), malformed);
    }

    /// As a virus scanner does: the file is open for a moment, and can't be
    /// replaced (nor read) meanwhile.
    #[cfg(windows)]
    #[test]
    fn a_file_in_use_for_a_moment_is_waited_for() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        fs::write(&path, "count = 1\n").unwrap();
        // 1: others may read it, but not replace it. 0: nothing.
        for share in [1, 0] {
            let open = OpenOptions::new().read(true).share_mode(share).open(&path).unwrap();
            let other = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                drop(open);
            });
            update_at(&path, |table| {
                table.insert("share".into(), i64::from(share).into());
                Ok(())
            }).unwrap();
            other.join().unwrap();
            let table = load_from(&path).unwrap();
            assert_eq!((table["count"].as_integer(), table["share"].as_integer()), (Some(1), Some(i64::from(share))));
        }
    }

    #[test]
    fn concurrent_updates_do_not_lose_changes() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("settings.toml");
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let path = &path;
                scope.spawn(move || {
                    for _ in 0..20 {
                        update_at(path, |table| {
                            let count = table.get("count").and_then(toml::Value::as_integer).unwrap_or(0);
                            table.insert("count".into(), (count + 1).into());
                            Ok(())
                        }).unwrap();
                    }
                });
            }
        });
        assert_eq!(load_from(&path).unwrap()["count"].as_integer(), Some(160));
    }
}
