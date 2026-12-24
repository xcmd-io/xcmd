//! Google Drive (API v3). Drive knows files by id, and a folder may hold
//! two files of one name: paths are mapped to ids from the listings (the
//! later of two names shown as `name (2)`). `version` is the revision.
//! Google Docs, Sheets and Slides have no bytes to read: they're listed,
//! and opened in the browser.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::json;
use xcmd_plugin_kit::connections::Store;
use xcmd_plugin_kit::server::{Expect, Meta, RemoteEntry, Session, CHANGED};
use xcmd_plugin_kit::{Failure, Job, Result};
use xcmd_protocol::code;

use crate::api::{failure, format_time, parse_time, Api};
use crate::oauth::{encode, Endpoints, Redirect};
use crate::Service;

const FOLDER: &str = "application/vnd.google-apps.folder";
const FIELDS: &str = "id,name,mimeType,size,modifiedTime,version";
/// Resumable upload parts: a multiple of 256 KiB.
const PART: u64 = 32 * 256 * 1024;

#[derive(Clone, Debug)]
struct Item {
    id: String,
    folder: bool,
    native: bool,
    size: u64,
    mtime: Option<i64>,
    version: String,
}

pub struct GoogleDrive {
    api: Arc<Api>,
    base: String,
    upload: String,
    /// Paths to items, from the listings.
    known: tokio::sync::Mutex<HashMap<String, Item>>,
}

impl Service for GoogleDrive {
    const STORE: Store = Store { id: "gdrive", label: "Google Drive" };
    const PROGRAM: &'static str = "xcmd-plugin-gdrive";
    const PACKAGE: &'static str = "gdrive";
    const BUILT_IN: Option<&'static str> = option_env!("XCMD_GDRIVE_CLIENT_ID");
    const BUILT_IN_SECRET: Option<&'static str> = option_env!("XCMD_GDRIVE_CLIENT_SECRET");
    const REQUIRES_CLIENT_SECRET: bool = true;
    const HELP: &'static str = "create one at console.cloud.google.com (enable the Google Drive API; Credentials → OAuth client ID → Desktop app), then enter its client ID in the connection's settings or in [plugin.gdrive] client_id. Its client secret is requested when needed.";
    type Session = GoogleDrive;

    fn endpoints() -> Endpoints {
        Endpoints {
            name: "Google Drive",
            authorize: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token: "https://oauth2.googleapis.com/token".into(),
            scope: "https://www.googleapis.com/auth/drive",
            redirect: Redirect::Loopback,
            extra: &[("access_type", "offline"), ("prompt", "consent")],
        }
    }

    fn session(api: Arc<Api>) -> GoogleDrive {
        GoogleDrive::with_base(api, "https://www.googleapis.com/drive/v3", "https://www.googleapis.com/upload/drive/v3")
    }
}

fn item(file: &serde_json::Value) -> Option<(String, Item)> {
    let mime = file["mimeType"].as_str().unwrap_or_default();
    let folder = mime == FOLDER;
    Some((
        file["name"].as_str()?.to_owned(),
        Item {
            id: file["id"].as_str()?.to_owned(),
            folder,
            native: !folder && mime.starts_with("application/vnd.google-apps."),
            size: file["size"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0),
            mtime: file["modifiedTime"].as_str().and_then(parse_time),
            version: file["version"].as_str().map(str::to_owned).unwrap_or_else(|| file["version"].to_string()),
        },
    ))
}

fn entry(name: &str, item: &Item) -> RemoteEntry {
    RemoteEntry { name: name.to_owned(), directory: item.folder, size: (!item.folder).then_some(item.size), mtime: item.mtime, link: false }
}

fn split(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some((parent, name)) => (parent, name),
        None => ("/", path),
    }
}

fn child(parent: &str, name: &str) -> String {
    format!("{}/{name}", parent.trim_end_matches('/'))
}

/// A Drive query's string literal.
fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

impl GoogleDrive {
    pub fn with_base(api: Arc<Api>, base: &str, upload: &str) -> GoogleDrive {
        GoogleDrive { api, base: base.trim_end_matches('/').to_owned(), upload: upload.trim_end_matches('/').to_owned(), known: Default::default() }
    }

    fn root() -> Item {
        Item { id: "root".into(), folder: true, native: false, size: 0, mtime: None, version: String::new() }
    }

    /// A folder's items, by the names shown (a second `a.txt` as
    /// `a.txt (2)`); they become known paths.
    async fn children(&self, path: &str, id: &str, job: Option<&Job>) -> Result<Vec<(String, Item)>> {
        let q = encode(&format!("{} in parents and trashed = false", literal(id)));
        let mut token = String::new();
        let mut out: Vec<(String, Item)> = Vec::new();
        loop {
            if let Some(job) = job {
                job.check()?;
            }
            let url = format!("{}/files?q={q}&fields=nextPageToken,files({FIELDS})&pageSize=1000&orderBy=name,createdTime{token}", self.base);
            let reply = self.api.json("GET", &url, None).await?;
            if !reply.ok() {
                return Err(failure(&reply, "Reading the folder"));
            }
            let page = reply.json();
            for (name, item) in page["files"].as_array().into_iter().flatten().filter_map(item) {
                let mut shown = name.clone();
                let mut n = 1;
                while out.iter().any(|(s, _)| *s == shown) {
                    n += 1;
                    shown = format!("{name} ({n})");
                }
                out.push((shown, item));
            }
            match page["nextPageToken"].as_str() {
                Some(next) => token = format!("&pageToken={}", encode(next)),
                None => break,
            }
        }
        let mut known = self.known.lock().await;
        let prefix = format!("{}/", path.trim_end_matches('/'));
        known.retain(|p, _| !(p.starts_with(&prefix) && !p[prefix.len()..].contains('/')));
        for (name, item) in &out {
            known.insert(child(path, name), item.clone());
        }
        Ok(out)
    }

    /// The item at `path`: from what's known, else by reading the folders
    /// on the way.
    async fn resolve(&self, path: &str) -> Result<Option<Item>> {
        if path.trim_matches('/').is_empty() {
            return Ok(Some(Self::root()));
        }
        if let Some(item) = self.known.lock().await.get(path) {
            return Ok(Some(item.clone()));
        }
        let (parent, name) = split(path);
        let Some(folder) = Box::pin(self.resolve(parent)).await? else { return Ok(None) };
        if !folder.folder {
            return Ok(None);
        }
        Ok(self.children(parent, &folder.id, None).await?.into_iter().find(|(n, _)| n == name).map(|(_, i)| i))
    }

    /// The item now (not as listed).
    async fn fresh(&self, id: &str) -> Result<Option<Item>> {
        let reply = self.api.json("GET", &format!("{}/files/{id}?fields={FIELDS}", self.base), None).await?;
        match reply.status {
            200 => Ok(item(&reply.json()).map(|(_, i)| i)),
            404 => Ok(None),
            _ => Err(failure(&reply, "Reading")),
        }
    }

    async fn forget(&self) {
        self.known.lock().await.clear();
    }

    async fn folder_id(&self, path: &str) -> Result<String> {
        match self.resolve(path).await? {
            Some(item) if item.folder => Ok(item.id),
            _ => Err(Failure::new(code::NOT_FOUND, "The folder doesn't exist")),
        }
    }
}

impl Session for GoogleDrive {
    async fn home(&self) -> Result<String> {
        Ok("/".into())
    }

    async fn list(&self, path: &str, job: &Job) -> Result<Vec<RemoteEntry>> {
        let id = self.folder_id(path).await?;
        Ok(self.children(path, &id, Some(job)).await?.iter().map(|(n, i)| entry(n, i)).collect())
    }

    async fn stat(&self, path: &str) -> Result<Option<RemoteEntry>> {
        let (_, name) = split(path);
        Ok(self.resolve(path).await?.map(|i| entry(name, &i)))
    }

    async fn read(&self, path: &str, offset: u64, length: u64, expected: Option<&str>) -> Result<(Meta, Vec<u8>)> {
        let listed = self.resolve(path).await?.ok_or_else(|| Failure::new(code::NOT_FOUND, "The file doesn't exist"))?;
        let now = self.fresh(&listed.id).await?.ok_or_else(|| Failure::new(code::NOT_FOUND, "The file doesn't exist"))?;
        if now.folder {
            return Err(Failure::new(code::UNSUPPORTED, "A folder can't be read as a file"));
        }
        if now.native {
            return Err(Failure::new(code::UNSUPPORTED, "Google Docs, Sheets and Slides open in the browser (drive.google.com)"));
        }
        let meta = Meta { size: now.size, revision: now.version.clone() };
        if expected.is_some_and(|e| e != meta.revision) {
            return Err(Failure::new(CHANGED, "The file changed in Google Drive"));
        }
        if length == 0 || offset >= meta.size {
            return Ok((meta, Vec::new()));
        }
        let end = (offset + length).min(meta.size) - 1;
        let reply = self.api.send("GET", &format!("{}/files/{}?alt=media", self.base, now.id), &[("Range", format!("bytes={offset}-{end}"))], None, true).await?;
        let bytes = match reply.status {
            206 => reply.body,
            200 => reply.body.get(offset as usize..=end as usize).unwrap_or_default().to_vec(),
            _ => return Err(failure(&reply, "Downloading")),
        };
        Ok((meta, bytes))
    }

    async fn write(&self, path: &str, mut file: std::fs::File, size: u64, expect: &Expect, mtime: Option<i64>, job: &Job) -> Result<()> {
        let (parent, name) = split(path);
        let existing = self.resolve(path).await?;
        // Drive has no conditional writes: checked here, just before.
        let (method, url, mut metadata) = match (expect, existing) {
            (Expect::Absent, Some(_)) => return Err(Failure::new(code::EXISTS, "The file already exists")),
            (Expect::Absent, None) => {
                let folder = self.folder_id(parent).await?;
                ("POST", format!("{}/files?uploadType=resumable&fields=id", self.upload), json!({ "name": name, "parents": [folder] }))
            }
            (Expect::Revision(r), Some(item)) => match self.fresh(&item.id).await? {
                Some(now) if now.version == *r => ("PATCH", format!("{}/files/{}?uploadType=resumable&fields=id", self.upload, item.id), json!({})),
                _ => return Err(Failure::new(CHANGED, "The file changed in Google Drive")),
            },
            (Expect::Revision(_), None) => return Err(Failure::new(CHANGED, "The file was removed in Google Drive")),
        };
        if let Some(mtime) = mtime {
            metadata["modifiedTime"] = json!(format_time(mtime));
        }
        let headers = [("Content-Type", "application/json; charset=UTF-8".to_owned()), ("X-Upload-Content-Length", size.to_string())];
        let started = self.api.send(method, &url, &headers, Some(metadata.to_string().into_bytes()), true).await?;
        if !started.ok() {
            return Err(failure(&started, "Uploading"));
        }
        let session = started.header("location").ok_or_else(|| Failure::new("http", "Uploading: no upload session"))?.to_owned();
        self.forget().await;
        if size == 0 {
            let reply = self.api.send("PUT", &session, &[("Content-Range", "bytes */0".into())], Some(Vec::new()), true).await?;
            return if reply.ok() { Ok(()) } else { Err(failure(&reply, "Uploading")) };
        }
        let mut offset = 0;
        while offset < size {
            job.check()?;
            let n = PART.min(size - offset);
            let bytes = crate::chunk(&mut file, n)?;
            let range = format!("bytes {offset}-{}/{size}", offset + n - 1);
            let reply = self.api.send("PUT", &session, &[("Content-Range", range)], Some(bytes), true).await?;
            // 308: the part arrived, more are wanted.
            if !reply.ok() && reply.status != 308 {
                return Err(failure(&reply, "Uploading"));
            }
            offset += n;
            job.uploaded(offset);
        }
        Ok(())
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        let (parent, name) = split(path);
        if self.resolve(path).await?.is_some() {
            return Err(Failure::new(code::EXISTS, "Something of that name exists already"));
        }
        let folder = self.folder_id(parent).await?;
        let reply = self.api.json("POST", &format!("{}/files?fields=id", self.base), Some(json!({ "name": name, "mimeType": FOLDER, "parents": [folder] }))).await?;
        self.forget().await;
        if reply.ok() { Ok(()) } else { Err(failure(&reply, "Making the folder")) }
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let item = self.resolve(from).await?.ok_or_else(|| Failure::new(code::NOT_FOUND, "It doesn't exist"))?;
        let ((old_parent, _), (new_parent, name)) = (split(from), split(to));
        let mut url = format!("{}/files/{}?fields=id", self.base, item.id);
        if old_parent != new_parent {
            let (old, new) = (self.folder_id(old_parent).await?, self.folder_id(new_parent).await?);
            url += &format!("&addParents={new}&removeParents={old}");
        }
        let reply = self.api.json("PATCH", &url, Some(json!({ "name": name }))).await?;
        self.forget().await;
        if reply.ok() { Ok(()) } else { Err(failure(&reply, "Moving")) }
    }

    /// To the trash (as Drive's own Delete does).
    async fn remove_file(&self, path: &str) -> Result<()> {
        let Some(item) = self.resolve(path).await? else { return Ok(()) };
        let reply = self.api.json("PATCH", &format!("{}/files/{}?fields=id", self.base, item.id), Some(json!({ "trashed": true }))).await?;
        self.forget().await;
        if reply.ok() { Ok(()) } else { Err(failure(&reply, "Deleting")) }
    }

    async fn remove_dir(&self, path: &str) -> Result<()> {
        self.remove_file(path).await
    }

    async fn remove_tree(&self, path: &str) -> Result<bool> {
        self.remove_file(path).await.map(|()| true)
    }

    /// Files on the server; folders through this computer.
    async fn copy(&self, from: &str, to: &str) -> Result<bool> {
        let Some(item) = self.resolve(from).await?.filter(|i| !i.folder) else { return Ok(false) };
        let (parent, name) = split(to);
        let folder = self.folder_id(parent).await?;
        let reply = self.api.json("POST", &format!("{}/files/{}/copy?fields=id", self.base, item.id), Some(json!({ "name": name, "parents": [folder] }))).await?;
        self.forget().await;
        if reply.ok() { Ok(true) } else { Err(failure(&reply, "Copying")) }
    }

    async fn set_mtime(&self, path: &str, mtime: i64) -> Result<bool> {
        let Some(item) = self.resolve(path).await? else { return Ok(false) };
        let reply = self.api.json("PATCH", &format!("{}/files/{}?fields=id", self.base, item.id), Some(json!({ "modifiedTime": format_time(mtime) }))).await?;
        self.forget().await;
        Ok(reply.ok())
    }
}
