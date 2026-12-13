//! Files xcmd makes to show things it has no file for: a cell's value, a
//! stream decompressed. They are in a folder of the process's, removed
//! when the app holding the [`Scratch`] ends.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

fn root() -> PathBuf {
    std::env::temp_dir().join(format!("xcmd-scratch-{}", std::process::id()))
}

/// Removes the scratch files when dropped (the app holds one).
#[derive(Default)]
pub struct Scratch;

impl Drop for Scratch {
    fn drop(&mut self) {
        // (Tests run many apps in one process at once: one ending would
        // take the others' files.)
        if cfg!(not(test)) {
            let _ = std::fs::remove_dir_all(root());
        }
    }
}

/// A new file's path, not yet made (`what`: its kind, in its name).
pub fn path(what: &str) -> io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let root = root();
    std::fs::create_dir_all(&root)?;
    Ok(root.join(format!("{what}-{}", NEXT.fetch_add(1, Ordering::Relaxed))))
}

/// A new file holding `bytes`.
pub fn write(what: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    let path = path(what)?;
    std::fs::write(&path, bytes)?;
    Ok(path)
}

/// Removes a file made here (still open on some systems: then it goes
/// with the folder).
pub fn remove(path: &std::path::Path) {
    if path.starts_with(root()) {
        let _ = std::fs::remove_file(path);
    }
}
