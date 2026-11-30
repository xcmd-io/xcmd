//! `size`: adds up what is in folders, for the Size column. Links and
//! junctions are counted as items but never followed, as when deleting.
//! While a big folder is being added up, its total so far is sent a few
//! times a second. Asked for them (`"subfolders":true`), the totals of
//! subfolders are sent too (`subsize`), each once it is whole: deepest
//! first, as the walk leaves them.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use xcmd_protocol::{code, Response, SubSizes};

use crate::send;

/// How often the total so far is sent.
const EVERY: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Default)]
struct Totals {
    bytes: u64,
    files: u64,
    folders: u64,
}

impl std::ops::AddAssign for Totals {
    fn add_assign(&mut self, o: Totals) {
        self.bytes += o.bytes;
        self.files += o.files;
        self.folders += o.folders;
    }
}

pub fn run(id: u64, dir: &str, names: &[String], subfolders: Option<SubSizes>, cancel: &AtomicBool) {
    let dir = Path::new(dir);
    let mut reported = 0;
    for name in names {
        let mut walk = Walk { id, name, cancel, sent: Instant::now(), so_far: Totals::default(), subfolders, reported };
        let Some((totals, whole)) = walk.folder(&dir.join(name), 0) else {
            send(&Response::error(id, code::CANCELLED, "Cancelled"));
            return;
        };
        reported = walk.reported;
        send(&size(id, name, &totals, true, !whole));
    }
    send(&Response::Done { id, path: None, parent: None, name: None });
}

fn size(id: u64, name: &str, t: &Totals, complete: bool, partial: bool) -> Response {
    Response::Size { id, name: name.to_owned(), bytes: t.bytes, files: t.files, folders: t.folders, complete, partial }
}

struct Walk<'a> {
    id: u64,
    name: &'a str,
    cancel: &'a AtomicBool,
    sent: Instant,
    /// The asked folder's total so far (for the progress messages).
    so_far: Totals,
    subfolders: Option<SubSizes>,
    /// Subfolder totals sent so far in this request.
    reported: u64,
}

impl Walk<'_> {
    /// What is in `folder` (`depth` levels below the asked one), and
    /// whether all of it could be read; None if cancelled. Folders that
    /// can't be read add nothing.
    fn folder(&mut self, folder: &Path, depth: u32) -> Option<(Totals, bool)> {
        if self.cancel.load(Ordering::Relaxed) {
            return None;
        }
        let mut t = Totals::default();
        let mut whole = true;
        let mut below = Vec::new();
        match fs::read_dir(folder) {
            Ok(entries) => {
                for e in entries {
                    let Ok(e) = e else {
                        whole = false;
                        continue;
                    };
                    let Ok(kind) = e.file_type() else {
                        whole = false;
                        continue;
                    };
                    if kind.is_dir() {
                        t.folders += 1;
                        below.push(e.path());
                    } else {
                        t.files += 1;
                        // A link is an item of its own; what it points to is not here.
                        if !kind.is_symlink() {
                            match e.metadata() {
                                Ok(m) => t.bytes += m.len(),
                                Err(_) => whole = false,
                            }
                        }
                    }
                }
            }
            Err(_) => whole = false,
        }
        self.so_far += t;
        if self.sent.elapsed() >= EVERY {
            send(&size(self.id, self.name, &self.so_far, false, false));
            self.sent = Instant::now();
        }
        for sub in below {
            let (st, sw) = self.folder(&sub, depth + 1)?;
            t += st;
            whole &= sw;
        }
        // Left: its total is whole now (unless part of it couldn't be read).
        if let Some(limits) = self.subfolders {
            if whole && self.reported < limits.max_reported && limits.wants(depth, t.bytes) {
                self.reported += 1;
                let path = folder.to_string_lossy().into_owned();
                send(&Response::SubSize { id: self.id, path, bytes: t.bytes, files: t.files, folders: t.folders });
            }
        }
        Some((t, whole))
    }
}
