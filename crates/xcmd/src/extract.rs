//! Extracting archives (Alt+F9): each archive is opened with the container
//! provider for it, as Enter on it does, and what it holds is copied to a
//! folder of any plugin that can write.
//!
//! Files are written whole and then put in place (see
//! [`xcmd_core::transfer::create_local`]), so a file that was being
//! written when Stop was pressed never appears. What was finished stays.
//! Files that are there already are asked about, as Copy does.

use std::cell::Cell;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use xcmd_core::clash::{Answer, Clashes, Placed, Step};
use xcmd_core::cross_transfer::{ensure_directory, list, preparing, set_folder_time, tree_with};
use xcmd_core::host::PluginHost;
use xcmd_core::path;
use xcmd_core::view::source::{ByteSource, LocalFile, PluginFile};
use xcmd_protocol::{ItemInfo, NameRules, Response};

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
    let last_sent = Cell::new(None::<Instant>);
    let progress = |done, total, bytes, total_bytes, current: String, skipped, now: bool| {
        if !now && last_sent.get().is_some_and(|at: Instant| at.elapsed() < Duration::from_millis(100)) {
            return;
        }
        last_sent.set(Some(Instant::now()));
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
    let mut clashes = Clashes::new(request.id, &request.answers, &request.cancelled, &send);
    for (index, archive) in request.archives.iter().enumerate() {
        stopped(&request.cancelled)?;
        let name = path::file_name(archive, &request.source.info.sep);
        progress(done, total, bytes, total_bytes, format!("Opening {name}"), skipped, true);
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
                progress(done, total, bytes, total_bytes, current.clone(), skipped, false);
                let src = ItemInfo { is_dir: false, size: entry.size, modified: entry.modified };
                let mut open = || -> io::Result<Box<dyn ByteSource>> {
                    Ok(Box::new(PluginFile::open(host.clone(), entry.source.clone(), request.cancelled.clone())?))
                };
                let written = Cell::new(0);
                let tell = |step: Step| {
                    if let Step::Written(part) = step {
                        written.set(part.max(written.get()));
                    }
                    let current = match step {
                        Step::Preparing(read) => preparing(&current, read, entry.size),
                        _ => current.clone(),
                    };
                    let bytes = bytes.saturating_add(written.get()).min(total_bytes);
                    // The question shows how far it is.
                    progress(done, total, bytes, total_bytes, current, skipped, step == Step::Asking);
                };
                let size = match clashes.place(destination, &entry.destination, src, &mut open, &tell)? {
                    Placed::New(size) => {
                        update(&|o| o.files += 1);
                        size
                    }
                    Placed::Replaced(size) => {
                        update(&|o| {
                            o.files += 1;
                            o.replaced += 1;
                        });
                        size
                    }
                    Placed::Skipped => {
                        skipped += 1;
                        update(&|o| o.skipped += 1);
                        entry.size.unwrap_or(0)
                    }
                };
                done += 1;
                bytes = bytes.saturating_add(size);
            }
        }
        // Deepest first (trees list folders before what they hold).
        for (folder, modified) in folder_times.into_iter().rev() {
            set_folder_time(destination, &folder, modified, &request.cancelled)?;
        }
        progress(done, total, bytes, total_bytes, format!("{name}: done"), skipped, true);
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
