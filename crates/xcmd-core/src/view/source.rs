//! Reading a file's bytes at any offset, without reading what is before.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::host::PluginHost;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use xcmd_protocol::{code, Request, Response, MAX_READ_BYTES};

const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Where a viewer's bytes come from. Used from the viewer's background
/// thread only.
pub trait ByteSource: Send {
    /// The size when it was opened.
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Reads at `offset` until `buf` is full or the end is reached; returns
    /// how many bytes were read.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
}

/// Adapts a version-pinned positional source to consumers that require seeking.
pub struct SeekableSource<S> {
    source: S,
    position: u64,
}

impl<S: ByteSource> SeekableSource<S> {
    pub fn new(source: S) -> Self {
        Self { source, position: 0 }
    }
}

impl<S: ByteSource> Read for SeekableSource<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.source.read_at(self.position, buf)?;
        self.position = self.position.checked_add(count as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Read position overflow"))?;
        Ok(count)
    }
}

impl<S: ByteSource> Seek for SeekableSource<S> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.source.len().checked_add_signed(offset),
        }.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid seek position"))?;
        self.position = position;
        Ok(position)
    }
}

/// A file in this computer's file system, read with positional reads.
///
/// Not memory-mapped: on Windows a mapped file can't be deleted or renamed,
/// and on Unix a mapped file that shrinks crashes the process. On Windows
/// it is opened sharing read, write *and* delete access, so viewing a file
/// never stops it from being changed, renamed or deleted.
pub struct LocalFile {
    file: File,
    len: u64,
}

impl LocalFile {
    /// Reads an already-open file using its current size.
    pub fn from_file(file: File) -> io::Result<Self> {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::other("This is not a regular file"));
        }
        Ok(Self { len: meta.len(), file })
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_with_sharing(path, false)
    }

    pub(crate) fn open_for_snapshot(path: &Path) -> io::Result<Self> {
        Self::open_with_sharing(path, true)
    }

    fn open_with_sharing(path: &Path, snapshot: bool) -> io::Result<Self> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ: u32 = 1;
            const FILE_SHARE_WRITE: u32 = 2;
            const FILE_SHARE_DELETE: u32 = 4;
            options.share_mode(if snapshot { FILE_SHARE_READ } else { FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE });
        }
        #[cfg(not(windows))]
        let _ = snapshot;
        let file = options.open(path)?;
        let meta = file.metadata()?;
        if meta.is_dir() {
            return Err(io::Error::other("This is a folder"));
        }
        Ok(LocalFile { len: meta.len(), file })
    }

    pub(crate) fn metadata(&self) -> io::Result<std::fs::Metadata> {
        self.file.metadata()
    }
}

/// A version-pinned file read through a plugin.
pub struct PluginFile {
    host: Arc<PluginHost>,
    path: String,
    len: u64,
    revision: String,
    cancelled: Arc<AtomicBool>,
}

impl PluginFile {
    pub fn open(host: Arc<PluginHost>, path: String, cancelled: Arc<AtomicBool>) -> io::Result<Self> {
        let (len, revision, data) = Self::request(
            &host, &path, 0, 0, None, &cancelled, &mut || Ok(()), READ_TIMEOUT,
        )?;
        if revision.is_empty() || !data.is_empty() {
            return Err(io::Error::other("Plugin returned invalid file metadata"));
        }

        Ok(Self { host, path, len, revision, cancelled })
    }

    pub fn revision(&self) -> &str {
        &self.revision
    }

    /// Reuses the pinned version with an independent cancellation flag.
    pub fn with_cancellation(&self, cancelled: Arc<AtomicBool>) -> Self {
        Self {
            host: self.host.clone(),
            path: self.path.clone(),
            len: self.len,
            revision: self.revision.clone(),
            cancelled,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn request(
        host: &Arc<PluginHost>, path: &str, offset: u64, length: u64,
        revision: Option<&str>, cancelled: &AtomicBool,
        on_progress: &mut impl FnMut() -> io::Result<()>,
        timeout: Duration,
    ) -> io::Result<(u64, String, Vec<u8>)> {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Viewer request cancelled"));
        }
        let id = host.next_id();
        let mut replies = host.request(&Request::Read {
            id, path: path.to_owned(), offset, length, revision: revision.map(str::to_owned),
        })?;
        let mut deadline = Instant::now() + timeout;
        let mut data = None;
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Viewer request cancelled"));
            }
            replies.extend_deadline_for_form(&mut deadline, timeout);
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "Plugin read timed out"));
            }
            match replies.recv_timeout(Duration::from_millis(100)) {
                Ok(Response::Progress { .. }) if data.is_none() => {
                    on_progress()?;
                    deadline = Instant::now() + timeout;
                }
                Ok(Response::Data { size, revision, data: encoded, .. }) if data.is_none() => {
                    if encoded.len() > (length as usize).div_ceil(3) * 4 {
                        return Err(io::Error::other("Plugin returned too much data"));
                    }
                    let bytes = STANDARD.decode(encoded).map_err(|e| io::Error::other(format!("Invalid plugin data: {e}")))?;
                    if bytes.len() as u64 > length {
                        return Err(io::Error::other("Plugin returned too much data"));
                    }
                    data = Some((size, revision, bytes));
                }
                Ok(Response::Done { .. }) => return data.ok_or_else(|| io::Error::other("Plugin returned no data")),
                Ok(Response::Error { code: error_code, message, .. }) => {
                    let kind = match error_code.as_deref() {
                        Some(code::NOT_FOUND) => io::ErrorKind::NotFound,
                        Some(code::ACCESS_DENIED) => io::ErrorKind::PermissionDenied,
                        _ => io::ErrorKind::Other,
                    };
                    return Err(io::Error::new(kind, message));
                }
                Ok(_) => return Err(io::Error::other("Unexpected plugin read response")),
                Err(RecvTimeoutError::Disconnected) => return Err(io::Error::other("Plugin stopped during read")),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    pub(crate) fn read_at_with_progress(
        &mut self,
        offset: u64,
        buf: &mut [u8],
        on_progress: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<usize> {
        let wanted = (self.len.saturating_sub(offset)).min(buf.len() as u64) as usize;
        let mut done = 0;
        while done < wanted {
            let length = (wanted - done).min(MAX_READ_BYTES as usize);
            let (size, revision, bytes) = Self::request(
                &self.host, &self.path, offset + done as u64, length as u64,
                Some(&self.revision), &self.cancelled, on_progress, READ_TIMEOUT,
            )?;
            if size != self.len || revision != self.revision || bytes.len() != length {
                return Err(io::Error::other("The file changed or the plugin returned an incomplete read"));
            }
            buf[done..done + length].copy_from_slice(&bytes);
            done += length;
        }
        Ok(done)
    }
}

impl ByteSource for PluginFile {
    fn len(&self) -> u64 { self.len }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.read_at_with_progress(offset, buf, &mut || Ok(()))
    }
}

impl ByteSource for LocalFile {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let mut done = 0;
        while done < buf.len() {
            let at = offset + done as u64;
            #[cfg(unix)]
            let n = {
                use std::os::unix::fs::FileExt;
                self.file.read_at(&mut buf[done..], at)
            };
            #[cfg(windows)]
            let n = {
                use std::os::windows::fs::FileExt;
                self.file.seek_read(&mut buf[done..], at)
            };
            #[cfg(not(any(unix, windows)))]
            let n = {
                use std::io::{Read, Seek, SeekFrom};
                self.file.seek(SeekFrom::Start(at)).and_then(|_| self.file.read(&mut buf[done..]))
            };
            match n {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(done)
    }
}

/// Bytes in memory (for tests, and small generated contents).
pub struct MemSource(pub Vec<u8>);

impl ByteSource for MemSource {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let start = (offset as usize).min(self.0.len());
        let n = buf.len().min(self.0.len() - start);
        buf[..n].copy_from_slice(&self.0[start..start + n]);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Write};
    use std::process::Command;
    use crate::host::HostEvent;
    use xcmd_protocol::{op, Choice, NameRules, PluginInfo, PROTOCOL_VERSION};

    #[test]
    fn form_source_fixture() {
        let Some(mode) = std::env::var_os("XCMD_TEST_FORM_SOURCE") else { return };
        println!();
        let emit = |response: Response| {
            println!("{}", response.to_line());
            io::stdout().flush().unwrap();
        };
        for line in io::stdin().lock().lines() {
            match Request::from_line(&line.unwrap()).unwrap() {
                Request::Hello { id, .. } => emit(Response::Hello { id, info: Box::new(PluginInfo {
                    props: Vec::new(),
                    layouts: Vec::new(),
                    root_item_icon: None,
                    root_columns: Vec::new(),
                    name: "Form fixture".into(), protocol: PROTOCOL_VERSION, sep: "/".into(),
                    version: None,
                    home: "/".into(), root_name: None, root_icon: None, columns: vec![], ops: vec![op::READ.into()],
                    names: NameRules::basic("/"), local: false, container: None,
                    package: None,
                    contribution: None,
                    roles: Vec::new(),
                    actions: Vec::new(),
                }) }),
                Request::Read { id, .. } => emit(Response::Form {
                    id, q: 1, title: "Test".into(), message: String::new(),
                    sections: Vec::new(), fields: vec![], choices: vec![Choice::new("ok", "OK")],
                }),
                Request::FormAnswer { target, .. } if mode != "stall" => {
                    emit(Response::Data { id: target, size: 4, revision: "revision".into(), data: "ZGF0YQ==".into() });
                    emit(Response::Done { id: target, path: None, parent: None, name: None });
                }
                Request::Cancel { target, .. } => emit(Response::error(target, code::CANCELLED, "Cancelled")),
                _ => {}
            }
        }
        std::process::exit(0);
    }

    #[test]
    fn forms_pause_read_deadline_but_not_cancellation_or_later_silence() {
        for mode in ["answer", "stall", "cancel"] {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", "view::source::tests::form_source_fixture", "--nocapture", "--"]);
            command.env("XCMD_TEST_FORM_SOURCE", mode);
            let host = Arc::new(PluginHost::spawn(command, Arc::new(|| {})).unwrap());
            let cancelled = Arc::new(AtomicBool::new(false));
            let worker_host = host.clone();
            let worker_cancelled = cancelled.clone();
            let worker = std::thread::spawn(move || PluginFile::request(
                &worker_host, "/file", 0, 4, None, &worker_cancelled,
                &mut || Ok(()), Duration::from_millis(150),
            ));
            let Some(HostEvent::Response(Response::Form { id, q, .. })) = host.wait(Duration::from_secs(3)) else { panic!("form not delivered") };
            std::thread::sleep(Duration::from_millis(350));
            assert!(host.is_form_active(id, q), "form timed out while waiting");
            if mode == "cancel" {
                cancelled.store(true, Ordering::Release);
            } else {
                host.send(&Request::FormAnswer { id: host.next_id(), target: id, q, choice: "ok".into(), values: Default::default() }).unwrap();
            }
            let result = worker.join().unwrap();
            match mode {
                "answer" => assert_eq!(result.unwrap().2, b"data"),
                "stall" => assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut),
                _ => assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted),
            }
            assert!(!host.is_form_active(id, q));
        }
    }

    #[test]
    fn read_progress_extends_timeout_but_silent_reads_still_expire() {
        let host = |mode: &str| {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command.args([
                "--exact", "range::tests::progress_source_fixture", "--nocapture", "--",
            ]);
            command.env("XCMD_TEST_PROGRESS_SOURCE", "1");
            command.env("XCMD_TEST_PROGRESS_MODE", mode);
            Arc::new(PluginHost::spawn(command, Arc::new(|| {})).unwrap())
        };
        let timeout = Duration::from_millis(400);
        let cancelled = AtomicBool::new(false);
        let mut progress = 0;
        let start = Instant::now();
        let (_, _, bytes) = PluginFile::request(
            &host("progress"), "/file", 0, 4, Some("revision"), &cancelled,
            &mut || {
                progress += 1;
                Ok(())
            }, timeout,
        )
        .unwrap();
        assert_eq!(bytes, b"data");
        assert!(progress > 1 && start.elapsed() > timeout);

        let error = PluginFile::request(
            &host("silent"), "/file", 0, 4, Some("revision"), &cancelled,
            &mut || Ok(()), timeout,
        ).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn positional_source_can_be_read_and_sought() {
        let mut source = SeekableSource::new(MemSource(b"abcdef".to_vec()));
        let mut bytes = [0; 3];
        source.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"abc");
        assert_eq!(source.seek(SeekFrom::Current(-1)).unwrap(), 2);
        source.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"cde");
        assert_eq!(source.seek(SeekFrom::End(-2)).unwrap(), 4);
        assert_eq!(source.read(&mut bytes).unwrap(), 2);
        assert_eq!(&bytes[..2], b"ef");
        assert_eq!(source.seek(SeekFrom::Start(100)).unwrap(), 100);
        assert_eq!(source.read(&mut bytes).unwrap(), 0);
        assert!(source.seek(SeekFrom::End(-7)).is_err());
        assert_eq!(source.stream_position().unwrap(), 100);
        assert!(source.seek(SeekFrom::Current(i64::MAX)).is_ok());
        assert!(source.seek(SeekFrom::Current(i64::MAX)).is_err());
    }

    #[test]
    fn reads_a_local_file_at_offsets() {
        let dir = std::env::temp_dir().join(format!("xcmd-view-src-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.bin");
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let mut f = LocalFile::open(&path).unwrap();
        assert_eq!(f.len(), data.len() as u64);
        let mut buf = vec![0; 1000];
        assert_eq!(f.read_at(150_000, &mut buf).unwrap(), 1000);
        assert_eq!(&buf[..], &data[150_000..151_000]);
        // Near the end: a short read.
        assert_eq!(f.read_at(199_500, &mut buf).unwrap(), 500);
        assert_eq!(&buf[..500], &data[199_500..]);
        assert_eq!(f.read_at(300_000, &mut buf).unwrap(), 0);
        // A viewed file can still be deleted (on Windows thanks to the share mode).
        std::fs::remove_file(&path).unwrap();
        drop(f);
        assert!(LocalFile::open(&dir).is_err(), "a folder is not viewed");
        std::fs::remove_dir_all(&dir).ok();
    }
}
