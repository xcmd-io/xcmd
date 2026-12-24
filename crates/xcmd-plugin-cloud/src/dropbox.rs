//! Dropbox (API v2): paths as they are, `rev` as revisions (downloads of
//! exactly that rev, uploads in `update` mode), upload sessions above 8 MB.

use std::sync::Arc;

use serde_json::json;
use xcmd_plugin_kit::connections::Store;
use xcmd_plugin_kit::server::{Expect, Meta, RemoteEntry, Session, CHANGED};
use xcmd_plugin_kit::{Failure, Job, Result};
use xcmd_protocol::code;

use crate::api::{failure, format_time, parse_time, Api, Reply};
use crate::oauth::{Endpoints, Redirect};
use crate::Service;

pub struct Dropbox {
    api: Arc<Api>,
    /// `https://api.dropboxapi.com/2`.
    rpc: String,
    /// `https://content.dropboxapi.com/2`.
    content: String,
}

/// Files up to this size go in one request; bigger ones in parts of it.
const PART: u64 = 8 * 1024 * 1024;

impl Service for Dropbox {
    const STORE: Store = Store { id: "dropbox", label: "Dropbox" };
    const PROGRAM: &'static str = "xcmd-plugin-dropbox";
    const PACKAGE: &'static str = "dropbox";
    const BUILT_IN: Option<&'static str> = option_env!("XCMD_DROPBOX_CLIENT_ID");
    const HELP: &'static str = "create one at dropbox.com/developers/apps (Scoped access, Full Dropbox; Permissions: files.metadata.read, files.content.read, files.content.write), then put its App key in the connection's settings or in [plugin.dropbox] client_id.";
    type Session = Dropbox;

    fn endpoints() -> Endpoints {
        Endpoints {
            name: "Dropbox",
            authorize: "https://www.dropbox.com/oauth2/authorize".into(),
            token: "https://api.dropboxapi.com/oauth2/token".into(),
            scope: "",
            redirect: Redirect::Paste,
            extra: &[("token_access_type", "offline")],
        }
    }

    fn session(api: Arc<Api>) -> Dropbox {
        Dropbox::with_base(api, "https://api.dropboxapi.com/2", "https://content.dropboxapi.com/2")
    }
}

/// JSON for the `Dropbox-API-Arg` header: non-ASCII as `\uXXXX`.
pub fn header_json(value: &serde_json::Value) -> String {
    let mut out = String::new();
    for c in value.to_string().chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// The API's path: `""` for the root.
fn api_path(path: &str) -> String {
    if path.trim_matches('/').is_empty() { String::new() } else { path.to_owned() }
}

fn entry(item: &serde_json::Value) -> Option<RemoteEntry> {
    let tag = item[".tag"].as_str()?;
    let directory = tag == "folder";
    if tag == "deleted" {
        return None;
    }
    let mtime = item["client_modified"].as_str().or(item["server_modified"].as_str()).and_then(parse_time);
    Some(RemoteEntry { name: item["name"].as_str()?.to_owned(), directory, size: (!directory).then(|| item["size"].as_u64().unwrap_or(0)), mtime, link: false })
}

/// A 409's error tag (`path/not_found/`, `path/conflict/file/`).
fn summary(reply: &Reply) -> String {
    reply.json()["error_summary"].as_str().unwrap_or_default().to_owned()
}

impl Dropbox {
    pub fn with_base(api: Arc<Api>, rpc: &str, content: &str) -> Dropbox {
        Dropbox { api, rpc: rpc.trim_end_matches('/').to_owned(), content: content.trim_end_matches('/').to_owned() }
    }

    async fn call(&self, endpoint: &str, body: serde_json::Value) -> Result<Reply> {
        self.api.json("POST", &format!("{}/{endpoint}", self.rpc), Some(body)).await
    }

    async fn metadata(&self, path: &str) -> Result<Option<serde_json::Value>> {
        let reply = self.call("files/get_metadata", json!({ "path": api_path(path) })).await?;
        match reply.status {
            200 => Ok(Some(reply.json())),
            409 if summary(&reply).contains("not_found") => Ok(None),
            _ => Err(failure(&reply, "Reading")),
        }
    }

    /// A content request (`files/upload`…) with its argument in the header.
    async fn content(&self, endpoint: &str, arg: serde_json::Value, headers: &[(&str, String)], body: Option<Vec<u8>>) -> Result<Reply> {
        let mut all = vec![("Dropbox-API-Arg", header_json(&arg))];
        if body.is_some() {
            all.push(("Content-Type", "application/octet-stream".into()));
        }
        all.extend(headers.iter().cloned());
        self.api.send("POST", &format!("{}/{endpoint}", self.content), &all, body, true).await
    }
}

fn written(reply: Reply, expect: &Expect) -> Result<()> {
    if reply.ok() {
        return Ok(());
    }
    if reply.status == 409 && summary(&reply).contains("conflict") {
        return Err(match expect {
            Expect::Absent => Failure::new(code::EXISTS, "The file already exists"),
            Expect::Revision(_) => Failure::new(CHANGED, "The file changed in Dropbox"),
        });
    }
    Err(failure(&reply, "Uploading"))
}

impl Session for Dropbox {
    async fn home(&self) -> Result<String> {
        Ok("/".into())
    }

    async fn list(&self, path: &str, job: &Job) -> Result<Vec<RemoteEntry>> {
        let mut reply = self.call("files/list_folder", json!({ "path": api_path(path), "limit": 2000 })).await?;
        let mut out = Vec::new();
        loop {
            job.check()?;
            if !reply.ok() {
                return Err(if summary(&reply).contains("not_found") { Failure::new(code::NOT_FOUND, "The folder doesn't exist") } else { failure(&reply, "Reading the folder") });
            }
            let page = reply.json();
            out.extend(page["entries"].as_array().into_iter().flatten().filter_map(entry));
            if !page["has_more"].as_bool().unwrap_or(false) {
                return Ok(out);
            }
            reply = self.call("files/list_folder/continue", json!({ "cursor": page["cursor"] })).await?;
        }
    }

    async fn stat(&self, path: &str) -> Result<Option<RemoteEntry>> {
        if path.trim_matches('/').is_empty() {
            return Ok(Some(RemoteEntry { directory: true, ..Default::default() }));
        }
        Ok(self.metadata(path).await?.and_then(|m| entry(&m)))
    }

    async fn read(&self, path: &str, offset: u64, length: u64, expected: Option<&str>) -> Result<(Meta, Vec<u8>)> {
        let item = self.metadata(path).await?.ok_or_else(|| Failure::new(code::NOT_FOUND, "The file doesn't exist"))?;
        if item[".tag"] != "file" {
            return Err(Failure::new(code::UNSUPPORTED, "A folder can't be read as a file"));
        }
        let meta = Meta { size: item["size"].as_u64().unwrap_or(0), revision: item["rev"].as_str().unwrap_or_default().to_owned() };
        if expected.is_some_and(|e| e != meta.revision) {
            return Err(Failure::new(CHANGED, "The file changed in Dropbox"));
        }
        if length == 0 || offset >= meta.size {
            return Ok((meta, Vec::new()));
        }
        let end = (offset + length).min(meta.size) - 1;
        // That revision exactly, whatever the file is now.
        let reply = self.content("files/download", json!({ "path": format!("rev:{}", meta.revision) }), &[("Range", format!("bytes={offset}-{end}"))], None).await?;
        let bytes = match reply.status {
            206 => reply.body,
            200 => reply.body.get(offset as usize..=end as usize).unwrap_or_default().to_vec(),
            409 => return Err(Failure::new(CHANGED, "The file changed in Dropbox")),
            _ => return Err(failure(&reply, "Downloading")),
        };
        Ok((meta, bytes))
    }

    async fn write(&self, path: &str, mut file: std::fs::File, size: u64, expect: &Expect, mtime: Option<i64>, job: &Job) -> Result<()> {
        let mut commit = json!({
            "path": path,
            "mode": match expect { Expect::Absent => json!({ ".tag": "add" }), Expect::Revision(r) => json!({ ".tag": "update", "update": r }) },
            "autorename": false,
            "mute": true,
            "strict_conflict": true,
        });
        if let Some(mtime) = mtime {
            commit["client_modified"] = json!(format_time(mtime));
        }
        if size <= PART {
            let bytes = crate::chunk(&mut file, size)?;
            return written(self.content("files/upload", commit, &[], Some(bytes)).await?, expect);
        }
        let first = crate::chunk(&mut file, PART)?;
        let started = self.content("files/upload_session/start", json!({ "close": false }), &[], Some(first)).await?;
        if !started.ok() {
            return Err(failure(&started, "Uploading"));
        }
        let session = started.json()["session_id"].clone();
        let mut offset = PART;
        job.uploaded(offset);
        while size - offset > PART {
            job.check()?;
            let bytes = crate::chunk(&mut file, PART)?;
            let reply = self.content("files/upload_session/append_v2", json!({ "cursor": { "session_id": session, "offset": offset }, "close": false }), &[], Some(bytes)).await?;
            if !reply.ok() {
                return Err(failure(&reply, "Uploading"));
            }
            offset += PART;
            job.uploaded(offset);
        }
        job.check()?;
        let last = crate::chunk(&mut file, size - offset)?;
        let reply = self.content("files/upload_session/finish", json!({ "cursor": { "session_id": session, "offset": offset }, "commit": commit }), &[], Some(last)).await?;
        written(reply, expect)
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        let reply = self.call("files/create_folder_v2", json!({ "path": path, "autorename": false })).await?;
        match reply.status {
            200 => Ok(()),
            409 if summary(&reply).contains("conflict") => Err(Failure::new(code::EXISTS, "Something of that name exists already")),
            _ => Err(failure(&reply, "Making the folder")),
        }
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let reply = self.call("files/move_v2", json!({ "from_path": from, "to_path": to, "autorename": false })).await?;
        match reply.status {
            200 => Ok(()),
            409 if summary(&reply).contains("conflict") => Err(Failure::new(code::EXISTS, "Destination already exists")),
            _ => Err(failure(&reply, "Moving")),
        }
    }

    async fn remove_file(&self, path: &str) -> Result<()> {
        let reply = self.call("files/delete_v2", json!({ "path": path })).await?;
        if reply.ok() || summary(&reply).contains("not_found") { Ok(()) } else { Err(failure(&reply, "Deleting")) }
    }

    async fn remove_dir(&self, path: &str) -> Result<()> {
        self.remove_file(path).await
    }

    async fn remove_tree(&self, path: &str) -> Result<bool> {
        self.remove_file(path).await.map(|()| true)
    }

    async fn copy(&self, from: &str, to: &str) -> Result<bool> {
        let reply = self.call("files/copy_v2", json!({ "from_path": from, "to_path": to, "autorename": false })).await?;
        match reply.status {
            200 => Ok(true),
            409 if summary(&reply).contains("conflict") => Err(Failure::new(code::EXISTS, "Destination already exists")),
            _ => Err(failure(&reply, "Copying")),
        }
    }

    /// Dropbox keeps a file's time only as it is uploaded.
    async fn set_mtime(&self, _: &str, _: i64) -> Result<bool> {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_json_is_ascii() {
        assert_eq!(header_json(&json!({ "path": "/Ümlaut 😀" })), r#"{"path":"/\u00dcmlaut \ud83d\ude00"}"#);
    }
}
