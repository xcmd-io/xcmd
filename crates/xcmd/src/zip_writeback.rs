//! Prepares nested archive replacements without modifying their sources.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tempfile::NamedTempFile;
use xcmd_core::host::PluginHost;
use xcmd_core::view::source::{ByteSource, LocalFile, PluginFile};

pub struct Layer {
    pub snapshot: File,
    /// Path of the previous (inner) archive in this archive.
    pub inner: Option<String>,
}

pub enum Edit {
    Mkdir(String),
    Rename { from: String, to: String },
    Delete(Vec<String>),
    Copy { items: Vec<(String, String)>, moving: bool },
    Import { source: Arc<PluginHost>, items: Vec<(String, String, bool)>, moving: bool },
    /// Replaces the bytes of the file `path` with those of the local `file`
    /// (an edited copy), only if the entry still holds the bytes of `base`
    /// (what it held when the copy was made).
    Replace { path: String, file: PathBuf, base: PathBuf },
    /// Adds the file `path` with the bytes of the local `file`; fails if
    /// `path` exists.
    Create { path: String, file: PathBuf },
}

pub fn normalize(path: &str, base: &str) -> io::Result<String> {
    if path.contains(['\\', '\0']) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid archive path"));
    }
    let mut parts = Vec::new();
    if !path.starts_with('/') {
        parts.extend(base.split('/').filter(|part| !part.is_empty()));
    }
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.pop().is_none() => return Err(io::Error::new(io::ErrorKind::InvalidInput, "Path escapes the archive")),
            ".." => {}
            other => parts.push(other),
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

struct CheckedOutput<'a> {
    file: &'a mut File,
    cancelled: &'a AtomicBool,
}

impl Write for CheckedOutput<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        check(self.cancelled)?;
        self.file.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        check(self.cancelled)?;
        self.file.flush()
    }
}

impl Seek for CheckedOutput<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        check(self.cancelled)?;
        self.file.seek(position)
    }
}

fn check(cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "Archive edit cancelled"))
    } else {
        Ok(())
    }
}

struct CompareSnapshot<'a> {
    file: File,
    remaining: u64,
    cancelled: &'a AtomicBool,
    /// The error when the bytes differ.
    changed: &'static str,
}

impl Write for CompareSnapshot<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        check(self.cancelled)?;
        if data.len() as u64 > self.remaining {
            return Err(io::Error::other(self.changed));
        }
        let mut expected = vec![0; data.len()];
        self.file.read_exact(&mut expected)?;
        if expected != data {
            return Err(io::Error::other(self.changed));
        }
        self.remaining -= data.len() as u64;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

/// Produces replacements from the edited inner archive outward. All input
/// snapshots remain unchanged, and the caller owns the temporary results.
#[cfg(test)]
pub fn prepare(layers: Vec<Layer>, edit: Edit, cancelled: &Arc<AtomicBool>) -> io::Result<Vec<NamedTempFile>> {
    prepare_with_removals(layers, edit, cancelled).map(|(outputs, _)| outputs)
}

pub enum Removals {
    Local(crate::local_move::LocalMove),
    Remote(Arc<PluginHost>, Vec<crate::cross_transfer::Removal>),
}

impl Removals {
    pub fn remove(self, cancelled: &AtomicBool) -> io::Result<()> {
        match self {
            Self::Local(local) => local.remove(cancelled),
            Self::Remote(source, entries) => crate::cross_transfer::remove_copied(&source, entries, cancelled),
        }
    }
}

fn prepare_with_removals(layers: Vec<Layer>, edit: Edit, cancelled: &Arc<AtomicBool>) -> io::Result<(Vec<NamedTempFile>, Option<Removals>)> {
    if layers.is_empty() || layers[0].inner.is_some() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid archive layer chain"));
    }
    let mut outputs: Vec<NamedTempFile> = Vec::with_capacity(layers.len());
    let mut imports = Vec::new();
    let mut import_entries = Vec::new();
    let mut removals = None;
    if let Edit::Replace { file, .. } | Edit::Create { file, .. } = &edit {
        imports.push(xcmd_core::mount::local_snapshot(file, cancelled)?);
    }
    if let Edit::Import { source, items, moving } = &edit {
        if *moving {
            if source.info.local {
                removals = Some(Removals::Local(crate::local_move::LocalMove::new()));
            } else if source.info.supports(xcmd_protocol::op::REMOVE_IF_REVISION) {
                removals = Some(Removals::Remote(source.clone(), Vec::new()));
            } else {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "Source does not support conditional removal"));
            }
        }
        for (path, destination, directory) in items {
            let parent = xcmd_core::path::parent(path, &source.info.sep)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Source has no parent"))?;
            let name = xcmd_core::path::file_name(path, &source.info.sep);
            let entries = crate::cross_transfer::tree(source, &parent, &name, destination, "/", &xcmd_protocol::NameRules::basic("/"), cancelled)?;
            if entries[0].directory != *directory {
                return Err(io::Error::other("Source item changed type before copying"));
            }
            if let Some(Removals::Local(local)) = &mut removals {
                local.add_root(Path::new(&entries[0].source));
            }
            for entry in entries {
                let id = if entry.directory {
                    match &mut removals {
                        Some(Removals::Remote(_, entries)) => entries.push(crate::cross_transfer::Removal::Directory { path: entry.source.clone() }),
                        Some(Removals::Local(local)) => local.add(Path::new(&entry.source), None)?,
                        None => {}
                    }
                    None
                } else {
                    let snapshot = if source.info.local {
                        let snapshot = xcmd_core::mount::local_snapshot(std::path::Path::new(&entry.source), cancelled)?;
                        if let Some(Removals::Local(local)) = &mut removals {
                            local.add(Path::new(&entry.source), Some(snapshot.reopen()?))?;
                        }
                        snapshot
                    } else {
                        let mut file = PluginFile::open(source.clone(), entry.source.clone(), cancelled.clone())?;
                        if let Some(Removals::Remote(_, entries)) = &mut removals {
                            entries.push(crate::cross_transfer::Removal::File { path: entry.source, revision: file.revision().to_owned() });
                        }
                        xcmd_core::mount::snapshot(&mut file, cancelled)?
                    };
                    let id = imports.len() as u64;
                    imports.push(snapshot);
                    Some(id)
                };
                import_entries.push((entry.destination, id));
            }
        }
    }
    let mut previous_snapshot: Option<File> = None;
    for (index, layer) in layers.into_iter().enumerate() {
        check(cancelled)?;
        let snapshot = layer.snapshot.try_clone()?;
        let archive = xcmd_plugin_zip::open(layer.snapshot)?;
        let mut plan = archive.edit();
        if index == 0 {
            match &edit {
                Edit::Mkdir(path) => {
                    let mut current = String::new();
                    for part in path.split('/') {
                        if part.is_empty() || matches!(part, "." | "..") {
                            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid archive folder"));
                        }
                        if !current.is_empty() {
                            current.push('/');
                        }
                        current.push_str(part);
                        let existing = plan.entries().find(|entry| entry.path == current).map(|entry| entry.directory);
                        if let Some(directory) = existing {
                            if !directory || current == *path {
                                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "Archive destination already exists"));
                            }
                        } else {
                            plan.add_directory(&current)?;
                        }
                    }
                }
                Edit::Rename { from, to } => plan.rename(from, to)?,
                Edit::Delete(paths) => {
                    for path in paths {
                        plan.remove(path)?;
                    }
                }
                Edit::Copy { items, moving } => {
                    for (from, to) in items {
                        if *moving { plan.rename(from, to)?; } else { plan.copy(from, to)?; }
                    }
                }
                Edit::Replace { path, base, .. } => {
                    const CHANGED: &str = "The file changed in the archive since it was opened for editing";
                    let base = File::open(base)?;
                    let length = base.metadata()?.len();
                    if !archive.entries().any(|entry| entry.path == *path && !entry.directory && entry.size == length) {
                        return Err(io::Error::other(CHANGED));
                    }
                    let mut comparison = CompareSnapshot { file: base, remaining: length, cancelled, changed: CHANGED };
                    archive.read_file(path, &mut comparison, length)?;
                    if comparison.remaining != 0 {
                        return Err(io::Error::other(CHANGED));
                    }
                    plan.replace_file(path, 0)?;
                }
                Edit::Create { path, .. } => plan.add_file(path, 0)?,
                Edit::Import { .. } => {
                    for (to, id) in &import_entries {
                        if let Some(id) = id {
                            plan.add_file(to, *id)?;
                        } else {
                            plan.add_directory(to)?;
                        }
                    }
                }
            }
        } else {
            let inner = layer.inner.as_deref().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Missing inner archive path"))?;
            let mut original = previous_snapshot.take().ok_or_else(|| io::Error::other("Missing nested archive snapshot"))?;
            let length = original.metadata()?.len();
            if !archive.entries().any(|entry| entry.path == inner && !entry.directory && entry.size == length) {
                return Err(io::Error::other("Nested archive changed; reopen it before editing"));
            }
            original.seek(SeekFrom::Start(0))?;
            let mut comparison = CompareSnapshot {
                file: original,
                remaining: length,
                cancelled,
                changed: "Nested archive changed; reopen it before editing",
            };
            archive.read_file(inner, &mut comparison, length)?;
            if comparison.remaining != 0 {
                return Err(io::Error::other("Nested archive changed; reopen it before editing"));
            }
            plan.replace_file(inner, 0)?;
        }
        let mut output = NamedTempFile::new()?;
        archive.rewrite(&plan, &mut CheckedOutput { file: output.as_file_mut(), cancelled }, |source, sink| {
            let input = if index == 0 {
                imports.get(source as usize).ok_or_else(|| io::Error::other("Missing imported file"))?
            } else {
                outputs.last().ok_or_else(|| io::Error::other("Missing nested archive replacement"))?
            };
            let mut input = input.reopen()?;
            io::copy(&mut input, sink)?;
            Ok(())
        })?;
        output.as_file_mut().flush()?;
        outputs.push(output);
        previous_snapshot = Some(snapshot);
    }
    Ok((outputs, removals))
}

#[derive(Debug)]
pub struct Failure {
    pub error: io::Error,
    /// Once the commit starts, a failed request may have changed the source.
    pub may_have_changed: bool,
}

fn local_commit(path: &Path, expected: &mut File, replacement: &NamedTempFile, cancelled: &AtomicBool) -> Result<(), Failure> {
    let before = |error| Failure { error, may_have_changed: false };
    let parent = path.parent().ok_or_else(|| before(io::Error::other("Archive has no parent folder")))?;
    path.file_name().ok_or_else(|| before(io::Error::other("Archive has no filename")))?;
    let mut staged = NamedTempFile::new_in(parent).map_err(before)?;
    let mut input = replacement.reopen().map_err(before)?;
    io::copy(&mut input, &mut CheckedOutput { file: staged.as_file_mut(), cancelled }).map_err(before)?;
    staged.as_file_mut().sync_all().map_err(before)?;
    check(cancelled).map_err(before)?;
    let original = crate::local_move::stage_source(path).map_err(before)?;
    let result = (|| -> io::Result<()> {
        let metadata = std::fs::symlink_metadata(&original)?;
        if !metadata.file_type().is_file() {
            return Err(io::Error::other("Archive source is not a regular file"));
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1);
        }
        let mut actual = options.open(&original)?;
        expected.seek(SeekFrom::Start(0))?;
        let mut a = [0; 65536];
        let mut b = [0; 65536];
        loop {
            check(cancelled)?;
            let count = expected.read(&mut a)?;
            if let Err(error) = actual.read_exact(&mut b[..count]) {
                return Err(if error.kind() == io::ErrorKind::UnexpectedEof {
                    io::Error::other("Archive changed since it was opened")
                } else {
                    error
                });
            }
            if a[..count] != b[..count] {
                return Err(io::Error::other("Archive changed since it was opened"));
            }
            if count == 0 {
                if actual.read(&mut b[..1])? != 0 {
                    return Err(io::Error::other("Archive changed since it was opened"));
                }
                break;
            }
        }
        staged.as_file().set_permissions(metadata.permissions())?;
        check(cancelled)?;
        staged.persist_noclobber(path).map_err(|error| error.error)?;
        Ok(())
    })();
    if let Err(error) = result {
        let message = match crate::local_move::rename_without_replace(&original, path) {
            Ok(()) => format!("{error}; the original was restored"),
            Err(restore) => format!("{error}; the original remains at {}; restore it manually ({restore})", original.display()),
        };
        return Err(Failure { error: io::Error::new(error.kind(), message), may_have_changed: true });
    }
    std::fs::remove_file(&original).map_err(|error| Failure {
        error: io::Error::other(format!("Archive was saved, but its temporary original could not be removed at {}: {error}", original.display())),
        may_have_changed: true,
    })?;
    Ok(())
}

pub fn commit(
    layers: Vec<Layer>,
    edit: Edit,
    host: Arc<PluginHost>,
    path: &str,
    revision: &str,
    cancelled: Arc<AtomicBool>,
) -> Result<(Vec<NamedTempFile>, String, Option<Removals>), Failure> {
    let before_commit = |error| Failure { error, may_have_changed: false };
    let after_commit = |error| Failure { error, may_have_changed: true };
    let mut expected = layers.last().ok_or_else(|| before_commit(io::Error::other("Missing archive snapshot")))?
        .snapshot.try_clone().map_err(before_commit)?;
    let (outputs, removals) = prepare_with_removals(layers, edit, &cancelled).map_err(before_commit)?;
    if host.info.local {
        if let Some(Removals::Local(local)) = &removals {
            local.check_destination(Path::new(path)).map_err(before_commit)?;
        }
    }
    let outer = outputs.last().expect("nonempty archive chain");
    if host.info.local {
        local_commit(Path::new(path), &mut expected, outer, &cancelled)?;
        return Ok((outputs, "local".to_owned(), removals));
    }
    let mut source = LocalFile::open(outer.path()).map_err(before_commit)?;
    xcmd_core::transfer::write(&host, path, Some(revision), &mut source, &cancelled)
        .map_err(after_commit)?;
    let mut actual = PluginFile::open(host, path.to_owned(), Arc::new(AtomicBool::new(false)))
        .map_err(after_commit)?;
    if source.len() != actual.len() {
        return Err(after_commit(io::Error::other("Archive changed after it was written")));
    }
    let mut expected = vec![0; 1024 * 1024];
    let mut received = vec![0; expected.len()];
    let mut offset = 0;
    while offset < source.len() {
        let length = (source.len() - offset).min(expected.len() as u64) as usize;
        if source.read_at(offset, &mut expected[..length]).map_err(after_commit)? != length
            || actual.read_at(offset, &mut received[..length]).map_err(after_commit)? != length
            || expected[..length] != received[..length]
        {
            return Err(after_commit(io::Error::other("Archive changed after it was written")));
        }
        offset += length as u64;
    }
    Ok((outputs, actual.revision().to_owned(), removals))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(name: &str, data: &[u8]) -> NamedTempFile {
        let mut output = NamedTempFile::new().unwrap();
        let mut writer = rawzip::ZipArchiveWriter::new(output.as_file_mut());
        let (mut file, config) = writer.new_file(name).start().unwrap();
        let mut sink = config.wrap(&mut file);
        sink.write_all(data).unwrap();
        let (_, descriptor) = sink.finish().unwrap();
        file.finish(descriptor).unwrap();
        writer.finish().unwrap();
        output
    }

    #[test]
    fn replaces_an_edited_file_only_if_unchanged_in_the_archive() {
        let dir = tempfile::tempdir().unwrap();
        let (edited, base) = (dir.path().join("edited"), dir.path().join("base"));
        std::fs::write(&edited, b"edited text").unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let replace = || Edit::Replace { path: "dir/file.txt".into(), file: edited.clone(), base: base.clone() };

        let source = archive("dir/file.txt", b"text");
        std::fs::write(&base, b"text").unwrap();
        let outputs = prepare(vec![Layer { snapshot: source.reopen().unwrap(), inner: None }], replace(), &cancelled).unwrap();
        let rewritten = xcmd_plugin_zip::open(outputs[0].reopen().unwrap()).unwrap();
        let mut data = Vec::new();
        rewritten.read_file("dir/file.txt", &mut data, 100).unwrap();
        assert_eq!(data, b"edited text");

        // Changed meanwhile: same size, other bytes; or another size.
        for held in [&b"TEXT"[..], b"longer text"] {
            let source = archive("dir/file.txt", held);
            let error = prepare(vec![Layer { snapshot: source.reopen().unwrap(), inner: None }], replace(), &cancelled).unwrap_err();
            assert!(error.to_string().contains("changed in the archive"), "{error}");
        }
    }

    #[test]
    fn creates_a_file_only_where_there_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        std::fs::write(&empty, b"").unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let source = archive("file.txt", b"text");
        let create = |path: &str| Edit::Create { path: path.into(), file: empty.clone() };
        let outputs = prepare(vec![Layer { snapshot: source.reopen().unwrap(), inner: None }], create("new.txt"), &cancelled).unwrap();
        let rewritten = xcmd_plugin_zip::open(outputs[0].reopen().unwrap()).unwrap();
        assert!(rewritten.entries().any(|entry| entry.path == "new.txt" && !entry.directory && entry.size == 0));
        let error = prepare(vec![Layer { snapshot: source.reopen().unwrap(), inner: None }], create("file.txt"), &cancelled).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn prepares_nested_edit_without_changing_originals() {
        let inner = archive("file.txt", b"data");
        let outer = archive("nested.zip", &std::fs::read(inner.path()).unwrap());
        let original = std::fs::read(outer.path()).unwrap();
        let outputs = prepare(
            vec![
                Layer { snapshot: inner.reopen().unwrap(), inner: None },
                Layer { snapshot: outer.reopen().unwrap(), inner: Some("nested.zip".into()) },
            ],
            Edit::Rename { from: "file.txt".into(), to: "new.txt".into() },
            &Arc::new(AtomicBool::new(false)),
        ).unwrap();
        let rewritten = xcmd_plugin_zip::open(outputs[1].reopen().unwrap()).unwrap();
        let mut inner_bytes = Vec::new();
        rewritten.read_file("nested.zip", &mut inner_bytes, 1_000_000).unwrap();
        let nested = xcmd_plugin_zip::open(std::io::Cursor::new(inner_bytes)).unwrap();
        let mut data = Vec::new();
        nested.read_file("new.txt", &mut data, 100).unwrap();
        assert_eq!(data, b"data");
        assert_eq!(std::fs::read(outer.path()).unwrap(), original);
    }

    #[test]
    fn rejected_or_cancelled_edit_keeps_the_source() {
        let source = archive("file.txt", b"data");
        let original = std::fs::read(source.path()).unwrap();
        let layer = || Layer { snapshot: source.reopen().unwrap(), inner: None };
        assert!(prepare(vec![layer()], Edit::Delete(vec!["missing".into()]), &Arc::new(AtomicBool::new(false))).is_err());
        let error = prepare(vec![layer()], Edit::Mkdir("folder".into()), &Arc::new(AtomicBool::new(true))).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(std::fs::read(source.path()).unwrap(), original);
    }

    #[test]
    fn refuses_to_replace_an_inner_archive_from_a_stale_snapshot() {
        let stale = archive("file.txt", b"old");
        let current = archive("file.txt", b"new");
        let outer = archive("nested.zip", &std::fs::read(current.path()).unwrap());
        let original = std::fs::read(outer.path()).unwrap();
        let error = prepare(
            vec![
                Layer { snapshot: stale.reopen().unwrap(), inner: None },
                Layer { snapshot: outer.reopen().unwrap(), inner: Some("nested.zip".into()) },
            ],
            Edit::Mkdir("folder".into()),
            &Arc::new(AtomicBool::new(false)),
        ).unwrap_err();
        assert!(error.to_string().contains("Nested archive changed"));
        assert_eq!(std::fs::read(outer.path()).unwrap(), original);
    }

    #[test]
    fn normalizes_archive_destinations_without_escaping_root() {
        assert_eq!(normalize("../other", "/dir/sub").unwrap(), "/dir/other");
        assert_eq!(normalize("/other", "/dir/sub").unwrap(), "/other");
        assert!(normalize("../../..", "/dir/sub").is_err());
        assert!(normalize("a\\b", "/").is_err());
    }

    #[test]
    fn local_commit_removes_temporary_original_and_refuses_changed_sources() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("archive.zip");
        std::fs::write(&path, b"original").unwrap();
        let expected = archive("file.txt", b"data");
        let mut original = NamedTempFile::new().unwrap();
        original.write_all(b"original").unwrap();
        local_commit(&path, &mut original.reopen().unwrap(), &expected, &AtomicBool::new(false)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), std::fs::read(expected.path()).unwrap());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);

        std::fs::write(&path, b"external change").unwrap();
        let failure = local_commit(&path, &mut original.reopen().unwrap(), &expected, &AtomicBool::new(false)).unwrap_err();
        assert!(failure.may_have_changed);
        assert!(failure.error.to_string().contains("changed since it was opened"));
        assert_eq!(std::fs::read(&path).unwrap(), b"external change");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}
