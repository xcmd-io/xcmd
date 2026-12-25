//! A connected FTP server: a few control connections in a pool, and the
//! download in progress, which a read at its next offset continues.

use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use xcmd_plugin_kit::server::{Expect, Meta, RemoteEntry, Session, CHANGED};
use xcmd_plugin_kit::ssh::Client;
use xcmd_plugin_kit::{Failure, Job, Result};
use xcmd_protocol::code;
use zeroize::Zeroizing;

use crate::backend::Config;
use crate::client::{Control, Stream};
use crate::listing;

/// Idle connections kept.
const POOL: usize = 4;

struct Download {
    path: String,
    revision: String,
    offset: u64,
    control: Control,
    data: Stream,
}

pub struct Ftp {
    config: Config,
    password: Option<Zeroizing<String>>,
    /// The SSH server it goes through, if any.
    through: Option<Arc<Client>>,
    home: String,
    idle: Mutex<Vec<Control>>,
    /// What one connection learned about the server, for the others.
    latin1: std::sync::atomic::AtomicBool,
    active: std::sync::atomic::AtomicBool,
    download: tokio::sync::Mutex<Option<Download>>,
}

fn parent_and_name(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some((parent, name)) => (parent, name),
        None => ("/", path),
    }
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// A file's revision: its size and time.
fn revision(entry: &RemoteEntry) -> String {
    format!("{}:{}", entry.size.unwrap_or(0), entry.mtime.map_or_else(|| "?".to_owned(), |t| t.to_string()))
}

impl Ftp {
    pub async fn open(config: &Config, password: Option<&str>, through: Option<Arc<Client>>, mut control: Control) -> Result<Ftp> {
        let reply = control.expect("PWD", "Finding the start folder").await?;
        // 257 "/home/me" is the current directory.
        let home = reply.text.split('"').nth(1).filter(|h| h.starts_with('/')).unwrap_or("/").replace("\"\"", "\"");
        Ok(Ftp {
            config: config.clone(),
            password: password.map(|p| Zeroizing::new(p.to_owned())),
            through,
            home,
            idle: Mutex::new(vec![control]),
            latin1: Default::default(),
            active: Default::default(),
            download: tokio::sync::Mutex::new(None),
        })
    }

    /// A control connection: an idle one that still answers, or a new one.
    async fn take(&self) -> Result<Control> {
        let mut control = self.take_any().await?;
        use std::sync::atomic::Ordering::Relaxed;
        control.latin1 |= self.latin1.load(Relaxed);
        control.active |= self.active.load(Relaxed);
        Ok(control)
    }

    async fn take_any(&self) -> Result<Control> {
        loop {
            let idle = self.idle.lock().unwrap().pop();
            let Some(mut control) = idle else { break };
            if control.used.elapsed() < Duration::from_secs(15) {
                return Ok(control);
            }
            if control.command("NOOP").await.is_ok_and(|r| r.code < 400) {
                return Ok(control);
            }
        }
        Control::connect(&self.config, self.password.as_deref().map(String::as_str), self.through.as_ref()).await.map_err(|error| match error {
            xcmd_plugin_kit::server::ConnectError::Failed(failure) => failure,
            _ => Failure::new(code::ACCESS_DENIED, "The server refused a new connection; reconnect to sign in again"),
        })
    }

    fn learn(&self, control: &Control) {
        use std::sync::atomic::Ordering::Relaxed;
        if control.latin1 {
            self.latin1.store(true, Relaxed);
        }
        if control.active {
            self.active.store(true, Relaxed);
        }
    }

    /// A download of `path` from `offset` on.
    async fn start_download(&self, path: &str, revision: &str, offset: u64) -> Result<Download> {
        let mut control = self.take().await?;
        if offset > 0 {
            let reply = control.command(&format!("REST {offset}")).await.map_err(|e| Failure::new("io", e.to_string()))?;
            if reply.code != 350 {
                self.put(control);
                return Err(reply.failure("Resuming the download"));
            }
        }
        let data = control.transfer(&format!("RETR {path}"), "Downloading").await?;
        self.learn(&control);
        Ok(Download { path: path.to_owned(), revision: revision.to_owned(), offset, control, data })
    }

    fn put(&self, control: Control) {
        self.learn(&control);
        let mut idle = self.idle.lock().unwrap();
        if idle.len() < POOL {
            idle.push(control);
        }
    }

    /// Runs `f` on a control connection, given back when it succeeds or
    /// fails with the server's reply (not when the connection broke).
    async fn with<T>(&self, f: impl AsyncFnOnce(&mut Control) -> Result<T>) -> Result<T> {
        let mut control = self.take().await?;
        let result = f(&mut control).await;
        if !matches!(&result, Err(e) if e.code == "io") {
            self.put(control);
        }
        result
    }

    async fn listing(&self, control: &mut Control, path: &str) -> Result<Vec<RemoteEntry>> {
        let text = control.list(path).await?;
        let mlsd = control.features.mlst;
        let now = now();
        let mut entries: Vec<RemoteEntry> = text.lines().filter_map(|line| if mlsd { listing::mlsd_line(line) } else { listing::list_line(line, now) }).collect();
        // Links to folders are entered: those CWD accepts.
        for entry in entries.iter_mut().filter(|e| e.link && !e.directory) {
            let target = format!("{}/{}", path.trim_end_matches('/'), entry.name);
            if control.command(&format!("CWD {target}")).await.is_ok_and(|r| r.code < 400) {
                entry.directory = true;
                entry.size = None;
            }
        }
        Ok(entries)
    }

    async fn stat_on(&self, control: &mut Control, path: &str) -> Result<Option<RemoteEntry>> {
        if path == "/" {
            return Ok(Some(RemoteEntry { name: String::new(), directory: true, ..Default::default() }));
        }
        let (parent, name) = parent_and_name(path);
        if control.features.mlst {
            let reply = control.command(&format!("MLST {path}")).await.map_err(|e| Failure::new("io", e.to_string()))?;
            if reply.code == 250 {
                // The facts are on the line(s) between the first and last.
                let line = reply.text.lines().skip(1).find(|l| l.starts_with(' ') || l.contains('='));
                if let Some(mut entry) = line.and_then(|l| listing::mlsd_line(l.trim_start())) {
                    entry.name = name.to_owned();
                    return Ok(Some(entry));
                }
            } else if reply.code == 550 || reply.code == 450 {
                return Ok(None);
            }
        }
        match self.listing(control, parent).await {
            Ok(entries) => Ok(entries.into_iter().find(|e| e.name == name)),
            Err(error) if error.code == code::NOT_FOUND || error.code == code::ACCESS_DENIED => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The file at `path`, at revision `expected` if one is given.
    async fn file(&self, control: &mut Control, path: &str, expected: Option<&str>) -> Result<Meta> {
        let entry = self.stat_on(control, path).await?.ok_or_else(|| Failure::new(code::NOT_FOUND, "The file doesn't exist"))?;
        if entry.directory {
            return Err(Failure::new(code::UNSUPPORTED, "A folder can't be read as a file"));
        }
        let meta = Meta { size: entry.size.unwrap_or(0), revision: revision(&entry) };
        if expected.is_some_and(|e| e != meta.revision) {
            return Err(Failure::new(CHANGED, "The file changed on the server"));
        }
        Ok(meta)
    }
}

/// Fills `buffer` (less at the end of the file): how much, and why it
/// stopped early if it broke off.
async fn read_up_to(data: &mut Stream, buffer: &mut [u8]) -> (usize, Option<std::io::Error>) {
    let mut filled = 0;
    while filled < buffer.len() {
        match tokio::time::timeout(Duration::from_secs(60), data.read(&mut buffer[filled..])).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => filled += n,
            Ok(Err(e)) => return (filled, Some(e)),
            Err(_) => return (filled, Some(std::io::Error::new(std::io::ErrorKind::TimedOut, "The download stalled"))),
        }
    }
    (filled, None)
}

impl Session for Ftp {
    async fn home(&self) -> Result<String> {
        Ok(self.home.clone())
    }

    async fn list(&self, path: &str, _: &Job) -> Result<Vec<RemoteEntry>> {
        self.with(async |c| self.listing(c, path).await).await
    }

    async fn stat(&self, path: &str) -> Result<Option<RemoteEntry>> {
        self.with(async |c| self.stat_on(c, path).await).await
    }

    async fn read(&self, path: &str, offset: u64, length: u64, expected: Option<&str>) -> Result<(Meta, Vec<u8>)> {
        let meta = self.with(async |c| self.file(c, path, expected).await).await?;
        if length == 0 || offset >= meta.size {
            return Ok((meta, Vec::new()));
        }
        let mut slot = self.download.lock().await;
        let mut download = match slot.take() {
            Some(d) if d.path == path && d.revision == meta.revision && d.offset == offset => d,
            // Another file, or another place: the old download is dropped
            // (its connection with it: its reply is unknown now).
            _ => self.start_download(path, &meta.revision, offset).await?,
        };
        let mut bytes = vec![0; length.min(meta.size - offset) as usize];
        let mut n = 0;
        // A transfer that breaks off resumes once, where it stopped.
        for attempt in 0..2 {
            let (got, mut error) = read_up_to(&mut download.data, &mut bytes[n..]).await;
            n += got;
            download.offset += got as u64;
            // The end before the file's: the connection broke.
            if error.is_none() && n < bytes.len() {
                error = Some(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "The download ended early"));
            }
            match error {
                None => break,
                Some(e) if attempt == 1 => return Err(Failure::new("io", format!("Downloading: {e}"))),
                Some(_) => download = self.start_download(path, &meta.revision, download.offset).await?,
            }
        }
        bytes.truncate(n);
        if download.offset >= meta.size || n == 0 {
            // The end: the server's reply, then the connection is free.
            let Download { mut control, data, .. } = download;
            drop(data);
            if control.finish("Downloading").await.is_ok() {
                self.put(control);
            }
        } else {
            *slot = Some(download);
        }
        Ok((meta, bytes))
    }

    async fn write(&self, path: &str, mut file: std::fs::File, size: u64, expect: &Expect, mtime: Option<i64>, job: &Job) -> Result<()> {
        let (parent, name) = parent_and_name(path);
        let temporary = format!("{}/.{name}.xcmd-part", parent.trim_end_matches('/'));
        // A connection that drops is tried once more, on another.
        for attempt in 0..2 {
            std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0))?;
            let result = self.upload(path, &temporary, name, &mut file, size, expect, mtime, job).await;
            match result {
                Err(error) if error.code == "io" && attempt == 0 && !job.is_cancelled() => continue,
                other => return other,
            }
        }
        unreachable!("the loop returns")
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        self.with(async |c| c.expect(&format!("MKD {path}"), "Making the folder").await.map(drop)).await
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.with(async |c| rename(c, from, to).await).await
    }

    async fn remove_file(&self, path: &str) -> Result<()> {
        self.with(async |c| c.expect(&format!("DELE {path}"), "Deleting").await.map(drop)).await
    }

    async fn remove_dir(&self, path: &str) -> Result<()> {
        self.with(async |c| c.expect(&format!("RMD {path}"), "Deleting the folder").await.map(drop)).await
    }

    async fn set_mtime(&self, path: &str, mtime: i64) -> Result<bool> {
        self.with(async |c| {
            if !c.features.mfmt {
                return Ok(false);
            }
            c.expect(&format!("MFMT {} {path}", listing::format_timeval(mtime)), "Setting the time").await?;
            Ok(true)
        })
        .await
    }
}

impl Ftp {
    #[allow(clippy::too_many_arguments)]
    async fn upload(&self, path: &str, temporary: &str, name: &str, file: &mut std::fs::File, size: u64, expect: &Expect, mtime: Option<i64>, job: &Job) -> Result<()> {
        self.with(async |c| {
            let existing = self.stat_on(c, path).await?;
            match (expect, &existing) {
                (Expect::Absent, Some(_)) => return Err(Failure::new(code::EXISTS, format!("“{name}” already exists"))),
                (Expect::Revision(_), None) => return Err(Failure::new(CHANGED, "The file was removed on the server")),
                (Expect::Revision(r), Some(e)) if *r != revision(e) => return Err(Failure::new(CHANGED, "The file changed on the server")),
                _ => {}
            }
            let mut data = c.transfer(&format!("STOR {temporary}"), "Uploading").await?;
            let mut buffer = vec![0; 256 * 1024];
            let mut sent = 0u64;
            let upload: Result<()> = async {
                while sent < size {
                    job.check()?;
                    let n = file.read(&mut buffer)?;
                    if n == 0 {
                        return Err(Failure::new("io", "The staged file is shorter than its size"));
                    }
                    data.write_all(&buffer[..n]).await.map_err(|e| Failure::new("io", format!("Uploading: {e}")))?;
                    sent += n as u64;
                    job.uploaded(sent);
                }
                data.shutdown().await.map_err(|e| Failure::new("io", format!("Uploading: {e}")))
            }
            .await;
            drop(data);
            let finished = c.finish("Uploading").await;
            if let Err(error) = upload.and(finished) {
                let _ = c.command(&format!("DELE {temporary}")).await;
                return Err(error);
            }
            // Into place: a rename (which some servers refuse onto a file).
            let mut moved = rename(c, temporary, path).await;
            if moved.is_err() && existing.is_some() {
                c.expect(&format!("DELE {path}"), "Replacing the file").await?;
                moved = rename(c, temporary, path).await;
            }
            if let Err(error) = moved {
                let _ = c.command(&format!("DELE {temporary}")).await;
                return Err(error);
            }
            if let (Some(mtime), true) = (mtime, c.features.mfmt) {
                let _ = c.command(&format!("MFMT {} {path}", listing::format_timeval(mtime))).await;
            }
            Ok(())
        })
        .await
    }
}

async fn rename(c: &mut Control, from: &str, to: &str) -> Result<()> {
    c.expect(&format!("RNFR {from}"), "Renaming").await?;
    c.expect(&format!("RNTO {to}"), "Renaming").await.map(drop)
}
