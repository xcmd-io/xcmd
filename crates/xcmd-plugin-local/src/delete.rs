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

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use xcmd_protocol::{ask, code, Choice, Response};

use crate::{send, trash};

/// An answer from the client: (question number, choice, for all).
pub type Answer = (u64, String, bool);

const PROGRESS_EVERY: Duration = Duration::from_millis(100);

/// The operation was cancelled, by the client or because it went away.
struct Cancelled;

/// What happened to one item.
#[derive(PartialEq)]
enum Outcome {
    Deleted,
    Skipped,
}

struct Job<'a> {
    id: u64,
    dir: PathBuf,
    cancel: &'a AtomicBool,
    answers: Receiver<Answer>,
    /// Number of the last question asked.
    q: u64,
    /// Answers given "for all", by kind of question.
    always: HashMap<&'static str, String>,
    done: u64,
    total: Option<u64>,
    bytes: u64,
    total_bytes: Option<u64>,
    skipped: u64,
    current: Option<String>,
    last_progress: Instant,
}

/// Runs a `delete` request to the end, answering with `progress`, `item`,
/// `ask` and finally `done` or `error`.
pub fn run(id: u64, dir: &str, names: &[String], to_trash: bool, cancel: &AtomicBool, answers: Receiver<Answer>) {
    let mut job = Job {
        id,
        dir: PathBuf::from(dir),
        cancel,
        answers,
        q: 0,
        always: HashMap::new(),
        done: 0,
        total: None,
        bytes: 0,
        total_bytes: None,
        skipped: 0,
        current: None,
        last_progress: Instant::now() - PROGRESS_EVERY,
    };
    let result = if to_trash { job.trash_all(names) } else { job.delete_all(names) };
    match result {
        Ok(()) => {
            job.current = None;
            job.progress(true);
            send(&Response::Done { id, path: None, parent: None, name: None });
        }
        Err(Cancelled) => send(&Response::error(id, code::CANCELLED, "Cancelled")),
    }
}

impl Job<'_> {
    fn check_cancel(&self) -> Result<(), Cancelled> {
        if self.cancel.load(Ordering::Relaxed) {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }

    /// Sends a `progress` message, at most every 100 ms unless `now`.
    fn progress(&mut self, now: bool) {
        if !now && self.last_progress.elapsed() < PROGRESS_EVERY {
            return;
        }
        self.last_progress = Instant::now();
        send(&Response::Progress {
            id: self.id,
            done: self.done,
            total: self.total,
            bytes: self.bytes,
            total_bytes: self.total_bytes,
            current: self.current.clone(),
            skipped: self.skipped,
        });
    }

    /// Asks the user and waits for the answer (or a cancel). An earlier
    /// answer "for all" of this kind is used without asking.
    fn ask(&mut self, kind: &'static str, name: &str, message: String, choices: Vec<Choice>) -> Result<String, Cancelled> {
        if let Some(c) = self.always.get(kind) {
            return Ok(c.clone());
        }
        self.progress(true); // so the client shows where we are
        self.q += 1;
        let q = self.q;
        send(&Response::Ask { id: self.id, q, kind: kind.into(), name: name.into(), message, choices, all: true });
        loop {
            self.check_cancel()?;
            match self.answers.recv_timeout(Duration::from_millis(50)) {
                Ok((aq, choice, all)) if aq == q => {
                    if all {
                        self.always.insert(kind, choice.clone());
                    }
                    return Ok(choice);
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(Cancelled),
            }
        }
    }

    /// Asks what to do about an error with `rel`: `true` to try again.
    fn ask_error(&mut self, rel: &str, what: &str, e: &io::Error) -> Result<bool, Cancelled> {
        let message = format!("Could not {what} “{}”: {}", display_name(rel), describe(e));
        let choices = vec![Choice::new("retry", "Try again"), Choice::new("skip", "Skip")];
        Ok(self.ask(ask::ERROR, rel, message, choices)? == "retry")
    }

    // ------------------------------------------------------ permanently --

    fn delete_all(&mut self, names: &[String]) -> Result<(), Cancelled> {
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
            if self.delete_tree(&path, name)? == Outcome::Deleted {
                send(&Response::Item { id: self.id, name: name.clone() });
            }
        }
        Ok(())
    }

    /// Counts the items and bytes under `path` (not following links).
    fn count(&self, path: &Path, items: &mut u64, bytes: &mut u64) -> Result<(), Cancelled> {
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
    fn delete_tree(&mut self, path: &Path, rel: &str) -> Result<Outcome, Cancelled> {
        self.check_cancel()?;
        let meta = loop {
            match fs::symlink_metadata(path) {
                Ok(m) => break m,
                // Gone already (deleted by someone else): that's what we wanted.
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Outcome::Deleted),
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
        Ok(Outcome::Deleted)
    }

    fn skip(&mut self) -> Result<Outcome, Cancelled> {
        self.skipped += 1;
        self.progress(false);
        Ok(Outcome::Skipped)
    }

    // ------------------------------------------------------------ trash --

    fn trash_all(&mut self, names: &[String]) -> Result<(), Cancelled> {
        self.total = Some(names.len() as u64);
        self.progress(true);
        for name in names {
            self.check_cancel()?;
            let path = self.dir.join(name);
            self.current = Some(name.clone());
            self.progress(false);
            if fs::symlink_metadata(&path).is_err() {
                self.done += 1; // gone already
                send(&Response::Item { id: self.id, name: name.clone() });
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
                    if outcome == Outcome::Deleted {
                        self.done += 1;
                    }
                    outcome
                } else {
                    self.skip()?
                }
            };
            if outcome == Outcome::Deleted {
                send(&Response::Item { id: self.id, name: name.clone() });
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
                    return Ok(Outcome::Deleted);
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

/// The last part of a relative path, for messages.
fn display_name(rel: &str) -> &str {
    rel.rsplit(['/', '\\']).next().unwrap_or(rel)
}

/// An I/O error as a short sentence fragment.
fn describe(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::PermissionDenied => "access denied".into(),
        io::ErrorKind::NotFound => "it no longer exists".into(),
        _ => {
            // "The process cannot access the file… (os error 32)" → without the code.
            let s = e.to_string();
            match s.rfind(" (os error") {
                Some(i) => s[..i].trim_end_matches('.').to_owned(),
                None => s,
            }
        }
    }
}
