//! Reading a side through its plugin: folders with `list` requests, files
//! directly on this computer (local plugins) or with `read` requests.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use xcmd_protocol::{op, Entry, Request, Response};

use super::Reader;
use crate::find::Slots;
use crate::host::PluginHost;
use crate::path;
use crate::view::source::{ByteSource, LocalFile, PluginFile};

/// How long a plugin may stay silent while listing a folder.
const LIST_TIMEOUT: Duration = Duration::from_secs(30);

pub struct PluginReader {
    host: Arc<PluginHost>,
    slots: Slots,
}

impl PluginReader {
    pub fn new(host: Arc<PluginHost>) -> PluginReader {
        PluginReader { slots: Slots::of(&host.info), host }
    }
}

impl Reader for PluginReader {
    fn list(&self, dir: &str, stop: &Arc<AtomicBool>) -> io::Result<Vec<Entry>> {
        let id = self.host.next_id();
        let mut replies = self.host.request(&Request::List { id, path: dir.to_owned(), base: None })?;
        let mut entries = Vec::new();
        let mut deadline = Instant::now() + LIST_TIMEOUT;
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Stopped")); // dropping `replies` cancels
            }
            replies.extend_deadline_for_form(&mut deadline, LIST_TIMEOUT);
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, format!("Reading “{dir}” timed out")));
            }
            match replies.recv_timeout(Duration::from_millis(100)) {
                Ok(Response::Items { items, .. }) => {
                    entries.extend(items);
                    deadline = Instant::now() + LIST_TIMEOUT;
                }
                Ok(Response::Done { .. }) => return Ok(entries),
                Ok(Response::Error { message, .. }) => return Err(io::Error::other(message)),
                // The normalized path, the terminal context, progress…
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(io::Error::other("The plugin stopped")),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn open(&self, file: &str, stop: &Arc<AtomicBool>) -> io::Result<Box<dyn ByteSource>> {
        if self.host.info.local {
            return Ok(Box::new(LocalFile::open(Path::new(file))?));
        }
        if !self.host.info.supports(op::READ) {
            return Err(io::Error::new(io::ErrorKind::Unsupported, format!("{} can't read files", self.host.info.name)));
        }
        Ok(Box::new(PluginFile::open(self.host.clone(), file.to_owned(), stop.clone())?))
    }

    fn size(&self, entry: &Entry) -> Option<u64> {
        self.slots.size(entry)
    }

    fn join(&self, dir: &str, name: &str) -> String {
        if dir.is_empty() && !self.host.info.local {
            format!("{}{name}", self.host.info.sep)
        } else {
            path::join(dir, name, &self.host.info.sep)
        }
    }
}
