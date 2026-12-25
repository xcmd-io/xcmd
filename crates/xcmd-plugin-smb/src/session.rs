//! A connected SMB server: paths are `/share/folder/file`; `/` lists the
//! shares.

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::sync::{Arc, Mutex};

use smb2::rpc::srvsvc::{STYPE_DISKTREE, STYPE_SPECIAL};
use smb2::pack::FileTime;
use smb2::{DfsTargetPolicy, ErrorKind, FileTimes, RenameOptions, SmbClient, Tree};
use xcmd_plugin_kit::server::{Expect, Meta, RemoteEntry, Session, CHANGED};
use xcmd_plugin_kit::ssh::tunnel::Forward;
use xcmd_plugin_kit::{Failure, Job, Result};
use xcmd_protocol::code;

/// Ticks of 100 ns from 1601 to 1970.
const EPOCH_TICKS: u64 = 116_444_736_000_000_000;

pub fn unix(ticks: u64) -> Option<i64> {
    (ticks > EPOCH_TICKS).then(|| ((ticks - EPOCH_TICKS) / 10_000_000) as i64)
}

pub fn ticks(unix: i64) -> u64 {
    (unix.max(0) as u64) * 10_000_000 + EPOCH_TICKS
}

pub fn failure(error: smb2::Error, what: &str) -> Failure {
    let code = match error.kind() {
        ErrorKind::NotFound => code::NOT_FOUND,
        ErrorKind::DfsTargetNotAllowed => {
            return Failure::new("dfs", format!("{what}: it is on another server (a DFS link). Open the folder it is in to sign in there."));
        }
        ErrorKind::AccessDenied | ErrorKind::AuthRequired | ErrorKind::SigningRequired => code::ACCESS_DENIED,
        ErrorKind::AlreadyExists => code::EXISTS,
        ErrorKind::Cancelled => code::CANCELLED,
        ErrorKind::SharingViolation => "in_use",
        ErrorKind::DiskFull => "full",
        _ => "io",
    };
    Failure::new(code, format!("{what}: {error}"))
}

/// A path's share and the rest (`docs\a.txt` as `docs/a.txt`).
pub fn split(path: &str) -> Option<(&str, &str)> {
    let path = path.trim_start_matches('/');
    if path.is_empty() {
        return None;
    }
    Some(path.split_once('/').unwrap_or((path, "")))
}

/// The servers DFS links may lead to: signing in there gives them the
/// password (hashed), so the user allows each.
#[derive(Clone, Default)]
pub struct Onward(Arc<Mutex<(BTreeSet<String>, Option<String>)>>);

impl Onward {
    pub fn new(allowed: &[String]) -> Self {
        Self(Arc::new(Mutex::new((allowed.iter().map(|s| s.to_lowercase()).collect(), None))))
    }

    pub fn policy(&self) -> DfsTargetPolicy {
        let onward = self.clone();
        DfsTargetPolicy::Ask(Arc::new(move |to| onward.may(&to.target)))
    }

    /// Whether it may go to `server`; if not, that is kept for the question.
    fn may(&self, server: &str) -> bool {
        let mut state = self.0.lock().unwrap();
        let may = state.0.contains(server);
        if !may {
            state.1 = Some(server.to_owned());
        }
        may
    }
}

struct State {
    client: SmbClient,
    trees: HashMap<String, Tree>,
}

pub struct Smb {
    state: tokio::sync::Mutex<State>,
    /// The way to it through an SSH server, kept while this is used.
    _forward: Option<Forward>,
    onward: Onward,
}

/// A file's revision: its size and last write time.
fn revision(size: u64, modified: u64) -> String {
    format!("{size}:{modified}")
}

fn folder(name: &str) -> RemoteEntry {
    RemoteEntry { name: name.to_owned(), directory: true, ..Default::default() }
}

impl State {
    async fn tree(&mut self, share: &str) -> Result<Tree> {
        if let Some(tree) = self.trees.get(share) {
            return Ok(tree.clone());
        }
        let tree = self.client.connect_share(share).await.map_err(|e| failure(e, &format!("Opening share “{share}”")))?;
        self.trees.insert(share.to_owned(), tree.clone());
        Ok(tree)
    }

    /// The item at `path`, and whether it is a link (a junction or symbolic
    /// link): then its size, time and kind are those of what it leads to, if
    /// that is there.
    async fn stat(&mut self, path: &str) -> Result<Option<(smb2::FileInfo, bool)>> {
        let Some((share, rest)) = split(path) else { return Ok(None) };
        let mut tree = match self.tree(share).await {
            Ok(tree) => tree,
            Err(error) if error.code == code::NOT_FOUND => return Ok(None),
            Err(error) => return Err(error),
        };
        if rest.is_empty() {
            return Ok(None);
        }
        let mut info = match self.client.stat(&mut tree, rest).await {
            Ok(info) => info,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(failure(e, "Reading")),
        };
        let link = info.is_link();
        if link {
            match self.client.open_file_reader(&tree, rest).await {
                Ok(reader) => {
                    info = reader.info().clone();
                    let _ = reader.close().await;
                }
                Err(e) if e.kind() == ErrorKind::IsADirectory => info.is_directory = true,
                Err(_) => {}
            }
        }
        Ok(Some((info, link)))
    }

    /// Sets a file's last write time, and its change time with it (some
    /// servers apply neither without the other).
    async fn set_mtime(&mut self, path: &str, mtime: i64) -> Result<bool> {
        let Some((share, rest)) = split(path) else { return Ok(false) };
        let tree = self.tree(share).await?;
        let time = FileTime(ticks(mtime));
        Ok(self.client.set_times(&tree, rest, FileTimes::new().set_modified(time).set_changed(time)).await.is_ok())
    }

    /// Removes the link at `path`, never what it leads to; false if it isn't
    /// a link. (A listing doesn't always tell: Samba shows a symbolic link
    /// as what it leads to.)
    async fn remove_link(&mut self, path: &str) -> Result<bool> {
        let (share, rest) = split(path).unwrap_or_default();
        if rest.is_empty() {
            return Ok(false);
        }
        let mut tree = self.tree(share).await?;
        if !self.client.stat(&mut tree, rest).await.map_err(|e| failure(e, "Deleting"))?.is_link() {
            return Ok(false);
        }
        self.client.delete_link(&tree, rest).await.map_err(|e| failure(e, "Deleting the link"))?;
        Ok(true)
    }
}

impl Smb {
    pub fn new(client: SmbClient, forward: Option<Forward>, onward: Onward) -> Smb {
        Smb { state: tokio::sync::Mutex::new(State { client, trees: HashMap::new() }), _forward: forward, onward }
    }

    /// The shares to show: disk shares, not the administrative ones (`C$`).
    pub async fn shares(&self) -> Result<Vec<String>> {
        let mut state = self.state.lock().await;
        let shares = state.client.list_shares().await.map_err(|e| failure(e, "Listing the shares"))?;
        Ok(shares.into_iter().filter(|s| s.share_type & 0xff == STYPE_DISKTREE && s.share_type & STYPE_SPECIAL == 0 && !s.name.ends_with('$')).map(|s| s.name).collect())
    }
}

impl Session for Smb {
    async fn home(&self) -> Result<String> {
        Ok("/".into())
    }

    async fn list(&self, path: &str, _: &Job) -> Result<Vec<RemoteEntry>> {
        let Some((share, rest)) = split(path) else {
            return Ok(self.shares().await?.iter().map(|s| folder(s)).collect());
        };
        let mut state = self.state.lock().await;
        let mut tree = state.tree(share).await?;
        let entries = state.client.list_directory(&mut tree, rest).await.map_err(|e| failure(e, "Reading the folder"))?;
        Ok(entries
            .into_iter()
            .filter(|e| e.name != "." && e.name != "..")
            .map(|e| RemoteEntry { link: e.is_link(), name: e.name, directory: e.is_directory, size: (!e.is_directory).then_some(e.size), mtime: unix(e.modified.0) })
            .collect())
    }

    async fn stat(&self, path: &str) -> Result<Option<RemoteEntry>> {
        let Some((share, rest)) = split(path) else { return Ok(Some(folder(""))) };
        let mut state = self.state.lock().await;
        if rest.is_empty() {
            return Ok(match state.tree(share).await {
                Ok(_) => Some(folder(share)),
                Err(error) if error.code == code::NOT_FOUND || error.code == code::ACCESS_DENIED => None,
                Err(error) => return Err(error),
            });
        }
        let name = rest.rsplit('/').next().unwrap_or(rest).to_owned();
        Ok(state.stat(path).await?.map(|(i, link)| RemoteEntry { name, directory: i.is_directory, size: (!i.is_directory).then_some(i.size), mtime: unix(i.modified.0), link }))
    }

    async fn read(&self, path: &str, offset: u64, length: u64, expected: Option<&str>) -> Result<(Meta, Vec<u8>)> {
        let mut state = self.state.lock().await;
        let (info, _) = state.stat(path).await?.ok_or_else(|| Failure::new(code::NOT_FOUND, "The file doesn't exist"))?;
        if info.is_directory {
            return Err(Failure::new(code::UNSUPPORTED, "A folder can't be read as a file"));
        }
        let meta = Meta { size: info.size, revision: revision(info.size, info.modified.0) };
        if expected.is_some_and(|e| e != meta.revision) {
            return Err(Failure::new(CHANGED, "The file changed on the server"));
        }
        if length == 0 || offset >= meta.size {
            return Ok((meta, Vec::new()));
        }
        let (share, rest) = split(path).unwrap();
        let tree = state.tree(share).await?;
        let reader = state.client.open_file_reader(&tree, rest).await.map_err(|e| failure(e, "Opening the file"))?;
        let bytes = reader.read_at(offset, length.min(meta.size - offset)).await.map_err(|e| failure(e, "Reading"));
        let _ = reader.close().await;
        Ok((meta, bytes?))
    }

    async fn write(&self, path: &str, mut file: std::fs::File, size: u64, expect: &Expect, mtime: Option<i64>, job: &Job) -> Result<()> {
        let (share, rest) = split(path).filter(|(_, r)| !r.is_empty()).ok_or_else(|| Failure::new(code::INVALID_PATH, "Files go in a share"))?;
        let (parent, name) = rest.rsplit_once('/').unwrap_or(("", rest));
        let temporary = if parent.is_empty() { format!(".{name}.xcmd-part") } else { format!("{parent}/.{name}.xcmd-part") };
        let mut state = self.state.lock().await;
        let existing = state.stat(path).await?;
        match (expect, &existing) {
            (Expect::Absent, Some(_)) => return Err(Failure::new(code::EXISTS, format!("“{name}” already exists"))),
            (Expect::Revision(_), None) => return Err(Failure::new(CHANGED, "The file was removed on the server")),
            (Expect::Revision(r), Some((i, _))) if *r != revision(i.size, i.modified.0) => return Err(Failure::new(CHANGED, "The file changed on the server")),
            _ => {}
        }
        let tree = state.tree(share).await?;
        let mut writer = state.client.create_file_writer_exclusive(&tree, &temporary).await.map_err(|e| failure(e, "Uploading"))?;
        let mut buffer = vec![0; 1024 * 1024];
        let mut sent = 0;
        let upload: Result<()> = async {
            while sent < size {
                job.check()?;
                let n = file.read(&mut buffer)?;
                if n == 0 {
                    return Err(Failure::new("io", "The staged file is shorter than its size"));
                }
                writer.write_chunk(&buffer[..n]).await.map_err(|e| failure(e, "Uploading"))?;
                sent += n as u64;
                job.uploaded(sent);
            }
            Ok(())
        }
        .await;
        let finished = match upload {
            Ok(()) => writer.finish().await.map(drop).map_err(|e| failure(e, "Uploading")),
            Err(error) => {
                let _ = writer.abort().await;
                Err(error)
            }
        };
        let placed = match finished {
            Ok(()) => {
                // Replaced in one step: there is always the old one or the new.
                let options = RenameOptions::new().replace_if_exists(existing.is_some());
                state.client.rename_with(&tree, &temporary, rest, options).await.map_err(|e| failure(e, "Renaming the upload into place"))
            }
            Err(error) => Err(error),
        };
        if let Err(error) = placed {
            let _ = state.client.delete_file(&tree, &temporary).await;
            return Err(error);
        }
        if let Some(mtime) = mtime {
            let _ = state.set_mtime(path, mtime).await;
        }
        Ok(())
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        let (share, rest) = split(path).filter(|(_, r)| !r.is_empty()).ok_or_else(|| Failure::new(code::UNSUPPORTED, "Shares are made on the server"))?;
        let mut state = self.state.lock().await;
        let tree = state.tree(share).await?;
        state.client.create_directory(&tree, rest).await.map_err(|e| failure(e, "Making the folder"))
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let ((share, a), (other, b)) = (split(from).unwrap_or_default(), split(to).unwrap_or_default());
        if share != other || a.is_empty() || b.is_empty() {
            return Err(Failure::new(code::UNSUPPORTED, "Items move within a share; between shares they are copied"));
        }
        let mut state = self.state.lock().await;
        let tree = state.tree(share).await?;
        state.client.rename(&tree, a, b).await.map_err(|e| failure(e, "Renaming"))
    }

    async fn remove_file(&self, path: &str) -> Result<()> {
        let (share, rest) = split(path).unwrap_or_default();
        let mut state = self.state.lock().await;
        if state.remove_link(path).await? {
            return Ok(());
        }
        let tree = state.tree(share).await?;
        state.client.delete_file(&tree, rest).await.map_err(|e| failure(e, "Deleting"))
    }

    async fn remove_dir(&self, path: &str) -> Result<()> {
        let (share, rest) = split(path).filter(|(_, r)| !r.is_empty()).ok_or_else(|| Failure::new(code::UNSUPPORTED, "Shares are removed on the server"))?;
        let mut state = self.state.lock().await;
        let tree = state.tree(share).await?;
        state.client.delete_directory(&tree, rest).await.map_err(|e| failure(e, "Deleting the folder"))
    }

    async fn remove_tree(&self, path: &str) -> Result<bool> {
        self.state.lock().await.remove_link(path).await
    }

    fn refused_server(&self) -> Option<String> {
        self.onward.0.lock().unwrap().1.take()
    }

    fn allow_server(&self, server: &str) {
        self.onward.0.lock().unwrap().0.insert(server.to_lowercase());
    }

    async fn copy(&self, from: &str, to: &str) -> Result<bool> {
        let ((share, a), (other, b)) = (split(from).unwrap_or_default(), split(to).unwrap_or_default());
        let mut state = self.state.lock().await;
        // Files within a share, on the server (FSCTL_SRV_COPYCHUNK).
        if share != other || a.is_empty() || state.stat(from).await?.is_none_or(|(i, _)| i.is_directory) {
            return Ok(false);
        }
        let tree = state.tree(share).await?;
        match state.client.server_side_copy_file(&tree, a, b).await {
            Ok(_) => Ok(true),
            // Not here, or the server answered what the client can't read:
            // through this computer, without what was begun.
            Err(_) => {
                let _ = state.client.delete_file(&tree, b).await;
                Ok(false)
            }
        }
    }

    async fn set_mtime(&self, path: &str, mtime: i64) -> Result<bool> {
        let mut state = self.state.lock().await;
        // Files only: a folder can't be opened for writing its data.
        if state.stat(path).await?.is_none_or(|(i, _)| i.is_directory) {
            return Ok(false);
        }
        state.set_mtime(path, mtime).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_paths() {
        assert_eq!(unix(ticks(1_700_000_000)), Some(1_700_000_000));
        assert_eq!(unix(0), None);
        assert_eq!(split("/docs/a/b.txt"), Some(("docs", "a/b.txt")));
        assert_eq!(split("/docs"), Some(("docs", "")));
        assert_eq!(split("/"), None);
    }

    #[test]
    fn links_lead_only_to_servers_that_were_allowed() {
        let onward = Onward::new(&["FS01".into()]);
        assert!(onward.may("fs01"));
        assert_eq!(onward.0.lock().unwrap().1, None);
        assert!(!onward.may("evil.example.com"));
        assert_eq!(onward.0.lock().unwrap().1.take().as_deref(), Some("evil.example.com"));
    }
}
