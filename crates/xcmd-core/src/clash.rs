//! Files that are at the destination already, for copies xcmd makes itself
//! (between plugins, and Extract): what is there, the question about it
//! (the protocol's `ask` of kind `exists`, as plugins send for their own
//! copies), and the write that follows from the answer.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use xcmd_protocol::{ask, Choice, ItemInfo, Response};

use crate::cross_transfer::list;
use crate::find::Slots;
use crate::host::PluginHost;
use crate::path;
use crate::transfer::{unix_seconds, write_local, write_reporting, Upload};
use crate::view::source::{ByteSource, PluginFile};

/// The user's answer to a question: its number, the choice, and whether it
/// is for the rest too (as the protocol's `answer`).
pub type Answer = (u64, String, bool);

/// How writing one file went (with its size).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Placed {
    New(u64),
    /// It replaced the one there.
    Replaced(u64),
    /// The one there stays.
    Skipped,
}

/// How far one item is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    /// A question follows.
    Asking,
    /// This many bytes were given to the plugin, which uploads them after.
    Preparing(u64),
    /// This many bytes are at the destination.
    Written(u64),
}

/// The clashes of one operation: what its destination has, and the answers
/// given so far.
pub struct Clashes<'a> {
    /// The operation's request.
    id: u64,
    answers: &'a Receiver<Answer>,
    cancelled: &'a Arc<AtomicBool>,
    send: &'a dyn Fn(Response),
    /// The number of the last question.
    q: u64,
    /// The answer given for the rest.
    always: Option<String>,
    /// What folders of a plugin hold: each is listed once, when the first
    /// item goes into it.
    listed: HashMap<String, HashMap<String, ItemInfo>>,
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "Stopped")
}

impl<'a> Clashes<'a> {
    pub fn new(id: u64, answers: &'a Receiver<Answer>, cancelled: &'a Arc<AtomicBool>, send: &'a dyn Fn(Response)) -> Self {
        Clashes { id, answers, cancelled, send, q: 0, always: None, listed: HashMap::new() }
    }

    /// The item at `path` of `host`, if one is known to be there. (One that
    /// isn't found here, such as one made meanwhile, is noticed when
    /// writing.)
    pub fn at(&mut self, host: &Arc<PluginHost>, path: &str) -> Option<ItemInfo> {
        if host.info.local {
            let metadata = std::fs::symlink_metadata(path).ok()?;
            let is_dir = metadata.is_dir();
            return Some(ItemInfo {
                is_dir,
                size: (!is_dir).then_some(metadata.len()),
                modified: metadata.modified().ok().and_then(unix_seconds),
            });
        }
        let sep = &host.info.sep;
        let name = path::file_name(path, sep);
        let folder = path.strip_suffix(name.as_str()).unwrap_or(path);
        if !self.listed.contains_key(folder) {
            let slots = Slots::of(&host.info);
            let dir = Some(folder.trim_end_matches(sep.as_str())).filter(|dir| !dir.is_empty()).unwrap_or(folder);
            let items = list(host, dir, self.cancelled).unwrap_or_default();
            let items = items.into_iter().map(|e| {
                let is_dir = e.is_dir();
                let info = ItemInfo { is_dir, size: if is_dir { None } else { slots.size(&e) }, modified: slots.modified(&e) };
                (e.name, info)
            });
            self.listed.insert(folder.to_owned(), items.collect());
        }
        self.listed[folder].get(&name).copied()
    }

    /// Folder `path` of `host` was just made, so nothing is in it.
    pub fn made(&mut self, host: &PluginHost, path: &str) {
        if !host.info.local {
            self.listed.insert(path::join(path, "", &host.info.sep), HashMap::new());
        }
    }

    /// Whether `name` (`src`) replaces what is there (`dst`; None if
    /// nothing is known about it); else it is left out. A file and a folder
    /// never replace each other, whatever was answered for the rest.
    pub fn replaces(&mut self, name: &str, src: ItemInfo, dst: Option<ItemInfo>) -> io::Result<bool> {
        let kinds_differ = src.is_dir || dst.is_some_and(|dst| dst.is_dir);
        let choice = match &self.always {
            Some(choice) => choice.clone(),
            None => self.ask(name, kinds_differ, src, dst)?,
        };
        Ok(match choice.as_str() {
            _ if kinds_differ => false,
            "overwrite" => true,
            "overwrite_older" => matches!((dst.and_then(|dst| dst.modified), src.modified), (Some(dst), Some(src)) if dst < src),
            _ => false,
        })
    }

    fn ask(&mut self, name: &str, kinds_differ: bool, src: ItemInfo, dst: Option<ItemInfo>) -> io::Result<String> {
        self.q += 1;
        let skip = Choice::new("skip", "Skip");
        let (message, choices) = if kinds_differ {
            let what = if src.is_dir { "file" } else { "folder" };
            (format!("The destination has a {what} named “{name}”, so it can't be replaced."), vec![skip])
        } else {
            let choices = vec![Choice::new("overwrite", "Overwrite"), Choice::new("overwrite_older", "Overwrite if older"), skip];
            (format!("“{name}” already exists in the destination."), choices)
        };
        (self.send)(Response::Ask {
            id: self.id,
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
            if self.cancelled.load(Ordering::Acquire) {
                return Err(stopped());
            }
            match self.answers.recv_timeout(Duration::from_millis(50)) {
                Ok((q, choice, all)) if q == self.q => {
                    if all {
                        self.always = Some(choice.clone());
                    }
                    return Ok(choice);
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(stopped()),
            }
        }
    }

    /// Writes the file `open` gives (`src`) to `path` of `host`, asking
    /// first if one is there. `tell` hears how far it is. Files left out
    /// aren't opened.
    pub fn place(
        &mut self,
        host: &Arc<PluginHost>,
        path: &str,
        src: ItemInfo,
        open: &mut dyn FnMut() -> io::Result<Box<dyn ByteSource>>,
        tell: &dyn Fn(Step),
    ) -> io::Result<Placed> {
        let name = path::file_name(path, &host.info.sep);
        let mut found = self.at(host, path);
        let mut in_the_way = found.is_some();
        loop {
            if in_the_way {
                tell(Step::Asking);
                if !self.replaces(&name, src, found)? {
                    return Ok(Placed::Skipped);
                }
            }
            let mut source = open()?;
            match write_file(host, path, source.as_mut(), src.modified, in_the_way, self.cancelled, tell) {
                Ok(()) if in_the_way => return Ok(Placed::Replaced(source.len())),
                Ok(()) => return Ok(Placed::New(source.len())),
                // Made meanwhile, or not seen in the listing.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists && !in_the_way => {
                    in_the_way = true;
                    found = self.at(host, path);
                }
                Err(error) => return Err(error),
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
    tell: &dyn Fn(Step),
) -> io::Result<()> {
    if host.info.local {
        return write_local(Path::new(path), source, modified, replace, cancelled, &|bytes| tell(Step::Written(bytes)));
    }
    let tell = |step| {
        tell(match step {
            Upload::Staged(bytes) => Step::Preparing(bytes),
            Upload::Sent(bytes) => Step::Written(bytes),
        })
    };
    // Replaced only as it is now (a conditional write).
    let revision = match replace {
        true => {
            let there = PluginFile::open(host.clone(), path.to_owned(), cancelled.clone())
                .map_err(|error| io::Error::new(error.kind(), format!("{path} can't be replaced: {error}")))?;
            Some(there.revision().to_owned())
        }
        false => None,
    };
    write_reporting(host, path, revision.as_deref(), modified, source, cancelled, &tell)
}
