//! OneDrive (personal, work and school) through Microsoft Graph: items by
//! path (`/root:/folder/file:`), eTags as revisions (`If-Match`), upload
//! sessions above 4 MB, server-side copies and moves.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use xcmd_plugin_kit::connections::Store;
use xcmd_plugin_kit::server::{Expect, Meta, RemoteEntry, Session, CHANGED};
use xcmd_plugin_kit::{Failure, Job, Result};
use xcmd_protocol::code;

use crate::api::{failure, format_time, parse_time, Api, Reply};
use crate::oauth::{encode, Endpoints, Redirect};
use crate::Service;

pub struct OneDrive {
    api: Arc<Api>,
    /// `https://graph.microsoft.com/v1.0/me/drive`.
    base: String,
}

/// The largest file uploaded in one request (Graph's limit).
const SIMPLE: u64 = 4 * 1024 * 1024;
/// Upload session parts: a multiple of 320 KiB.
const PART: u64 = 32 * 320 * 1024;
const SELECT: &str = "$select=id,name,size,folder,file,eTag,lastModifiedDateTime,fileSystemInfo";

impl Service for OneDrive {
    const STORE: Store = Store { id: "onedrive", label: "OneDrive" };
    const PROGRAM: &'static str = "xcmd-plugin-onedrive";
    const PACKAGE: &'static str = "onedrive";
    const BUILT_IN: Option<&'static str> = option_env!("XCMD_ONEDRIVE_CLIENT_ID");
    const HELP: &'static str = "register one at entra.microsoft.com (App registrations → New registration: personal and work accounts; Authentication → Mobile and desktop applications, redirect http://localhost; API permissions: Files.ReadWrite, offline_access), then put its Application (client) ID in the connection's settings or in [plugin.onedrive] client_id.";
    type Session = OneDrive;

    fn endpoints() -> Endpoints {
        Endpoints {
            name: "OneDrive",
            authorize: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize".into(),
            token: "https://login.microsoftonline.com/common/oauth2/v2.0/token".into(),
            scope: "Files.ReadWrite offline_access",
            redirect: Redirect::Loopback,
            extra: &[],
        }
    }

    fn session(api: Arc<Api>) -> OneDrive {
        OneDrive::with_base(api, "https://graph.microsoft.com/v1.0/me/drive")
    }
}

fn entry(item: &serde_json::Value) -> RemoteEntry {
    let directory = item.get("folder").is_some();
    let mtime = item["fileSystemInfo"]["lastModifiedDateTime"].as_str().or(item["lastModifiedDateTime"].as_str()).and_then(parse_time);
    RemoteEntry { name: item["name"].as_str().unwrap_or_default().to_owned(), directory, size: (!directory).then(|| item["size"].as_u64().unwrap_or(0)), mtime, link: false }
}

fn split(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some((parent, name)) => (parent, name),
        None => ("/", path),
    }
}

impl OneDrive {
    pub fn with_base(api: Arc<Api>, base: &str) -> OneDrive {
        OneDrive { api, base: base.trim_end_matches('/').to_owned() }
    }

    /// The item URL of `path`.
    fn item(&self, path: &str) -> String {
        if path.trim_matches('/').is_empty() {
            return format!("{}/root", self.base);
        }
        let encoded: Vec<String> = path.split('/').filter(|p| !p.is_empty()).map(encode).collect();
        format!("{}/root:/{}:", self.base, encoded.join("/"))
    }

    /// `parentReference.path` of a folder.
    fn parent_reference(path: &str) -> String {
        if path.trim_matches('/').is_empty() { "/drive/root:".into() } else { format!("/drive/root:{path}") }
    }

    async fn metadata(&self, path: &str) -> Result<Option<serde_json::Value>> {
        let reply = self.api.json("GET", &format!("{}?{SELECT}", self.item(path)), None).await?;
        match reply.status {
            200 => Ok(Some(reply.json())),
            404 => Ok(None),
            _ => Err(failure(&reply, "Reading")),
        }
    }

    async fn set_time(&self, path: &str, mtime: i64) -> Result<bool> {
        let reply = self.api.json("PATCH", &self.item(path), Some(json!({ "fileSystemInfo": { "lastModifiedDateTime": format_time(mtime) } }))).await?;
        Ok(reply.ok())
    }
}

fn conflict(reply: &Reply, expect: &Expect, what: &str) -> Failure {
    match (reply.status, expect) {
        (409, Expect::Absent) => Failure::new(code::EXISTS, "The file already exists"),
        (412, _) | (409, _) => Failure::new(CHANGED, "The file changed in OneDrive"),
        _ => failure(reply, what),
    }
}

impl Session for OneDrive {
    async fn home(&self) -> Result<String> {
        Ok("/".into())
    }

    async fn list(&self, path: &str, job: &Job) -> Result<Vec<RemoteEntry>> {
        let mut url = format!("{}/children?{SELECT}&$top=1000", self.item(path));
        let mut out = Vec::new();
        loop {
            job.check()?;
            let reply = self.api.json("GET", &url, None).await?;
            if !reply.ok() {
                return Err(failure(&reply, "Reading the folder"));
            }
            let page = reply.json();
            out.extend(page["value"].as_array().into_iter().flatten().map(entry));
            match page["@odata.nextLink"].as_str() {
                Some(next) => url = next.to_owned(),
                None => return Ok(out),
            }
        }
    }

    async fn stat(&self, path: &str) -> Result<Option<RemoteEntry>> {
        Ok(self.metadata(path).await?.map(|m| entry(&m)))
    }

    async fn read(&self, path: &str, offset: u64, length: u64, expected: Option<&str>) -> Result<(Meta, Vec<u8>)> {
        let item = self.metadata(path).await?.ok_or_else(|| Failure::new(code::NOT_FOUND, "The file doesn't exist"))?;
        if item.get("folder").is_some() {
            return Err(Failure::new(code::UNSUPPORTED, "A folder can't be read as a file"));
        }
        let meta = Meta { size: item["size"].as_u64().unwrap_or(0), revision: item["eTag"].as_str().unwrap_or_default().to_owned() };
        if expected.is_some_and(|e| e != meta.revision) {
            return Err(Failure::new(CHANGED, "The file changed in OneDrive"));
        }
        if length == 0 || offset >= meta.size {
            return Ok((meta, Vec::new()));
        }
        let end = (offset + length).min(meta.size) - 1;
        let reply = self.api.send("GET", &format!("{}/content", self.item(path)), &[("Range", format!("bytes={offset}-{end}"))], None, true).await?;
        let bytes = match reply.status {
            206 => reply.body,
            200 => reply.body.get(offset as usize..=end as usize).unwrap_or_default().to_vec(),
            _ => return Err(failure(&reply, "Downloading")),
        };
        Ok((meta, bytes))
    }

    async fn write(&self, path: &str, mut file: std::fs::File, size: u64, expect: &Expect, mtime: Option<i64>, job: &Job) -> Result<()> {
        let behavior = if *expect == Expect::Absent { "fail" } else { "replace" };
        let if_match: Vec<(&str, String)> = match expect {
            Expect::Revision(r) => vec![("If-Match", r.clone())],
            Expect::Absent => Vec::new(),
        };
        if size <= SIMPLE {
            let bytes = crate::chunk(&mut file, size)?;
            let mut headers = if_match.clone();
            headers.push(("Content-Type", "application/octet-stream".into()));
            let url = format!("{}/content?@microsoft.graph.conflictBehavior={behavior}", self.item(path));
            let reply = self.api.send("PUT", &url, &headers, Some(bytes), true).await?;
            if !reply.ok() {
                return Err(conflict(&reply, expect, "Uploading"));
            }
            if let Some(mtime) = mtime {
                let _ = self.set_time(path, mtime).await;
            }
            return Ok(());
        }
        let mut item = json!({ "@microsoft.graph.conflictBehavior": behavior });
        if let Some(mtime) = mtime {
            item["fileSystemInfo"] = json!({ "lastModifiedDateTime": format_time(mtime) });
        }
        let mut headers = if_match;
        headers.push(("Content-Type", "application/json".into()));
        let reply = self.api.send("POST", &format!("{}/createUploadSession", self.item(path)), &headers, Some(json!({ "item": item }).to_string().into_bytes()), true).await?;
        if !reply.ok() {
            return Err(conflict(&reply, expect, "Uploading"));
        }
        let upload = reply.json()["uploadUrl"].as_str().ok_or_else(|| Failure::new("http", "Uploading: no upload URL"))?.to_owned();
        let mut offset = 0;
        while offset < size {
            if job.is_cancelled() {
                let _ = self.api.send("DELETE", &upload, &[], None, false).await;
                return Err(Failure::cancelled());
            }
            let n = PART.min(size - offset);
            let bytes = crate::chunk(&mut file, n)?;
            let range = format!("bytes {offset}-{}/{size}", offset + n - 1);
            let reply = self.api.send("PUT", &upload, &[("Content-Range", range)], Some(bytes), false).await?;
            if !reply.ok() {
                return Err(conflict(&reply, expect, "Uploading"));
            }
            offset += n;
            job.uploaded(offset);
        }
        Ok(())
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        let (parent, name) = split(path);
        let body = json!({ "name": name, "folder": {}, "@microsoft.graph.conflictBehavior": "fail" });
        let reply = self.api.json("POST", &format!("{}/children", self.item(parent)), Some(body)).await?;
        match reply.status {
            200..=299 => Ok(()),
            409 => Err(Failure::new(code::EXISTS, "Something of that name exists already")),
            _ => Err(failure(&reply, "Making the folder")),
        }
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let (parent, name) = split(to);
        let body = json!({ "name": name, "parentReference": { "path": Self::parent_reference(parent) } });
        let reply = self.api.json("PATCH", &self.item(from), Some(body)).await?;
        match reply.status {
            200..=299 => Ok(()),
            409 => Err(Failure::new(code::EXISTS, "Destination already exists")),
            _ => Err(failure(&reply, "Moving")),
        }
    }

    async fn remove_file(&self, path: &str) -> Result<()> {
        let reply = self.api.json("DELETE", &self.item(path), None).await?;
        if reply.ok() || reply.status == 404 { Ok(()) } else { Err(failure(&reply, "Deleting")) }
    }

    async fn remove_dir(&self, path: &str) -> Result<()> {
        self.remove_file(path).await
    }

    async fn remove_tree(&self, path: &str) -> Result<bool> {
        self.remove_file(path).await.map(|()| true)
    }

    async fn copy(&self, from: &str, to: &str) -> Result<bool> {
        let (parent, name) = split(to);
        let body = json!({ "name": name, "parentReference": { "path": Self::parent_reference(parent) } });
        let reply = self.api.json("POST", &format!("{}/copy?@microsoft.graph.conflictBehavior=fail", self.item(from)), Some(body)).await?;
        if reply.status == 409 {
            return Err(Failure::new(code::EXISTS, "Destination already exists"));
        }
        if reply.status != 202 {
            return Err(failure(&reply, "Copying"));
        }
        // The copy runs on its own: its monitor says when it's done.
        let Some(monitor) = reply.header("location").map(str::to_owned) else { return Ok(true) };
        for _ in 0..1200 {
            let status = self.api.send("GET", &monitor, &[], None, false).await?;
            match status.json()["status"].as_str() {
                Some("completed") => return Ok(true),
                Some("failed") => return Err(Failure::new("http", "Copying: OneDrive couldn't copy it")),
                _ if status.status == 303 || status.status == 200 && status.json().get("id").is_some() => return Ok(true),
                _ => tokio::time::sleep(Duration::from_millis(500)).await,
            }
        }
        Err(Failure::new("busy", "Copying: OneDrive is still copying; look again later"))
    }

    async fn set_mtime(&self, path: &str, mtime: i64) -> Result<bool> {
        self.set_time(path, mtime).await
    }
}
