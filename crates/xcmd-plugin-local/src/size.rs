//! `size`: adds up what is in folders, for the Size column. Links and
//! junctions are counted as items but never followed, as when deleting.
//! While a big folder is being added up, its total so far is sent a few
//! times a second.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use xcmd_protocol::{code, Response};

use crate::send;

/// How often the total so far is sent.
const EVERY: Duration = Duration::from_millis(100);

#[derive(Default)]
struct Totals {
    bytes: u64,
    files: u64,
    folders: u64,
}

pub fn run(id: u64, dir: &str, names: &[String], cancel: &AtomicBool) {
    let dir = Path::new(dir);
    for name in names {
        let Some(totals) = add_up(id, name, &dir.join(name), cancel) else {
            send(&Response::error(id, code::CANCELLED, "Cancelled"));
            return;
        };
        send(&size(id, name, &totals, true));
    }
    send(&Response::Done { id, path: None, parent: None, name: None });
}

fn size(id: u64, name: &str, t: &Totals, complete: bool) -> Response {
    Response::Size { id, name: name.to_owned(), bytes: t.bytes, files: t.files, folders: t.folders, complete }
}

/// What is in `folder`, or None if cancelled. Folders that can't be read
/// add nothing.
fn add_up(id: u64, name: &str, folder: &Path, cancel: &AtomicBool) -> Option<Totals> {
    let mut t = Totals::default();
    let mut todo: Vec<PathBuf> = vec![folder.to_owned()];
    let mut sent = Instant::now();
    while let Some(dir) = todo.pop() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let Ok(kind) = e.file_type() else { continue };
            if kind.is_dir() {
                t.folders += 1;
                todo.push(e.path());
            } else {
                t.files += 1;
                // A link is an item of its own; what it points to is not here.
                if !kind.is_symlink() {
                    t.bytes += e.metadata().map_or(0, |m| m.len());
                }
            }
        }
        if sent.elapsed() >= EVERY {
            send(&size(id, name, &t, false));
            sent = Instant::now();
        }
    }
    Some(t)
}
