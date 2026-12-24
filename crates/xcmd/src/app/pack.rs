//! Pack into archive (Alt+F5) in the app: the dialog for the active tab's
//! selection (or the item under the cursor), into a new archive in the
//! other panel's folder, and the worker that makes it.
//!
//! The archive is made by the container provider that creates archives of
//! that name (`container.create` in its `hello`), started on an empty
//! snapshot and sent the items as one `container_begin`, as when copying
//! into an archive (see [`crate::container_writeback::create`]). Nothing
//! appears at the destination until the whole archive is written.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use eframe::egui;
use xcmd_core::host::PluginHost;
use xcmd_core::path;
use xcmd_core::search::Query;
use xcmd_core::view::source::PluginFile;
use xcmd_protocol::{code, op, ContainerOptions, NameRules, Response};

use crate::container_writeback::{Edit, Layer, Pack, PackProgress};
use crate::op_dlg::{Destination, Level, Op, OpDialog, PackForm, PackFormat, Several, Stage, TRANSFER_WIDTH};

use super::{op_groups, OpenOp, Pending, XcmdApp};

/// The archive's name for these items (`(name, is_dir)`) of folder `dir`,
/// without its extension: one folder: its name; one file: its name without
/// its last extension; several: the name of their folder.
pub(super) fn archive_stem(items: &[(String, bool)], dir: &str, sep: &str) -> String {
    let stem = match items {
        [(name, true)] => path::file_name(name, sep),
        [(name, false)] => {
            let name = path::file_name(name, sep);
            match name.rsplit_once('.') {
                Some((stem, _)) if !stem.is_empty() => stem.to_owned(),
                _ => name,
            }
        }
        _ => path::file_name(dir.trim_end_matches(sep), sep),
    };
    // A drive (`C:\`) or the root has no name worth giving.
    if stem.is_empty() || stem.contains([':', '/', '\\']) { "archive".to_owned() } else { stem }
}

/// The name of the one file selected, if it is one file (archives of one
/// file keep it whole: `notes.txt.gz`).
pub(super) fn single_file(items: &[(String, bool)], sep: &str) -> Option<String> {
    match items {
        [(name, false)] => Some(path::file_name(name, sep)),
        _ => None,
    }
}

/// Items of search results (`(name, is_dir)`, named by their path from
/// the searched folder) without those inside a selected folder, which go
/// in with it.
pub(super) fn outermost(items: Vec<(String, bool)>, sep: &str) -> Vec<(String, bool)> {
    let folders: Vec<String> = items.iter().filter(|(_, d)| *d).map(|(n, _)| format!("{n}{sep}")).collect();
    items.into_iter().filter(|(n, _)| !folders.iter().any(|f| n.starts_with(f.as_str()))).collect()
}

/// Some items of search results (named by their paths from the searched
/// folder) are in folders below it: only then do they have folders to keep.
pub(super) fn below_searched(items: &[(String, bool)], sep: &str) -> bool {
    items.iter().any(|(name, _)| name.contains(sep))
}

/// The names that items (`(name, is_dir)`) would share in the archive's
/// root without their folders (each once; case ignored, as Windows
/// unpacks them).
pub(super) fn clashes(items: &[(String, bool)], sep: &str) -> Vec<String> {
    let mut seen = std::collections::HashMap::<String, usize>::new();
    let mut shared = Vec::new();
    for (name, _) in items {
        let name = path::file_name(name, sep);
        let count = seen.entry(name.to_lowercase()).or_default();
        *count += 1;
        if *count == 2 {
            shared.push(name);
        }
    }
    shared
}

/// Where item `name` goes in the archive: at its path (with `/`) if it
/// keeps its folders, else at the root.
pub(super) fn archive_path(name: &str, sep: &str, keep_folders: bool) -> String {
    if keep_folders {
        name.split(sep).filter(|part| !part.is_empty()).collect::<Vec<_>>().join("/")
    } else {
        path::file_name(name, sep)
    }
}

/// What Skip left out (names, in the order met), said after packing:
/// `left out .git, target and 3 more (Skip)`; None if nothing.
pub(super) fn left_out_note(names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    // Each name once (`target` in several folders).
    let mut distinct: Vec<&str> = Vec::new();
    for name in names {
        if !distinct.contains(&name.as_str()) {
            distinct.push(name);
        }
    }
    const SHOWN: usize = 3;
    let mut shown = distinct.iter().take(SHOWN).copied().collect::<Vec<_>>().join(", ");
    if distinct.len() > SHOWN {
        shown.push_str(&format!(" and {} more", distinct.len() - SHOWN));
    }
    let count = match names.len() {
        1 => "1 item".to_owned(),
        n => format!("{n} items"),
    };
    Some(format!("left out {count} by Skip: {shown}"))
}

/// The formats the plugins make, for the dialog.
pub(super) fn pack_formats(formats: Vec<crate::containers::Format>) -> Vec<PackFormat> {
    formats
        .into_iter()
        .map(|f| PackFormat {
            levels: f.levels.iter().filter_map(|l| Level::from_key(l)).collect(),
            extension: f.extension,
            one_file: f.one_file,
        })
        .collect()
}

/// Judges Pack's destination: folder `to`, archive `name`, which must end
/// with one of `extensions` (and whether each holds one file; None while
/// the plugins are asked); `one_file`: a single file is packed; `there`:
/// a file of that name is there already (the items are added to it). Ok
/// with a preview, or what's wrong.
pub(super) fn check(
    rules: &NameRules,
    empty_root: bool,
    to: &str,
    name: Option<&str>,
    extensions: Option<&[(String, bool)]>,
    one_file: bool,
    there: bool,
) -> Result<Option<String>, String> {
    let Some(extensions) = extensions else {
        return Err("Asking the plugins which archives they can make…".to_owned());
    };
    if extensions.is_empty() {
        return Err("No plugin can make archives".to_owned());
    }
    if to.trim().is_empty() && !empty_root {
        return Err("Type the folder the archive goes to".to_owned());
    }
    let name = name.unwrap_or_default().trim();
    if name.is_empty() {
        return Err("Type the archive's name".to_owned());
    }
    rules.check(name)?;
    let lower = name.to_lowercase();
    let matched = extensions
        .iter()
        .filter(|(ext, _)| lower.len() > ext.len() + 1 && lower.ends_with(&format!(".{ext}")))
        .max_by_key(|(ext, _)| ext.len());
    match matched {
        None => {
            let names: Vec<String> = extensions.iter().map(|(ext, _)| format!(".{ext}")).collect();
            Err(format!("The name must end with {}", names.join(", ")))
        }
        Some((ext, true)) if !one_file => Err(format!(
            "A .{ext} archive holds one file; choose another format for these items"
        )),
        // One file in it: nothing can be added.
        Some((_, true)) if there => Err(format!("“{name}” already exists")),
        Some(_) if there => Ok(Some(format!("“{name}” is there: the items are added to it"))),
        Some(_) => Ok(None),
    }
}

/// Each into its own archive: judges their `names` in folder `to`;
/// `there`: those already there (added to, unless the format holds one
/// file: `one_file`). Ok with a preview, or what's wrong.
pub(super) fn check_each(
    rules: &NameRules,
    empty_root: bool,
    to: &str,
    names: &[String],
    there: &[String],
    one_file: bool,
) -> Result<Option<String>, String> {
    if to.trim().is_empty() && !empty_root {
        return Err("Type the folder the archives go to".to_owned());
    }
    for name in names {
        rules.check(name)?;
    }
    let list = |names: &[String]| {
        const SHOWN: usize = 3;
        let mut list = names.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", ");
        if names.len() > SHOWN {
            list.push_str(&format!(" and {} more", names.len() - SHOWN));
        }
        list
    };
    let mut seen = std::collections::HashSet::new();
    let mut repeated: Vec<String> = names.iter().filter(|name| !seen.insert(name.to_lowercase())).cloned().collect();
    repeated.dedup_by_key(|name| name.to_lowercase());
    if !repeated.is_empty() {
        return Err(format!("Archive names would repeat: {}", list(&repeated)));
    }
    if one_file && !there.is_empty() {
        let verb = if there.len() == 1 { "exists" } else { "exist" };
        return Err(format!("{} already {verb}", list(there)));
    }
    let mut preview = format!("Archives: {}", list(names));
    match there {
        [] => {}
        [one] => preview.push_str(&format!("; {one} is there: added to")),
        _ => preview.push_str(&format!("; {} of them are there: added to", there.len())),
    }
    Ok(Some(preview))
}

/// Is archive `name` already in folder `to` of a plugin (`local`: the local
/// files; `panels`: tabs, which show what's in a folder of `plugin`)? The
/// disk says for local files, elsewhere a tab showing that folder does;
/// None if neither can (it's taken as new, and refused if there after all).
pub(super) fn archive_there<'a>(
    local: bool,
    mut panels: impl Iterator<Item = &'a crate::panel::Panel>,
    plugin: usize,
    to: &str,
    name: &str,
) -> Option<bool> {
    if name.is_empty() {
        return Some(false);
    }
    if local {
        return Some(std::path::Path::new(to).join(name).is_file());
    }
    panels
        .find(|p| p.plugin == plugin && p.listing.path == to && !p.in_search() && !p.listing.is_loading() && !p.listing.missing)
        .map(|p| p.listing.row_by_name(name).is_some_and(|row| !row.entry.is_dir()))
}

/// An `io::Error` of the worker as the protocol's error code.
fn code_of(error: &std::io::Error) -> Option<String> {
    use std::io::ErrorKind as K;
    let c = match error.kind() {
        K::Interrupted => code::CANCELLED,
        K::AlreadyExists => code::EXISTS,
        K::InvalidInput => code::INVALID_PATH,
        K::Unsupported => code::UNSUPPORTED,
        K::NotFound => code::NOT_FOUND,
        K::PermissionDenied => code::ACCESS_DENIED,
        _ => return None,
    };
    Some(c.to_owned())
}

/// One archive Pack makes (or adds to): its name, the items (source path,
/// path in the archive, whether a folder), whether a single folder goes
/// without its top, the names of the items it moves (their rows go once
/// it's written), and whether it is there (None: found out when packing).
struct OneArchive {
    name: String,
    items: Vec<(String, String, bool)>,
    flatten: bool,
    moved: Vec<String>,
    there: Option<bool>,
}

/// What every archive of one Pack shares.
struct PackJob {
    source: Arc<PluginHost>,
    destination: Arc<PluginHost>,
    folder: String,
    level: Option<Level>,
    skip: Option<Query>,
    left_out: Arc<std::sync::Mutex<Vec<String>>>,
    keep_folders: bool,
    moving: bool,
    /// The format holds one file (nothing can be added to one).
    one_file: bool,
    id: u64,
    tx: std::sync::mpsc::Sender<Response>,
    waker: xcmd_core::host::Waker,
    cancelled: Arc<AtomicBool>,
}

/// The first few of `names`, and how many more.
fn names_note(names: &[String]) -> String {
    const SHOWN: usize = 3;
    let mut note = names.iter().take(SHOWN).map(|n| format!("“{n}”")).collect::<Vec<_>>().join(", ");
    if names.len() > SHOWN {
        note.push_str(&format!(" and {} more", names.len() - SHOWN));
    }
    note
}

/// Is there a file at `path` of `host`?
fn is_there(host: &Arc<PluginHost>, path: &str, cancelled: &Arc<AtomicBool>) -> bool {
    if host.info.local {
        std::path::Path::new(path).is_file()
    } else {
        PluginFile::open(host.clone(), path.to_owned(), cancelled.clone()).is_ok()
    }
}

/// Packs `archive` of `job` (in the worker): a new archive, or added to the
/// one there; `label` (`2 of 5 · docs.zip`) goes before the file being read
/// when there are several.
fn pack_archive(job: &PackJob, archive: OneArchive, label: Option<String>) -> std::io::Result<()> {
    let cancelled = &job.cancelled;
    let path = path::join(&job.folder, &archive.name, &job.destination.info.sep);
    let adding = archive.there.unwrap_or_else(|| is_there(&job.destination, &path, cancelled));
    if adding && job.one_file {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, format!("“{}” already exists", archive.name)));
    }
    let (_, command, levels) = crate::containers::find_creator(&archive.name, cancelled)?;
    // The level the plugin for this name takes (it may not be the format
    // the form had, if the name was typed).
    let level = job.level.filter(|_| !levels.is_empty()).map(|level| {
        if levels.iter().any(|known| known == level.key()) {
            level.key().to_owned()
        } else if levels.iter().any(|known| known == Level::Normal.key()) {
            Level::Normal.key().to_owned()
        } else {
            levels[0].clone()
        }
    });
    // Into an existing archive: the archive as it is now, and how to tell
    // it was changed meanwhile (then nothing is written).
    let (snapshot, revision) = if !adding {
        (tempfile::NamedTempFile::new()?, String::new())
    } else if job.destination.info.local {
        (xcmd_core::mount::local_snapshot(std::path::Path::new(&path), cancelled)?, "local".to_owned())
    } else {
        let mut file = PluginFile::open(job.destination.clone(), path.clone(), cancelled.clone())?;
        let revision = file.revision().to_owned();
        (xcmd_core::mount::snapshot(&mut file, cancelled)?, revision)
    };
    let provider = PluginHost::spawn_with_snapshot(command, snapshot, Arc::new(|| {}))?;
    // How reading the items goes, for the window.
    let (id, tx, waker) = (job.id, job.tx.clone(), job.waker.clone());
    let progress: Arc<dyn Fn(PackProgress) + Send + Sync> = Arc::new(move |read: PackProgress| {
        let current = match (&label, read.current) {
            (Some(label), Some(file)) => Some(format!("{label} · {file}")),
            (Some(label), None) => Some(label.clone()),
            (None, file) => file,
        };
        let response = Response::Progress {
            id,
            done: read.done,
            total: Some(read.total),
            bytes: read.bytes,
            total_bytes: Some(read.total_bytes),
            current,
            skipped: 0,
            waiting: None,
        };
        if tx.send(response).is_ok() {
            waker();
        }
    });
    let edit = Edit::Pack {
        source: job.source.clone(),
        items: archive.items,
        pack: Pack {
            options: ContainerOptions { level, comment: None },
            skip: job.skip.clone(),
            left_out: job.left_out.clone(),
            flatten: archive.flatten,
            keep_folders: job.keep_folders,
            progress: Some(progress),
            adding,
            moving: job.moving,
        },
    };
    if adding {
        let provider = Arc::new(provider);
        let layer = Layer { snapshot: provider.snapshot(cancelled.clone())?, host: provider, inner: None };
        let (_, _, removals) = crate::container_writeback::commit(vec![layer], edit, job.destination.clone(), &path, &revision, cancelled.clone())
            .map_err(|failure| failure.error)?;
        return crate::container_writeback::remove_originals(removals);
    }
    crate::container_writeback::create(Arc::new(provider), edit, job.destination.clone(), &path, cancelled).map(|_| ())
}

impl XcmdApp {
    /// Alt+F5: asks how to pack the selection (or the item under the
    /// cursor) into a new archive in the other panel's folder.
    pub(super) fn start_pack(&mut self, ctx: &egui::Context) {
        self.start_pack_as(ctx, false);
    }

    /// Alt+F5, or with `moving` Alt+Shift+F5: the originals deleted once
    /// the archive is written (checked in the window, where they can be).
    pub(super) fn start_pack_as(&mut self, ctx: &egui::Context, moving: bool) {
        if self.refuse_archive_items(self.active) {
            return;
        }
        let p = self.panel(self.active);
        if p.is_drives() {
            return self.toast("Drives can't be packed; open one to pack what is on it");
        }
        let (uid, plugin, dir, sep, found) = (p.uid, p.plugin, p.listing.path.clone(), p.sep.clone(), p.results.is_some());
        let mut targets = p.targets();
        if targets.is_empty() {
            return self.toast("Select an item to pack it");
        }
        if found {
            targets = outermost(targets, &sep);
        }
        if !self.hosts[plugin].as_ref().is_some_and(|h| h.info.local || h.info.supports(op::READ)) {
            return self.toast("Items here can't be read, so they can't be packed");
        }
        let other = self.panel(1 - self.active);
        let (destination_plugin, to) = (other.plugin, other.listing.path.clone());
        // An archive open in the other panel: copying adds to it (a new
        // archive inside it is rarely what's meant, and isn't made).
        if self.mount_parents[destination_plugin].is_some() {
            return self.toast("To add these to the open archive, copy them with F5; Pack makes a new archive in a folder");
        }
        if !self.hosts[destination_plugin].as_ref().is_some_and(|h| h.info.local || h.info.supports(op::WRITE)) {
            return self.toast("Files can't be written in the other panel's folder");
        }
        // Moving is offered where the originals can be removed safely: local
        // files (all in one folder), or a plugin that removes only what
        // wasn't changed, as for F6 into an archive.
        let several_folders = || {
            let mut parents = targets.iter().map(|(n, _)| n.rsplit_once(sep.as_str()).map_or("", |(parent, _)| parent));
            parents.next().is_some_and(|first| parents.any(|other| other != first))
        };
        let can_move = self.hosts[plugin].as_ref().is_some_and(|h| {
            (h.info.local && !several_folders()) || (!h.info.local && h.info.supports(op::REMOVE_IF_REVISION))
        });
        if moving && !can_move {
            return self.toast(if several_folders() {
                "Moving into an archive works on the items of one folder: go to the folder first (Shift+Enter)"
            } else {
                "Items here can't be moved into an archive"
            });
        }
        // No plugin here makes archives (as their manifests say), one the
        // release has does: offered first.
        let creates = self.registry.serving(xcmd_protocol::manifest::role::CONTAINER)
            .any(|e| !self.plugin_disabled(&e.key) && e.exe.container.as_ref().is_some_and(|c| c.create.is_some()));
        if !creates {
            if let Some(package) = self.offered_creator() {
                return self.offer_plugin(package, "Packing".to_owned(), super::plugin_packages::Offered::Pack { uid, moving });
            }
        }
        let names: Vec<String> = targets.iter().map(|(n, _)| n.clone()).collect();
        if let Some(o) = self.ops.iter_mut().find(|o| o.dlg.op == Op::Pack && o.plugin == plugin && o.dir == dir && o.names == names) {
            if let (Stage::Confirm, Some(d)) = (&o.dlg.stage, &mut o.dlg.dest) {
                d.dir = to;
                d.error = None;
            }
            if let (Stage::Confirm, Some(pack)) = (&o.dlg.stage, &mut o.dlg.pack) {
                if moving {
                    pack.moving = Some(true);
                }
            }
            return o.win.focus(ctx);
        }
        let one_folder = matches!(&targets[..], [(_, true)]);
        // What the plugins make is asked once, in the background; the
        // window offers it once they have answered.
        self.ask_pack_formats();
        let form = PackForm::new(
            self.pack_level,
            self.pack_skip.clone(),
            one_folder,
            single_file(&targets, &sep),
            archive_stem(&targets, &dir, &sep),
            self.pack_formats.clone(),
            &self.pack_format,
        );
        let mut form = if found && below_searched(&targets, &sep) { form.found(clashes(&targets, &sep)) } else { form };
        form.has_folders = targets.iter().any(|(_, is_dir)| *is_dir);
        form.moving = can_move.then_some(moving);
        if targets.len() > 1 {
            form = form.several(targets.iter().map(|(n, is_dir)| (path::file_name(n, &sep), *is_dir)).collect());
        }
        let name = form.name();
        let (title, dlg) = if let [(item, is_dir)] = &targets[..] {
            let dlg = OpDialog::new(Op::Pack, path::join(&dir, item, &sep), *is_dir, None);
            (format!("Pack {}", path::file_name(item, &sep)), dlg)
        } else {
            let dlg = OpDialog::new(Op::Pack, dir.clone(), true, Some(Several::new(&targets)));
            (format!("Pack {} items", targets.len()), dlg)
        };
        let dlg = dlg.with_destination(Destination::new(to, Some(name), false)).with_pack(form);
        let win = self.new_window(ctx, title).with_width(TRANSFER_WIDTH);
        let folders: Vec<String> = targets.iter().filter(|(_, d)| *d).map(|(n, _)| n.clone()).collect();
        let groups = op_groups(&dir, &names, &folders, &sep);
        self.ops.push(OpenOp {
            uid,
            plugin,
            destination_plugin,
            cross_cancel: None,
            answers: None,
            cross_move_source: None,
            cross_move_complete: None,
            cross_move_copied: false,
            sep,
            dir,
            names,
            folders,
            dlg,
            win,
            req: None,
            started: Instant::now(),
            arrived: Vec::new(),
            groups,
            group: 0,
            whole: None,
            group_folder: None,
        });
    }

    /// Asks the plugins, once, which kinds of archive they make (they are
    /// started for it, so in the background).
    fn ask_pack_formats(&mut self) {
        if self.pack_formats.is_some() || self.pack_formats_rx.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        let spawn = thread::Builder::new().name("xcmd-pack-formats".into()).spawn(move || {
            let formats = crate::containers::formats(&AtomicBool::new(false)).map(pack_formats).unwrap_or_default();
            if tx.send(formats).is_ok() {
                waker();
            }
        });
        if spawn.is_ok() {
            self.pack_formats_rx = Some(rx);
        }
    }

    /// The plugins said what they make: the Pack windows offer it.
    pub(super) fn receive_pack_formats(&mut self) {
        let Some(rx) = &self.pack_formats_rx else { return };
        let formats = match rx.try_recv() {
            Ok(formats) => formats,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Vec::new(),
        };
        self.pack_formats_rx = None;
        for o in &mut self.ops {
            if let (Some(form), Some(dest)) = (&mut o.dlg.pack, &mut o.dlg.dest) {
                if let Some(name) = &mut dest.name {
                    form.set_formats(formats.clone(), name);
                }
            }
        }
        // None (no plugin answered, or none makes archives): asked again
        // the next time.
        if !formats.is_empty() {
            self.pack_formats = Some(formats);
        }
    }

    /// Pack's dialog was confirmed: the archive is made in a worker, which
    /// answers through `transfer_tx` as a cross-plugin copy does.
    pub(super) fn start_pack_op(&mut self, k: usize) {
        let o = &self.ops[k];
        let (Some(source), Some(destination)) = (self.hosts[o.plugin].clone(), self.hosts[o.destination_plugin].clone()) else {
            self.ops[k].dlg.stage = Stage::Failed("The plugin is not available".into());
            return;
        };
        let (Some(dest), Some(form)) = (&o.dlg.dest, &o.dlg.pack) else { return };
        let folder = dest.dir.trim().to_owned();
        // Skip applies inside folders; with none selected it isn't shown,
        // and what was typed before is kept for next time.
        // (Not when moving: a folder goes whole or not at all.)
        let moving = form.moving == Some(true);
        let skip_text = if form.has_folders && !moving { form.skip.trim() } else { "" };
        let skip = match skip_text {
            "" => None,
            text => match Query::parse(&format!("| {text}")) {
                Ok(query) => query,
                Err(error) => return self.ops[k].dlg.refused(format!("Skip: {error}")),
            },
        };
        if let Some(clash) = form.clash() {
            return self.ops[k].dlg.refused(clash);
        }
        let keep_folders = form.keeps_folders();
        let item = |n: &String| (path::join(&o.dir, n, &o.sep), archive_path(n, &o.sep, keep_folders), o.folders.contains(n));
        // What goes where: one archive, or each item into its own (whose
        // being there is found out when it's its turn).
        let archives: Vec<OneArchive> = match form.each_names() {
            Some(names) => o.names.iter().zip(names).map(|(n, name)| OneArchive {
                name,
                items: vec![item(n)],
                flatten: form.flatten && o.folders.contains(n),
                moved: if moving { vec![n.clone()] } else { Vec::new() },
                there: None,
            }).collect(),
            None => {
                let items: Vec<_> = o.names.iter().map(item).collect();
                vec![OneArchive {
                    name: dest.name.clone().unwrap_or_default().trim().to_owned(),
                    flatten: form.flatten && matches!(&items[..], [(_, _, true)]),
                    items,
                    moved: if moving { o.names.clone() } else { Vec::new() },
                    there: Some(form.adding),
                }]
            }
        };
        let level = form.effective_level();
        let (uid, dir, plugin) = (o.uid, o.dir.clone(), o.plugin);
        let Some(format) = form.format() else {
            return self.ops[k].dlg.refused("No plugin can make archives".into());
        };
        let one_file = format.one_file;
        self.pack_level = form.level;
        self.pack_format = format.extension.clone();
        if form.has_folders && !moving {
            self.pack_skip = form.skip.trim().to_owned();
        }
        let left_out = form.left_out.clone();
        if let Ok(mut names) = left_out.lock() {
            names.clear();
        }

        let id = source.next_id();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let tx = self.transfer_tx.clone();
        let waker = self.waker.clone();
        let (done_folder, first) = (folder.clone(), archives.first().map(|a| a.name.clone()));
        let job = PackJob { source, destination, folder, level, skip, left_out, keep_folders, moving, one_file, id, tx, waker, cancelled: worker_cancelled };
        let spawn = thread::Builder::new().name("xcmd-pack".into()).spawn(move || {
            let count = archives.len();
            let mut made: Vec<String> = Vec::new();
            let mut result = Ok(());
            for (i, archive) in archives.into_iter().enumerate() {
                let label = (count > 1).then(|| format!("{} of {count} · {}", i + 1, archive.name));
                let (name, moved) = (archive.name.clone(), archive.moved.clone());
                if let Err(error) = pack_archive(&job, archive, label) {
                    result = Err(error);
                    break;
                }
                made.push(name);
                // Moved: their rows go from the panels at once, as with F6.
                for name in moved {
                    if job.tx.send(Response::Item { id, name, to: None }).is_ok() {
                        (job.waker)();
                    }
                }
            }
            let stopped = job.cancelled.load(Ordering::Acquire);
            let response = match result {
                Ok(()) => Response::Done { id, path: Some(done_folder), parent: None, name: first },
                Err(_) if stopped && made.is_empty() => Response::Error {
                    id,
                    code: Some(code::CANCELLED.to_owned()),
                    message: "Stopped".into(),
                },
                Err(error) if made.is_empty() => Response::Error { id, code: code_of(&error), message: error.to_string() },
                // Some are made: they stay, and the window says which.
                Err(error) => {
                    let what = if stopped { "Stopped".to_owned() } else { error.to_string() };
                    Response::Error { id, code: None, message: format!("{what} (made: {})", names_note(&made)) }
                }
            };
            if job.tx.send(response).is_ok() {
                (job.waker)();
            }
        });
        let o = &mut self.ops[k];
        if let Err(error) = spawn {
            o.dlg.stage = Stage::Failed(format!("Cannot start packing: {error}"));
            return;
        }
        o.cross_cancel = Some(cancelled);
        o.req = Some(id);
        o.started = Instant::now();
        o.arrived.clear();
        o.dlg.stage = Stage::Running;
        self.pending.insert(id, Pending::Op { uid, dir });
        self.request_plugins.insert(id, plugin);
    }

    /// Packing ended: done (`error` None), stopped, or failed. `to`: the
    /// archive's folder.
    pub(super) fn pack_finished(&mut self, k: usize, to: Option<String>, error: Option<(Option<String>, String)>) {
        let o = &self.ops[k];
        let plugin = o.destination_plugin;
        let (folder, name) = o
            .dlg
            .dest
            .as_ref()
            .map(|d| (d.dir.trim().to_owned(), d.name.clone().unwrap_or_default().trim().to_owned()))
            .unwrap_or_default();
        let folder = to.unwrap_or(folder);
        let names = o.names.clone();
        let sep = o.sep.clone();
        let left_out = o.dlg.pack.as_ref().map(|p| p.left_out.lock().map(|l| l.clone()).unwrap_or_default()).unwrap_or_default();
        let added = o.dlg.pack.as_ref().is_some_and(|p| p.adding);
        // Each into its own archive: how many, and the cursor on the first.
        let each = o.dlg.pack.as_ref().and_then(|p| p.each_names());
        let name = each.as_ref().and_then(|names| names.first().cloned()).unwrap_or(name);
        let moved = o.dlg.pack.as_ref().is_some_and(|p| p.moving == Some(true));
        match error {
            None => {
                self.ops.remove(k);
                // Show it: the folder read again wherever it is shown, with
                // the cursor on the archive.
                self.cache.remove(&(plugin, folder.clone()));
                let showing: Vec<(usize, usize)> = self
                    .sides
                    .iter()
                    .enumerate()
                    .flat_map(|(si, s)| s.tabs.iter().enumerate().map(move |(ti, t)| (si, ti, t)))
                    .filter(|(_, _, t)| t.plugin == plugin && t.listing.path == folder && !t.in_search())
                    .map(|(si, ti, _)| (si, ti))
                    .collect();
                for (si, ti) in showing {
                    self.navigate_tab(si, ti, folder.clone(), Some(name.clone()));
                }
                let packed = match (&names[..], moved, added) {
                    (_, moved, _) if each.is_some() => {
                        let verb = if moved { "Moved" } else { "Packed" };
                        format!("{verb} {} items into {} archives", names.len(), each.as_ref().map_or(0, Vec::len))
                    }
                    ([one], true, _) => format!("Moved “{}” into “{name}”", path::file_name(one, &sep)),
                    (_, true, _) => format!("Moved {} items into “{name}”", names.len()),
                    ([one], false, false) => format!("Packed “{}” into “{name}”", path::file_name(one, &sep)),
                    (_, false, false) => format!("Packed {} items into “{name}”", names.len()),
                    ([one], false, true) => format!("Added “{}” to “{name}”", path::file_name(one, &sep)),
                    (_, false, true) => format!("Added {} items to “{name}”", names.len()),
                };
                self.toast(match left_out_note(&left_out) {
                    Some(note) => format!("{packed}; {note}"),
                    None => packed,
                });
            }
            Some((code, _)) if code.as_deref() == Some(code::CANCELLED) => {
                self.ops.remove(k);
                self.toast("Stopped; no archive was made");
            }
            // What can be fixed in the form: back to it, saying why.
            Some((code, message))
                if matches!(code.as_deref(), Some(code::EXISTS | code::INVALID_PATH | code::INVALID_NAME | code::UNSUPPORTED)) =>
            {
                self.ops[k].dlg.refused(message);
            }
            Some((_, message)) => self.ops[k].dlg.stage = Stage::Failed(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_archives_after_what_they_hold() {
        let one = |name: &str, dir: bool| archive_stem(&[(name.to_owned(), dir)], "/home/me", "/");
        assert_eq!(one("crates", true), "crates");
        assert_eq!(one("v1.2", true), "v1.2");
        assert_eq!(one("notes.txt", false), "notes");
        assert_eq!(one("report.tar.gz", false), "report.tar");
        assert_eq!(one("Makefile", false), "Makefile");
        assert_eq!(one(".bashrc", false), ".bashrc");
        assert_eq!(one("src/found.rs", false), "found", "an item found by Find files");
        let two = [("a".to_owned(), false), ("b".to_owned(), true)];
        assert_eq!(archive_stem(&two, "C:\\Home\\dev\\xcmd", "\\"), "xcmd");
        assert_eq!(archive_stem(&two, "C:\\", "\\"), "archive");
        assert_eq!(archive_stem(&two, "/", "/"), "archive");
        assert_eq!(single_file(&[("src/notes.txt".to_owned(), false)], "/").as_deref(), Some("notes.txt"));
        assert_eq!(single_file(&[("src".to_owned(), true)], "/"), None);
        assert_eq!(single_file(&two, "/"), None);
    }

    #[test]
    fn the_form_names_the_archive_by_format() {
        let formats = || pack_formats(vec![
            crate::containers::Format { extension: "tar".into(), levels: vec![], one_file: false },
            crate::containers::Format { extension: "tar.gz".into(), levels: vec!["fast".into(), "normal".into(), "best".into()], one_file: false },
            crate::containers::Format { extension: "zip".into(), levels: vec!["store".into(), "fast".into(), "normal".into(), "best".into()], one_file: false },
            crate::containers::Format { extension: "gz".into(), levels: vec!["fast".into(), "normal".into(), "best".into()], one_file: true },
        ]);
        // Until the plugins answer: no format, no extension, no level.
        let mut form = PackForm::new(Level::Store, String::new(), false, Some("notes.txt".into()), "notes".into(), None, "gz");
        assert!(form.loading() && form.format().is_none());
        assert_eq!((form.name().as_str(), form.effective_level()), ("notes", None));
        // One file: archives of one file keep its whole name.
        let mut name = form.name();
        form.set_formats(formats(), &mut name);
        assert_eq!((name.as_str(), form.format().unwrap().extension.as_str()), ("notes.txt.gz", "gz"));
        assert_eq!(form.effective_level(), Some(Level::Normal), "gz has no Store");
        // Several items: no archives of one file; the preferred format if
        // offered (ZIP the first time), else the first.
        let form = PackForm::new(Level::Best, String::new(), false, None, "xcmd".into(), Some(formats()), "zip");
        assert_eq!(form.name(), "xcmd.zip");
        assert_eq!(form.extensions().len(), 3);
        let form = PackForm::new(Level::Best, String::new(), false, None, "xcmd".into(), Some(formats()), "gz");
        assert_eq!((form.name().as_str(), form.effective_level()), ("xcmd.tar", None), "the first");
        // A name typed meanwhile is kept, and its extension picks the format.
        let mut form = PackForm::new(Level::Fast, String::new(), false, None, "xcmd".into(), None, "zip");
        let mut name = "backup.tar.gz".to_owned();
        form.typed(&name);
        form.set_formats(formats(), &mut name);
        assert_eq!((name.as_str(), form.format().unwrap().extension.as_str()), ("backup.tar.gz", "tar.gz"));
        assert_eq!(form.effective_level(), Some(Level::Fast));
        // Typed without an extension: it gets the preferred one.
        let mut form = PackForm::new(Level::Fast, String::new(), false, None, "xcmd".into(), None, "zip");
        let mut name = "backup".to_owned();
        form.typed(&name);
        form.set_formats(formats(), &mut name);
        assert_eq!(name, "backup.zip");
        // No plugin makes archives: nothing to choose.
        let mut form = PackForm::new(Level::Fast, String::new(), false, None, "xcmd".into(), None, "zip");
        let mut name = form.name();
        form.set_formats(Vec::new(), &mut name);
        assert!(!form.loading() && form.format().is_none());
        assert_eq!(name, "xcmd");
    }

    #[test]
    fn says_what_skip_left_out() {
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(left_out_note(&[]), None);
        assert_eq!(left_out_note(&names(&[".git"])).unwrap(), "left out 1 item by Skip: .git");
        // A name in several folders is named once, but each counts.
        let many = names(&[".git", "target", "target", "a.tmp", "b.tmp"]);
        assert_eq!(left_out_note(&many).unwrap(), "left out 5 items by Skip: .git, target, a.tmp and 1 more");
    }

    #[test]
    fn packs_search_results_with_their_folders() {
        let items = |names: &[(&str, bool)]| names.iter().map(|(n, d)| (n.to_string(), *d)).collect::<Vec<_>>();
        // A file inside a selected folder goes in with the folder.
        let found = items(&[("src", true), ("src\\main.rs", false), ("srcs\\a.rs", false), ("docs\\a.RS", false)]);
        assert_eq!(outermost(found, "\\"), items(&[("src", true), ("srcs\\a.rs", false), ("docs\\a.RS", false)]));
        // Without their folders: the names they would share.
        let flat = items(&[("a\\x.rs", false), ("b\\X.rs", false), ("c\\x.rs", false), ("y", true), ("d\\y", false)]);
        assert_eq!(clashes(&flat, "\\"), ["X.rs", "y"]);
        assert!(clashes(&items(&[("a\\x.rs", false), ("b", true)]), "\\").is_empty());
        // Only items in folders below the searched one have folders to keep.
        assert!(below_searched(&items(&[("top.rs", false), ("a\\x.rs", false)]), "\\"));
        assert!(!below_searched(&items(&[("top.rs", false), ("docs", true)]), "\\"));
        assert_eq!(archive_path("a\\b\\x.rs", "\\", true), "a/b/x.rs");
        assert_eq!(archive_path("a\\b\\x.rs", "\\", false), "x.rs");
        assert_eq!(archive_path("x.rs", "/", true), "x.rs");
    }

    #[test]
    fn search_results_keep_their_folders_unless_turned_off() {
        let formats = || {
            pack_formats(vec![
                crate::containers::Format { extension: "zip".into(), levels: vec![], one_file: false },
                crate::containers::Format { extension: "gz".into(), levels: vec![], one_file: true },
            ])
        };
        let mut form = PackForm::new(Level::Normal, String::new(), false, None, "src".into(), Some(formats()), "zip");
        assert!(!form.keeps_folders() && form.keep_folders.is_none(), "not search results");
        form = form.found(vec!["x.rs".into()]);
        assert!(form.keeps_folders());
        assert_eq!(form.clash(), None, "no clash with their folders");
        form.keep_folders = Some(false);
        assert!(!form.keeps_folders());
        assert!(form.clash().unwrap().contains("x.rs"));
        // One line: the first three, and how many more.
        let four: Vec<String> = ["a.rs", "b.rs", "c.rs", "d.rs"].map(String::from).into();
        assert_eq!(crate::op_dlg::clash_message(&four), "Names would repeat: a.rs, b.rs, c.rs and 1 more");
        // One folder without its top: what it holds, at the root.
        let mut form = PackForm::new(Level::Normal, String::new(), true, None, "a".into(), Some(formats()), "zip").found(Vec::new());
        form.flatten = true;
        assert!(!form.keeps_folders());
        // An archive of one file holds no folders.
        let form = PackForm::new(Level::Normal, String::new(), false, Some("x.rs".into()), "x".into(), Some(formats()), "gz").found(Vec::new());
        assert!(!form.keeps_folders());
    }

    #[test]
    fn each_into_its_own_archive_names_them_and_offers_what_fits() {
        let formats = || {
            pack_formats(vec![
                crate::containers::Format { extension: "zip".into(), levels: vec![], one_file: false },
                crate::containers::Format { extension: "gz".into(), levels: vec![], one_file: true },
            ])
        };
        let new = |items: &[(&str, bool)]| {
            let items = items.iter().map(|(n, d)| (n.to_string(), *d)).collect();
            PackForm::new(Level::Normal, String::new(), false, None, "from".into(), Some(formats()), "zip").several(items)
        };
        // Files and a folder: ZIP only; names as for one item each.
        let mut form = new(&[("docs", true), ("notes.txt", false), ("v1.2", true)]);
        let mut name = Some("from.zip".to_owned());
        assert_eq!(form.each, Some(false));
        assert_eq!(form.each_names(), None, "off");
        form.each = Some(true);
        form.set_each(&mut name);
        assert_eq!(name, None, "each has its own");
        assert_eq!(form.each_names().unwrap(), ["docs.zip", "notes.zip", "v1.2.zip"]);
        assert_eq!(form.extensions(), [("zip".to_owned(), false)]);
        assert!(form.flatten_offered(), "for each folder");
        form.each = Some(false);
        form.set_each(&mut name);
        assert_eq!(name.as_deref(), Some("from.zip"), "the name comes back");

        // Only files: GZ too, which keeps each file's whole name.
        let mut form = new(&[("notes.txt", false), ("readme.md", false)]);
        let mut name = Some("from.zip".to_owned());
        form.each = Some(true);
        form.set_each(&mut name);
        assert_eq!(form.extensions(), [("zip".to_owned(), false), ("gz".to_owned(), true)]);
        form.choose_format(1);
        assert_eq!(form.each_names().unwrap(), ["notes.txt.gz", "readme.md.gz"]);
        assert!(!form.flatten_offered());
        // Off again: GZ isn't for several files in one archive.
        form.each = Some(false);
        form.set_each(&mut name);
        assert_eq!(form.extensions(), [("zip".to_owned(), false)]);
        assert_eq!(name.as_deref(), Some("from.zip"));
    }

    #[test]
    fn checks_the_names_of_archives_of_their_own() {
        let rules = NameRules::basic("/");
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let all = names(&["a.zip", "b.zip", "c.zip", "d.zip"]);
        assert_eq!(check_each(&rules, false, "/tmp", &all, &[], false), Ok(Some("Archives: a.zip, b.zip, c.zip and 1 more".to_owned())));
        assert_eq!(
            check_each(&rules, false, "/tmp", &all, &names(&["b.zip"]), false),
            Ok(Some("Archives: a.zip, b.zip, c.zip and 1 more; b.zip is there: added to".to_owned()))
        );
        assert!(check_each(&rules, false, "/tmp", &all, &names(&["a.zip", "b.zip"]), false).unwrap().unwrap().ends_with("2 of them are there: added to"));
        // A file and a folder of the same name: one archive name twice.
        assert_eq!(check_each(&rules, false, "/tmp", &names(&["a.zip", "A.zip"]), &[], false), Err("Archive names would repeat: A.zip".to_owned()));
        assert_eq!(check_each(&rules, false, "/tmp", &names(&["a.gz"]), &names(&["a.gz"]), true), Err("a.gz already exists".to_owned()));
        assert!(check_each(&rules, false, "", &all, &[], false).is_err());
    }

    #[test]
    fn checks_the_archive_name_and_folder() {
        let rules = NameRules::basic("/");
        let zip: &[(String, bool)] = &[("zip".to_owned(), false)];
        let all: &[(String, bool)] = &[("zip".to_owned(), false), ("tar.gz".to_owned(), false), ("gz".to_owned(), true)];
        let (zip, all) = (Some(zip), Some(all));
        assert_eq!(check(&rules, false, "/tmp", Some("a.zip"), zip, false, false), Ok(None));
        assert_eq!(check(&rules, false, "/tmp", Some("A.ZIP"), zip, false, false), Ok(None));
        assert!(check(&rules, false, "", Some("a.zip"), zip, false, false).is_err());
        assert_eq!(check(&rules, true, "", Some("a.zip"), zip, false, false), Ok(None));
        assert!(check(&rules, false, "/tmp", Some("a.7z"), all, false, false).unwrap_err().contains(".zip, .tar.gz, .gz"));
        assert!(check(&rules, false, "/tmp", Some(".zip"), zip, false, false).is_err());
        assert!(check(&rules, false, "/tmp", Some("  "), zip, false, false).is_err());
        assert!(check(&rules, false, "/tmp", Some("a/b.zip"), zip, false, false).is_err());
        assert_eq!(check(&rules, false, "/tmp", Some("a.tar.gz"), all, false, false), Ok(None), "tar.gz, not gz");
        assert!(check(&rules, false, "/tmp", Some("a.gz"), all, false, false).is_err(), "several items");
        assert_eq!(check(&rules, false, "/tmp", Some("a.txt.gz"), all, true, false), Ok(None));
        // While the plugins are asked, and when none makes archives.
        assert!(check(&rules, false, "/tmp", Some("a.zip"), None, false, false).unwrap_err().contains("Asking"));
        assert_eq!(check(&rules, false, "/tmp", Some("a.zip"), Some(&[][..]), false, false), Err("No plugin can make archives".to_owned()));
        // There already: added to, unless it holds one file.
        assert_eq!(check(&rules, false, "/tmp", Some("a.zip"), zip, false, true), Ok(Some("“a.zip” is there: the items are added to it".to_owned())));
        assert_eq!(check(&rules, false, "/tmp", Some("a.txt.gz"), all, true, true), Err("“a.txt.gz” already exists".to_owned()));
    }
}
