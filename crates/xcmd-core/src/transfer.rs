//! Bounded, conditional writes to plugins.

use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use xcmd_protocol::{code, op, Request, Response, MAX_WRITE_BYTES};

use crate::host::{PluginHost, Replies};
use crate::view::source::ByteSource;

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
    };
    let mut commit_started = false;
    write_staged(host, begin, &mut [source], cancelled, &mut commit_started)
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
    write_staged(host, begin, &mut [expected, replacement], cancelled, &mut commit_started)
        .map_err(|error| WriteFailure { error, may_have_changed: commit_started })
}

fn write_staged(
    host: &Arc<PluginHost>,
    begin: Request,
    sources: &mut [&mut dyn ByteSource],
    cancelled: &AtomicBool,
    commit_started: &mut bool,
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
            ready(host, &mut replies, id, offset, cancelled)?;
        }
    }
    if cancelled.load(Ordering::Acquire) {
        return Err(abort(host, &mut replies, id, io::Error::new(io::ErrorKind::Interrupted, "Transfer cancelled")));
    }
    *commit_started = true;
    host.send(&Request::WriteCommit { id }).map_err(|error| io::Error::other(format!("Could not send write commit; its outcome is uncertain: {error}")))?;
    let mut deadline = Instant::now() + Duration::from_secs(30 * 60);
    let mut cancel_sent = false;
    loop {
        if cancelled.load(Ordering::Acquire) && !cancel_sent {
            host.cancel(id);
            cancel_sent = true;
        }
        replies.extend_deadline_for_form(&mut deadline, Duration::from_secs(30 * 60));
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "Write commit timed out; its outcome is uncertain"));
        }
        match replies.recv_timeout(Duration::from_millis(100)) {
            Ok(Response::Done { .. }) => return Ok(()),
            Ok(Response::Error { code, message, .. }) => return Err(plugin_error(code, message)),
            Ok(_) => return Err(io::Error::other("Unexpected commit response; its outcome is uncertain")),
            Err(RecvTimeoutError::Disconnected) => return Err(io::Error::other("Plugin stopped during commit; its outcome is uncertain")),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Creates a local file without replacing an existing destination.
pub fn create_local(
    path: &Path,
    source: &mut dyn ByteSource,
    cancelled: &AtomicBool,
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
    }
    if cancelled.load(Ordering::Acquire) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Transfer cancelled"));
    }
    staged.flush()?;
    staged.persist_noclobber(path).map_err(|error| error.error)?;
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
        create_local(&path, &mut MemSource(Vec::new()), &cancelled).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        let error = create_local(&path, &mut MemSource(b"new".to_vec()), &cancelled).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        cancelled.store(true, Ordering::Release);
        let error = create_local(&dir.path().join("cancelled"), &mut MemSource(b"new".to_vec()), &cancelled).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
