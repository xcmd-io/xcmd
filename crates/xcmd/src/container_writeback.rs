//! Coordinates provider-owned nested container replacements.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tempfile::NamedTempFile;
use xcmd_core::host::PluginHost;
use xcmd_core::search::Query;
use xcmd_core::view::source::{ByteSource, LocalFile, PluginFile};
use xcmd_protocol::{ContainerChange, ContainerOptions, EntryMeta};

pub struct Layer {
    pub host: Arc<PluginHost>,
    pub snapshot: File,
    /// Path of the previous (inner) archive in this archive.
    pub inner: Option<String>,
}

pub enum Edit {
    Mkdir(String),
    Rename { from: String, to: String },
    Delete(Vec<String>),
    /// Copies or moves items within the archive. `folder`: the folder they
    /// go to, made first (with its parents) if it isn't there.
    Copy { items: Vec<(String, String)>, moving: bool, folder: Option<String> },
    /// Brings items of `source` into the archive; `folder` as for `Copy`.
    Import { source: Arc<PluginHost>, items: Vec<(String, String, bool)>, moving: bool, folder: Option<String> },
    /// Packs items of `source` into a new archive (Alt+F5): as `Import`,
    /// with what [`Pack`] says.
    Pack { source: Arc<PluginHost>, items: Vec<(String, String, bool)>, pack: Pack },
    /// Replaces the bytes of the file `path` with those of the local `file`
    /// (an edited copy), only if the entry still holds the bytes of `base`
    /// (what it held when the copy was made).
    Replace { path: String, file: PathBuf, base: PathBuf },
    /// Adds the file `path` with the bytes of the local `file`; fails if
    /// `path` exists.
    Create { path: String, file: PathBuf },
    /// Changes entries' times, permissions or hidden attribute (Properties):
    /// `set_meta` changes.
    Meta(Vec<ContainerChange>),
}

/// How items are packed into a new archive.
pub struct Pack {
    /// Compression level (and comment).
    pub options: ContainerOptions,
    /// Names left out below the selected items (folders with all they
    /// hold), as after `|` in the filter.
    pub skip: Option<Query>,
    /// Filled with the paths (in the archive) of what `skip` left out:
    /// folders with all they hold, and files.
    pub left_out: Arc<std::sync::Mutex<Vec<String>>>,
    /// A single selected folder: its contents go to the archive's root.
    pub flatten: bool,
    /// The items go to paths with folders (`a/b/c.rs`, from search
    /// results), which are made first.
    pub keep_folders: bool,
    /// Told how reading the items goes (at most every 100 ms, and once
    /// they are all read); nothing is said while they are counted.
    pub progress: Option<Arc<dyn Fn(PackProgress) + Send + Sync>>,
    /// Into an existing archive (the layer's snapshot): items already in it
    /// are refused before anything is read, naming them; folders the items
    /// only pass through (`keep_folders`) merge with those there.
    pub adding: bool,
    /// The originals are removed once the archive is written (see
    /// [`remove_originals`]), if unchanged since read. Links are refused
    /// then, not left out, so a folder goes whole or not at all (and `skip`
    /// should be None).
    pub moving: bool,
}

/// How far packing has read the items: `done` of `total` files, `bytes` of
/// `total_bytes`; `current`: the file being read, by its path in the
/// archive. Once all are read, the plugin writes the archive (which it
/// can't say how far along it is).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackProgress {
    pub done: u64,
    pub total: u64,
    pub bytes: u64,
    pub total_bytes: u64,
    pub current: Option<String>,
}

/// Folder `folder` of the archive `host` shows (`a/b`), made with its
/// parents by `changes` unless it is there already.
fn make_folder(host: &Arc<PluginHost>, folder: &str, changes: &mut Vec<ContainerChange>, cancelled: &AtomicBool) -> io::Result<()> {
    let folder = folder.trim_matches('/');
    if folder.is_empty() {
        return Ok(());
    }
    let (parent, name) = folder.rsplit_once('/').unwrap_or(("", folder));
    // A parent that isn't there can't be listed: none of it is there.
    let there = xcmd_core::cross_transfer::list(host, &format!("/{parent}"), cancelled)
        .map(|entries| entries.iter().any(|entry| entry.name == name && entry.is_dir()))
        .unwrap_or(false);
    if !there {
        changes.push(ContainerChange::Mkdir { path: folder.to_owned(), parents: true, meta: EntryMeta::default() });
    }
    Ok(())
}

/// Which of `paths` (`a/b.rs`) the archive `host` shows already has; a
/// folder it can't list (not there) has none of them.
fn already_there(host: &Arc<PluginHost>, paths: &[&str], cancelled: &AtomicBool) -> io::Result<Vec<String>> {
    let mut listed: std::collections::HashMap<&str, std::collections::HashSet<String>> = std::collections::HashMap::new();
    let mut there = Vec::new();
    for path in paths {
        check(cancelled)?;
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let names = listed.entry(parent).or_insert_with(|| {
            xcmd_core::cross_transfer::list(host, &format!("/{parent}"), cancelled)
                .map(|entries| entries.into_iter().map(|entry| entry.name).collect())
                .unwrap_or_default()
        });
        if names.contains(name) {
            there.push((*path).to_owned());
        }
    }
    Ok(there)
}

/// The folders that items going to `destinations` (`a/b/c.rs`) are in,
/// for `mkdir` with its parents: only the deepest of each branch (`a/b`,
/// not also `a`), so none is made twice.
fn folders_on_the_way(destinations: &[&str]) -> Vec<String> {
    let mut parents: Vec<&str> = destinations.iter().filter_map(|to| to.rsplit_once('/').map(|(parent, _)| parent)).collect();
    parents.sort_unstable();
    parents.dedup();
    parents
        .iter()
        .filter(|parent| !parents.iter().any(|other| other.len() > parent.len() && other.starts_with(*parent) && other.as_bytes()[parent.len()] == b'/'))
        .map(|parent| (*parent).to_owned())
        .collect()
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

fn check(cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "Archive edit cancelled"))
    } else {
        Ok(())
    }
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
    if let Edit::Replace { base, .. } = &edit {
        imports.push(xcmd_core::mount::local_snapshot(base, cancelled)?);
    }
    let transfer = match &edit {
        Edit::Import { source, items, moving, .. } => Some((source, items, *moving, None)),
        Edit::Pack { source, items, pack } => Some((source, items, pack.moving, Some(pack))),
        _ => None,
    };
    if let Some((source, items, moving, pack)) = transfer {
        if moving {
            if source.info.local {
                removals = Some(Removals::Local(crate::local_move::LocalMove::new()));
            } else if source.info.supports(xcmd_protocol::op::REMOVE_IF_REVISION) {
                removals = Some(Removals::Remote(source.clone(), Vec::new()));
            } else {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "Source does not support conditional removal"));
            }
        }
        // Everything is walked first, so packing can say how much is left;
        // then read item by item (a local move's root before its entries).
        let mut walked = Vec::with_capacity(items.len());
        for (path, destination, directory) in items {
            let parent = xcmd_core::path::parent(path, &source.info.sep)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Source has no parent"))?;
            let name = xcmd_core::path::file_name(path, &source.info.sep);
            // Packing leaves out what Skip names, and links (a link
            // selected itself is refused, as when copying).
            let keep = |entry: &xcmd_protocol::Entry| {
                pack.is_none_or(|pack| {
                    // (Moving: kept, so the walk refuses it.)
                    if entry.link {
                        return pack.moving;
                    }
                    let skipped = pack.skip.as_ref().is_some_and(|skip| skip.excluded(&entry.name, entry.is_dir()));
                    if skipped {
                        if let Ok(mut left_out) = pack.left_out.lock() {
                            left_out.push(entry.name.clone());
                        }
                    }
                    !skipped
                })
            };
            let mut entries = crate::cross_transfer::tree_with(source, &parent, &name, destination, "/", &xcmd_protocol::NameRules::basic("/"), &keep, cancelled)?;
            if entries[0].directory != *directory {
                return Err(io::Error::other("Source item changed type before copying"));
            }
            let root = entries[0].source.clone();
            // Without the top folder: what it holds, at the root.
            if *directory && pack.is_some_and(|pack| pack.flatten) {
                let prefix = format!("{destination}/");
                entries.remove(0);
                for entry in &mut entries {
                    entry.destination = entry.destination.strip_prefix(&prefix)
                        .ok_or_else(|| io::Error::other("Unexpected archive path"))?
                        .to_owned();
                }
            }
            walked.push((root, entries));
        }
        // Into an existing archive: nothing that is already there (as F5
        // into an archive replaces nothing).
        if pack.is_some_and(|pack| pack.adding) {
            let folders: std::collections::HashSet<&str> = walked.iter()
                .flat_map(|(_, entries)| entries)
                .filter(|entry| entry.directory)
                .map(|entry| entry.destination.as_str())
                .collect();
            let tops: Vec<&str> = walked.iter()
                .flat_map(|(_, entries)| entries)
                .map(|entry| entry.destination.as_str())
                .filter(|to| to.rsplit_once('/').is_none_or(|(parent, _)| !folders.contains(parent)))
                .collect();
            let there = already_there(&layers[0].host, &tops, cancelled)?;
            if !there.is_empty() {
                const SHOWN: usize = 3;
                let mut names = there.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", ");
                if there.len() > SHOWN {
                    names.push_str(&format!(" and {} more", there.len() - SHOWN));
                }
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("Already in the archive: {names}")));
            }
        }
        let report = pack.and_then(|pack| pack.progress.clone());
        let files = || walked.iter().flat_map(|(_, entries)| entries).filter(|entry| !entry.directory);
        let mut read = PackProgress {
            done: 0,
            total: files().count() as u64,
            bytes: 0,
            total_bytes: files().map(|entry| entry.size.unwrap_or(0)).sum(),
            current: None,
        };
        let mut said = std::time::Instant::now();
        if let Some(report) = &report {
            report(read.clone());
        }
        for (root, entries) in walked {
            if let Some(Removals::Local(local)) = &mut removals {
                local.add_root(Path::new(&root));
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
                    if let Some(report) = &report {
                        read.done += 1;
                        read.bytes += snapshot.as_file().metadata().map_or(0, |m| m.len());
                        read.current = Some(entry.destination.clone());
                        if said.elapsed() >= std::time::Duration::from_millis(100) {
                            said = std::time::Instant::now();
                            report(read.clone());
                        }
                    }
                    let id = imports.len() as u64;
                    imports.push(snapshot);
                    Some(id)
                };
                let meta = EntryMeta { mtime: entry.modified, mode: entry.mode, hidden: entry.hidden };
                import_entries.push((entry.destination, id, meta));
            }
        }
        // All read: on to writing the archive.
        if let Some(report) = &report {
            read.current = None;
            report(read);
        }
    }
    let mut previous_snapshot: Option<File> = None;
    for (index, layer) in layers.into_iter().enumerate() {
        check(cancelled)?;
        let snapshot = layer.snapshot.try_clone()?;
        let mut changes = Vec::new();
        let mut inputs = Vec::new();
        if index == 0 {
            match &edit {
                Edit::Mkdir(path) => changes.push(ContainerChange::Mkdir { path: path.clone(), parents: true, meta: EntryMeta::default() }),
                Edit::Rename { from, to } => changes.push(ContainerChange::Rename { from: from.clone(), to: to.clone() }),
                Edit::Delete(paths) => {
                    for path in paths {
                        changes.push(ContainerChange::Delete { path: path.clone() });
                    }
                }
                Edit::Copy { items, moving, folder } => {
                    if let Some(folder) = folder {
                        make_folder(&layer.host, folder, &mut changes, cancelled)?;
                    }
                    for (from, to) in items {
                        changes.push(if *moving {
                            ContainerChange::Rename { from: from.clone(), to: to.clone() }
                        } else {
                            ContainerChange::Copy { from: from.clone(), to: to.clone() }
                        });
                    }
                }
                Edit::Replace { path, .. } => changes.push(ContainerChange::ReplaceFile { path: path.clone(), input: 0, expected: 1 }),
                Edit::Create { path, .. } => changes.push(ContainerChange::AddFile { path: path.clone(), input: 0, meta: EntryMeta::default() }),
                Edit::Meta(meta) => changes.extend(meta.iter().cloned()),
                Edit::Import { .. } | Edit::Pack { .. } => {
                    if let Edit::Import { folder: Some(folder), .. } = &edit {
                        make_folder(&layer.host, folder, &mut changes, cancelled)?;
                    }
                    // Items packed with their folders (found by Find
                    // files): the folders on the way first.
                    if let Edit::Pack { items, pack, .. } = &edit {
                        if pack.keep_folders {
                            let destinations: Vec<&str> = items.iter().map(|(_, to, _)| to.as_str()).collect();
                            for folder in folders_on_the_way(&destinations) {
                                if pack.adding {
                                    make_folder(&layer.host, &folder, &mut changes, cancelled)?;
                                } else {
                                    changes.push(ContainerChange::Mkdir { path: folder, parents: true, meta: EntryMeta::default() });
                                }
                            }
                        }
                    }
                    for (to, id, meta) in &import_entries {
                        if let Some(id) = id {
                            changes.push(ContainerChange::AddFile { path: to.clone(), input: *id, meta: meta.clone() });
                        } else {
                            changes.push(ContainerChange::Mkdir { path: to.clone(), parents: false, meta: meta.clone() });
                        }
                    }
                }
            }
            inputs = imports.iter().map(NamedTempFile::reopen).collect::<io::Result<_>>()?;
        } else {
            let inner = layer.inner.as_deref().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Missing inner archive path"))?;
            let original = previous_snapshot.take().ok_or_else(|| io::Error::other("Missing nested archive snapshot"))?;
            inputs.push(outputs.last().ok_or_else(|| io::Error::other("Missing nested archive replacement"))?.reopen()?);
            inputs.push(original);
            changes.push(ContainerChange::ReplaceFile { path: inner.to_owned(), input: 0, expected: 1 });
        }
        let options = match &edit {
            Edit::Pack { pack, .. } if index == 0 => pack.options.clone(),
            _ => ContainerOptions::default(),
        };
        outputs.push(crate::container_rewrite::rewrite(&layer.host, changes, inputs, options, cancelled)?);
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
    let expected = layers.last().ok_or_else(|| before_commit(io::Error::other("Missing archive snapshot")))?
        .snapshot.try_clone().map_err(before_commit)?;
    let (outputs, removals) = prepare_with_removals(layers, edit, &cancelled).map_err(before_commit)?;
    if host.info.local {
        if let Some(Removals::Local(local)) = &removals {
            local.check_destination(Path::new(path)).map_err(before_commit)?;
        }
    }
    let outer = outputs.last().expect("nonempty archive chain");
    if host.info.supports(xcmd_protocol::op::WRITE_COMPARE) {
        let mut expected = LocalFile::from_file(expected).map_err(before_commit)?;
        let mut replacement = LocalFile::open(outer.path()).map_err(before_commit)?;
        xcmd_core::transfer::write_compared(&host, path, &mut expected, &mut replacement, &cancelled)
            .map_err(|failure| Failure { error: failure.error, may_have_changed: failure.may_have_changed })?;
        if host.info.local {
            return Ok((outputs, "local".to_owned(), removals));
        }
    } else {
        let mut source = LocalFile::open(outer.path()).map_err(before_commit)?;
        xcmd_core::transfer::write(&host, path, Some(revision), &mut source, &cancelled)
            .map_err(after_commit)?;
    }
    let revision = verify_written(host, path, outer.path()).map_err(after_commit)?;
    Ok((outputs, revision, removals))
}

/// Reads back what was written to `path` of `host` and compares it with
/// the local file `written`; returns the file's revision.
fn verify_written(host: Arc<PluginHost>, path: &str, written: &Path) -> io::Result<String> {
    let mut source = LocalFile::open(written)?;
    let mut actual = PluginFile::open(host, path.to_owned(), Arc::new(AtomicBool::new(false)))?;
    if source.len() != actual.len() {
        return Err(io::Error::other("Archive changed after it was written"));
    }
    let mut expected = vec![0; 1024 * 1024];
    let mut received = vec![0; expected.len()];
    let mut offset = 0;
    while offset < source.len() {
        let length = (source.len() - offset).min(expected.len() as u64) as usize;
        if source.read_at(offset, &mut expected[..length])? != length
            || actual.read_at(offset, &mut received[..length])? != length
            || expected[..length] != received[..length]
        {
            return Err(io::Error::other("Archive changed after it was written"));
        }
        offset += length as u64;
    }
    Ok(actual.revision().to_owned())
}

/// Writes a new archive (Alt+F5): `edit` (a [`Edit::Pack`]) goes to
/// `provider`, a container provider started on an empty snapshot, and the
/// archive it makes is created as `path` of `host`, only if there is nothing
/// there yet. Nothing appears at `path` unless all went well. Returns the
/// archive's size.
pub fn create(provider: Arc<PluginHost>, edit: Edit, host: Arc<PluginHost>, path: &str, cancelled: &Arc<AtomicBool>) -> io::Result<u64> {
    let layer = Layer { host: provider, snapshot: tempfile::tempfile()?, inner: None };
    let (outputs, removals) = prepare_with_removals(vec![layer], edit, cancelled)?;
    let archive = outputs.into_iter().next().ok_or_else(|| io::Error::other("Missing archive"))?;
    let size = archive.as_file().metadata()?.len();
    check(cancelled)?;
    if host.info.local {
        // Moving: never into a folder that goes.
        if let (Some(Removals::Local(local)), Some(folder)) = (&removals, Path::new(path).parent()) {
            local.check_destination(folder)?;
        }
        install_new(archive.path(), Path::new(path), cancelled)?;
    } else {
        let mut source = LocalFile::open(archive.path())?;
        xcmd_core::transfer::write(&host, path, None, &mut source, cancelled)?;
        verify_written(host, path, archive.path())?;
    }
    remove_originals(removals)?;
    Ok(size)
}

/// Once the archive is written: removes the originals of a move, those
/// unchanged since they were read. Not stopped halfway; a failure says the
/// archive is there.
pub fn remove_originals(removals: Option<Removals>) -> io::Result<()> {
    let Some(removals) = removals else { return Ok(()) };
    removals.remove(&AtomicBool::new(false))
        .map_err(|error| io::Error::other(format!("The archive is written, but removing the originals failed: {error}")))
}

/// Copies the local file `file` to `destination` (on this computer), which
/// must not exist: into a hidden file next to it first, which is then
/// renamed to it without replacing anything. A failure leaves nothing.
fn install_new(file: &Path, destination: &Path, cancelled: &AtomicBool) -> io::Result<()> {
    use std::io::{Read, Write};
    let (Some(folder), Some(name)) = (destination.parent(), destination.file_name()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid archive path"));
    };
    if destination.symlink_metadata().is_ok() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "There is already an item with this name"));
    }
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let unique = NEXT.fetch_add(1, Ordering::Relaxed);
    let partial = folder.join(format!(".{}.xcmd-partial-{}-{unique}", name.to_string_lossy(), std::process::id()));
    let mut input = File::open(file)?;
    // Ours only once created: a failure from here on removes it.
    let mut output = File::options().write(true).create_new(true).open(&partial)?;
    let result = (|| {
        let mut buffer = vec![0; 1024 * 1024];
        loop {
            check(cancelled)?;
            let count = input.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            output.write_all(&buffer[..count])?;
        }
        output.sync_all()?;
        drop(output);
        check(cancelled)?;
        xcmd_core::local_move::rename_without_replace(&partial, destination).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                io::Error::new(io::ErrorKind::AlreadyExists, "There is already an item with this name")
            } else {
                error
            }
        })
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};
    use std::process::Command;

    fn layer(mut snapshot: File, inner: Option<String>) -> Layer {
        layer_as(&mut snapshot, inner, "zip-fixture", None)
    }

    fn layer_as(snapshot: &mut File, inner: Option<String>, provider: &str, name: Option<&str>) -> Layer {
        let mut copy = NamedTempFile::new().unwrap();
        snapshot.seek(SeekFrom::Start(0)).unwrap();
        io::copy(&mut *snapshot, &mut copy).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture", "--"]);
        command.env("XCMD_TEST_PLUGIN", provider);
        if let Some(name) = name { command.env("XCMD_CONTAINER_NAME", name); }
        let host = Arc::new(PluginHost::spawn_with_snapshot(command, copy, Arc::new(|| {})).unwrap());
        Layer { host, snapshot: snapshot.try_clone().unwrap(), inner }
    }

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
        let outputs = prepare(vec![layer(source.reopen().unwrap(), None)], replace(), &cancelled).unwrap();
        let rewritten = xcmd_plugin_zip::open(outputs[0].reopen().unwrap()).unwrap();
        let mut data = Vec::new();
        rewritten.read_file("dir/file.txt", &mut data, 100).unwrap();
        assert_eq!(data, b"edited text");

        // Changed meanwhile: same size, other bytes; or another size.
        for held in [&b"TEXT"[..], b"longer text"] {
            let source = archive("dir/file.txt", held);
            let error = prepare(vec![layer(source.reopen().unwrap(), None)], replace(), &cancelled).unwrap_err();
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
        let outputs = prepare(vec![layer(source.reopen().unwrap(), None)], create("new.txt"), &cancelled).unwrap();
        let rewritten = xcmd_plugin_zip::open(outputs[0].reopen().unwrap()).unwrap();
        assert!(rewritten.entries().any(|entry| entry.path == "new.txt" && !entry.directory && entry.size == 0));
        let error = prepare(vec![layer(source.reopen().unwrap(), None)], create("file.txt"), &cancelled).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn streams_large_import_and_output_through_provider() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("large");
        // Bytes that don't compress, so the archive stays over one read.
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let data: Vec<u8> = (0..1_200_000).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect();
        std::fs::write(&file, &data).unwrap();
        let source = archive("existing", b"text");
        let outputs = prepare(
            vec![layer(source.reopen().unwrap(), None)],
            Edit::Create { path: "large".into(), file },
            &Arc::new(AtomicBool::new(false)),
        ).unwrap();
        assert!(outputs[0].as_file().metadata().unwrap().len() > xcmd_protocol::MAX_READ_BYTES);
        let rewritten = xcmd_plugin_zip::open(outputs[0].reopen().unwrap()).unwrap();
        let mut actual = Vec::new();
        rewritten.read_file("large", &mut actual, data.len() as u64).unwrap();
        assert_eq!(actual, data);
    }

    #[test]
    fn prepares_nested_edit_without_changing_originals() {
        let inner = archive("file.txt", b"data");
        let outer = archive("nested.zip", &std::fs::read(inner.path()).unwrap());
        let original = std::fs::read(outer.path()).unwrap();
        let outputs = prepare(
            vec![
                layer(inner.reopen().unwrap(), None),
                layer(outer.reopen().unwrap(), Some("nested.zip".into())),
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
    fn rewrites_tar_gz_inside_zip_without_changing_original() {
        use std::io::Read;
        let mut tar_bytes = Vec::new();
        {
            let mut writer = tar::Builder::new(&mut tar_bytes);
            let mut header = tar::Header::new_ustar();
            header.set_mode(0o644);
            header.set_size(4);
            writer.append_data(&mut header, "file.txt", &b"data"[..]).unwrap();
            writer.finish().unwrap();
        }
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&tar_bytes).unwrap();
        let bytes = gzip.finish().unwrap();
        let mut inner = NamedTempFile::new().unwrap();
        inner.write_all(&bytes).unwrap();
        let outer = archive("nested.tar.gz", &bytes);
        let original = std::fs::read(outer.path()).unwrap();
        let outputs = prepare(
            vec![
                layer_as(&mut inner.reopen().unwrap(), None, "gz-fixture", Some("nested.tar.gz")),
                layer(outer.reopen().unwrap(), Some("nested.tar.gz".into())),
            ],
            Edit::Rename { from: "file.txt".into(), to: "new.txt".into() },
            &Arc::new(AtomicBool::new(false)),
        ).unwrap();
        let rewritten = xcmd_plugin_zip::open(outputs[1].reopen().unwrap()).unwrap();
        let mut nested = Vec::new();
        rewritten.read_file("nested.tar.gz", &mut nested, 1_000_000).unwrap();
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(&nested[..]).read_to_end(&mut decoded).unwrap();
        let mut tar_file = tempfile::tempfile().unwrap();
        tar_file.write_all(&decoded).unwrap();
        let archive = xcmd_plugin_tar::open(tar_file).unwrap();
        let mut data = Vec::new();
        archive.read_file("new.txt", &mut data, 100).unwrap();
        assert_eq!(data, b"data");
        assert_eq!(std::fs::read(outer.path()).unwrap(), original);
    }

    #[test]
    fn rejected_or_cancelled_edit_keeps_the_source() {
        let source = archive("file.txt", b"data");
        let original = std::fs::read(source.path()).unwrap();
        let layer = || layer(source.reopen().unwrap(), None);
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
                layer(stale.reopen().unwrap(), None),
                layer(outer.reopen().unwrap(), Some("nested.zip".into())),
            ],
            Edit::Mkdir("folder".into()),
            &Arc::new(AtomicBool::new(false)),
        ).unwrap_err();
        assert!(error.to_string().contains("changed in the archive"));
        assert_eq!(std::fs::read(outer.path()).unwrap(), original);
    }

    #[test]
    fn packs_with_progress_leaving_out_what_skip_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("a.txt"), b"hello").unwrap();
        std::fs::write(root.join("sub").join("b.txt"), b"abc").unwrap();
        std::fs::write(root.join("target").join("big.bin"), vec![0u8; 1000]).unwrap();
        // The real local plugin as the source, a new ZIP as the archive.
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture"]);
        command.env("XCMD_TEST_PLUGIN", "local-files");
        let source = Arc::new(PluginHost::spawn(command, Arc::new(|| {})).unwrap());
        let mut empty = tempfile::tempfile().unwrap();
        let provider = layer_as(&mut empty, None, "zip-fixture", Some("new.zip"));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let told = seen.clone();
        let left_out = Arc::new(std::sync::Mutex::new(Vec::new()));
        let pack = Pack {
            options: ContainerOptions::default(),
            skip: Query::parse("| target/").unwrap(),
            left_out: left_out.clone(),
            flatten: false,
            keep_folders: false,
            progress: Some(Arc::new(move |read| told.lock().unwrap().push(read))),
            adding: false,
            moving: false,
        };
        let items = vec![(root.to_str().unwrap().to_owned(), "src".to_owned(), true)];
        let cancelled = Arc::new(AtomicBool::new(false));
        let outputs = prepare(vec![provider], Edit::Pack { source, items, pack }, &cancelled).unwrap();

        let packed = xcmd_plugin_zip::open(outputs[0].reopen().unwrap()).unwrap();
        let mut paths: Vec<String> = packed.entries().filter(|e| !e.directory).map(|e| e.path.clone()).collect();
        paths.sort();
        assert_eq!(paths, ["src/a.txt", "src/sub/b.txt"]);
        assert_eq!(*left_out.lock().unwrap(), ["target"]);
        // Counted first (what Skip leaves out isn't), then read to the end.
        let seen = seen.lock().unwrap();
        let first = seen.first().unwrap();
        assert_eq!((first.done, first.total, first.bytes, first.total_bytes), (0, 2, 0, 8));
        let last = seen.last().unwrap();
        assert_eq!(*last, PackProgress { done: 2, total: 2, bytes: 8, total_bytes: 8, current: None });
    }

    /// The real local plugin, as the source of what is packed.
    fn local_files() -> Arc<PluginHost> {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture"]);
        command.env("XCMD_TEST_PLUGIN", "local-files");
        Arc::new(PluginHost::spawn(command, Arc::new(|| {})).unwrap())
    }

    #[test]
    fn adds_to_an_existing_archive_refusing_what_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), b"hello").unwrap();
        std::fs::write(root.join("sub").join("b.txt"), b"abc").unwrap();
        std::fs::write(dir.path().join("new.txt"), b"new").unwrap();
        let pack = |keep_folders| Pack {
            options: ContainerOptions::default(),
            skip: None,
            left_out: Default::default(),
            flatten: false,
            keep_folders,
            progress: None,
            adding: true,
            moving: false,
        };
        let names = |archive: &NamedTempFile| {
            let mut paths: Vec<String> = xcmd_plugin_zip::open(archive.reopen().unwrap()).unwrap()
                .entries().filter(|e| !e.directory).map(|e| e.path.clone()).collect();
            paths.sort();
            paths
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let folder = vec![(root.to_str().unwrap().to_owned(), "src".to_owned(), true)];

        // Added next to what the archive holds.
        let existing = archive("old.txt", b"old");
        let layer = layer_as(&mut existing.reopen().unwrap(), None, "zip-fixture", None);
        let edit = Edit::Pack { source: local_files(), items: folder.clone(), pack: pack(false) };
        let added = prepare(vec![layer], edit, &cancelled).unwrap().remove(0);
        assert_eq!(names(&added), ["old.txt", "src/a.txt", "src/sub/b.txt"]);

        // Again: src is there now, so nothing is added, and it says so.
        let layer = layer_as(&mut added.reopen().unwrap(), None, "zip-fixture", None);
        let edit = Edit::Pack { source: local_files(), items: folder, pack: pack(false) };
        let error = prepare(vec![layer], edit, &cancelled).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(error.to_string(), "Already in the archive: src");

        // Keeping its folders, a file goes into the src that is there.
        let file = vec![(dir.path().join("new.txt").to_str().unwrap().to_owned(), "src/new.txt".to_owned(), false)];
        let layer = layer_as(&mut added.reopen().unwrap(), None, "zip-fixture", None);
        let edit = Edit::Pack { source: local_files(), items: file, pack: pack(true) };
        let again = prepare(vec![layer], edit, &cancelled).unwrap().remove(0);
        assert_eq!(names(&again), ["old.txt", "src/a.txt", "src/new.txt", "src/sub/b.txt"]);
    }

    #[test]
    fn makes_each_folder_on_the_way_once() {
        assert_eq!(folders_on_the_way(&["a.rs", "b"]), Vec::<String>::new());
        assert_eq!(folders_on_the_way(&["a/b/c.rs", "a/b/d.rs", "a/e.rs", "ab/f.rs", "x/y"]), ["a/b", "ab", "x"]);
    }

    #[test]
    fn normalizes_archive_destinations_without_escaping_root() {
        assert_eq!(normalize("../other", "/dir/sub").unwrap(), "/dir/other");
        assert_eq!(normalize("/other", "/dir/sub").unwrap(), "/other");
        assert!(normalize("../../..", "/dir/sub").is_err());
        assert!(normalize("a\\b", "/").is_err());
    }

}
