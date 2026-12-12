//! `link`: symbolic and hard links.

use std::fs;
use std::io;
use std::path::Path;

use xcmd_protocol::{code, NameRules, Response};

use crate::{name_rules, op_error, send, send_created};

/// Creates in folder `dir` link `name` to `target` (see `Request::Link`),
/// and answers: the new item, then `done`; or an error.
pub(crate) fn link(id: u64, dir: &str, name: &str, target: &str, hard: bool) {
    let base = Path::new(dir);
    match fs::metadata(base) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return send(&Response::error(id, code::NOT_FOUND, format!("“{dir}” is not a folder"))),
        Err(e) => return send(&op_error(id, &e, dir)),
    }
    match create_link(base, name, target, hard, &name_rules()) {
        Ok(()) => send_created(id, base, name),
        Err(e) => send(&link_error(id, &e, name, target, hard)),
    }
}

/// Creates link `name` in folder `base` to `target`, never replacing an
/// item. Errors: `InvalidInput` for a name the rules refuse (the rule
/// broken), `AlreadyExists` if `name` is taken, `NotFound` if a hard link's
/// target is missing, `IsADirectory` for a hard link to a folder.
pub(crate) fn create_link(base: &Path, name: &str, target: &str, hard: bool, rules: &NameRules) -> io::Result<()> {
    rules.check(name).map_err(|m| io::Error::new(io::ErrorKind::InvalidInput, m))?;
    if target.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "The link needs a target"));
    }
    let at = base.join(name);
    if fs::symlink_metadata(&at).is_ok() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("“{name}” already exists")));
    }
    // A relative target is relative to the link's folder (an absolute one
    // replaces `base` in the join).
    let resolved = base.join(target);
    if hard {
        if fs::metadata(&resolved)?.is_dir() {
            return Err(io::Error::new(io::ErrorKind::IsADirectory, "Folders can't have hard links; create a symbolic link instead"));
        }
        return fs::hard_link(&resolved, &at);
    }
    symlink(Path::new(target), &at, fs::metadata(&resolved).is_ok_and(|m| m.is_dir()))
}

#[cfg(unix)]
fn symlink(target: &Path, at: &Path, _dir: bool) -> io::Result<()> {
    std::os::unix::fs::symlink(target, at)
}

/// Windows tells links to folders from links to files; a link to nothing
/// is a file's.
#[cfg(windows)]
fn symlink(target: &Path, at: &Path, dir: bool) -> io::Result<()> {
    if dir { std::os::windows::fs::symlink_dir(target, at) } else { std::os::windows::fs::symlink_file(target, at) }
}

#[cfg(not(any(unix, windows)))]
fn symlink(_: &Path, _: &Path, _: bool) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "Symbolic links are not supported here"))
}

fn link_error(id: u64, e: &io::Error, name: &str, target: &str, hard: bool) -> Response {
    // ERROR_PRIVILEGE_NOT_HELD: neither Developer Mode nor an elevated process.
    if cfg!(windows) && !hard && e.raw_os_error() == Some(1314) {
        return Response::error(
            id,
            code::NOT_PERMITTED,
            "Creating symbolic links on Windows needs Developer Mode, or running as administrator",
        );
    }
    if hard && crate::transfer::crosses_devices(e) {
        return Response::error(id, code::INVALID_PATH, "A hard link must be on the same drive as its file");
    }
    match e.kind() {
        io::ErrorKind::InvalidInput => Response::error(id, code::INVALID_NAME, e.to_string()),
        io::ErrorKind::AlreadyExists => Response::error(id, code::EXISTS, format!("“{name}” already exists")),
        io::ErrorKind::IsADirectory => Response::error(id, code::INVALID_PATH, e.to_string()),
        io::ErrorKind::NotFound => Response::error(id, code::NOT_FOUND, format!("“{target}” no longer exists")),
        io::ErrorKind::Unsupported => Response::error(id, code::UNSUPPORTED, e.to_string()),
        _ => op_error(id, e, name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_links_without_replacing() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let rules = name_rules();
        fs::write(base.join("a.txt"), b"abc").unwrap();
        fs::create_dir(base.join("folder")).unwrap();
        let a = base.join("a.txt").to_string_lossy().into_owned();

        create_link(base, "hard.txt", &a, true, &rules).unwrap();
        assert_eq!(fs::read(base.join("hard.txt")).unwrap(), b"abc");
        assert!(!fs::symlink_metadata(base.join("hard.txt")).unwrap().file_type().is_symlink());
        // Relative to the folder, too.
        create_link(base, "hard2.txt", "a.txt", true, &rules).unwrap();

        let err = |r: io::Result<()>| r.unwrap_err().kind();
        assert_eq!(err(create_link(base, "hard.txt", &a, true, &rules)), io::ErrorKind::AlreadyExists);
        assert_eq!(err(create_link(base, "h", "folder", true, &rules)), io::ErrorKind::IsADirectory);
        assert_eq!(err(create_link(base, "h", "missing", true, &rules)), io::ErrorKind::NotFound);
        assert_eq!(err(create_link(base, "..", &a, true, &rules)), io::ErrorKind::InvalidInput);
        assert_eq!(err(create_link(base, "h", "", false, &rules)), io::ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(base.join("h")).is_err());

        // Symbolic links need a privilege on Windows that a test can't count on.
        match create_link(base, "sym", "folder", false, &rules) {
            Err(e) if cfg!(windows) && e.raw_os_error() == Some(1314) => return,
            r => r.unwrap(),
        }
        let meta = fs::symlink_metadata(base.join("sym")).unwrap();
        assert!(meta.file_type().is_symlink() && base.join("sym").is_dir());
        assert_eq!(fs::read_link(base.join("sym")).unwrap(), Path::new("folder"));
        // A link to nothing (yet) is fine.
        create_link(base, "dangling", "nothing", false, &rules).unwrap();
        assert!(fs::symlink_metadata(base.join("dangling")).unwrap().file_type().is_symlink());
        assert_eq!(err(create_link(base, "sym", &a, false, &rules)), io::ErrorKind::AlreadyExists);
    }
}
