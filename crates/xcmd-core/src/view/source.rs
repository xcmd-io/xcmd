//! Reading a file's bytes at any offset, without reading what is before.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::host::PluginHost;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use xcmd_protocol::{code, Request, Response, MAX_READ_BYTES};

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
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ: u32 = 1;
            const FILE_SHARE_WRITE: u32 = 2;
            const FILE_SHARE_DELETE: u32 = 4;
            options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
        }
        let file = options.open(path)?;
        let meta = file.metadata()?;
        if meta.is_dir() {
            return Err(io::Error::other("This is a folder"));
        }
        Ok(LocalFile { len: meta.len(), file })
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
        let (len, revision, data) = Self::request(&host, &path, 0, 0, None, &cancelled)?;
        if revision.is_empty() || !data.is_empty() {
            return Err(io::Error::other("Plugin returned invalid file metadata"));
        }
        Ok(Self { host, path, len, revision, cancelled })
    }

    fn request(
        host: &Arc<PluginHost>, path: &str, offset: u64, length: u64,
        revision: Option<&str>, cancelled: &AtomicBool,
    ) -> io::Result<(u64, String, Vec<u8>)> {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Viewer request cancelled"));
        }
        let id = host.next_id();
        let mut replies = host.request(&Request::Read {
            id, path: path.to_owned(), offset, length, revision: revision.map(str::to_owned),
        })?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut data = None;
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Viewer request cancelled"));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "Plugin read timed out"));
            }
            match replies.recv_timeout(Duration::from_millis(100)) {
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
}

impl ByteSource for PluginFile {
    fn len(&self) -> u64 { self.len }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let wanted = (self.len.saturating_sub(offset)).min(buf.len() as u64) as usize;
        let mut done = 0;
        while done < wanted {
            let length = (wanted - done).min(MAX_READ_BYTES as usize);
            let (size, revision, bytes) = Self::request(
                &self.host, &self.path, offset + done as u64, length as u64, Some(&self.revision), &self.cancelled,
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
