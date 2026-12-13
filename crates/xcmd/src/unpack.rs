//! Compressed content, as the viewer shows it: a file whose first bytes
//! are those of a stream an archive plugin opens, holding one file (gzip,
//! xz), is decompressed by that plugin into a scratch file, at most
//! [`LIMIT`] of it. An archive of several files (or a TAR in such a
//! stream) is listed instead, to a scratch file of text; Enter in the
//! viewer opens it as a folder.

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use xcmd_core::host::PluginHost;
use xcmd_core::view::source::{ByteSource, PluginFile};
use xcmd_protocol::{Request, Response};

use crate::containers::Sniffed;

/// The most decompressed (a small stream can hold a great deal).
pub const LIMIT: u64 = 256 * 1024 * 1024;

/// Where the compressed file is.
pub enum Packed {
    Local(PathBuf),
    Remote(Arc<PluginHost>, String),
}

/// A stream decompressed, or an archive listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unpacked {
    /// The scratch file holding it (an archive's: what it holds, as text).
    pub path: PathBuf,
    /// An archive: its files and folders (as far as listed), and whether
    /// all were listed.
    pub archive: Option<(usize, usize, bool)>,
    /// The file in the stream, as the plugin names it.
    pub name: String,
    /// The plugin's name for the format (`gzip`).
    pub format: String,
    /// The sizes: compressed, and decompressed (`written` of it, less if
    /// it was cut at `LIMIT`).
    pub packed: u64,
    pub size: u64,
    pub written: u64,
}

impl Unpacked {
    /// For the viewer's footer: `Gzip stream · 1.2 KB → 14 KB`, or an
    /// archive's `ZIP archive · 12 files · Enter opens it as a folder`.
    pub fn note(&self) -> String {
        let size = crate::fmt::size;
        if let Some((files, folders, all)) = self.archive {
            let more = if all { "" } else { " (and more)" };
            let folders = if folders > 0 { format!(", {}", crate::fmt::plural(folders, "folder", "folders")) } else { String::new() };
            return format!("{}  ·  {}{folders}{more}  ·  Enter opens it as a folder", self.format, crate::fmt::plural(files, "file", "files"));
        }
        let cut = if self.written < self.size { format!(", the first {} shown", size(self.written)) } else { String::new() };
        format!("{}  ·  {} → {}{cut}", self.format, size(self.packed), size(self.size))
    }
}

/// How long to wait for a plugin's answer before looking whether it was
/// cancelled.
const TICK: Duration = Duration::from_millis(50);

fn interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "Cancelled")
}

/// Entries of an archive listed at most.
pub const LISTED: usize = 5000;

/// Lists folder `path` of the archive `host` has open: where it is (as the
/// plugin writes it), and its items.
fn list(host: &Arc<PluginHost>, path: &str, cancelled: &AtomicBool) -> io::Result<(String, Vec<xcmd_protocol::Entry>)> {
    let id = host.next_id();
    let mut replies = host.request(&Request::List { id, path: path.to_owned(), base: None })?;
    let mut at = path.to_owned();
    let mut items = Vec::new();
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(interrupted());
        }
        match replies.recv_timeout(TICK) {
            Ok(Response::Location { path, .. }) => at = path,
            Ok(Response::Items { items: more, .. }) => items.extend(more),
            Ok(Response::Done { .. }) => return Ok((at, items)),
            Ok(Response::Error { message, .. }) => return Err(io::Error::other(message)),
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err(io::Error::other("The archive plugin stopped")),
        }
    }
}

/// What an archive holds, as text: a line per file or folder (folders end
/// in `/`), folders before files, at most [`LISTED`]; and how many files
/// and folders, and whether all were listed.
fn listing(host: &Arc<PluginHost>, top: (String, Vec<xcmd_protocol::Entry>), cancelled: &AtomicBool) -> io::Result<(String, usize, usize, bool)> {
    let sep = host.info.sep.clone();
    let (mut files, mut folders, mut lines) = (0, 0, Vec::new());
    // Folders to list: where each is, and its path from the top.
    let mut queue = std::collections::VecDeque::from([(top, String::new())]);
    while let Some(((at, mut items), shown)) = queue.pop_front() {
        items.sort_by(|a, b| b.is_dir().cmp(&a.is_dir()).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
        for item in items {
            if lines.len() >= LISTED {
                return Ok((lines.join("\n") + "\n", files, folders, false));
            }
            let name = format!("{shown}{}", item.name);
            if item.is_dir() {
                folders += 1;
                lines.push(format!("{name}/"));
                let path = xcmd_core::path::join(&at, &item.name, &sep);
                queue.push_back((list(host, &path, cancelled)?, format!("{name}/")));
            } else {
                files += 1;
                lines.push(name);
            }
        }
    }
    Ok((lines.join("\n") + "\n", files, folders, true))
}

/// Decompresses `packed` with the plugin `sniffed` found for it, or (an
/// archive of more than one file) lists it.
pub fn unpack(packed: Packed, sniffed: Sniffed, cancelled: Arc<AtomicBool>) -> io::Result<Unpacked> {
    let waker: xcmd_core::host::Waker = Arc::new(|| {});
    let (host, packed_size) = match packed {
        Packed::Local(path) => {
            let version = xcmd_core::mount::LocalVersion::of(&path)?;
            let size = std::fs::metadata(&path)?.len();
            (PluginHost::spawn_with_local(sniffed.command, &path, version, &cancelled, waker)?, size)
        }
        Packed::Remote(host, path) => {
            let source = PluginFile::open(host, path, cancelled.clone())?;
            let size = source.len();
            (PluginHost::spawn_with_ranges(sniffed.command, source, cancelled.clone(), waker)?, size)
        }
    };
    let host = Arc::new(host);
    // Its top level: one file, for a stream.
    let (at, items) = list(&host, "", &cancelled)?;
    let item = match items.as_slice() {
        [item] if sniffed.one_file && !item.is_dir() => item.clone(),
        _ => {
            let (text, files, folders, all) = listing(&host, (at, items), &cancelled)?;
            let path = crate::scratch::write("listing", text.as_bytes())?;
            let size = text.len() as u64;
            return Ok(Unpacked { path, archive: Some((files, folders, all)), name: String::new(), format: sniffed.name, packed: packed_size, size, written: size });
        }
    };
    let member = xcmd_core::path::join(&at, &item.name, &host.info.sep);
    let mut source = PluginFile::open(host.clone(), member, cancelled.clone())?;
    let size = source.len();
    let path = crate::scratch::path("unpacked")?;
    let mut out = std::io::BufWriter::new(std::fs::File::create(&path)?);
    let mut buf = vec![0; 1024 * 1024];
    let mut written = 0;
    while written < size.min(LIMIT) {
        if cancelled.load(Ordering::Acquire) {
            drop(out);
            crate::scratch::remove(&path);
            return Err(interrupted());
        }
        let want = (size.min(LIMIT) - written).min(buf.len() as u64) as usize;
        let n = source.read_at(written, &mut buf[..want])?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        written += n as u64;
    }
    out.flush()?;
    Ok(Unpacked { path, archive: None, name: item.name, format: sniffed.name, packed: packed_size, size, written })
}
