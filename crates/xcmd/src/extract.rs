//! Extracting archives (Alt+F9): each archive is opened with the container
//! provider for it, as Enter on it does, and what it holds is copied to a
//! folder of any plugin that can write.
//!
//! Files are written whole and then put in place (see
//! [`xcmd_core::transfer::create_local`]), so a file that was being
//! written when Stop was pressed never appears. What was finished stays.
//! Files that are there already are asked about, as Copy does.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use xcmd_core::cross_transfer::{ensure_directory, list, set_folder_time, tree_with};
use xcmd_core::find::Slots;
use xcmd_core::host::PluginHost;
use xcmd_core::path;
use xcmd_core::view::source::{ByteSource, LocalFile, PluginFile};
use xcmd_protocol::{ask, Choice, ItemInfo, NameRules, Response};

/// The user's answer to a question: its number, the choice, and whether it
/// is for the rest too (as the protocol's `answer`).
pub type Answer = (u64, String, bool);

/// One extraction: `archives` (full paths) of `source` into folder `dst`
/// of `destination`.
pub struct Extract {
    pub id: u64,
    pub source: Arc<PluginHost>,
    pub archives: Vec<String>,
    pub destination: Arc<PluginHost>,
    pub dst: String,
    /// Each archive into a folder named after it, unless it holds just one
    /// item (which then goes to `dst` itself).
    pub own_folder: bool,
    /// The answers to the questions about files there already.
    pub answers: Receiver<Answer>,
    pub cancelled: Arc<AtomicBool>,
}

/// What an extraction did, for saying so afterwards.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Outcome {
    /// Files written (new or replacing others).
    pub files: u64,
    /// Files that replaced one already there.
    pub replaced: u64,
    /// Files left out because one was there already.
    pub skipped: u64,
    /// Symbolic links in the archives, which aren't extracted.
    pub links: u64,
    /// The name in `dst` of what the first archive went to (its folder, or
    /// its one item), for the cursor.
    pub first: Option<String>,
}

/// Endings that name an archive as a whole (`x.tar.gz` is `x`, not `x.tar`).
const COMPOUND: [&str; 6] = [".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst", ".tar.lz", ".tar.lzma"];

/// The name of the folder archive `name` is extracted to: its name without
/// the archive's extension (`xcmd.zip` → `xcmd`, `src.tar.gz` → `src`); a
/// name with nothing before its extension keeps it all.
pub fn folder_name(name: &str) -> String {
    let lower = name.to_lowercase();
    if let Some(ending) = COMPOUND.iter().find(|e| lower.len() > e.len() && lower.ends_with(*e)) {
        // (Lowercasing keeps these ASCII endings' byte lengths.)
        return name[..name.len() - ending.len()].to_owned();
    }
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() && !stem.ends_with(' ') => stem.to_owned(),
        _ => name.to_owned(),
    }
}

/// Opens archive `file` of `source` with the container provider for it
/// (found by its name and first bytes), as Enter on it does.
pub fn open(source: &Arc<PluginHost>, file: &str, cancelled: &Arc<AtomicBool>) -> io::Result<PluginHost> {
    let name = path::file_name(file, &source.info.sep);
    let waker: xcmd_core::host::Waker = Arc::new(|| {});
    let probe = |source: &mut dyn ByteSource| -> io::Result<Vec<u8>> {
        let mut prefix = vec![0; source.len().min(xcmd_protocol::MAX_CONTAINER_PROBE_BYTES as u64) as usize];
        let count = source.read_at(0, &mut prefix)?;
        prefix.truncate(count);
        Ok(prefix)
    };
    if source.info.local {
        let path = Path::new(file);
        let version = xcmd_core::mount::LocalVersion::of(path)?;
        let prefix = probe(&mut LocalFile::open(path)?)?;
        let (_, command) = crate::containers::find(&name, &prefix, cancelled)?;
        stopped(cancelled)?;
        PluginHost::spawn_with_local(command, path, version, cancelled, waker)
    } else {
        let mut first = PluginFile::open(source.clone(), file.to_owned(), cancelled.clone())?;
        let prefix = probe(&mut first)?;
        let (_, command) = crate::containers::find(&name, &prefix, cancelled)?;
        stopped(cancelled)?;
        let file = PluginFile::open(source.clone(), file.to_owned(), cancelled.clone())?;
        if file.revision() != first.revision() {
            return Err(io::Error::other(format!("{name} changed while it was opened")));
        }
        PluginHost::spawn_with_ranges(command, file, cancelled.clone(), waker)
    }
}

fn stopped(cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "Stopped"))
    } else {
        Ok(())
    }
}

/// `name` can be an item of a folder of a plugin with `rules` and `sep`.
fn check_name(name: &str, sep: &str, rules: &NameRules) -> io::Result<()> {
    rules.check(name).map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, format!("“{name}”: {message}")))?;
    if !sep.is_empty() && name.contains(sep) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("“{name}” contains a path separator")));
    }
    Ok(())
}

/// What is at the destination already, by folder: each is looked at once,
/// when the first file goes into it.
#[derive(Default)]
struct There(HashMap<String, HashMap<String, ItemInfo>>);

impl There {
    /// The item at `path` of `host`, if one is known to be there. (One that
    /// isn't found here, such as one made meanwhile, is noticed when writing.)
    fn at(&mut self, host: &Arc<PluginHost>, path: &str, cancelled: &AtomicBool) -> Option<ItemInfo> {
        if host.info.local {
            let metadata = std::fs::symlink_metadata(path).ok()?;
            let is_dir = metadata.is_dir();
            return Some(ItemInfo {
                is_dir,
                size: (!is_dir).then_some(metadata.len()),
                modified: metadata.modified().ok().and_then(xcmd_core::transfer::unix_seconds),
            });
        }
        let sep = &host.info.sep;
        let name = path::file_name(path, sep);
        let folder = path.strip_suffix(name.as_str()).unwrap_or(path);
        if !self.0.contains_key(folder) {
            let slots = Slots::of(&host.info);
            let dir = Some(folder.trim_end_matches(sep.as_str())).filter(|dir| !dir.is_empty()).unwrap_or(folder);
            let items = list(host, dir, cancelled).unwrap_or_default();
            let items = items.into_iter().map(|e| {
                let is_dir = e.is_dir();
                let info = ItemInfo { is_dir, size: if is_dir { None } else { slots.size(&e) }, modified: slots.modified(&e) };
                (e.name, info)
            });
            self.0.insert(folder.to_owned(), items.collect());
        }
        self.0[folder].get(&name).copied()
    }
}

/// Asks about the files that are there already.
struct Asker<'a> {
    request: &'a Extract,
    send: &'a dyn Fn(Response),
    /// The number of the last question.
    q: u64,
    /// The answer given for the rest.
    always: Option<String>,
}

impl Asker<'_> {
    /// Whether file `name` (`src`) replaces what is there (`dst`; None if
    /// nothing is known about it); else it is left out.
    fn overwrites(&mut self, name: &str, src: ItemInfo, dst: Option<ItemInfo>) -> io::Result<bool> {
        let folder = dst.is_some_and(|dst| dst.is_dir);
        let choice = match &self.always {
            Some(choice) => choice.clone(),
            None => self.ask(name, folder, src, dst)?,
        };
        Ok(match choice.as_str() {
            // (A file never replaces a folder.)
            _ if folder => false,
            "overwrite" => true,
            "overwrite_older" => matches!((dst.and_then(|dst| dst.modified), src.modified), (Some(dst), Some(src)) if dst < src),
            _ => false,
        })
    }

    fn ask(&mut self, name: &str, folder: bool, src: ItemInfo, dst: Option<ItemInfo>) -> io::Result<String> {
        self.q += 1;
        let skip = Choice::new("skip", "Skip");
        let (message, choices) = if folder {
            (format!("The destination has a folder named “{name}”, so it can't be replaced."), vec![skip])
        } else {
            let choices = vec![Choice::new("overwrite", "Overwrite"), Choice::new("overwrite_older", "Overwrite if older"), skip];
            (format!("“{name}” already exists in the destination."), choices)
        };
        (self.send)(Response::Ask {
            id: self.request.id,
            q: self.q,
            kind: ask::EXISTS.into(),
            name: name.to_owned(),
            message,
            choices,
            all: true,
            src: dst.is_some().then_some(src),
            dst,
        });
        loop {
            stopped(&self.request.cancelled)?;
            match self.request.answers.recv_timeout(Duration::from_millis(50)) {
                Ok((q, choice, all)) if q == self.q => {
                    if all {
                        self.always = Some(choice.clone());
                    }
                    return Ok(choice);
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(io::Error::new(io::ErrorKind::Interrupted, "Stopped")),
            }
        }
    }
}

/// Writes `source` as file `path` of `host`: over the one there with
/// `replace`, else only if there is none (`AlreadyExists`).
fn write_file(
    host: &Arc<PluginHost>,
    path: &str,
    source: &mut dyn ByteSource,
    modified: Option<i64>,
    replace: bool,
    cancelled: &Arc<AtomicBool>,
) -> io::Result<()> {
    use xcmd_core::transfer::{create_local, replace_local, write_with_mtime};
    match (host.info.local, replace) {
        (true, false) => create_local(Path::new(path), source, modified, cancelled),
        (true, true) => replace_local(Path::new(path), source, modified, cancelled),
        (false, false) => write_with_mtime(host, path, None, modified, source, cancelled),
        (false, true) => {
            // Replaced only as it is now (a conditional write).
            let there = PluginFile::open(host.clone(), path.to_owned(), cancelled.clone())
                .map_err(|error| io::Error::new(error.kind(), format!("{path} can't be replaced: {error}")))?;
            write_with_mtime(host, path, Some(there.revision()), modified, source, cancelled)
        }
    }
}

/// Extracts `request.archives`, one after the other, telling `send` how far
/// it is (`Progress`) and `outcome` what it did. Stops at the first error.
pub fn extract(request: &Extract, outcome: &Mutex<Outcome>, send: impl Fn(Response)) -> io::Result<()> {
    let destination = &request.destination;
    let (dsep, rules) = (destination.info.sep.as_str(), &destination.info.names);
    let dst = request.dst.trim();
    if destination.info.local && !Path::new(dst).is_absolute() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "The destination folder must be an absolute path"));
    }
    if !destination.info.local && !dst.starts_with(dsep) && !destination.info.home.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "The destination folder must be an absolute path"));
    }
    let update = |change: &dyn Fn(&mut Outcome)| {
        if let Ok(mut outcome) = outcome.lock() {
            change(&mut outcome);
        }
    };
    let (mut done, mut total, mut bytes, mut total_bytes) = (0u64, 0u64, 0u64, 0u64);
    let mut last_sent: Option<Instant> = None;
    let progress = |done, total, bytes, total_bytes, current: String, skipped, last_sent: &mut Option<Instant>, now: bool| {
        if !now && last_sent.is_some_and(|at: Instant| at.elapsed() < Duration::from_millis(100)) {
            return;
        }
        *last_sent = Some(Instant::now());
        send(Response::Progress {
            id: request.id,
            done,
            total: Some(total),
            bytes,
            total_bytes: Some(total_bytes),
            current: Some(current),
            skipped,
            waiting: None,
        });
    };
    let mut skipped = 0u64;
    let mut there = There::default();
    let mut asker = Asker { request, send: &send, q: 0, always: None };
    for (index, archive) in request.archives.iter().enumerate() {
        stopped(&request.cancelled)?;
        let name = path::file_name(archive, &request.source.info.sep);
        progress(done, total, bytes, total_bytes, format!("Opening {name}"), skipped, &mut last_sent, true);
        let host = Arc::new(open(&request.source, archive, &request.cancelled).map_err(|error| {
            if error.kind() == io::ErrorKind::Interrupted {
                error
            } else {
                io::Error::new(error.kind(), format!("{name}: {error}"))
            }
        })?);
        let root = host.info.home.clone();
        let mut items = list(&host, &root, &request.cancelled)?;
        let links = items.iter().filter(|item| item.link).count() as u64;
        items.retain(|item| !item.link);
        items.sort_by(|a, b| a.name.cmp(&b.name));
        // Into its own folder, unless it holds one item.
        let base = if request.own_folder && items.len() != 1 {
            let folder = folder_name(&name);
            check_name(&folder, dsep, rules)?;
            let base = path::join(dst, &folder, dsep);
            if !items.is_empty() {
                ensure_directory(destination, &base, &request.cancelled)?;
            }
            if index == 0 {
                update(&|o| o.first = Some(folder.clone()));
            }
            base
        } else {
            if index == 0 {
                if let Some(item) = items.first() {
                    update(&|o| o.first = Some(item.name.clone()));
                }
            }
            dst.to_owned()
        };
        // Everything it holds, before writing (names checked for the
        // destination, links left out and counted).
        let link_count = AtomicU64::new(links);
        let keep = |entry: &xcmd_protocol::Entry| {
            if entry.link {
                link_count.fetch_add(1, Ordering::Relaxed);
            }
            !entry.link
        };
        let mut trees = Vec::new();
        for item in &items {
            check_name(&item.name, dsep, rules)?;
            let target = path::join(&base, &item.name, dsep);
            let tree = tree_with(&host, &root, &item.name, &target, dsep, rules, &keep, &request.cancelled)?;
            for entry in tree.iter().filter(|e| !e.directory) {
                total += 1;
                total_bytes = total_bytes.saturating_add(entry.size.unwrap_or(0));
            }
            trees.push(tree);
        }
        let links = link_count.load(Ordering::Relaxed);
        update(&|o| o.links += links);
        let mut folder_times = Vec::new();
        for tree in trees {
            for entry in tree {
                stopped(&request.cancelled)?;
                let inside = entry.source.strip_prefix(root.as_str()).unwrap_or(&entry.source).trim_start_matches('/');
                if entry.directory {
                    ensure_directory(destination, &entry.destination, &request.cancelled)?;
                    if let Some(modified) = entry.modified {
                        folder_times.push((entry.destination.clone(), modified));
                    }
                    continue;
                }
                let current = format!("{name}: {inside}");
                progress(done, total, bytes, total_bytes, current.clone(), skipped, &mut last_sent, false);
                let src = ItemInfo { is_dir: false, size: entry.size, modified: entry.modified };
                let file_name = path::file_name(&entry.destination, dsep);
                let mut found = there.at(destination, &entry.destination, &request.cancelled);
                let mut replace = false;
                let mut size = entry.size.unwrap_or(0);
                let mut in_the_way = found.is_some();
                loop {
                    if in_the_way {
                        // The question shows how far it is.
                        progress(done, total, bytes, total_bytes, current.clone(), skipped, &mut last_sent, true);
                        replace = asker.overwrites(&file_name, src, found)?;
                        if !replace {
                            skipped += 1;
                            update(&|o| o.skipped += 1);
                            break;
                        }
                    }
                    let mut file = PluginFile::open(host.clone(), entry.source.clone(), request.cancelled.clone())?;
                    size = file.len();
                    match write_file(destination, &entry.destination, &mut file, entry.modified, replace, &request.cancelled) {
                        Ok(()) => {
                            update(&|o| {
                                o.files += 1;
                                o.replaced += u64::from(replace);
                            });
                            break;
                        }
                        // Made meanwhile, or not seen in the listing.
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && !in_the_way => {
                            in_the_way = true;
                            found = there.at(destination, &entry.destination, &request.cancelled);
                        }
                        Err(error) => return Err(error),
                    }
                }
                done += 1;
                bytes = bytes.saturating_add(size);
            }
        }
        // Deepest first (trees list folders before what they hold).
        for (folder, modified) in folder_times.into_iter().rev() {
            set_folder_time(destination, &folder, modified, &request.cancelled)?;
        }
        progress(done, total, bytes, total_bytes, format!("{name}: done"), skipped, &mut last_sent, true);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_folder_after_the_archive() {
        assert_eq!(folder_name("xcmd.zip"), "xcmd");
        assert_eq!(folder_name("xcmd-0.1.0.tar.gz"), "xcmd-0.1.0");
        assert_eq!(folder_name("Backup.TAR.XZ"), "Backup");
        assert_eq!(folder_name("v1.2.7z"), "v1.2");
        assert_eq!(folder_name("notes.txt.gz"), "notes.txt");
        assert_eq!(folder_name("src.tgz"), "src");
        assert_eq!(folder_name(".tar.gz"), ".tar");
        assert_eq!(folder_name(".zip"), ".zip");
        assert_eq!(folder_name("archive"), "archive");
        assert_eq!(folder_name("odd .zip"), "odd .zip", "a folder can't end with a space on Windows");
    }
}
