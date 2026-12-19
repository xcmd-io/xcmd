//! Shared application and plugin configuration.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use fs2::FileExt;

fn env_dir(k: &str) -> Option<PathBuf> {
    std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The folder for caches: what loose plugin executables told about
/// themselves, the plugin catalog. Losing it costs only time.
pub fn cache_dir() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        env_dir("LOCALAPPDATA").map(|d| d.join("xcmd").join("cache"))
    } else if cfg!(target_os = "macos") {
        env_dir("HOME").map(|h| h.join("Library").join("Caches").join("xcmd"))
    } else {
        env_dir("XDG_CACHE_HOME").or_else(|| env_dir("HOME").map(|h| h.join(".cache"))).map(|d| d.join("xcmd"))
    };
    base
}

/// The folder installed plugin packages live in, one folder per package
/// (`<id>/current.json` naming the active `<id>/<version>/`).
pub fn plugins_dir() -> Option<PathBuf> {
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
    let env = env_dir;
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
    let text = match fs::read_to_string(path) {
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
    temp.persist(path).map_err(|e| e.error)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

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
