//! *Copy differences* in the app (compare mode): its window, the worker
//! that works out what differs, and the one that copies it (see
//! [`xcmd_core::copy_differences`]).

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use eframe::egui;
use xcmd_core::copy_differences::{plan, run, Outcome};
use xcmd_core::path;
use xcmd_protocol::{code, op, Response};

use crate::differences::{done_note, DifferencesForm};
use crate::fmt;
use crate::op_dlg::{Destination, Op, OpDialog, Stage, TRANSFER_WIDTH};

use super::{OpenOp, Pending, XcmdApp};

impl XcmdApp {
    /// Why the differences can't be copied from side `source` (0 left, 1
    /// right) to the other; None: they can.
    pub(super) fn differences_blocked(&self, source: usize) -> Option<&'static str> {
        use xcmd_core::listing::LoadState;
        let (from, to) = (self.panel(source), self.panel(1 - source));
        if from.listing.missing {
            return Some("The folder isn't on this side");
        }
        for p in [from, to] {
            match p.listing.state {
                LoadState::Loading => return Some("The folders are still being read"),
                LoadState::Failed(_) if p.listing.missing => {}
                LoadState::Failed(_) | LoadState::Cancelled => return Some("One of the folders couldn't be read"),
                _ => {}
            }
        }
        if self.mount_parents[to.plugin].is_some() {
            return Some("Existing files in an open archive can't be replaced");
        }
        let (Some(source), Some(target)) = (&self.hosts[from.plugin], &self.hosts[to.plugin]) else {
            return Some("The plugin is not available");
        };
        if from.plugin == to.plugin && target.info.supports(op::COPY) {
            return None;
        }
        if !(target.info.local || target.info.supports(op::WRITE)) {
            return Some("Files can't be written there");
        }
        if !(source.info.local || source.info.supports(op::READ)) {
            return Some("The files here can't be read");
        }
        None
    }

    /// Opens the window that copies compare mode's differences to the right
    /// (or left): of the selected items, or else of all, with what is in
    /// them.
    pub(super) fn start_copy_differences(&mut self, ctx: &egui::Context, to_right: bool) {
        let source = usize::from(!to_right);
        if self.compare.is_none() {
            return self.toast("Not in compare mode (Shift+F2 compares the panels' folders)");
        }
        if let Some(why) = self.differences_blocked(source) {
            return self.toast(why);
        }
        let Some(job) = self.differences_job(source) else { return };
        let (from, to) = (self.panel(source), self.panel(1 - source));
        let (uid, plugin, dir, sep) = (from.uid, from.plugin, from.listing.path.clone(), from.sep.clone());
        let (destination_plugin, target) = (to.plugin, to.listing.path.clone());
        // One window for the same two folders: what it copies goes on; else
        // it is opened anew (something may have changed).
        let same = |o: &OpenOp| {
            o.dlg.op == Op::Differences && (o.plugin, &o.dir) == (plugin, &dir)
                && o.destination_plugin == destination_plugin && o.dlg.dest.as_ref().is_some_and(|d| d.dir == target)
        };
        if let Some(k) = self.ops.iter().position(same) {
            if !matches!(self.ops[k].dlg.stage, Stage::Confirm | Stage::Failed(_)) {
                return self.ops[k].win.focus(ctx);
            }
            self.ops.remove(k);
        }

        let form = DifferencesForm::new();
        let (reading, stop, waker) = (form.reading.clone(), form.stop.clone(), self.waker.clone());
        let spawn = thread::Builder::new().name("xcmd-differences".into()).spawn(move || {
            let last = std::cell::Cell::new(Instant::now());
            let read = |folders: usize| {
                reading.lock().unwrap_or_else(|e| e.into_inner()).folders = folders;
                if last.get().elapsed() > std::time::Duration::from_millis(100) {
                    last.set(Instant::now());
                    waker();
                }
            };
            let found = plan(&job, &stop, &read).map(Arc::new).map_err(|error| error.to_string());
            reading.lock().unwrap_or_else(|e| e.into_inner()).found = Some(found);
            waker();
        });
        if let Err(error) = spawn {
            return self.toast(format!("Cannot compare the folders: {error}"));
        }
        let mut dlg = OpDialog::new(Op::Differences, dir.clone(), true, None).with_destination(Destination::new(target, None, true));
        dlg.differences = Some(form);
        let win = self.new_window(ctx, "Copy differences".to_owned()).with_width(TRANSFER_WIDTH);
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
            names: Vec::new(),
            folders: Vec::new(),
            dlg,
            win,
            req: None,
            started: Instant::now(),
            arrived: Vec::new(),
            groups: Vec::new(),
            group: 0,
            whole: None,
            group_folder: None,
        });
    }

    /// The form was confirmed: a worker copies what was checked, and
    /// answers through `transfer_tx` as a cross-plugin copy.
    pub(super) fn start_differences_op(&mut self, k: usize) {
        let o = &self.ops[k];
        let Some(form) = &o.dlg.differences else { return };
        let (Some(plan), chosen, outcome) = (form.plan().cloned(), form.groups(), form.outcome.clone()) else { return };
        let Some(host) = &self.hosts[o.plugin] else {
            self.ops[k].dlg.stage = Stage::Failed("The plugin is not available".into());
            return;
        };
        let id = host.next_id();
        let (uid, dir, plugin) = (o.uid, o.dir.clone(), o.plugin);
        let target = o.dlg.dest.as_ref().map(|d| d.dir.clone());
        let (answers_tx, answers) = std::sync::mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let (stop, tx, waker) = (cancelled.clone(), self.transfer_tx.clone(), self.waker.clone());
        let spawn = thread::Builder::new().name("xcmd-differences".into()).spawn(move || {
            let send = |response: Response| {
                if tx.send(response).is_ok() {
                    waker();
                }
            };
            let result = run(&plan, chosen, id, &answers, &stop, &outcome, &send);
            send(match result {
                Ok(()) => Response::Done { id, path: target, parent: None, name: None },
                Err(error) => Response::Error {
                    id,
                    code: (stop.load(Ordering::Acquire) || error.kind() == std::io::ErrorKind::Interrupted).then(|| code::CANCELLED.to_owned()),
                    message: error.to_string(),
                },
            });
        });
        let o = &mut self.ops[k];
        if let Err(error) = spawn {
            o.dlg.stage = Stage::Failed(format!("Cannot start copying: {error}"));
            return;
        }
        o.cross_cancel = Some(cancelled);
        o.answers = Some(answers_tx);
        o.req = Some(id);
        o.started = Instant::now();
        o.dlg.stage = Stage::Running;
        self.pending.insert(id, Pending::Op { uid, dir });
        self.request_plugins.insert(id, plugin);
    }

    /// Copying the differences ended: done (`error` None), stopped, or
    /// failed. Whatever happened, the target is read again.
    pub(super) fn differences_finished(&mut self, k: usize, error: Option<(Option<String>, String)>) {
        let o = &self.ops[k];
        let (uid, dir, plugin) = (o.uid, o.dir.clone(), o.destination_plugin);
        let target = o.dlg.dest.as_ref().map(|d| d.dir.clone()).unwrap_or_default();
        let outcome: Outcome = o.dlg.differences.as_ref().and_then(|f| f.outcome.lock().ok().map(|o| o.clone())).unwrap_or_default();
        let sep = self.hosts[plugin].as_ref().map_or_else(|| o.sep.clone(), |h| h.info.sep.clone());
        let inside = path::join(&target, "", &sep);
        let changed = |path: &str| path == target || path.starts_with(&inside);
        self.cache.retain(|(pl, dir)| *pl != plugin || !changed(dir));
        self.size_removed(plugin, &target);
        self.sizes_changed(plugin, &target, &[]);
        if error.is_none() {
            // Done with them: no longer selected.
            for p in self.sides.iter_mut().flat_map(|side| side.tabs.iter_mut()) {
                if ((p.uid == uid && p.listing.path == dir) || (p.plugin == plugin && p.listing.path == target)) && !p.selected.is_empty() {
                    p.selected.clear();
                    p.refresh();
                }
            }
        }
        let showing: Vec<(usize, usize, String, Option<String>)> = self
            .sides
            .iter()
            .enumerate()
            .flat_map(|(si, side)| side.tabs.iter().enumerate().map(move |(ti, tab)| (si, ti, tab)))
            .filter(|(_, _, tab)| tab.plugin == plugin && changed(&tab.listing.path) && !tab.in_search())
            .map(|(si, ti, tab)| (si, ti, tab.listing.path.clone(), tab.cursor_name()))
            .collect();
        for (si, ti, path, cursor) in showing {
            self.navigate_tab(si, ti, path, cursor);
        }
        match error {
            None => {
                self.ops.remove(k);
                self.toast(done_note(&outcome));
            }
            Some((code, _)) if code.as_deref() == Some(code::CANCELLED) => {
                self.ops.remove(k);
                self.toast(match outcome.files {
                    0 => "Stopped; nothing was copied".to_owned(),
                    n => format!("Stopped; {} copied before that stay", fmt::plural(n, "file", "files")),
                });
            }
            Some((_, message)) => {
                let message = match outcome.files {
                    0 => message,
                    n => format!("{message}\n{} copied before that stay. Copying the differences again copies the rest.", fmt::plural(n, "file", "files")),
                };
                let o = &mut self.ops[k];
                o.dlg.stage = Stage::Failed(message);
                self.focus_viewport = Some(o.win.viewport);
            }
        }
    }

    /// The items the copy is limited to, by their compared names: the
    /// selected ones, or those a filter shows. None: all.
    pub(super) fn differences_scope(&self, case_sensitive: bool) -> Option<HashSet<String>> {
        let panels = [self.panel(0), self.panel(1)];
        let key = |name: &str| xcmd_core::compare::name_key(name, case_sensitive);
        let selected: HashSet<String> = panels.iter().flat_map(|p| p.selected.iter().map(|name| key(name))).collect();
        if !selected.is_empty() {
            return Some(selected);
        }
        panels.iter().any(|p| p.filter.is_some()).then(|| {
            panels.iter().flat_map(|p| (0..p.listing.len()).filter_map(|i| p.listing.get(i)).map(|row| key(&row.entry.name))).collect()
        })
    }
}
