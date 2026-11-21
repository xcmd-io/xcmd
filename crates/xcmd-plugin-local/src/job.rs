//! What long operations (delete, copy, move) share: counting progress and
//! reporting it a few times a second, asking the user and waiting for the
//! answer (remembering answers given "for all"), and stopping when the
//! client cancels.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use xcmd_protocol::{ask, Choice, ItemInfo, Response};

use crate::send;

/// An answer from the client: (question number, choice, for all).
pub type Answer = (u64, String, bool);

const PROGRESS_EVERY: Duration = Duration::from_millis(100);

/// The operation was cancelled, by the client or because it went away.
pub struct Cancelled;

/// What happened to one item.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum Outcome {
    Done,
    Skipped,
}

pub struct Job<'a> {
    pub id: u64,
    /// The request's folder; `current` and question names are relative to it.
    pub dir: PathBuf,
    cancel: &'a AtomicBool,
    answers: Receiver<Answer>,
    /// Number of the last question asked.
    q: u64,
    /// Answers given "for all", by kind of question.
    always: HashMap<&'static str, String>,
    pub done: u64,
    pub total: Option<u64>,
    pub bytes: u64,
    pub total_bytes: Option<u64>,
    pub skipped: u64,
    pub current: Option<String>,
    /// The `path` of the final `done` (e.g. where items were copied to).
    pub done_path: Option<String>,
    /// Waiting for other operations on these drives (see `queue`).
    pub waiting: Option<String>,
    last_progress: Instant,
}

impl<'a> Job<'a> {
    pub fn new(id: u64, dir: &str, cancel: &'a AtomicBool, answers: Receiver<Answer>) -> Self {
        Job {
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
            done_path: None,
            waiting: None,
            last_progress: Instant::now() - PROGRESS_EVERY,
        }
    }

    pub fn check_cancel(&self) -> Result<(), Cancelled> {
        if self.cancel.load(Ordering::Relaxed) {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }

    /// Sends a `progress` message, at most every 100 ms unless `now`.
    pub fn progress(&mut self, now: bool) {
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
            waiting: self.waiting.clone(),
        });
    }

    /// Asks the user and waits for the answer (or a cancel). An earlier
    /// answer "for all" of this kind is used without asking.
    pub fn ask(&mut self, kind: &'static str, name: &str, message: String, choices: Vec<Choice>) -> Result<String, Cancelled> {
        self.ask_about(kind, name, message, choices, None, None)
    }

    /// [`ask`](Self::ask) with the details of the two items involved.
    pub fn ask_about(
        &mut self,
        kind: &'static str,
        name: &str,
        message: String,
        choices: Vec<Choice>,
        src: Option<ItemInfo>,
        dst: Option<ItemInfo>,
    ) -> Result<String, Cancelled> {
        if let Some(c) = self.always.get(kind) {
            return Ok(c.clone());
        }
        self.progress(true); // so the client shows where we are
        self.q += 1;
        let q = self.q;
        send(&Response::Ask { id: self.id, q, kind: kind.into(), name: name.into(), message, choices, all: true, src, dst });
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
    pub fn ask_error(&mut self, rel: &str, what: &str, e: &io::Error) -> Result<bool, Cancelled> {
        let message = format!("Could not {what} “{}”: {}", display_name(rel), describe(e));
        let choices = vec![Choice::new("retry", "Try again"), Choice::new("skip", "Skip")];
        Ok(self.ask(ask::ERROR, rel, message, choices)? == "retry")
    }

    pub fn skip(&mut self) -> Result<Outcome, Cancelled> {
        self.skipped += 1;
        self.progress(false);
        Ok(Outcome::Skipped)
    }

    /// Ends the request: a final `progress`, then `done`, or `cancelled`.
    pub fn finish(mut self, result: Result<(), Cancelled>) {
        let id = self.id;
        match result {
            Ok(()) => {
                self.current = None;
                self.progress(true);
                send(&Response::Done { id, path: self.done_path.take(), parent: None, name: None });
            }
            Err(Cancelled) => send(&Response::error(id, xcmd_protocol::code::CANCELLED, "Cancelled")),
        }
    }
}

/// The last part of a relative path, for messages.
pub fn display_name(rel: &str) -> &str {
    rel.rsplit(['/', '\\']).next().unwrap_or(rel)
}

/// An I/O error as a short sentence fragment.
pub fn describe(e: &io::Error) -> String {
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
