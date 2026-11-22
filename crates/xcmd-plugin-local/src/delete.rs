//! `delete`: deleting items permanently or moving them to the trash.
//!
//! Permanent deletion first counts what it will delete (so the client can
//! show real progress), then deletes depth-first. It **never follows
//! symbolic links or junctions**: a link is removed, never what it points
//! to. Read-only items and items that can't be deleted are questions to the
//! user (`ask`), not errors that end the operation.
//!
//! Moving to the trash works item by item (see [`crate::trash`]). Where a
//! volume has no trash, the user is asked before anything is deleted
//! permanently.

use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;

use xcmd_protocol::{ask, Choice, Response};

use crate::job::{display_name, Answer, Cancelled, Job, Outcome};
use crate::{send, trash};

/// Runs a `delete` request to the end, answering with `progress`, `item`,
/// `ask` and finally `done` or `error`.
pub fn run(id: u64, dir: &str, names: &[String], to_trash: bool, cancel: &AtomicBool, answers: Receiver<Answer>) {
    let mut job = Job::new(id, dir, cancel, answers);
    let dir = job.dir.clone();
    match crate::queue::enter(&mut job, &[&dir]) {
        Ok(slot) => {
            let result = if to_trash { job.trash_all(names) } else { job.delete_all(names) };
            job.finish(result);
            // Only now may the next operation on the drive start, so it
            // can't end (and say so) before this one.
            drop(slot);
        }
        Err(cancelled) => job.finish(Err(cancelled)),
    }
}

impl Job<'_> {
    // ------------------------------------------------------ permanently --

    pub(crate) fn delete_all(&mut self, names: &[String]) -> Result<(), Cancelled> {
        // Count first, so progress can be shown as a fraction.
        let (mut items, mut bytes) = (0, 0);
        for name in names {
            self.count(&self.dir.join(name), &mut items, &mut bytes)?;
            self.done = items; // shown as "found so far" while counting
            self.progress(false);
        }
        self.done = 0;
        (self.total, self.total_bytes) = (Some(items), Some(bytes));
        self.progress(true);
        for name in names {
            let path = self.dir.join(name);
            if self.delete_tree(&path, name)? == Outcome::Done {
                send(&Response::Item { id: self.id, name: name.clone(), to: None });
            }
        }
        Ok(())
    }

    /// Counts the items and bytes under `path` (not following links).
    pub(crate) fn count(&self, path: &Path, items: &mut u64, bytes: &mut u64) -> Result<(), Cancelled> {
        self.check_cancel()?;
        let Ok(meta) = fs::symlink_metadata(path) else { return Ok(()) };
        *items += 1;
        if meta.is_dir() {
            if let Ok(rd) = fs::read_dir(path) {
                for de in rd.flatten() {
                    self.count(&de.path(), items, bytes)?;
                }
            }
        } else {
            *bytes += meta.len();
        }
        Ok(())
    }

    /// Deletes `path` (`rel` relative to the job's folder) and everything
    /// in it. Links are removed, never followed.
    pub(crate) fn delete_tree(&mut self, path: &Path, rel: &str) -> Result<Outcome, Cancelled> {
        self.check_cancel()?;
        let meta = loop {
            match fs::symlink_metadata(path) {
                Ok(m) => break m,
                // Gone already (deleted by someone else): that's what we wanted.
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Outcome::Done),
                Err(e) => {
                    if !self.ask_error(rel, "read", &e)? {
                        return self.skip();
                    }
                }
            }
        };
        self.current = Some(rel.to_owned());
        self.progress(false);
        // A real folder (not a link to one): its contents first.
        if meta.is_dir() {
            let mut skipped_inside = false;
            loop {
                match fs::read_dir(path) {
                    Ok(rd) => {
                        let children: Vec<_> = rd.flatten().map(|de| de.file_name()).collect();
                        for child in children {
                            let child_rel = format!("{rel}{}{}", std::path::MAIN_SEPARATOR, child.to_string_lossy());
                            if self.delete_tree(&path.join(&child), &child_rel)? == Outcome::Skipped {
                                skipped_inside = true;
                            }
                        }
                        break;
                    }
                    Err(e) => {
                        if !self.ask_error(rel, "open", &e)? {
                            return self.skip();
                        }
                    }
                }
            }
            if skipped_inside {
                // Something in it stays, so the folder stays too.
                return self.skip();
            }
        } else if meta.permissions().readonly() && !meta.file_type().is_symlink() {
            let message = format!("“{}” is read-only. Delete it anyway?", display_name(rel));
            let choices = vec![Choice::new("delete", "Delete"), Choice::new("skip", "Skip")];
            if self.ask(ask::READONLY, rel, message, choices)? != "delete" {
                return self.skip();
            }
            // Windows refuses to delete read-only files.
            let mut perms = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
        loop {
            match remove_one(path, &meta) {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => {
                    if !self.ask_error(rel, "delete", &e)? {
                        return self.skip();
                    }
                }
            }
        }
        self.done += 1;
        if !meta.is_dir() {
            self.bytes += meta.len();
        }
        self.progress(false);
        Ok(Outcome::Done)
    }

    // ------------------------------------------------------------ trash --

    pub(crate) fn trash_all(&mut self, names: &[String]) -> Result<(), Cancelled> {
        self.total = Some(names.len() as u64);
        self.progress(true);
        for name in names {
            self.check_cancel()?;
            let path = self.dir.join(name);
            self.current = Some(name.clone());
            self.progress(false);
            if fs::symlink_metadata(&path).is_err() {
                self.done += 1; // gone already
                send(&Response::Item { id: self.id, name: name.clone(), to: None });
                continue;
            }
            let outcome = if trash::available(&path) {
                self.trash_one(&path, name)?
            } else {
                let message = format!(
                    "“{}” is on a drive without a {}. Delete it permanently?",
                    display_name(name),
                    trash::NAME
                );
                let choices = vec![Choice::new("delete", "Delete permanently"), Choice::new("skip", "Skip")];
                if self.ask(ask::NO_TRASH, name, message, choices)? == "delete" {
                    let (done, total) = (self.done, self.total);
                    let outcome = self.delete_tree(&path, name)?;
                    // Progress stays counted in top-level items.
                    (self.done, self.total) = (done, total);
                    if outcome == Outcome::Done {
                        self.done += 1;
                    }
                    outcome
                } else {
                    self.skip()?
                }
            };
            if outcome == Outcome::Done {
                send(&Response::Item { id: self.id, name: name.clone(), to: None });
            }
            self.progress(false);
        }
        Ok(())
    }

    fn trash_one(&mut self, path: &Path, name: &str) -> Result<Outcome, Cancelled> {
        loop {
            match trash::move_to_trash(path) {
                Ok(()) => {
                    self.done += 1;
                    return Ok(Outcome::Done);
                }
                Err(e) => {
                    let what = format!("move to the {}", trash::NAME);
                    if !self.ask_error(name, &what, &e)? {
                        return self.skip();
                    }
                }
            }
        }
    }
}

/// Removes one file, link or (empty) folder. Links to folders are removed
/// as links: on Windows with `remove_dir`, elsewhere with `remove_file`.
fn remove_one(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    let ft = meta.file_type();
    if ft.is_dir() {
        return fs::remove_dir(path);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        if ft.is_symlink_dir() {
            return fs::remove_dir(path);
        }
    }
    fs::remove_file(path)
}
