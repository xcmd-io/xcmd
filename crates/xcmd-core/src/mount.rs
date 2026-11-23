//! Staging source-independent, immutable snapshots for mounted providers.

use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use tempfile::NamedTempFile;

use crate::view::source::{ByteSource, LocalFile};

/// Stages a local file, rejecting detected changes during the copy. On
/// Windows the source is opened without write or delete sharing; elsewhere
/// metadata checks detect changes on a best-effort basis.
pub fn local_snapshot(path: &Path, cancelled: &AtomicBool) -> io::Result<NamedTempFile> {
    let mut source = LocalFile::open_for_snapshot(path)?;
    let before = source.metadata()?;
    let staged = snapshot(&mut source, cancelled)?;
    let after = source.metadata()?;
    let at_path = std::fs::metadata(path)?;
    if !same_version(&before, &after)? || !same_version(&after, &at_path)? {
        return Err(io::Error::other(
            "Source file changed while the archive was being opened",
        ));
    }
    Ok(staged)
}

fn same_version(a: &std::fs::Metadata, b: &std::fs::Metadata) -> io::Result<bool> {
    if a.len() != b.len() || a.modified()? != b.modified()? {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if a.dev() != b.dev()
            || a.ino() != b.ino()
            || a.ctime() != b.ctime()
            || a.ctime_nsec() != b.ctime_nsec()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Copies a source to a private temporary file, with bounded memory.
///
/// The caller must supply a source pinned to one revision or otherwise ensure
/// it cannot change during the copy. A cancelled or failed copy is discarded.
pub fn snapshot(
    source: &mut (impl ByteSource + ?Sized),
    cancelled: &AtomicBool,
) -> io::Result<NamedTempFile> {
    let mut snapshot = NamedTempFile::new()?;
    let size = source.len();
    let mut offset = 0u64;
    let mut buffer = vec![0u8; 1024 * 1024];
    while offset < size {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Mount cancelled",
            ));
        }
        let wanted = (size - offset).min(buffer.len() as u64) as usize;
        let count = source.read_at(offset, &mut buffer[..wanted])?;
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Mount cancelled",
            ));
        }
        if count == 0 || count > wanted {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Source returned an incomplete snapshot",
            ));
        }
        snapshot.write_all(&buffer[..count])?;
        offset += count as u64;
    }
    if cancelled.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Mount cancelled",
        ));
    }
    snapshot.flush()?;
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::source::MemSource;

    #[test]
    fn stages_the_exact_source_and_cleans_up() {
        let bytes = vec![42; 1024 * 1024 + 17];
        let snapshot = snapshot(&mut MemSource(bytes.clone()), &AtomicBool::new(false)).unwrap();
        let path = snapshot.path().to_owned();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        drop(snapshot);
        assert!(!path.exists());
    }

    #[test]
    fn rejects_cancellation_and_short_sources() {
        let error = snapshot(&mut MemSource(vec![1]), &AtomicBool::new(true)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        struct Short;
        impl ByteSource for Short {
            fn len(&self) -> u64 {
                1
            }
            fn read_at(&mut self, _: u64, _: &mut [u8]) -> io::Result<usize> {
                Ok(0)
            }
        }
        let error = snapshot(&mut Short, &AtomicBool::new(false)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn cancellation_during_read_is_reported_as_cancelled() {
        use std::sync::Arc;
        struct Cancelling(Arc<AtomicBool>);
        impl ByteSource for Cancelling {
            fn len(&self) -> u64 {
                1
            }
            fn read_at(&mut self, _: u64, _: &mut [u8]) -> io::Result<usize> {
                self.0.store(true, Ordering::Release);
                Ok(0)
            }
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let error = snapshot(&mut Cancelling(cancelled.clone()), &cancelled).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }

    #[cfg(windows)]
    #[test]
    fn local_snapshot_handle_excludes_writers() {
        let file = NamedTempFile::new().unwrap().into_temp_path();
        let source = LocalFile::open_for_snapshot(&file).unwrap();
        assert!(std::fs::OpenOptions::new().write(true).open(&file).is_err());
        drop(source);
        assert!(std::fs::OpenOptions::new().write(true).open(&file).is_ok());
    }
}
