//! Checked removal of local sources after a cross-plugin copy.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub struct LocalMove {
    roots: Vec<Root>,
}

struct Root {
    path: PathBuf,
    entries: BTreeMap<PathBuf, Option<File>>,
}

impl LocalMove {
    pub fn new() -> Self {
        Self { roots: Vec::new() }
    }

    pub fn add_root(&mut self, path: &Path) {
        self.roots.push(Root {
            path: path.to_owned(),
            entries: BTreeMap::new(),
        });
    }

    /// Leaves item `path` where it is: it wasn't copied whole.
    pub fn leave(&mut self, path: &Path) {
        self.roots.retain(|root| root.path != path);
    }

    /// Adds `path`, copied as `snapshot` (None: a folder), to the root it is
    /// in.
    pub fn add(&mut self, path: &Path, snapshot: Option<File>) -> io::Result<()> {
        let (root, relative) = self
            .roots
            .iter_mut()
            .find_map(|root| {
                let relative = path.strip_prefix(&root.path).ok()?.to_owned();
                Some((root, relative))
            })
            .ok_or_else(|| io::Error::other("Move entry is outside its source"))?;
        if root.entries.insert(relative, snapshot).is_some() {
            return Err(io::Error::other("Duplicate source entry"));
        }
        Ok(())
    }

    pub fn check_destination(&self, destination: &Path) -> io::Result<()> {
        let destination = fs::canonicalize(destination)?;
        for root in &self.roots {
            let source = fs::canonicalize(&root.path)?;
            if destination.starts_with(&source) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Destination is inside a source item",
                ));
            }
        }
        Ok(())
    }

    /// Removes copied roots only after validating their snapshots.
    pub fn remove(mut self, cancelled: &AtomicBool) -> io::Result<()> {
        check(cancelled)?;
        let first = self
            .roots
            .first()
            .ok_or_else(|| io::Error::other("No move sources"))?;
        let parent = first
            .path
            .parent()
            .ok_or_else(|| io::Error::other("Source has no parent"))?
            .to_owned();
        if self
            .roots
            .iter()
            .any(|root| root.path.parent() != Some(parent.as_path()))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Move sources have different parents",
            ));
        }
        let mut names = HashSet::new();
        for root in &self.roots {
            let name = root
                .path
                .file_name()
                .ok_or_else(|| io::Error::other("Source has no name"))?;
            if !names.insert(name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Duplicate move source",
                ));
            }
        }
        for root in &mut self.roots {
            verify(&root.path, &mut root.entries, cancelled)?;
        }
        let mut removed = false;
        for mut root in self.roots {
            let staged = match check(cancelled).and_then(|_| stage_source(&root.path)) {
                Ok(path) => path,
                Err(error) if removed => {
                    return Err(io::Error::other(format!(
                        "{error}; source removal is partial"
                    )))
                }
                Err(error) => return Err(error),
            };
            let mut partial = false;
            let result = verify(&staged, &mut root.entries, cancelled)
                .and_then(|_| remove_verified(&staged, &mut root.entries, cancelled, &mut partial));
            if let Err(error) = result {
                let message = match rename_without_replace(&staged, &root.path) {
                    Ok(()) => format!(
                        "{error}; remaining source restored to {}",
                        root.path.display()
                    ),
                    Err(restore) => format!(
                        "{error}; remaining source is at {}; restore it manually ({restore})",
                        staged.display()
                    ),
                };
                let kind = if removed || partial {
                    io::ErrorKind::Other
                } else {
                    error.kind()
                };
                let suffix = if removed || partial {
                    "; source removal is partial"
                } else {
                    ""
                };
                return Err(io::Error::new(kind, format!("{message}{suffix}")));
            }
            removed = true;
        }
        Ok(())
    }
}

impl Default for LocalMove {
    fn default() -> Self {
        Self::new()
    }
}

/// Renames a source to a unique sibling without replacing an existing entry.
pub fn stage_source(source: &Path) -> io::Result<PathBuf> {
    let parent = source
        .parent()
        .ok_or_else(|| io::Error::other("Source has no parent"))?;
    let temporary = tempfile::Builder::new()
        .prefix(".xcmd-stage-")
        .tempfile_in(parent)?;
    let path = temporary.path().to_owned();
    temporary.close()?;
    rename_without_replace(source, &path)?;
    Ok(path)
}

#[cfg(windows)]
pub fn rename_without_replace(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileW(source: *const u16, destination: *const u16) -> i32;
    }
    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let destination: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    // SAFETY: Both paths are NUL-terminated and remain alive for the call.
    if unsafe { MoveFileW(source.as_ptr(), destination.as_ptr()) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "redox"
))]
pub fn rename_without_replace(source: &Path, destination: &Path) -> io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    renameat_with(CWD, source, CWD, destination, RenameFlags::NOREPLACE).map_err(Into::into)
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "redox"
)))]
pub fn rename_without_replace(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Safe local moves are unavailable on this platform",
    ))
}

fn check(cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "Move cancelled"))
    } else {
        Ok(())
    }
}

fn verify_file(
    path: &Path,
    expected: &mut File,
    cancelled: &AtomicBool,
    remove: bool,
) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(if remove { 1 | 4 } else { 1 });
    }
    let mut actual = options.open(path)?;
    if !actual.metadata()?.is_file() {
        return Err(io::Error::other("Source changed type during the copy"));
    }
    expected.seek(SeekFrom::Start(0))?;
    let mut a = [0; 65536];
    let mut b = [0; 65536];
    loop {
        check(cancelled)?;
        let count = expected.read(&mut a)?;
        if let Err(error) = actual.read_exact(&mut b[..count]) {
            if error.kind() != io::ErrorKind::UnexpectedEof {
                return Err(error);
            }
            return Err(io::Error::other("Source file changed during the copy"));
        }
        if a[..count] != b[..count] {
            return Err(io::Error::other("Source file changed during the copy"));
        }
        if count == 0 {
            if actual.read(&mut b[..1])? != 0 {
                return Err(io::Error::other("Source file changed during the copy"));
            }
            break;
        }
    }
    if remove {
        check(cancelled)?;
        fs::remove_file(path)?;
    }
    Ok(())
}

fn remove_verified(
    root: &Path,
    expected: &mut BTreeMap<PathBuf, Option<File>>,
    cancelled: &AtomicBool,
    partial: &mut bool,
) -> io::Result<()> {
    let mut paths: Vec<_> = expected.keys().cloned().collect();
    paths.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for relative in paths {
        check(cancelled)?;
        let path = if relative.as_os_str().is_empty() {
            root.to_owned()
        } else {
            root.join(&relative)
        };
        let metadata = fs::symlink_metadata(&path)?;
        match expected.get_mut(&relative).expect("known source entry") {
            Some(snapshot) if metadata.file_type().is_file() => {
                verify_file(&path, snapshot, cancelled, true)?
            }
            None if metadata.file_type().is_dir() => fs::remove_dir(&path)?,
            _ => return Err(io::Error::other("Source changed type during removal")),
        }
        *partial = true;
    }
    Ok(())
}

fn verify(
    root: &Path,
    expected: &mut BTreeMap<PathBuf, Option<File>>,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    let mut pending = vec![PathBuf::new()];
    let mut visited = HashSet::new();
    while let Some(relative) = pending.pop() {
        check(cancelled)?;
        let path = if relative.as_os_str().is_empty() {
            root.to_owned()
        } else {
            root.join(&relative)
        };
        let metadata = fs::symlink_metadata(&path)?;
        let entry = expected
            .get_mut(&relative)
            .ok_or_else(|| io::Error::other("Source gained an item during the copy"))?;
        if metadata.file_type().is_dir() && entry.is_none() {
            for child in fs::read_dir(&path)? {
                pending.push(relative.join(child?.file_name()));
            }
        } else if metadata.file_type().is_file() {
            let expected = entry
                .as_mut()
                .ok_or_else(|| io::Error::other("Source changed type during the copy"))?;
            verify_file(&path, expected, cancelled, false)?;
        } else {
            return Err(io::Error::other("Source changed type during the copy"));
        }
        visited.insert(relative);
    }
    if visited.len() != expected.len() {
        return Err(io::Error::other("Source lost an item during the copy"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(root: &Path) -> LocalMove {
        let mut result = LocalMove::new();
        result.add_root(root);
        result.add(root, None).unwrap();
        result.add(&root.join("empty"), None).unwrap();
        let mut snapshot = tempfile::tempfile().unwrap();
        use std::io::Write;
        snapshot.write_all(b"copied").unwrap();
        result.add(&root.join("file"), Some(snapshot)).unwrap();
        result
    }

    #[test]
    fn removes_the_original_tree_and_rejects_changed_sources() {
        for changed in 0..3 {
            let parent = tempfile::tempdir().unwrap();
            let root = parent.path().join("folder");
            fs::create_dir(&root).unwrap();
            fs::create_dir(root.join("empty")).unwrap();
            fs::write(root.join("file"), b"copied").unwrap();
            let manifest = manifest(&root);
            if changed == 1 {
                fs::write(root.join("file"), b"newer").unwrap();
            } else if changed == 2 {
                fs::write(root.join("new"), b"new file").unwrap();
            }
            let result = manifest.remove(&AtomicBool::new(false));
            if changed != 0 {
                assert!(result.is_err());
                assert_eq!(
                    fs::read(root.join("file")).unwrap(),
                    if changed == 1 {
                        b"newer".as_slice()
                    } else {
                        b"copied".as_slice()
                    }
                );
                if changed == 2 {
                    assert_eq!(fs::read(root.join("new")).unwrap(), b"new file");
                }
            } else {
                result.unwrap();
                assert!(!root.exists());
                assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);
            }
        }
    }

    #[test]
    fn cancellation_and_destination_inside_source_leave_source_in_place() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("folder");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        fs::write(root.join("file"), b"copied").unwrap();
        let move_source = manifest(&root);
        assert!(move_source.check_destination(&root.join("empty")).is_err());
        let error = move_source.remove(&AtomicBool::new(true)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(fs::read(root.join("file")).unwrap(), b"copied");
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 1);
    }

    #[test]
    fn removes_multiple_sources_without_retaining_staging() {
        use std::io::Write;
        let parent = tempfile::tempdir().unwrap();
        let mut sources = LocalMove::new();
        for name in ["a.txt", "b.txt"] {
            let path = parent.path().join(name);
            fs::write(&path, name).unwrap();
            let mut snapshot = tempfile::tempfile().unwrap();
            snapshot.write_all(name.as_bytes()).unwrap();
            sources.add_root(&path);
            sources.add(&path, Some(snapshot)).unwrap();
        }
        sources.remove(&AtomicBool::new(false)).unwrap();
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);
    }

    #[test]
    fn staging_rename_never_overwrites_an_existing_target() {
        let parent = tempfile::tempdir().unwrap();
        let source = parent.path().join("source");
        let target = parent.path().join("target");
        fs::write(&source, b"source").unwrap();
        fs::write(&target, b"target").unwrap();
        assert!(rename_without_replace(&source, &target).is_err());
        assert_eq!(fs::read(&source).unwrap(), b"source");
        assert_eq!(fs::read(&target).unwrap(), b"target");
        let source_dir = parent.path().join("source-dir");
        let target_dir = parent.path().join("target-dir");
        fs::create_dir(&source_dir).unwrap();
        fs::create_dir(&target_dir).unwrap();
        assert!(rename_without_replace(&source_dir, &target_dir).is_err());
        assert!(source_dir.is_dir());
        assert!(target_dir.is_dir());
    }

    #[cfg(windows)]
    #[test]
    fn reports_partial_removal_when_a_later_source_is_locked() {
        use std::io::Write;
        use std::os::windows::fs::OpenOptionsExt;
        let parent = tempfile::tempdir().unwrap();
        let first = parent.path().join("first");
        let second = parent.path().join("second");
        fs::write(&first, b"first").unwrap();
        fs::write(&second, b"second").unwrap();
        let locked = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&second)
            .unwrap();
        let mut sources = LocalMove::new();
        for (path, data) in [
            (&first, b"first".as_slice()),
            (&second, b"second".as_slice()),
        ] {
            let mut snapshot = tempfile::tempfile().unwrap();
            snapshot.write_all(data).unwrap();
            sources.add_root(path);
            sources.add(path, Some(snapshot)).unwrap();
        }
        let error = sources
            .remove(&AtomicBool::new(false))
            .unwrap_err()
            .to_string();
        assert!(error.contains("partial"), "{error}");
        assert!(!first.exists());
        assert_eq!(fs::read(&second).unwrap(), b"second");
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 1);
        drop(locked);
    }

    #[test]
    fn removal_never_deletes_unexpected_entries() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("folder");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        fs::write(root.join("file"), b"copied").unwrap();
        let mut source = manifest(&root);
        fs::write(root.join("new"), b"new data").unwrap();
        let mut partial = false;
        assert!(remove_verified(
            &root,
            &mut source.roots[0].entries,
            &AtomicBool::new(false),
            &mut partial
        )
        .is_err());
        assert!(partial);
        assert_eq!(fs::read(root.join("new")).unwrap(), b"new data");
    }
}
