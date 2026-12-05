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
use xcmd_protocol::{code, op, ContainerOptions, NameRules, Response};

use crate::container_writeback::{Edit, Pack};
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
/// with one of `extensions` (and whether each holds one file); `one_file`:
/// a single file is packed. Ok with a preview, or what's wrong.
pub(super) fn check(
    rules: &NameRules,
    empty_root: bool,
    to: &str,
    name: Option<&str>,
    extensions: &[(String, bool)],
    one_file: bool,
) -> Result<Option<String>, String> {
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
        Some(_) => Ok(None),
    }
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

impl XcmdApp {
    /// Alt+F5: asks how to pack the selection (or the item under the
    /// cursor) into a new archive in the other panel's folder.
    pub(super) fn start_pack(&mut self, ctx: &egui::Context) {
        if self.refuse_archive_items(self.active) {
            return;
        }
        let p = self.panel(self.active);
        if p.is_drives() {
            return self.toast("Drives can't be packed; open one to pack what is on it");
        }
        let targets = p.targets();
        if targets.is_empty() {
            return self.toast("Select an item to pack it");
        }
        let (uid, plugin, dir, sep) = (p.uid, p.plugin, p.listing.path.clone(), p.sep.clone());
        if !self.hosts[plugin].as_ref().is_some_and(|h| h.info.local || h.info.supports(op::READ)) {
            return self.toast("Items here can't be read, so they can't be packed");
        }
        let other = self.panel(1 - self.active);
        let (destination_plugin, to) = (other.plugin, other.listing.path.clone());
        if self.mount_parents[destination_plugin].is_some() {
            return self.toast("Packing into an open archive isn't supported yet; open a folder outside it in the other panel");
        }
        if !self.hosts[destination_plugin].as_ref().is_some_and(|h| h.info.local || h.info.supports(op::WRITE)) {
            return self.toast("Files can't be written in the other panel's folder");
        }
        let names: Vec<String> = targets.iter().map(|(n, _)| n.clone()).collect();
        if let Some(o) = self.ops.iter_mut().find(|o| o.dlg.op == Op::Pack && o.plugin == plugin && o.dir == dir && o.names == names) {
            if let (Stage::Confirm, Some(d)) = (&o.dlg.stage, &mut o.dlg.dest) {
                d.dir = to;
                d.error = None;
            }
            return o.win.focus(ctx);
        }
        let one_folder = matches!(&targets[..], [(_, true)]);
        // What the plugins make is asked once, in the background; until
        // then ZIP is offered.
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
            cross_move_source: None,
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
        // None found (no plugin answered): ZIP stays, asked again next time.
        if formats.is_empty() {
            return;
        }
        for o in &mut self.ops {
            if let (Some(form), Some(dest)) = (&mut o.dlg.pack, &mut o.dlg.dest) {
                if let Some(name) = &mut dest.name {
                    form.set_formats(formats.clone(), &self.pack_format, name);
                }
            }
        }
        self.pack_formats = Some(formats);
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
        let name = dest.name.clone().unwrap_or_default().trim().to_owned();
        let folder = dest.dir.trim().to_owned();
        let archive = path::join(&folder, &name, &destination.info.sep);
        let skip = match form.skip.trim() {
            "" => None,
            text => match Query::parse(&format!("| {text}")) {
                Ok(query) => query,
                Err(error) => return self.ops[k].dlg.refused(format!("Skip: {error}")),
            },
        };
        let items: Vec<(String, String, bool)> = o
            .names
            .iter()
            .map(|n| (path::join(&o.dir, n, &o.sep), path::file_name(n, &o.sep), o.folders.contains(n)))
            .collect();
        let flatten = form.flatten && matches!(&items[..], [(_, _, true)]);
        let level = form.effective_level();
        let (uid, dir, plugin) = (o.uid, o.dir.clone(), o.plugin);
        self.pack_level = form.level;
        self.pack_format = form.format().extension.clone();
        self.pack_skip = form.skip.trim().to_owned();

        let id = source.next_id();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let tx = self.transfer_tx.clone();
        let waker = self.waker.clone();
        let (done_folder, done_name) = (folder.clone(), name.clone());
        let spawn = thread::Builder::new().name("xcmd-pack".into()).spawn(move || {
            let result = (|| -> std::io::Result<u64> {
                let (_, command, levels) = crate::containers::find_creator(&name, &worker_cancelled)?;
                // The level the plugin for this name takes (it may not be
                // the format the form had, if the name was typed).
                let level = level.filter(|_| !levels.is_empty()).map(|level| {
                    if levels.iter().any(|known| known == level.key()) {
                        level.key().to_owned()
                    } else if levels.iter().any(|known| known == Level::Normal.key()) {
                        Level::Normal.key().to_owned()
                    } else {
                        levels[0].clone()
                    }
                });
                let empty = tempfile::NamedTempFile::new()?;
                let provider = PluginHost::spawn_with_snapshot(command, empty, Arc::new(|| {}))?;
                let edit = Edit::Pack {
                    source,
                    items,
                    pack: Pack {
                        options: ContainerOptions { level, comment: None },
                        skip,
                        flatten,
                    },
                };
                crate::container_writeback::create(Arc::new(provider), edit, destination, &archive, &worker_cancelled)
            })();
            let response = match result {
                Ok(_) => Response::Done { id, path: Some(done_folder), parent: None, name: Some(done_name) },
                Err(_) if worker_cancelled.load(Ordering::Acquire) => Response::Error {
                    id,
                    code: Some(code::CANCELLED.to_owned()),
                    message: "Stopped".into(),
                },
                Err(error) => Response::Error { id, code: code_of(&error), message: error.to_string() },
            };
            if tx.send(response).is_ok() {
                waker();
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
                self.toast(match &names[..] {
                    [one] => format!("Packed “{}” into “{name}”", path::file_name(one, &sep)),
                    _ => format!("Packed {} items into “{name}”", names.len()),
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
            crate::containers::Format { extension: "zip".into(), levels: vec!["store".into(), "fast".into(), "normal".into(), "best".into()], one_file: false },
            crate::containers::Format { extension: "tar".into(), levels: vec![], one_file: false },
            crate::containers::Format { extension: "tar.gz".into(), levels: vec!["fast".into(), "normal".into(), "best".into()], one_file: false },
            crate::containers::Format { extension: "gz".into(), levels: vec!["fast".into(), "normal".into(), "best".into()], one_file: true },
        ]);
        // One file: archives of one file keep its whole name.
        let mut form = PackForm::new(Level::Store, String::new(), false, Some("notes.txt".into()), "notes".into(), None, "gz");
        assert_eq!(form.name(), "notes.zip", "ZIP until the plugins answer");
        let mut name = form.name();
        form.set_formats(formats(), "gz", &mut name);
        assert_eq!((name.as_str(), form.format().extension.as_str()), ("notes.txt.gz", "gz"));
        assert_eq!(form.effective_level(), Some(Level::Normal), "gz has no Store");
        // Several items: no archives of one file; the last format, if offered.
        let form = PackForm::new(Level::Best, String::new(), false, None, "xcmd".into(), Some(formats()), "gz");
        assert_eq!(form.name(), "xcmd.zip");
        assert_eq!(form.extensions().len(), 3);
        let form = PackForm::new(Level::Best, String::new(), false, None, "xcmd".into(), Some(formats()), "tar");
        assert_eq!((form.name().as_str(), form.effective_level()), ("xcmd.tar", None));
        // A name typed meanwhile is kept, and its extension picks the format.
        let mut form = PackForm::new(Level::Fast, String::new(), false, None, "xcmd".into(), None, "zip");
        let mut name = "backup.tar.gz".to_owned();
        form.set_formats(formats(), "zip", &mut name);
        assert_eq!((name.as_str(), form.format().extension.as_str()), ("backup.tar.gz", "tar.gz"));
        assert_eq!(form.effective_level(), Some(Level::Fast));
    }

    #[test]
    fn checks_the_archive_name_and_folder() {
        let rules = NameRules::basic("/");
        let zip = [("zip".to_owned(), false)];
        let all = [("zip".to_owned(), false), ("tar.gz".to_owned(), false), ("gz".to_owned(), true)];
        assert_eq!(check(&rules, false, "/tmp", Some("a.zip"), &zip, false), Ok(None));
        assert_eq!(check(&rules, false, "/tmp", Some("A.ZIP"), &zip, false), Ok(None));
        assert!(check(&rules, false, "", Some("a.zip"), &zip, false).is_err());
        assert_eq!(check(&rules, true, "", Some("a.zip"), &zip, false), Ok(None));
        assert!(check(&rules, false, "/tmp", Some("a.7z"), &all, false).unwrap_err().contains(".zip, .tar.gz, .gz"));
        assert!(check(&rules, false, "/tmp", Some(".zip"), &zip, false).is_err());
        assert!(check(&rules, false, "/tmp", Some("  "), &zip, false).is_err());
        assert!(check(&rules, false, "/tmp", Some("a/b.zip"), &zip, false).is_err());
        assert_eq!(check(&rules, false, "/tmp", Some("a.tar.gz"), &all, false), Ok(None), "tar.gz, not gz");
        assert!(check(&rules, false, "/tmp", Some("a.gz"), &all, false).is_err(), "several items");
        assert_eq!(check(&rules, false, "/tmp", Some("a.txt.gz"), &all, true), Ok(None));
    }
}
