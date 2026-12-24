//! A device: its files through `sync:` (lists, stats and transfers) and
//! its shell (folders, moves, copies, removal and times).

use std::io::Read;

use xcmd_plugin_kit::server::{Expect, Meta, RemoteEntry, Session, CHANGED};
use xcmd_plugin_kit::{Failure, Job, Result};
use xcmd_protocol::code;

use crate::adb::{self, quote, Stat, Sync};

struct Download {
    path: String,
    revision: String,
    offset: u64,
    sync: Sync,
    /// Bytes received past `offset` and not given yet.
    pending: Vec<u8>,
}

pub struct Device {
    address: String,
    serial: String,
    v2: bool,
    sync: tokio::sync::Mutex<Option<Sync>>,
    download: tokio::sync::Mutex<Option<Download>>,
}

fn io(error: std::io::Error, what: &str) -> Failure {
    let text = error.to_string();
    let lower = text.to_ascii_lowercase();
    let code = if lower.contains("no such file") {
        code::NOT_FOUND
    } else if lower.contains("permission denied") || lower.contains("read-only file system") {
        code::ACCESS_DENIED
    } else {
        "io"
    };
    Failure::new(code, format!("{what}: {text}"))
}

/// A failed shell command's words as a failure.
fn shell_failure(output: &str, what: &str) -> Failure {
    let lower = output.to_ascii_lowercase();
    let code = if lower.contains("no such file") {
        code::NOT_FOUND
    } else if lower.contains("file exists") {
        code::EXISTS
    } else if lower.contains("permission denied") || lower.contains("read-only") || lower.contains("not permitted") {
        code::ACCESS_DENIED
    } else if lower.contains("not empty") {
        code::INVALID_PATH
    } else {
        "shell"
    };
    let text = output.lines().last().unwrap_or("the command failed");
    Failure::new(code, format!("{what}: {text}"))
}

fn revision(stat: &Stat) -> String {
    format!("{}:{}", stat.size, stat.mtime)
}

fn entry(name: String, stat: &Stat, directory: bool) -> RemoteEntry {
    RemoteEntry { name, directory, size: (!directory).then_some(stat.size), mtime: Some(stat.mtime), link: stat.is_link() }
}

/// `YYYYMMDDhhmm.ss` of Unix seconds (for `touch -t`, in UTC).
fn touch_time(unix: i64) -> String {
    let (day, second) = (unix.div_euclid(86_400), unix.rem_euclid(86_400));
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}{:02}{:02}.{:02}", second / 3600, second / 60 % 60, second % 60)
}

impl Device {
    pub fn new(address: String, serial: String, v2: bool) -> Device {
        Device { address, serial, v2, sync: tokio::sync::Mutex::new(None), download: tokio::sync::Mutex::new(None) }
    }

    /// Runs `f` on the sync session (opened if there's none); a session
    /// that failed is dropped.
    async fn with_sync<T>(&self, what: &str, f: impl AsyncFnOnce(&mut Sync) -> std::io::Result<T>) -> Result<T> {
        let mut slot = self.sync.lock().await;
        let mut sync = match slot.take() {
            Some(sync) => sync,
            None => Sync::open(&self.address, &self.serial, self.v2).await.map_err(|e| io(e, what))?,
        };
        let result = f(&mut sync).await;
        if result.is_ok() {
            *slot = Some(sync);
        }
        result.map_err(|e| io(e, what))
    }

    async fn shell(&self, command: &str, what: &str) -> Result<()> {
        let (status, output) = adb::shell(&self.address, &self.serial, command).await.map_err(|e| io(e, what))?;
        if status == 0 { Ok(()) } else { Err(shell_failure(&output, what)) }
    }

    /// Whether `path` is a folder, following links (v1 stats don't).
    async fn is_dir(&self, path: &str, stat: &Stat) -> Result<bool> {
        if !stat.is_link() || self.v2 {
            return Ok(stat.is_dir());
        }
        let (status, _) = adb::shell(&self.address, &self.serial, &format!("[ -d {} ]", quote(path))).await.map_err(|e| io(e, "Following a link"))?;
        Ok(status == 0)
    }

    async fn stat_raw(&self, path: &str) -> Result<Option<Stat>> {
        self.with_sync("Reading", async |s| s.stat(path, false).await).await
    }
}

impl Session for Device {
    async fn home(&self) -> Result<String> {
        Ok("/sdcard".into())
    }

    async fn list(&self, path: &str, _: &Job) -> Result<Vec<RemoteEntry>> {
        let items = self.with_sync("Reading the folder", async |s| s.list(path).await).await?;
        if items.is_empty() && self.stat_raw(path).await?.is_none() {
            return Err(Failure::new(code::NOT_FOUND, format!("“{path}” doesn't exist")));
        }
        let mut out = Vec::with_capacity(items.len());
        for (name, stat) in items {
            let full = format!("{}/{name}", path.trim_end_matches('/'));
            // A link: what it points to (a link to a folder can be entered).
            let (target, directory) = if stat.is_link() {
                match self.stat_raw(&full).await? {
                    Some(t) if self.v2 => (Stat { mode: stat.mode, ..t }, t.is_dir()),
                    Some(t) => (stat, self.is_dir(&full, &t).await?),
                    None => (stat, false),
                }
            } else {
                (stat, stat.is_dir())
            };
            out.push(entry(name, &target, directory));
        }
        Ok(out)
    }

    async fn stat(&self, path: &str) -> Result<Option<RemoteEntry>> {
        let Some(stat) = self.stat_raw(path).await? else { return Ok(None) };
        let name = path.rsplit('/').next().unwrap_or_default().to_owned();
        let directory = self.is_dir(path, &stat).await?;
        Ok(Some(entry(name, &stat, directory)))
    }

    async fn read(&self, path: &str, offset: u64, length: u64, expected: Option<&str>) -> Result<(Meta, Vec<u8>)> {
        let stat = self.stat_raw(path).await?.ok_or_else(|| Failure::new(code::NOT_FOUND, "The file doesn't exist"))?;
        if stat.is_dir() {
            return Err(Failure::new(code::UNSUPPORTED, "A folder can't be read as a file"));
        }
        let meta = Meta { size: stat.size, revision: revision(&stat) };
        if expected.is_some_and(|e| e != meta.revision) {
            return Err(Failure::new(CHANGED, "The file changed on the device"));
        }
        if length == 0 || offset >= meta.size {
            return Ok((meta, Vec::new()));
        }
        let mut slot = self.download.lock().await;
        let mut download = match slot.take() {
            Some(d) if d.path == path && d.revision == meta.revision && d.offset <= offset => d,
            _ => {
                let mut sync = Sync::open(&self.address, &self.serial, self.v2).await.map_err(|e| io(e, "Downloading"))?;
                sync.recv(path).await.map_err(|e| io(e, "Downloading"))?;
                Download { path: path.to_owned(), revision: meta.revision.clone(), offset: 0, sync, pending: Vec::new() }
            }
        };
        let want = length.min(meta.size - offset) as usize;
        let mut bytes = Vec::with_capacity(want);
        // RECV sends a file from its start: what is before `offset` is
        // skipped (a read further on continues the same transfer).
        while bytes.len() < want {
            if download.pending.is_empty() {
                match download.sync.chunk().await.map_err(|e| io(e, "Downloading"))? {
                    Some(chunk) => download.pending = chunk,
                    None => break,
                }
            }
            let skip = (offset.saturating_sub(download.offset) as usize).min(download.pending.len());
            download.pending.drain(..skip);
            download.offset += skip as u64;
            if download.offset < offset {
                continue;
            }
            let take = (want - bytes.len()).min(download.pending.len());
            bytes.extend(download.pending.drain(..take));
            download.offset += take as u64;
        }
        if download.offset < meta.size && !bytes.is_empty() {
            *slot = Some(download);
        }
        Ok((meta, bytes))
    }

    async fn write(&self, path: &str, mut file: std::fs::File, size: u64, expect: &Expect, mtime: Option<i64>, job: &Job) -> Result<()> {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let temporary = format!("{parent}/.{name}.xcmd-part");
        let existing = self.stat_raw(path).await?;
        match (expect, &existing) {
            (Expect::Absent, Some(_)) => return Err(Failure::new(code::EXISTS, format!("“{name}” already exists"))),
            (Expect::Revision(_), None) => return Err(Failure::new(CHANGED, "The file was removed on the device")),
            (Expect::Revision(r), Some(s)) if *r != revision(s) => return Err(Failure::new(CHANGED, "The file changed on the device")),
            _ => {}
        }
        let mode = existing.map_or(0o100644, |s| 0o100000 | (s.mode & 0o7777));
        let when = mtime.or_else(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs() as i64)).unwrap_or(0);
        let mut left = size;
        let sent = self
            .with_sync("Uploading", async |s| {
                s.send(&temporary, mode, when.clamp(0, u32::MAX as i64) as u32, |buffer| {
                    if job.is_cancelled() {
                        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Cancelled"));
                    }
                    let room = left.min(buffer.len() as u64) as usize;
                    let n = file.read(&mut buffer[..room])?;
                    left -= n as u64;
                    job.uploaded(size - left);
                    Ok(n)
                })
                .await
            })
            .await;
        let placed = match sent {
            Ok(()) => self.shell(&format!("mv -f -- {} {}", quote(&temporary), quote(path)), "Putting the upload in place").await,
            Err(error) => Err(error),
        };
        if let Err(error) = placed {
            let _ = self.shell(&format!("rm -f -- {}", quote(&temporary)), "Cleaning up").await;
            return Err(if job.is_cancelled() { Failure::cancelled() } else { error });
        }
        Ok(())
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        self.shell(&format!("mkdir -- {}", quote(path)), "Making the folder").await
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.shell(&format!("mv -- {} {}", quote(from), quote(to)), "Moving").await
    }

    async fn remove_file(&self, path: &str) -> Result<()> {
        self.shell(&format!("rm -f -- {}", quote(path)), "Deleting").await
    }

    async fn remove_dir(&self, path: &str) -> Result<()> {
        self.shell(&format!("rmdir -- {}", quote(path)), "Deleting the folder").await
    }

    async fn remove_tree(&self, path: &str) -> Result<bool> {
        self.shell(&format!("rm -rf -- {}", quote(path)), "Deleting").await.map(|()| true)
    }

    async fn copy(&self, from: &str, to: &str) -> Result<bool> {
        self.shell(&format!("cp -rp -- {} {}", quote(from), quote(to)), "Copying").await.map(|()| true)
    }

    async fn set_mtime(&self, path: &str, mtime: i64) -> Result<bool> {
        self.shell(&format!("TZ=UTC touch -c -m -t {} -- {}", touch_time(mtime), quote(path)), "Setting the time").await.map(|()| true)
    }
}

#[cfg(test)]
pub mod tests_support {
    /// `touch -t`'s `YYYYMMDDhhmm` and seconds, as Unix seconds (UTC).
    pub fn parse_touch(date: &str, seconds: &str) -> i64 {
        let n = |a: usize, b: usize| date[a..b].parse::<i64>().unwrap();
        let (y, m, d) = (n(0, 4), n(4, 6), n(6, 8));
        let y2 = if m <= 2 { y - 1 } else { y };
        let era = y2.div_euclid(400);
        let yoe = y2 - era * 400;
        let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
        let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
        days * 86_400 + n(8, 10) * 3600 + n(10, 12) * 60 + seconds.parse::<i64>().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_for_touch() {
        assert_eq!(touch_time(1_700_000_000), "202311142213.20");
        assert_eq!(touch_time(0), "197001010000.00");
    }
}
