//! Long operations on the same drives run one after another, in the order
//! they were requested; operations on different drives run side by side.
//! (Two copies to one disk at once are slower than one after the other,
//! as the disk keeps seeking between them.)
//!
//! An operation names the drives it touches when it starts and waits until
//! no earlier operation still in the queue uses any of them. While waiting
//! it reports `progress` with `waiting` set, and a cancel ends the wait.
//! An operation leaves the queue when its [`Slot`] is dropped, which it does
//! only after sending its final answer, so answers come in the same order.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use crate::job::{Cancelled, Job};

struct Entry {
    id: u64,
    drives: Vec<String>,
}

static QUEUE: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
static CHANGED: Condvar = Condvar::new();

/// A place in the queue; leaving it lets the next operations start.
pub struct Slot {
    id: u64,
}

impl Drop for Slot {
    fn drop(&mut self) {
        leave(self.id);
    }
}

fn leave(id: u64) {
    let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    q.retain(|e| e.id != id);
    CHANGED.notify_all();
}

/// Joins the queue for the drives of `paths` and waits for the turn of
/// `job`. Err if the job is cancelled while waiting.
pub fn enter(job: &mut Job<'_>, paths: &[&Path]) -> Result<Slot, Cancelled> {
    let mut drives: Vec<(String, String)> = paths.iter().map(|p| drive_of(p)).collect();
    drives.sort();
    drives.dedup_by(|a, b| a.0 == b.0);
    let keys: Vec<String> = drives.iter().map(|(k, _)| k.clone()).collect();
    let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    q.push(Entry { id: job.id, drives: keys.clone() });
    let mut told = false;
    loop {
        let me = q.iter().position(|e| e.id == job.id).expect("in the queue");
        let busy: Vec<&String> = q[..me].iter().flat_map(|e| &e.drives).filter(|d| keys.contains(d)).collect();
        if busy.is_empty() {
            drop(q);
            if told {
                job.waiting = None;
                job.progress(true);
            }
            return Ok(Slot { id: job.id });
        }
        if !told {
            told = true;
            let labels: Vec<&str> =
                drives.iter().filter(|(k, _)| busy.contains(&k)).map(|(_, label)| label.as_str()).collect();
            job.waiting = Some(labels.join(", "));
            drop(q);
            job.progress(true);
            q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        }
        if job.check_cancel().is_err() {
            q.retain(|e| e.id != job.id);
            CHANGED.notify_all();
            return Err(Cancelled);
        }
        q = CHANGED.wait_timeout(q, Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// The nearest existing folder at or above `path`.
fn existing(path: &Path) -> PathBuf {
    let mut p = path.to_path_buf();
    while fs::symlink_metadata(&p).is_err() {
        if !p.pop() {
            break;
        }
    }
    p
}

/// (key, label) of the drive `path` is on: the file system (device) on
/// Unix, the drive letter or network share on Windows.
#[cfg(unix)]
fn drive_of(path: &Path) -> (String, String) {
    use std::os::unix::fs::MetadataExt;
    let p = existing(path);
    let Ok(dev) = fs::metadata(&p).map(|m| m.dev()) else {
        return (format!("path:{}", p.display()), p.display().to_string());
    };
    // Named after its mount point: the topmost folder on the same device.
    let mut top = fs::canonicalize(&p).unwrap_or(p);
    while let Some(up) = top.parent() {
        if fs::metadata(up).map(|m| m.dev()).ok() != Some(dev) {
            break;
        }
        top = up.to_path_buf();
    }
    (format!("dev:{dev}"), top.display().to_string())
}

#[cfg(windows)]
fn drive_of(path: &Path) -> (String, String) {
    use std::path::{Component, Prefix};
    let p = existing(path);
    let full = fs::canonicalize(&p).unwrap_or(p);
    let label = match full.components().next() {
        Some(Component::Prefix(pre)) => match pre.kind() {
            Prefix::VerbatimDisk(d) | Prefix::Disk(d) => format!("{}:\\", d as char),
            Prefix::VerbatimUNC(server, share) | Prefix::UNC(server, share) => {
                format!("\\\\{}\\{}", server.to_string_lossy(), share.to_string_lossy())
            }
            _ => pre.as_os_str().to_string_lossy().into_owned(),
        },
        _ => full.display().to_string(),
    };
    (label.to_lowercase(), label)
}

// Its tests are Unix-only (drive names differ on Windows).
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn names_drives() {
        let (key, label) = drive_of(Path::new("/tmp/does/not/exist"));
        assert!(key.starts_with("dev:"));
        assert!(label.starts_with('/'));
        assert_eq!(drive_of(Path::new("/tmp")).0, drive_of(Path::new("/tmp/x/y")).0);
    }
}
