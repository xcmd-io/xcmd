//! File copies between independent plugin path spaces.

use std::cell::Cell;
use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::clash::{Answer, Clashes, Placed, Step};
use crate::host::PluginHost;
use crate::path;
use crate::view::source::{ByteSource, LocalFile, PluginFile};
use xcmd_protocol::{code, op, Entry, ItemInfo, Kind, Request, Response};

pub struct Copy<'a> {
    pub id: u64,
    pub source: Arc<PluginHost>,
    pub destination: Arc<PluginHost>,
    pub dir: &'a str,
    pub dst: &'a str,
    pub names: &'a [String],
    pub folders: &'a [String],
    pub rename_to: Option<&'a str>,
    pub moving: bool,
    /// The answers to questions about files that are there already (folders
    /// are merged).
    pub answers: &'a Receiver<Answer>,
    pub cancelled: Arc<AtomicBool>,
}

pub struct TreeEntry {
    pub source: String,
    pub destination: String,
    pub directory: bool,
    /// The source's modification time (Unix seconds), if known.
    pub modified: Option<i64>,
    /// Its Unix permission bits, if known (local files, elsewhere than on
    /// Windows).
    pub mode: Option<u32>,
    pub hidden: bool,
    /// A file's size in bytes, if known.
    pub size: Option<u64>,
}

pub enum Removal {
    File { path: String, revision: String },
    Directory { path: String },
}

pub fn remove_copied(
    host: &Arc<PluginHost>,
    entries: Vec<Removal>,
    cancel: &AtomicBool,
) -> io::Result<()> {
    for entry in entries.into_iter().rev() {
        cancelled(cancel)?;
        let id = host.next_id();
        let request = match entry {
            Removal::File { path, revision } => Request::RemoveIfRevision { id, path, revision },
            Removal::Directory { path } => Request::RemoveEmptyDir { id, path },
        };
        let mut replies = host.request(&request)?;
        let mut deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(io::Error::other(
                    "Move cancelled while removing a source; removal outcome may be uncertain",
                ));
            }
            replies.extend_deadline_for_form(&mut deadline, Duration::from_secs(30));
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Source removal timed out; its outcome may be uncertain",
                ));
            }
            match replies.recv_timeout(Duration::from_millis(100)) {
                Ok(Response::Done { .. }) => break,
                Ok(Response::Error { message, .. }) => return Err(io::Error::other(message)),
                Ok(_) => {
                    return Err(io::Error::other(
                        "Unexpected source removal response; its outcome may be uncertain",
                    ))
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other(
                        "Plugin stopped during source removal; its outcome may be uncertain",
                    ))
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
    Ok(())
}

fn cancelled(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Transfer cancelled",
        ))
    } else {
        Ok(())
    }
}

/// The items of folder `dir` of `host` (read directly for local files).
pub fn list(host: &Arc<PluginHost>, dir: &str, cancel: &AtomicBool) -> io::Result<Vec<Entry>> {
    if host.info.local {
        return std::fs::read_dir(dir)?
            .map(|entry| {
                cancelled(cancel)?;
                let entry = entry?;
                let kind = entry.file_type()?;
                if !kind.is_file() && !kind.is_dir() && !kind.is_symlink() {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Copying special files between plugins is not supported",
                    ));
                }
                let name = entry.file_name().into_string().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "Filename is not Unicode")
                })?;
                Ok(Entry {
                    name,
                    kind: if kind.is_dir() { Kind::Dir } else { Kind::File },
                    hidden: false,
                    link: kind.is_symlink(),
                    values: Vec::new(),
                })
            })
            .collect();
    }
    let id = host.next_id();
    let mut replies = host.request(&Request::List {
        id,
        path: dir.to_owned(),
        base: None,
    })?;
    let mut entries = Vec::new();
    let mut deadline = Instant::now() + Duration::from_secs(30);
    loop {
        cancelled(cancel)?;
        replies.extend_deadline_for_form(&mut deadline, Duration::from_secs(30));
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Plugin folder listing timed out",
            ));
        }
        match replies.recv_timeout(Duration::from_millis(100)) {
            Ok(Response::Items { items, .. }) => {
                entries.extend(items);
                deadline = Instant::now() + Duration::from_secs(30);
            }
            // Listings may carry navigation metadata (the normalized path,
            // the terminal context) that a transfer does not need.
            Ok(Response::Location { .. } | Response::ShellContext { .. }) => {}
            Ok(Response::Done { .. }) => return Ok(entries),
            Ok(Response::Error { message, .. }) => return Err(io::Error::other(message)),
            Ok(_) => return Err(io::Error::other("Unexpected folder listing response")),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("Plugin stopped while listing a folder"))
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

pub(crate) fn check_component(name: &str, sep: &str, rules: &xcmd_protocol::NameRules) -> io::Result<()> {
    rules
        .check(name)
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    if !sep.is_empty() && name.contains(sep) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Filename contains a path separator",
        ));
    }
    Ok(())
}

/// Enumerates before writing, rejecting links and ambiguous plugin listings.
pub fn tree(
    host: &Arc<PluginHost>,
    dir: &str,
    name: &str,
    destination: &str,
    destination_sep: &str,
    rules: &xcmd_protocol::NameRules,
    cancel: &AtomicBool,
) -> io::Result<Vec<TreeEntry>> {
    tree_with(host, dir, name, destination, destination_sep, rules, &|_| true, cancel)
}

/// Like [`tree`], leaving out the items below `name` that `keep` turns
/// down (and everything in such a folder, which isn't listed then).
#[allow(clippy::too_many_arguments)]
pub fn tree_with(
    host: &Arc<PluginHost>,
    dir: &str,
    name: &str,
    destination: &str,
    destination_sep: &str,
    rules: &xcmd_protocol::NameRules,
    keep: &dyn Fn(&Entry) -> bool,
    cancel: &AtomicBool,
) -> io::Result<Vec<TreeEntry>> {
    let entries = list(host, dir, cancel)?;
    let mut roots = entries.into_iter().filter(|entry| entry.name == name);
    let root = roots
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Source item no longer exists"))?;
    if roots.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Source listing contains duplicate names",
        ));
    }
    let mut pending = vec![(
        path::join(dir, name, &host.info.sep),
        destination.to_owned(),
        root,
    )];
    let slots = crate::find::Slots::of(&host.info);
    let mut tree = Vec::new();
    while let Some((source, destination, entry)) = pending.pop() {
        cancelled(cancel)?;
        check_component(&entry.name, &host.info.sep, &host.info.names)?;
        if entry.link {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Copying symbolic links between plugins is not supported",
            ));
        }
        let directory = entry.is_dir();
        if directory {
            let children = list(host, &source, cancel)?;
            let mut seen = HashSet::new();
            for child in children.into_iter().rev() {
                if !keep(&child) {
                    continue;
                }
                check_component(&child.name, &host.info.sep, &host.info.names)?;
                check_component(&child.name, destination_sep, rules)?;
                if !seen.insert(child.name.clone()) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Source listing contains duplicate names",
                    ));
                }
                pending.push((
                    path::join(&source, &child.name, &host.info.sep),
                    path::join(&destination, &child.name, destination_sep),
                    child,
                ));
            }
        }
        let (modified, mode, size) = if host.info.local {
            let metadata = std::fs::symlink_metadata(&source).ok();
            (
                metadata.as_ref().and_then(|metadata| metadata.modified().ok()).and_then(crate::transfer::unix_seconds),
                metadata.as_ref().and_then(unix_mode),
                metadata.as_ref().filter(|metadata| metadata.is_file()).map(|metadata| metadata.len()),
            )
        } else {
            (slots.modified(&entry), None, if directory { None } else { slots.size(&entry) })
        };
        tree.push(TreeEntry {
            source,
            destination,
            directory,
            modified,
            mode,
            hidden: entry.hidden,
            size,
        });
    }
    Ok(tree)
}

#[cfg(unix)]
fn unix_mode(metadata: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(metadata.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn unix_mode(_: &std::fs::Metadata) -> Option<u32> {
    None
}

/// Best effort: a folder keeps the copy's time if its time can't be set;
/// only cancellation stops the transfer.
pub fn set_folder_time(
    host: &Arc<PluginHost>,
    path: &str,
    modified: i64,
    cancel: &AtomicBool,
) -> io::Result<()> {
    cancelled(cancel)?;
    let result = if host.info.local {
        crate::transfer::set_local_mtime(Path::new(path), modified)
    } else {
        crate::transfer::set_plugin_mtime(host, path, modified, cancel)
    };
    match result {
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Err(error),
        _ => Ok(()),
    }
}

fn create_directory(host: &Arc<PluginHost>, path: &str, cancel: &AtomicBool) -> io::Result<()> {
    make_directory(host, path, false, cancel)
}

/// Creates folder `path` of `host`, or finds it there already (an item
/// there that isn't a folder is an error).
pub fn ensure_directory(host: &Arc<PluginHost>, path: &str, cancel: &AtomicBool) -> io::Result<()> {
    make_directory(host, path, true, cancel)
}

fn make_directory(host: &Arc<PluginHost>, path: &str, existing: bool, cancel: &AtomicBool) -> io::Result<()> {
    cancelled(cancel)?;
    if host.info.local {
        return match std::fs::create_dir(path) {
            Err(error) if existing && error.kind() == io::ErrorKind::AlreadyExists => {
                if std::fs::symlink_metadata(path)?.is_dir() {
                    Ok(())
                } else {
                    Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("A file is in the way of folder {path}")))
                }
            }
            result => result,
        };
    }
    if !host.info.supports(op::MKDIR) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Destination plugin cannot create folders",
        ));
    }
    let parent = path::parent(path, &host.info.sep)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Destination has no parent"))?;
    let name = path::file_name(path, &host.info.sep);
    if name.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Destination has no name",
        ));
    }
    let id = host.next_id();
    let mut replies = host.request(&Request::Mkdir {
        id,
        path: parent,
        name,
    })?;
    let mut deadline = Instant::now() + Duration::from_secs(30);
    loop {
        cancelled(cancel)?;
        replies.extend_deadline_for_form(&mut deadline, Duration::from_secs(30));
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Creating a destination folder timed out",
            ));
        }
        match replies.recv_timeout(Duration::from_millis(100)) {
            Ok(Response::Done { .. }) => return Ok(()),
            // There already: fine when asked so (the plugin's mkdir answers
            // `exists` whatever is in the way; a file there makes the
            // writes into it fail).
            Ok(Response::Error { code, .. }) if existing && code.as_deref() == Some(code::EXISTS) => return Ok(()),
            Ok(Response::Error { code, message, .. }) if code.as_deref() == Some(code::EXISTS) => {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, message))
            }
            Ok(Response::Error { message, .. }) => return Err(io::Error::other(message)),
            Ok(Response::Items { .. }) => {}
            Ok(_) => return Err(io::Error::other("Unexpected create-folder response")),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("Plugin stopped while creating a folder"))
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// What is shown while `current` is read for a plugin that uploads it
/// afterwards: "Preparing docs/a.iso: 12 MB of 1.2 GB".
pub fn preparing(current: &str, read: u64, size: Option<u64>) -> String {
    let read = crate::fmt::size(read);
    match size {
        Some(size) => format!("Preparing {current}: {read} of {}", crate::fmt::size(size)),
        None => format!("Preparing {current}: {read}"),
    }
}

/// What became of a folder at the destination.
enum Merged {
    Created,
    /// There already: what is copied goes into it.
    There,
    /// A file is in the way: left out with all it holds.
    Skipped,
}

/// Creates folder `path` of `host`, or finds it there. A file in the way is
/// asked about (`src` is the folder copied).
fn merge_directory(
    clashes: &mut Clashes<'_>,
    host: &Arc<PluginHost>,
    path: &str,
    src: ItemInfo,
    tell: &dyn Fn(Step),
    cancel: &AtomicBool,
) -> io::Result<Merged> {
    let mut found = clashes.at(host, path);
    if found.is_none() {
        match create_directory(host, path, cancel) {
            Ok(()) => {
                clashes.made(host, path);
                return Ok(Merged::Created);
            }
            // Made meanwhile, or not seen in the listing (then taken for a
            // folder: if it is a file, writing into it fails).
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => found = clashes.at(host, path),
            Err(error) => return Err(error),
        }
    }
    if found.is_none_or(|found| found.is_dir) {
        return Ok(Merged::There);
    }
    tell(Step::Asking);
    clashes.replaces(&path::file_name(path, &host.info.sep), src, found)?;
    Ok(Merged::Skipped)
}

pub fn copy(request: Copy<'_>, send: impl Fn(Response)) {
    let mut partially_written = false;
    let conditional_move = request.moving && request.source.info.supports(op::REMOVE_IF_REVISION);
    let mut local_move =
        (request.moving && request.source.info.local).then(crate::local_move::LocalMove::new);
    let result = (|| {
        if request.moving && !request.source.info.local && !conditional_move {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Source plugin cannot safely remove copied items",
            ));
        }
        if request.destination.info.local && !Path::new(request.dst).is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Destination folder must be an absolute path",
            ));
        }
        if !request.destination.info.local
            && !request.dst.starts_with(&request.destination.info.sep)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Destination folder must be an absolute plugin path",
            ));
        }
        // Everything is walked before anything is written, for the totals.
        let mut items = Vec::new();
        let (mut total, mut total_bytes) = (0u64, 0u64);
        for name in request.names {
            cancelled(&request.cancelled)?;
            let target = request.rename_to.unwrap_or(name);
            check_component(
                target,
                &request.destination.info.sep,
                &request.destination.info.names,
            )?;
            let target_path = path::join(request.dst, target, &request.destination.info.sep);
            let entries = tree(
                &request.source,
                request.dir,
                name,
                &target_path,
                &request.destination.info.sep,
                &request.destination.info.names,
                &request.cancelled,
            )?;
            if entries[0].directory != request.folders.contains(name) {
                return Err(io::Error::other("Source item changed type before copying"));
            }
            if let Some(local) = &mut local_move {
                local.add_root(Path::new(&entries[0].source));
                if request.destination.info.local {
                    local.check_destination(Path::new(request.dst))?;
                }
            }
            total += entries.len() as u64;
            for entry in &entries {
                total_bytes = total_bytes.saturating_add(entry.size.unwrap_or(0));
            }
            items.push((name, target, entries));
        }
        let (mut done, mut bytes, mut skipped) = (0u64, 0u64, 0u64);
        let progress = |done, bytes, skipped, current: &str| {
            send(Response::Progress {
                id: request.id,
                done,
                total: Some(total),
                bytes,
                total_bytes: Some(total_bytes),
                current: Some(current.to_owned()),
                skipped,
                waiting: None,
            });
        };
        let last_sent = Cell::new(None::<Instant>);
        let mut removals = Vec::new();
        let mut clashes = Clashes::new(request.id, request.answers, &request.cancelled, &send);
        // Copied whole: only these leave the source of a move.
        let mut complete = Vec::new();
        for (name, target, entries) in items {
            let skipped_before = skipped;
            let removals_before = removals.len();
            let root = entries[0].source.clone();
            // Folder times are set once everything in them is written.
            let mut folder_times = Vec::new();
            // A folder left out: all it holds is, too.
            let mut left_out: Option<String> = None;
            for entry in entries {
                cancelled(&request.cancelled)?;
                let size = entry.size.unwrap_or(0);
                if left_out.as_ref().is_some_and(|folder| entry.source.starts_with(folder)) {
                    done += 1;
                    bytes = bytes.saturating_add(size);
                    continue;
                }
                let current = entry
                    .source
                    .strip_prefix(request.dir)
                    .map_or(entry.source.as_str(), |inside| inside.trim_start_matches(&request.source.info.sep))
                    .to_owned();
                // Ten times a second at most, except before a question.
                let written = Cell::new(0);
                let tell = |step: Step| {
                    let now = step == Step::Asking;
                    if !now && last_sent.get().is_some_and(|at| at.elapsed() < Duration::from_millis(100)) {
                        return;
                    }
                    last_sent.set(Some(Instant::now()));
                    if let Step::Written(part) = step {
                        written.set(part.max(written.get()));
                    }
                    let current = match step {
                        Step::Preparing(read) => preparing(&current, read, entry.size),
                        _ => current.clone(),
                    };
                    progress(done, bytes.saturating_add(written.get()).min(total_bytes), skipped, &current);
                };
                tell(Step::Written(0));
                let src = ItemInfo {
                    is_dir: entry.directory,
                    size: entry.size,
                    modified: entry.modified,
                };
                if entry.directory {
                    let merged = merge_directory(&mut clashes, &request.destination, &entry.destination, src, &tell, &request.cancelled)?;
                    done += 1;
                    match merged {
                        Merged::Created => {
                            partially_written = true;
                            if let Some(modified) = entry.modified {
                                folder_times.push((entry.destination.clone(), modified));
                            }
                        }
                        Merged::There => {}
                        Merged::Skipped => {
                            skipped += 1;
                            left_out = Some(path::join(&entry.source, "", &request.source.info.sep));
                            continue;
                        }
                    }
                    if conditional_move {
                        removals.push(Removal::Directory { path: entry.source });
                    } else if let Some(local) = &mut local_move {
                        local.add(Path::new(&entry.source), None)?;
                    }
                    continue;
                }
                // What was read, for removing the source only if it is still
                // that. (Opened again after a clash: the last one counts.)
                let mut snapshot = None;
                let mut revision = None;
                let mut open = || -> io::Result<Box<dyn ByteSource>> {
                    if request.source.info.local {
                        let taken = crate::mount::local_snapshot(Path::new(&entry.source), &request.cancelled)?;
                        let file = LocalFile::open(taken.path())?;
                        snapshot = Some(taken);
                        return Ok(Box::new(file));
                    }
                    let file = PluginFile::open(
                        request.source.clone(),
                        entry.source.clone(),
                        request.cancelled.clone(),
                    )?;
                    revision = Some(file.revision().to_owned());
                    Ok(Box::new(file))
                };
                match clashes.place(&request.destination, &entry.destination, src, &mut open, &tell)? {
                    Placed::New(written) | Placed::Replaced(written) => {
                        partially_written = true;
                        if let (Some(local), Some(snapshot)) = (&mut local_move, &snapshot) {
                            local.add(Path::new(&entry.source), Some(snapshot.reopen()?))?;
                        }
                        if let (true, Some(revision)) = (conditional_move, revision) {
                            removals.push(Removal::File { path: entry.source.clone(), revision });
                        }
                        // (Never past a total that lacks a size.)
                        bytes = bytes.saturating_add(written).min(total_bytes);
                    }
                    Placed::Skipped => {
                        skipped += 1;
                        bytes = bytes.saturating_add(size);
                    }
                }
                done += 1;
            }
            // Deepest first (the tree lists folders before their contents).
            for (folder, modified) in folder_times.into_iter().rev() {
                set_folder_time(&request.destination, &folder, modified, &request.cancelled)?;
            }
            // An item with something left out isn't reported as done, and
            // stays whole at the source.
            if skipped > skipped_before {
                removals.truncate(removals_before);
                if let Some(local) = &mut local_move {
                    local.leave(Path::new(&root));
                }
            } else if request.moving {
                complete.push((name, target));
            } else {
                send(Response::Item {
                    id: request.id,
                    name: name.clone(),
                    to: Some(target.to_owned()),
                });
            }
            progress(done, bytes, skipped, name);
        }
        if !complete.is_empty() {
            if let Some(local) = local_move {
                local.remove(&request.cancelled).map_err(|error| {
                    io::Error::other(format!("{error}; copied items remain at the destination"))
                })?;
            } else {
                remove_copied(&request.source, removals, &request.cancelled)
                    .map_err(|error| io::Error::other(format!("{error}; copied items remain at the destination and source removal may be partial")))?;
            }
            for (name, target) in complete {
                send(Response::Item {
                    id: request.id,
                    name: name.clone(),
                    to: Some(target.to_owned()),
                });
            }
        }
        Ok(())
    })();
    send(match result {
        Ok(()) => Response::Done {
            id: request.id,
            path: Some(request.dst.to_owned()),
            parent: None,
            name: None,
        },
        Err(error) => Response::Error {
            id: request.id,
            code: match error.kind() {
                // Stopped while copying: no failure, what was copied stays
                // (and so do a move's originals).
                io::ErrorKind::Interrupted => Some(code::CANCELLED.into()),
                io::ErrorKind::AlreadyExists => Some(code::EXISTS.into()),
                io::ErrorKind::NotFound => Some(code::NOT_FOUND.into()),
                io::ErrorKind::PermissionDenied => Some(code::ACCESS_DENIED.into()),
                _ => None,
            },
            message: if partially_written {
                format!("{error}; the destination may contain partially copied items")
            } else {
                error.to_string()
            },
        },
    });
}
