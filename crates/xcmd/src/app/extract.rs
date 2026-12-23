//! Extract (Alt+F9) in the app: the dialog for the archives selected in the
//! active tab (or the one under the cursor), into the other panel's
//! folder, and the worker that extracts them (see [`crate::extract`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use eframe::egui;
use xcmd_core::path;
use xcmd_protocol::{code, op, Response};

use crate::extract::{folder_name, Extract, Outcome};
use crate::fmt;
use crate::op_dlg::{Destination, ExtractForm, Op, OpDialog, Several, Stage, TRANSFER_WIDTH};

use super::{op_groups, OpenOp, Pending, XcmdApp};

/// What an extraction did, said when done: `Extracted “a.zip”: 12 files`,
/// with what was kept or left out.
pub(super) fn done_note(archives: &[String], sep: &str, outcome: &Outcome) -> String {
    let what = match archives {
        [one] => format!("“{}”", path::file_name(one, sep)),
        _ => format!("{} archives", archives.len()),
    };
    let mut note = format!("Extracted {what}: {}", fmt::plural(outcome.files as usize, "file", "files"));
    if outcome.replaced > 0 {
        note.push_str(&format!(" ({} overwritten)", outcome.replaced));
    }
    if outcome.skipped > 0 {
        note.push_str(&format!("; {} already there kept", fmt::plural(outcome.skipped as usize, "file", "files")));
    }
    if outcome.links > 0 {
        note.push_str(&format!("; {} left out", fmt::plural(outcome.links as usize, "link", "links")));
    }
    note
}

/// The files of a selection (`(name, is_dir)`): what Extract acts on.
pub(super) fn archives_of(targets: Vec<(String, bool)>) -> Vec<String> {
    targets.into_iter().filter(|(_, is_dir)| !is_dir).map(|(name, _)| name).collect()
}

/// The error of the worker as the protocol's code (as for Pack).
fn code_of(error: &std::io::Error) -> Option<String> {
    use std::io::ErrorKind as K;
    let c = match error.kind() {
        K::Interrupted => code::CANCELLED,
        K::NotFound => code::NOT_FOUND,
        K::PermissionDenied => code::ACCESS_DENIED,
        K::Unsupported => code::UNSUPPORTED,
        K::InvalidInput => code::INVALID_PATH,
        _ => return None,
    };
    Some(c.to_owned())
}

impl XcmdApp {
    /// Alt+F9: asks where to extract the archives selected (or the one under
    /// the cursor): the other panel's folder, each into a folder of its own.
    pub(super) fn start_extract(&mut self, ctx: &egui::Context) {
        if self.refuse_archive_items(self.active) {
            return;
        }
        let p = self.panel(self.active);
        if p.is_drives() {
            return self.toast("Put the cursor on an archive to extract it (Alt+F9)");
        }
        let (uid, plugin, dir, sep) = (p.uid, p.plugin, p.listing.path.clone(), p.sep.clone());
        let targets = p.targets();
        let names = archives_of(targets.clone());
        if names.is_empty() {
            return self.toast(if targets.is_empty() {
                "Put the cursor on an archive to extract it (Alt+F9)"
            } else {
                "Folders aren't archives; select archive files to extract them"
            });
        }
        if !self.hosts[plugin].as_ref().is_some_and(|h| h.info.local || h.info.supports(op::READ)) {
            return self.toast("Files here can't be read, so they can't be extracted");
        }
        // No archive plugin here opens them (by their names), one the release
        // has does: offered first.
        let first = path::file_name(&names[0], &sep);
        let opened = |n: &String| crate::containers::opens_name(&path::file_name(n, &sep));
        if crate::containers::inspected().is_some() && !names.iter().any(opened) {
            if let Some(package) = self.offered_archive_plugin(&first, None) {
                let what = if names.len() == 1 { format!("Extracting {first}") } else { "Extracting these archives".to_owned() };
                return self.offer_plugin(package, what, super::plugin_packages::Offered::Extract { uid, dir });
            }
        }
        let other = self.panel(1 - self.active);
        let (destination_plugin, to) = (other.plugin, other.listing.path.clone());
        if other.is_drives() {
            return self.toast("Open a folder in the other panel to extract into it");
        }
        if self.mount_parents[destination_plugin].is_some() {
            return self.toast("Extracting into an open archive isn't supported; open a folder outside it in the other panel");
        }
        if !self.hosts[destination_plugin].as_ref().is_some_and(|h| h.info.local || h.info.supports(op::WRITE)) {
            return self.toast("Files can't be written in the other panel's folder");
        }
        if let Some(o) = self.ops.iter_mut().find(|o| o.dlg.op == Op::Extract && o.plugin == plugin && o.dir == dir && o.names == names) {
            if let (Stage::Confirm, Some(d)) = (&o.dlg.stage, &mut o.dlg.dest) {
                d.dir = to;
                d.error = None;
            }
            return o.win.focus(ctx);
        }
        let items: Vec<(String, bool)> = names.iter().map(|n| (n.clone(), false)).collect();
        let (title, dlg, folder) = if let [one] = &names[..] {
            let name = path::file_name(one, &sep);
            let dlg = OpDialog::new(Op::Extract, path::join(&dir, one, &sep), false, None);
            (format!("Extract {name}"), dlg, Some(folder_name(&name)))
        } else {
            let dlg = OpDialog::new(Op::Extract, dir.clone(), true, Some(Several::new(&items)));
            (format!("Extract {} archives", names.len()), dlg, None)
        };
        let form = ExtractForm::new(self.extract_own_folder, folder);
        let dlg = dlg.with_destination(Destination::new(to, None, true)).with_extract(form);
        let win = self.new_window(ctx, title).with_width(TRANSFER_WIDTH);
        let groups = op_groups(&dir, &names, &[], &sep);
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
            folders: Vec::new(),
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

    /// Extract's dialog was confirmed: the archives are extracted in a
    /// worker, which answers through `transfer_tx` as a cross-plugin copy.
    pub(super) fn start_extract_op(&mut self, k: usize) {
        let o = &self.ops[k];
        let (Some(source), Some(destination)) = (self.hosts[o.plugin].clone(), self.hosts[o.destination_plugin].clone()) else {
            self.ops[k].dlg.stage = Stage::Failed("The plugin is not available".into());
            return;
        };
        let (Some(dest), Some(form)) = (&o.dlg.dest, &o.dlg.extract) else { return };
        let dst = dest.dir.trim().to_owned();
        let archives: Vec<String> = o.names.iter().map(|n| path::join(&o.dir, n, &o.sep)).collect();
        let (own_folder, outcome) = (form.own_folder, form.outcome.clone());
        self.extract_own_folder = own_folder;
        let (answers_tx, answers) = std::sync::mpsc::channel();
        if let Ok(mut outcome) = outcome.lock() {
            *outcome = Outcome::default();
        }
        let (uid, dir, plugin) = (o.uid, o.dir.clone(), o.plugin);
        let id = source.next_id();
        let cancelled = Arc::new(AtomicBool::new(false));
        let request = Extract { id, source, archives, destination, dst: dst.clone(), own_folder, answers, cancelled: cancelled.clone() };
        let tx = self.transfer_tx.clone();
        let waker = self.waker.clone();
        let spawn = thread::Builder::new().name("xcmd-extract".into()).spawn(move || {
            let send = |response: Response| {
                if tx.send(response).is_ok() {
                    waker();
                }
            };
            let result = crate::extract::extract(&request, &outcome, send);
            let first = outcome.lock().ok().and_then(|o| o.first.clone());
            send(match result {
                Ok(()) => Response::Done { id, path: Some(dst), parent: None, name: first },
                Err(_) if request.cancelled.load(Ordering::Acquire) => Response::Error {
                    id,
                    code: Some(code::CANCELLED.to_owned()),
                    message: "Stopped".into(),
                },
                Err(error) => Response::Error { id, code: code_of(&error), message: error.to_string() },
            });
        });
        let o = &mut self.ops[k];
        if let Err(error) = spawn {
            o.dlg.stage = Stage::Failed(format!("Cannot start extracting: {error}"));
            return;
        }
        o.cross_cancel = Some(cancelled);
        if let Some(form) = &mut o.dlg.extract {
            form.answers = Some(answers_tx);
        }
        o.req = Some(id);
        o.started = Instant::now();
        o.arrived.clear();
        o.dlg.stage = Stage::Running;
        self.pending.insert(id, Pending::Op { uid, dir });
        self.request_plugins.insert(id, plugin);
    }

    /// A question of Extract's worker (about a file that is there already)
    /// was answered.
    pub(super) fn answer_extract(&mut self, k: usize, answer: crate::extract::Answer) {
        let dlg = &mut self.ops[k].dlg;
        // (A worker that is gone has sent why it ended.)
        if let Some(answers) = dlg.extract.as_ref().and_then(|form| form.answers.as_ref()) {
            let _ = answers.send(answer);
        }
        dlg.stage = Stage::Running;
    }

    /// Extracting ended: done (`error` None), stopped, or failed. `to`: the
    /// destination folder; `first`: what the first archive went to there.
    pub(super) fn extract_finished(&mut self, k: usize, to: Option<String>, error: Option<(Option<String>, String)>) {
        let o = &self.ops[k];
        let plugin = o.destination_plugin;
        let folder = to.unwrap_or_else(|| o.dlg.dest.as_ref().map(|d| d.dir.trim().to_owned()).unwrap_or_default());
        let (names, sep) = (o.names.clone(), o.sep.clone());
        let dsep = self.hosts[plugin].as_ref().map_or_else(|| sep.clone(), |h| h.info.sep.clone());
        let outcome = o.dlg.extract.as_ref().and_then(|f| f.outcome.lock().ok().map(|o| o.clone())).unwrap_or_default();
        // Whatever happened, the folder may hold something new: read again
        // wherever it is shown (with the cursor on what came out, if done).
        let select = if error.is_none() { outcome.first.clone() } else { None };
        self.cache.retain(|(pl, dir)| *pl != plugin || !(dir == &folder || dir.starts_with(&path::join(&folder, "", &dsep))));
        let showing: Vec<(usize, usize)> = self
            .sides
            .iter()
            .enumerate()
            .flat_map(|(si, s)| s.tabs.iter().enumerate().map(move |(ti, t)| (si, ti, t)))
            .filter(|(_, _, t)| t.plugin == plugin && t.listing.path == folder && !t.in_search())
            .map(|(si, ti, _)| (si, ti))
            .collect();
        for (si, ti) in showing {
            let cursor = select.clone().or_else(|| self.sides[si].tabs[ti].cursor_name());
            self.navigate_tab(si, ti, folder.clone(), cursor);
        }
        match error {
            None => {
                self.ops.remove(k);
                self.toast(done_note(&names, &sep, &outcome));
            }
            Some((code, _)) if code.as_deref() == Some(code::CANCELLED) => {
                self.ops.remove(k);
                self.toast(match outcome.files {
                    0 => "Stopped; nothing was extracted".to_owned(),
                    n => format!("Stopped; {} extracted before that stay", fmt::plural(n as usize, "file", "files")),
                });
            }
            Some((code, message)) if code.as_deref() == Some(code::INVALID_PATH) && outcome.files == 0 => {
                self.ops[k].dlg.refused(message);
            }
            Some((_, message)) => {
                let message = match outcome.files {
                    0 => message,
                    n => format!("{message}. {} extracted before that stay.", fmt::plural(n as usize, "file", "files")),
                };
                self.ops[k].dlg.stage = Stage::Failed(message);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_what_was_extracted() {
        let mut outcome = Outcome { files: 12, ..Default::default() };
        assert_eq!(done_note(&["a.zip".into()], "/", &outcome), "Extracted “a.zip”: 12 files");
        outcome.replaced = 2;
        outcome.skipped = 1;
        outcome.links = 3;
        assert_eq!(
            done_note(&["a.zip".into(), "b.7z".into()], "/", &outcome),
            "Extracted 2 archives: 12 files (2 overwritten); 1 file already there kept; 3 links left out"
        );
        // Found by Find files: named by their paths.
        let one = Outcome { files: 1, ..Default::default() };
        assert_eq!(done_note(&["sub\\x.zip".into()], "\\", &one), "Extracted “x.zip”: 1 file");
    }

    #[test]
    fn extracts_only_files() {
        let targets = vec![("a.zip".to_owned(), false), ("docs".to_owned(), true), ("b.tar.gz".to_owned(), false)];
        assert_eq!(archives_of(targets), ["a.zip", "b.tar.gz"]);
    }
}
