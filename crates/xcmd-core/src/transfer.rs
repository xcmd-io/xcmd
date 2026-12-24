//! Bounded, conditional writes to plugins.

use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use xcmd_protocol::{code, op, Request, Response, MAX_WRITE_BYTES};

use crate::host::{PluginHost, Replies};
use crate::view::source::ByteSource;

/// How long a commit may take without a word from the plugin.
const COMMIT_TIMEOUT: Duration = Duration::from_secs(30 * 60);

fn plugin_error(code: Option<String>, message: String) -> io::Error {
    let kind = match code.as_deref() {
        Some(code::CANCELLED) => io::ErrorKind::Interrupted,
        Some(code::NOT_FOUND) => io::ErrorKind::NotFound,
        Some(code::ACCESS_DENIED) => io::ErrorKind::PermissionDenied,
        Some(code::EXISTS) => io::ErrorKind::AlreadyExists,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, message)
}

fn abort(host: &Arc<PluginHost>, replies: &mut Replies, id: u64, cause: io::Error) -> io::Error {
    if let Err(error) = host.send(&Request::WriteAbort { id }) {
        return io::Error::other(format!("{cause}; could not abort staged write: {error}"));
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        match replies.recv_timeout(Duration::from_millis(100)) {
            Ok(Response::Done { .. } | Response::Error { .. }) => return cause,
            Ok(Response::WriteReady { .. }) => {}
            Ok(_) => return io::Error::other(format!("{cause}; unexpected abort response")),
            Err(RecvTimeoutError::Disconnected) => return cause,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    io::Error::other(format!("{cause}; staged write cleanup was not confirmed"))
}

fn ready(
    host: &Arc<PluginHost>,
    replies: &mut Replies,
    id: u64,
    expected: u64,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    let mut deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(abort(host, replies, id, io::Error::new(io::ErrorKind::Interrupted, "Transfer cancelled")));
        }
        replies.extend_deadline_for_form(&mut deadline, Duration::from_secs(30));
        if Instant::now() >= deadline {
            return Err(abort(host, replies, id, io::Error::new(io::ErrorKind::TimedOut, "Plugin write timed out")));
        }
        match replies.recv_timeout(Duration::from_millis(100)) {
            Ok(Response::WriteReady { offset, .. }) if offset == expected => return Ok(()),
            Ok(Response::Error { code, message, .. }) => return Err(plugin_error(code, message)),
            Ok(_) => return Err(abort(host, replies, id, io::Error::other("Unexpected plugin write response"))),
            Err(RecvTimeoutError::Disconnected) => return Err(io::Error::other("Plugin stopped during write")),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Writes a source in bounded chunks. `revision` requires an exact existing
/// destination revision; `None` creates only if the destination is absent.
///
/// Once commit is sent, cancellation is best effort. A timeout or lost plugin
/// connection at that point is reported as an uncertain outcome.
pub fn write(
    host: &Arc<PluginHost>,
    path: &str,
    revision: Option<&str>,
    source: &mut dyn ByteSource,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    write_with_mtime(host, path, revision, None, source, cancelled)
}

/// Like [`write`], also giving the file modification time `mtime` (Unix
/// seconds). Only plugins offering [`op::MTIME`] are sent it; the others
/// keep their own time.
pub fn write_with_mtime(
    host: &Arc<PluginHost>,
    path: &str,
    revision: Option<&str>,
    mtime: Option<i64>,
    source: &mut dyn ByteSource,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    write_reporting(host, path, revision, mtime, source, cancelled, &|_| {})
}

/// How far a write to a plugin is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Upload {
    /// The plugin has this many bytes, and hasn't begun to send them on.
    Staged(u64),
    /// It has sent on this many: 0 once it has them all, then as many as it
    /// reports.
    Sent(u64),
}

/// Like [`write_with_mtime`], telling how far it is.
pub fn write_reporting(
    host: &Arc<PluginHost>,
    path: &str,
    revision: Option<&str>,
    mtime: Option<i64>,
    source: &mut dyn ByteSource,
    cancelled: &AtomicBool,
    tell: &dyn Fn(Upload),
) -> io::Result<()> {
    if !host.info.supports(op::WRITE) {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "Destination plugin cannot write files"));
    }
    if cancelled.load(Ordering::Acquire) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Transfer cancelled"));
    }
    let id = host.next_id();
    let begin = Request::WriteBegin {
        id,
        path: path.to_owned(),
        size: source.len(),
        revision: revision.map(str::to_owned),
        mtime: mtime.filter(|_| host.info.supports(op::MTIME)),
    };
    let mut commit_started = false;
    write_staged(host, begin, &mut [source], cancelled, &mut commit_started, tell)
}

#[derive(Debug)]
pub struct WriteFailure {
    pub error: io::Error,
    pub may_have_changed: bool,
}

/// Replaces a file only if its current bytes equal the supplied snapshot.
pub fn write_compared(
    host: &Arc<PluginHost>,
    path: &str,
    expected: &mut dyn ByteSource,
    replacement: &mut dyn ByteSource,
    cancelled: &AtomicBool,
) -> Result<(), WriteFailure> {
    let before = |error| WriteFailure { error, may_have_changed: false };
    if !host.info.supports(op::WRITE_COMPARE) {
        return Err(before(io::Error::new(io::ErrorKind::Unsupported, "Destination plugin cannot compare and replace files")));
    }
    expected.len().checked_add(replacement.len())
        .filter(|total| *total <= i64::MAX as u64)
        .ok_or_else(|| before(io::Error::new(io::ErrorKind::InvalidInput, "Write is too large")))?;
    let begin = Request::WriteCompareBegin {
        id: host.next_id(), path: path.to_owned(), expected_size: expected.len(), size: replacement.len(),
    };
    let mut commit_started = false;
    write_staged(host, begin, &mut [expected, replacement], cancelled, &mut commit_started, &|_| {})
        .map_err(|error| WriteFailure { error, may_have_changed: commit_started })
}

fn write_staged(
    host: &Arc<PluginHost>,
    begin: Request,
    sources: &mut [&mut dyn ByteSource],
    cancelled: &AtomicBool,
    commit_started: &mut bool,
    tell: &dyn Fn(Upload),
) -> io::Result<()> {
    if cancelled.load(Ordering::Acquire) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Transfer cancelled"));
    }
    let id = begin.id();
    let mut replies = match host.request(&begin) {
        Ok(replies) => replies,
        Err(error) => {
            let cleanup = host.send(&Request::WriteAbort { id });
            return Err(io::Error::other(match cleanup {
                Ok(()) => format!("Could not start write: {error}; staging cleanup was not confirmed"),
                Err(abort_error) => format!("Could not start write: {error}; could not abort staged write: {abort_error}"),
            }));
        }
    };
    ready(host, &mut replies, id, 0, cancelled)?;
    let mut offset = 0;
    let mut buffer = vec![0; MAX_WRITE_BYTES as usize];
    for source in sources {
        let mut source_offset = 0;
        while source_offset < source.len() {
            if cancelled.load(Ordering::Acquire) {
                return Err(abort(host, &mut replies, id, io::Error::new(io::ErrorKind::Interrupted, "Transfer cancelled")));
            }
            let wanted = (source.len() - source_offset).min(MAX_WRITE_BYTES) as usize;
            let count = match source.read_at(source_offset, &mut buffer[..wanted]) {
                Ok(count) if count > 0 && count <= wanted => count,
                Ok(_) => return Err(abort(host, &mut replies, id, io::Error::new(io::ErrorKind::UnexpectedEof, "Source returned an incomplete transfer"))),
                Err(error) => return Err(abort(host, &mut replies, id, error)),
            };
            if let Err(error) = host.send(&Request::WriteChunk { id, offset, data: STANDARD.encode(&buffer[..count]) }) {
                return Err(abort(host, &mut replies, id, error));
            }
            offset += count as u64;
            source_offset += count as u64;
            tell(Upload::Staged(offset));
            ready(host, &mut replies, id, offset, cancelled)?;
        }
    }
    if cancelled.load(Ordering::Acquire) {
        return Err(abort(host, &mut replies, id, io::Error::new(io::ErrorKind::Interrupted, "Transfer cancelled")));
    }
    *commit_started = true;
    tell(Upload::Sent(0));
    host.send(&Request::WriteCommit { id, progress: true }).map_err(|error| io::Error::other(format!("Could not send write commit; its outcome is uncertain: {error}")))?;
    let mut deadline = Instant::now() + COMMIT_TIMEOUT;
    let mut cancel_sent = false;
    loop {
        if cancelled.load(Ordering::Acquire) && !cancel_sent {
            host.cancel(id);
            cancel_sent = true;
        }
        replies.extend_deadline_for_form(&mut deadline, COMMIT_TIMEOUT);
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "Write commit timed out; its outcome is uncertain"));
        }
        match replies.recv_timeout(Duration::from_millis(100)) {
            Ok(Response::Done { .. }) => return Ok(()),
            // Still uploading, however long it takes.
            Ok(Response::Progress { bytes, .. }) => {
                deadline = Instant::now() + COMMIT_TIMEOUT;
                tell(Upload::Sent(bytes));
            }
            Ok(Response::Error { code, message, .. }) => return Err(plugin_error(code, message)),
            Ok(_) => return Err(io::Error::other("Unexpected commit response; its outcome is uncertain")),
            Err(RecvTimeoutError::Disconnected) => return Err(io::Error::other("Plugin stopped during commit; its outcome is uncertain")),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Sets the modification time (Unix seconds) of plugin item `path`, if the
/// plugin offers [`op::MTIME`]; otherwise does nothing.
pub fn set_plugin_mtime(
    host: &Arc<PluginHost>,
    path: &str,
    mtime: i64,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    if !host.info.supports(op::MTIME) {
        return Ok(());
    }
    let id = host.next_id();
    let mut replies = host.request(&Request::SetMtime { id, path: path.to_owned(), mtime })?;
    let mut deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Transfer cancelled"));
        }
        replies.extend_deadline_for_form(&mut deadline, Duration::from_secs(30));
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "Setting a modification time timed out"));
        }
        match replies.recv_timeout(Duration::from_millis(100)) {
            Ok(Response::Done { .. }) => return Ok(()),
            Ok(Response::Error { code, message, .. }) => return Err(plugin_error(code, message)),
            Ok(_) => return Err(io::Error::other("Unexpected set-time response")),
            Err(RecvTimeoutError::Disconnected) => return Err(io::Error::other("Plugin stopped while setting a time")),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Unix seconds of `time` (rounded down).
pub fn unix_seconds(time: SystemTime) -> Option<i64> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_secs()).ok(),
        Err(before) => {
            let before = before.duration();
            let seconds = before.as_secs() + u64::from(before.subsec_nanos() > 0);
            i64::try_from(seconds).ok().map(|seconds| -seconds)
        }
    }
}

/// The time `seconds` after (or before, if negative) the Unix epoch.
pub fn from_unix_seconds(seconds: i64) -> Option<SystemTime> {
    let offset = Duration::from_secs(seconds.unsigned_abs());
    if seconds >= 0 { UNIX_EPOCH.checked_add(offset) } else { UNIX_EPOCH.checked_sub(offset) }
}

/// Sets the modification time (Unix seconds) of a local file or folder.
pub fn set_local_mtime(path: &Path, mtime: i64) -> io::Result<()> {
    let time = from_unix_seconds(mtime)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Modification time out of range"))?;
    // Folders can only be opened read-only on Unix (where that is enough to
    // set times as their owner); Windows needs the right to write attributes.
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        std::fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?
    };
    #[cfg(not(windows))]
    let file = std::fs::File::open(path)?;
    file.set_modified(time)
}

/// Creates a local file without replacing an existing destination, with
/// modification time `mtime` (Unix seconds) if given and representable.
pub fn create_local(
    path: &Path,
    source: &mut dyn ByteSource,
    mtime: Option<i64>,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    write_local(path, source, mtime, false, cancelled, &|_| {})
}

/// Like [`create_local`], but a file already at `path` is replaced (at
/// once, when the new one is complete; until then it is left as it is).
pub fn replace_local(
    path: &Path,
    source: &mut dyn ByteSource,
    mtime: Option<i64>,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    write_local(path, source, mtime, true, cancelled, &|_| {})
}

/// [`replace_local`] with `replace`, else [`create_local`]; tells how many
/// bytes are written.
pub fn write_local(
    path: &Path,
    source: &mut dyn ByteSource,
    mtime: Option<i64>,
    replace: bool,
    cancelled: &AtomicBool,
    written: &dyn Fn(u64),
) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Destination has no parent"))?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    let mut offset = 0;
    let mut buffer = vec![0; MAX_WRITE_BYTES as usize];
    while offset < source.len() {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Transfer cancelled"));
        }
        let wanted = (source.len() - offset).min(buffer.len() as u64) as usize;
        let count = source.read_at(offset, &mut buffer[..wanted])?;
        if count == 0 || count > wanted {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Source returned an incomplete transfer"));
        }
        staged.write_all(&buffer[..count])?;
        offset += count as u64;
        written(offset);
    }
    if cancelled.load(Ordering::Acquire) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Transfer cancelled"));
    }
    staged.flush()?;
    if let Some(time) = mtime.and_then(from_unix_seconds) {
        // Best effort: the bytes matter more than their date.
        let _ = staged.as_file().set_modified(time);
    }
    if replace {
        staged.persist(path).map_err(|error| error.error)?;
    } else {
        staged.persist_noclobber(path).map_err(|error| error.error)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::source::MemSource;

    #[test]
    fn local_creation_never_replaces_existing_files_and_cleans_up_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let cancelled = AtomicBool::new(false);
        create_local(&path, &mut MemSource(Vec::new()), None, &cancelled).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        let error = create_local(&path, &mut MemSource(b"new".to_vec()), None, &cancelled).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        cancelled.store(true, Ordering::Release);
        let error = create_local(&dir.path().join("cancelled"), &mut MemSource(b"new".to_vec()), None, &cancelled).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn local_creation_and_folders_keep_given_modification_times() {
        let dir = tempfile::tempdir().unwrap();
        let cancelled = AtomicBool::new(false);
        let modified = |path: &Path| unix_seconds(std::fs::metadata(path).unwrap().modified().unwrap());
        let file = dir.path().join("file");
        create_local(&file, &mut MemSource(b"x".to_vec()), Some(1_600_000_000), &cancelled).unwrap();
        assert_eq!(modified(&file), Some(1_600_000_000));
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        set_local_mtime(&folder, 1_500_000_000).unwrap();
        assert_eq!(modified(&folder), Some(1_500_000_000));
        set_local_mtime(&file, 1_400_000_000).unwrap();
        assert_eq!(modified(&file), Some(1_400_000_000));
    }

    #[test]
    fn unix_seconds_round_down_and_back() {
        for seconds in [0, 1, 1_700_000_000, -1, -86_400] {
            assert_eq!(unix_seconds(from_unix_seconds(seconds).unwrap()), Some(seconds));
        }
        assert_eq!(unix_seconds(UNIX_EPOCH + Duration::from_millis(1500)), Some(1));
        assert_eq!(unix_seconds(UNIX_EPOCH - Duration::from_millis(1500)), Some(-2));
    }
}
