use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use russh::client;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use xcmd_protocol::{
    code, group, op, Choice, ColumnDef, ColumnType, Entry, ItemInfo, Kind, NameRules, PluginInfo, PropChange, PropDecl, PropItem,
    PropType, PropValue, Request, Response, Root, UploadProgress, Value, MAX_READ_BYTES, MAX_WRITE_BYTES, PROTOCOL_VERSION,
};

use crate::connections::{self, Connection};

/// The drive menu's New connection… (`root_action`).
const NEW_CONNECTION: &str = "new-connection";
use crate::{send, Copying, Failure, Job, Result};

pub(crate) const TIMEOUT: Duration = Duration::from_secs(30);
pub type Writes = Mutex<HashMap<u64, StagedWrite>>;

pub fn info() -> PluginInfo {
    PluginInfo {
        props: props_decls(),
        // The saved connections: where each goes, and whether its server's
        // key is trusted yet (it's asked on the first connection).
        layouts: Vec::new(),
        root_item_icon: None,
        root_columns: vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef { width: Some(160.0), ..ColumnDef::new("address", "Address", ColumnType::Text) },
            ColumnDef { width: Some(76.0), ..ColumnDef::new("server_key", "Server key", ColumnType::Text) },
            ColumnDef { width: Some(104.0), ..ColumnDef::new("login", "Login", ColumnType::Text) },
        ],
        name: "SFTP".into(),
        version: Some(option_env!("XCMD_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")).into()),
        protocol: PROTOCOL_VERSION,
        sep: "/".into(),
        home: String::new(),
        root_name: Some("SFTP".into()),
        root_icon: Some(xcmd_protocol::root_icon::TERMINAL.into()),
        columns: vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef::new("ext", "Ext", ColumnType::Ext),
            ColumnDef::new("size", "Size", ColumnType::Size),
            ColumnDef::new("modified", "Modified", ColumnType::DateTime),
            // Permissions as `ls` shows them; shown when the user wants it.
            ColumnDef { width: Some(84.0), visible: false, ..ColumnDef::new("attrs", "Attributes", ColumnType::Text) },
        ],
        ops: [
            op::ROOTS,
            op::REORDER,
            op::READ,
            op::WRITE,
            op::REMOVE_IF_REVISION,
            op::MKDIR,
            op::RENAME,
            op::DELETE,
            op::COPY,
            op::MOVE,
            op::SHELL,
            op::MTIME,
            op::PROPS,
            op::SET_PROPS,
        ]
        .map(String::from)
        .to_vec(),
        names: NameRules::basic("/"),
        local: false,
        container: None,
        package: Some("sftp".into()),
        contribution: Some("files".into()),
        roles: vec!["filesystem".into()],
        actions: Vec::new(),
    }
}

impl From<russh_sftp::client::error::Error> for Failure {
    fn from(error: russh_sftp::client::error::Error) -> Self {
        let code = match &error {
            russh_sftp::client::error::Error::Status(status) => match status.status_code {
                StatusCode::NoSuchFile => code::NOT_FOUND,
                StatusCode::PermissionDenied => code::ACCESS_DENIED,
                StatusCode::OpUnsupported => code::UNSUPPORTED,
                _ => "sftp",
            },
            _ => "sftp",
        };
        Self::new(code, error.to_string())
    }
}

pub(crate) async fn network<T>(
    future: impl std::future::Future<Output = std::result::Result<T, russh::Error>>,
) -> Result<T> {
    tokio::time::timeout(TIMEOUT, future)
        .await
        .map_err(|_| Failure::new("connection", "SSH operation timed out"))?
        .map_err(|error| Failure::new("connection", error.to_string()))
}

struct ServerKey {
    keys: mpsc::UnboundedSender<(String, oneshot::Sender<bool>)>,
    accepted: Option<String>,
    /// Set once the server says it is OpenSSH.
    openssh: Arc<AtomicBool>,
}

impl client::Handler for ServerKey {
    type Error = russh::Error;

    async fn kex_done(
        &mut self,
        _: Option<&[u8]>,
        _: &russh::Names,
        session: &mut client::Session,
    ) -> std::result::Result<(), Self::Error> {
        let id = String::from_utf8_lossy(session.remote_sshid()).into_owned();
        self.openssh.store(id.contains("OpenSSH"), Ordering::Relaxed);
        Ok(())
    }

    async fn check_server_key(
        &mut self,
        key: &russh::keys::PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        let fingerprint = key
            .public_key()
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string();
        // Re-keying must not replace the key approved at initial connection.
        if let Some(accepted) = &self.accepted {
            return Ok(accepted == &fingerprint);
        }
        let (reply, receiver) = oneshot::channel();
        if self.keys.send((fingerprint.clone(), reply)).is_err() {
            return Ok(false);
        }
        let accepted = receiver.await.unwrap_or(false);
        if accepted {
            self.accepted = Some(fingerprint);
        }
        Ok(accepted)
    }
}

struct Session {
    ssh: client::Handle<ServerKey>,
    sftp: SftpSession,
    connection: Connection,
    /// The server is OpenSSH (see [`make_link`]).
    openssh: Arc<AtomicBool>,
}

#[derive(Default)]
pub struct Clients {
    sessions: AsyncMutex<HashMap<String, Arc<AsyncMutex<Option<Session>>>>>,
}

impl Clients {
    async fn session(
        &self,
        name: &str,
        connection: &Connection,
        job: &mut Job,
    ) -> Result<tokio::sync::OwnedMutexGuard<Option<Session>>> {
        let slot = self.slot(name).await;
        let mut guard = tokio::select! {
            guard = slot.lock_owned() => guard,
            _ = job.cancelled() => return Err(Failure::new(code::CANCELLED, "Cancelled")),
        };
        if guard
            .as_ref()
            .is_some_and(|s| s.ssh.is_closed() || s.connection != *connection)
        {
            *guard = None;
        }
        if guard.is_none() {
            *guard = Some(connect(name, connection, job).await?);
        }
        Ok(guard)
    }
    async fn slot(&self, name: &str) -> Arc<AsyncMutex<Option<Session>>> {
        self.sessions
            .lock()
            .await
            .entry(name.to_owned())
            .or_default()
            .clone()
    }

    async fn forget(&self, name: &str) {
        self.sessions.lock().await.remove(name);
    }
}

async fn connect(name: &str, connection: &Connection, job: &mut Job) -> Result<Session> {
    job.check()?;
    let stream = tokio::time::timeout(
        TIMEOUT,
        tokio::net::TcpStream::connect((connection.host.as_str(), connection.port)),
    )
    .await
    .map_err(|_| Failure::new("connection", "SFTP connection timed out"))??;
    let (keys, mut receiver) = mpsc::unbounded_channel();
    let config = client::Config {
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 3,
        ..Default::default()
    };
    let openssh = Arc::new(AtomicBool::new(false));
    let handshake = client::connect_stream(
        Arc::new(config),
        stream,
        ServerKey {
            keys,
            accepted: None,
            openssh: openssh.clone(),
        },
    );
    tokio::pin!(handshake);
    let mut trusted = connection.clone();
    let mut deadline = tokio::time::Instant::now() + TIMEOUT;
    let mut ssh = loop {
        tokio::select! {
            result = &mut handshake => break result.map_err(|error| Failure::new("connection", error.to_string()))?,
            Some((fingerprint, reply)) = receiver.recv() => {
                match &connection.host_key {
                    Some(expected) if *expected != fingerprint => {
                        let _ = reply.send(false);
                        return Err(Failure::new("host_key_changed", format!(
                            "SSH host key changed for {}. Expected {expected}, received {fingerprint}. No credentials were sent. Verify the change independently before updating the saved host key.",
                            connection.credential_id(),
                        )));
                    }
                    Some(_) => {}
                    None => {
                        let answer = job.form(
                            "Verify SFTP server",
                            format!("{}\nSSH host key: {fingerprint}\nVerify this fingerprint with the server administrator before trusting it.", connection.credential_id()),
                            Vec::new(), vec![Choice::new("trust", "Trust and connect")],
                        ).await?;
                        if answer.choice != "trust" {
                            return Err(Failure::new(code::CANCELLED, "Cancelled"));
                        }
                        connections::trust(name, connection, &fingerprint)?;
                        trusted.host_key = Some(fingerprint);
                    }
                }
                let _ = reply.send(true);
                deadline = tokio::time::Instant::now() + TIMEOUT;
            }
            _ = job.cancelled() => return Err(Failure::new(code::CANCELLED, "Cancelled")),
            _ = tokio::time::sleep_until(deadline) => return Err(Failure::new("connection", "SSH handshake timed out")),
        }
    };
    crate::auth::authenticate(&mut ssh, &trusted, job).await?;
    job.check()?;
    let channel = network(ssh.channel_open_session()).await?;
    network(channel.request_subsystem(true, "sftp")).await?;
    let sftp = SftpSession::new(channel.into_stream()).await?;
    sftp.set_timeout(TIMEOUT.as_secs());
    Ok(Session {
        ssh,
        sftp,
        openssh,
        connection: trusted,
    })
}

fn normalize(path: &str, base: Option<&str>) -> Result<String> {
    if path.contains('\0') {
        return Err(Failure::new(
            code::INVALID_PATH,
            "A path cannot contain NUL",
        ));
    }
    let combined = if path.is_empty() || path.starts_with('/') {
        path.to_owned()
    } else {
        format!("{}/{path}", base.unwrap_or("/"))
    };
    let mut parts = Vec::new();
    for part in combined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    Ok(if parts.is_empty() {
        String::new()
    } else {
        format!("/{}", parts.join("/"))
    })
}

fn split(path: &str) -> Result<(&str, &str)> {
    let path = path
        .strip_prefix('/')
        .ok_or_else(|| Failure::new(code::INVALID_PATH, "Expected an absolute SFTP path"))?;
    let (name, remote) = path.split_once('/').unwrap_or((path, ""));
    connections::validate_name(name)?;
    Ok((name, remote))
}

fn remote_path(remote: &str) -> String {
    format!("/{remote}")
}

fn parent(path: &str) -> Option<String> {
    (!path.is_empty()).then(|| {
        path.rsplit_once('/').map_or("", |(p, _)| p).to_owned()
    })
}

fn child_name(name: &str) -> Result<()> {
    connections::validate_name(name)
}

/// What SFTP (version 3) can tell and change: the mode, the owner and
/// group (by number: the protocol can't look names up), and two times.
fn props_decls() -> Vec<PropDecl> {
    vec![
        PropDecl::new("target", "Link target", PropType::Text, group::GENERAL),
        PropDecl::new("mode", "Permissions", PropType::Mode, group::PERMISSIONS).recurse(),
        PropDecl::new("owner", "Owner", PropType::Principal, group::PERMISSIONS)
            .recurse()
            .hint("a number (uid); usually only root can change it"),
        PropDecl::new("group", "Group", PropType::Principal, group::PERMISSIONS)
            .recurse()
            .hint("a number (gid)"),
        PropDecl::new("modified", "Modified", PropType::DateTime, group::TIMES).edit(),
        PropDecl::new("accessed", "Accessed", PropType::DateTime, group::TIMES).edit(),
        // The saved connections' settings (only they have these values).
        PropDecl::new("host", "Hostname", PropType::Text, CONNECTION).edit().only(Kind::Dir),
        PropDecl::new("port", "Port", PropType::Number, CONNECTION).edit().only(Kind::Dir),
        PropDecl::new("username", "Username", PropType::Text, CONNECTION).edit().only(Kind::Dir),
        PropDecl::new("identity_file", "Private key file", PropType::Text, CONNECTION)
            .edit()
            .only(Kind::Dir)
            .hint("empty: your SSH agent and the usual keys in ~/.ssh"),
        PropDecl::new("agent", "Use the SSH agent", PropType::Flag, CONNECTION).edit().only(Kind::Dir),
        PropDecl::new("host_key", "Server key", PropType::Text, CONNECTION)
            .only(Kind::Dir)
            .hint("verified again on the next connection when the hostname or port changes"),
    ]
}

/// The Properties tab of a saved connection's settings.
const CONNECTION: &str = "connection";

/// A saved connection's settings, as the Connection tab shows them.
fn connection_values(c: &Connection) -> Vec<(String, PropValue)> {
    vec![
        ("host".into(), PropValue::Text(c.host.clone())),
        ("port".into(), PropValue::Int(i64::from(c.port))),
        ("username".into(), PropValue::Text(c.username.clone())),
        ("identity_file".into(), PropValue::Text(c.identity_file.clone().unwrap_or_default())),
        ("agent".into(), PropValue::Bool(c.uses_agent())),
        ("host_key".into(), PropValue::Text(c.host_key.clone().unwrap_or_else(|| "Not verified yet".into()))),
    ]
}

/// Connection `c` with the Connection tab's changes. A new hostname or port
/// is another server: its key is verified again on the next connection.
fn edit_connection(c: &Connection, set: &[(String, PropChange)]) -> Result<Connection> {
    let invalid = |message: String| Failure::new(code::INVALID_VALUE, message);
    let text = |key: &str, value: &PropValue| match value {
        PropValue::Text(t) => Ok(t.trim().to_owned()),
        _ => Err(invalid(format!("{key} must be text"))),
    };
    let mut new = c.clone();
    for (key, change) in set {
        let PropChange::Set(value) = change else {
            return Err(invalid(format!("{key} can't be changed that way")));
        };
        match key.as_str() {
            "host" => new.host = text(key, value)?,
            "username" => new.username = text(key, value)?,
            "port" => {
                new.port = value
                    .as_i64()
                    .filter(|p| value.as_f64() == Some(*p as f64))
                    .and_then(|p| u16::try_from(p).ok())
                    .filter(|p| *p > 0)
                    .ok_or_else(|| invalid("The port must be a number from 1 to 65535".into()))?;
            }
            "identity_file" => {
                let file = text(key, value)?;
                new.identity_file = (!file.is_empty()).then_some(file);
            }
            "agent" => {
                let on = value.as_bool().ok_or_else(|| invalid("agent must be on or off".into()))?;
                // On is the default, so it isn't written.
                new.agent = (!on).then_some(false);
            }
            other => return Err(invalid(format!("{other} isn't a setting of a saved connection"))),
        }
    }
    if !new.host.eq_ignore_ascii_case(&c.host) || new.port != c.port {
        new.host_key = None;
    }
    new.validate().map_err(|e| invalid(e.message))?;
    Ok(new)
}

/// The values of an item from its own attributes (`lstat`); `names`: user
/// and group names from the folder's listing, where the server sent them.
fn prop_values(attrs: &FileAttributes, target: Option<String>, names: Option<&(Option<String>, Option<String>)>) -> Vec<(String, PropValue)> {
    let mut v = Vec::new();
    if attrs.is_symlink() {
        v.push(("target".into(), target.map_or(PropValue::Null, PropValue::Text)));
    } else if let Some(p) = attrs.permissions {
        v.push(("mode".into(), PropValue::Int(i64::from(p & 0o7777))));
    }
    if let Some(uid) = attrs.uid {
        let name = names.and_then(|n| n.0.clone()).or_else(|| attrs.user.clone());
        v.push(("owner".into(), PropValue::Principal { id: uid.to_string(), name }));
    }
    if let Some(gid) = attrs.gid {
        let name = names.and_then(|n| n.1.clone()).or_else(|| attrs.group.clone());
        v.push(("group".into(), PropValue::Principal { id: gid.to_string(), name }));
    }
    if let Some(m) = attrs.mtime {
        v.push(("modified".into(), PropValue::Int(i64::from(m))));
    }
    if let Some(a) = attrs.atime {
        v.push(("accessed".into(), PropValue::Int(i64::from(a))));
    }
    v
}

/// A uid or gid given as a number (SFTP has no way to look up names).
fn numeric_principal(label: &str, v: &PropValue) -> Result<u32> {
    let text = match v {
        PropValue::Principal { id, .. } => id.clone(),
        PropValue::Text(t) => t.trim().to_owned(),
        PropValue::Int(i) => i.to_string(),
        _ => String::new(),
    };
    text.parse().map_err(|_| {
        Failure::new(code::INVALID_VALUE, format!("{label}: give a number; SFTP can't look up “{text}”"))
    })
}

/// A time for SFTP (unsigned 32-bit seconds).
fn sftp_time(v: &PropValue) -> Result<u32> {
    v.as_f64()
        .filter(|s| s.is_finite() && *s >= 0.0 && *s <= f64::from(u32::MAX))
        .map(|s| s as u32)
        .ok_or_else(|| Failure::new(code::INVALID_VALUE, "SFTP can't store this time (before 1970 or after 2106)"))
}

/// The checked changes of a `set_props`.
#[derive(Clone)]
struct PropChanges {
    mode: Option<xcmd_protocol::ModeChange>,
    uid: Option<u32>,
    gid: Option<u32>,
    mtime: Option<PropChange>,
    atime: Option<PropChange>,
}

fn check_changes(set: &[(String, PropChange)]) -> Result<PropChanges> {
    let mut c = PropChanges { mode: None, uid: None, gid: None, mtime: None, atime: None };
    for (key, change) in set {
        match (key.as_str(), change) {
            ("mode", PropChange::Mode(m)) => c.mode = Some(*m),
            ("owner", PropChange::Set(v)) => c.uid = Some(numeric_principal("Owner", v)?),
            ("group", PropChange::Set(v)) => c.gid = Some(numeric_principal("Group", v)?),
            ("modified" | "accessed", PropChange::Set(v)) => {
                sftp_time(v)?;
                if key == "modified" { c.mtime = Some(change.clone()) } else { c.atime = Some(change.clone()) }
            }
            ("modified" | "accessed", PropChange::From(other)) if matches!(other.as_str(), "modified" | "accessed") => {
                if key == "modified" { c.mtime = Some(change.clone()) } else { c.atime = Some(change.clone()) }
            }
            _ => return Err(Failure::new(code::INVALID_VALUE, format!("“{key}” can't be changed like that over SFTP"))),
        }
    }
    Ok(c)
}

impl PropChanges {
    /// Only what applies inside folders (times don't).
    fn inside(&self) -> PropChanges {
        PropChanges { mtime: None, atime: None, ..self.clone() }
    }

    fn is_empty(&self) -> bool {
        self.mode.is_none() && self.uid.is_none() && self.gid.is_none() && self.mtime.is_none() && self.atime.is_none()
    }

    /// The attributes to set on an item whose attributes are `old`; None:
    /// nothing to change. Links are never changed: SFTP would change what
    /// they point to.
    fn attributes(&self, old: &FileAttributes) -> Result<Option<FileAttributes>> {
        if old.is_symlink() {
            return Ok(None);
        }
        let mut new = FileAttributes::empty();
        let mut any = false;
        if let (Some(m), Some(p)) = (self.mode, old.permissions) {
            let mode = m.apply(p, old.is_dir()) & 0o7777;
            if mode != p & 0o7777 {
                new.permissions = Some(mode);
                any = true;
            }
        }
        if self.uid.is_some() || self.gid.is_some() {
            // SFTP sets both together.
            let (uid, gid) = (self.uid.or(old.uid), self.gid.or(old.gid));
            if (uid, gid) != (old.uid, old.gid) {
                new.uid = uid;
                new.gid = gid;
                any = true;
            }
        }
        let time = |c: &Option<PropChange>, own: Option<u32>| -> Result<Option<u32>> {
            match c {
                None => Ok(own),
                Some(PropChange::Set(v)) => sftp_time(v).map(Some),
                Some(PropChange::From(k)) => Ok(if k == "modified" { old.mtime } else { old.atime }),
                Some(_) => Ok(own),
            }
        };
        if self.mtime.is_some() || self.atime.is_some() {
            // And the two times together.
            new.mtime = time(&self.mtime, old.mtime)?;
            new.atime = time(&self.atime, old.atime)?;
            any = true;
        }
        Ok(any.then_some(new))
    }
}

/// Answers `props` for items of folder `remote`.
async fn read_props(sftp: &SftpSession, id: u64, remote: &str, names: &[String], job: &Job) -> Result<()> {
    // Owner names come only with directory listings.
    let mut listed: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
    if let Ok(entries) = sftp.read_dir(remote).await {
        for e in entries {
            let m = e.metadata();
            listed.insert(e.file_name(), (m.user.clone(), m.group.clone()));
        }
    }
    let mut items = Vec::new();
    for name in names {
        job.check()?;
        let path = child(remote, name)?;
        let Ok(attrs) = sftp.symlink_metadata(&path).await else { continue };
        let target = if attrs.is_symlink() { sftp.read_link(&path).await.ok() } else { None };
        items.push(PropItem { name: name.clone(), values: prop_values(&attrs, target, listed.get(name)) });
        if items.len() >= 64 {
            send(Response::Props { id, items: std::mem::take(&mut items) });
        }
    }
    if !items.is_empty() {
        send(Response::Props { id, items });
    }
    Ok(())
}

/// Changes items of folder `remote` (and, with `recurse`, what is inside
/// them first, never following links). Stops at the first failure.
async fn set_props(sftp: &SftpSession, id: u64, remote: &str, names: &[String], changes: &PropChanges, recurse: bool, job: &Job) -> Result<()> {
    let inside = changes.inside();
    let recurse = recurse && !inside.is_empty();
    let mut done = 0u64;
    let total = (!recurse).then_some(names.len() as u64);
    let progress = |done: u64, current: &str| {
        send(Response::Progress {
            id,
            done,
            total,
            bytes: 0,
            total_bytes: None,
            current: Some(current.to_owned()),
            skipped: 0,
            waiting: None,
        })
    };
    for name in names {
        let path = child(remote, name)?;
        let attrs = sftp.symlink_metadata(&path).await?;
        if recurse && attrs.is_dir() {
            // Depth first, each folder after its contents.
            let mut stack = vec![(path.clone(), false)];
            while let Some((dir, visited)) = stack.pop() {
                job.check()?;
                if visited {
                    if dir != path {
                        let a = sftp.symlink_metadata(&dir).await?;
                        if let Some(new) = inside.attributes(&a)? {
                            sftp.set_metadata(&dir, new).await?;
                        }
                        done += 1;
                    }
                    continue;
                }
                stack.push((dir.clone(), true));
                for e in sftp.read_dir(&dir).await? {
                    let file = e.file_name();
                    child_name(&file)?;
                    let full = format!("{}/{file}", dir.trim_end_matches('/'));
                    let m = e.metadata();
                    if m.is_dir() {
                        stack.push((full, false));
                    } else {
                        job.check()?;
                        if let Some(new) = inside.attributes(&m)? {
                            sftp.set_metadata(&full, new).await?;
                        }
                        done += 1;
                        if done.is_multiple_of(50) {
                            progress(done, &full);
                        }
                    }
                }
            }
        }
        job.check()?;
        let attrs = sftp.symlink_metadata(&path).await?;
        if let Some(new) = changes.attributes(&attrs)? {
            sftp.set_metadata(&path, new).await?;
        }
        done += 1;
        progress(done, name);
        if let Ok(a) = sftp.symlink_metadata(&path).await {
            let target = if a.is_symlink() { sftp.read_link(&path).await.ok() } else { None };
            send(Response::Props { id, items: vec![PropItem { name: name.clone(), values: prop_values(&a, target, None) }] });
        }
        send(Response::Item { id, name: name.clone(), to: None });
    }
    Ok(())
}

fn child(path: &str, name: &str) -> Result<String> {
    child_name(name)?;
    normalize(&format!("{}/{name}", path.trim_end_matches('/')), None)
}

fn entry(name: String, attrs: &FileAttributes) -> Entry {
    Entry {
        hidden: name.starts_with('.'),
        name,
        kind: if attrs.is_dir() {
            Kind::Dir
        } else {
            Kind::File
        },
        link: false,
        values: vec![
            attrs
                .size
                .filter(|_| !attrs.is_dir())
                .map_or(Value::Null, |s| Value::Int(s.min(i64::MAX as u64) as i64)),
            attrs
                .mtime
                .map_or(Value::Null, |m| Value::Int(i64::from(m))),
            attrs
                .permissions
                .map_or(Value::Null, |p| Value::Text(xcmd_protocol::mode_text(p & 0o7777))),
        ],
    }
}

fn revision(connection: &Connection, path: &str, attrs: &FileAttributes) -> Result<String> {
    let size = attrs
        .size
        .ok_or_else(|| Failure::new(code::UNSUPPORTED, "SFTP server omitted file size"))?;
    let modified = attrs.mtime.ok_or_else(|| {
        Failure::new(
            code::UNSUPPORTED,
            "SFTP server omitted file modification time",
        )
    })?;
    let data = format!(
        "{}\n{:?}\n{path}\n{size}\n{modified}\n{:?}\n{:?}",
        connection.credential_id(),
        connection.host_key,
        attrs.uid,
        attrs.permissions
    );
    Ok(format!("sftp-v1:{:x}", Sha256::digest(data.as_bytes())))
}

pub struct StagedWrite {
    path: String,
    size: u64,
    offset: u64,
    /// The file there must have this revision and is replaced; None: a
    /// new file.
    revision: Option<String>,
    mtime: Option<i64>,
    file: NamedTempFile,
}

pub fn stage_write(
    writes: &Writes,
    id: u64,
    path: String,
    size: u64,
    revision: Option<String>,
    mtime: Option<i64>,
) -> Result<()> {
    if revision.as_deref() == Some("") {
        return Err(Failure::new(code::INVALID_PATH, "A revision must not be empty"));
    }
    split(&normalize(&path, None)?)?;
    let mut writes = writes.lock().unwrap();
    if writes.contains_key(&id) {
        return Err(Failure::new(
            code::EXISTS,
            "Write transaction already exists",
        ));
    }
    writes.insert(
        id,
        StagedWrite {
            path,
            size,
            offset: 0,
            revision,
            mtime,
            file: NamedTempFile::new()?,
        },
    );
    Ok(())
}

pub fn stage_chunk(writes: &Writes, id: u64, offset: u64, data: &str) -> Result<u64> {
    if data.len() as u64 > MAX_WRITE_BYTES.div_ceil(3) * 4 {
        return Err(Failure::new(
            code::INVALID_PATH,
            "Write chunk exceeds the protocol limit",
        ));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| Failure::new(code::INVALID_PATH, "Invalid base64 write chunk"))?;
    if bytes.len() as u64 > MAX_WRITE_BYTES {
        return Err(Failure::new(
            code::INVALID_PATH,
            "Write chunk exceeds the protocol limit",
        ));
    }
    let mut writes = writes.lock().unwrap();
    let stage = writes
        .get_mut(&id)
        .ok_or_else(|| Failure::new(code::NOT_FOUND, "Write transaction not found"))?;
    if stage.offset != offset || bytes.len() as u64 > stage.size.saturating_sub(offset) {
        return Err(Failure::new(
            code::INVALID_PATH,
            "Write offset or size does not match the transaction",
        ));
    }
    stage.file.write_all(&bytes)?;
    stage.offset += bytes.len() as u64;
    Ok(stage.offset)
}

async fn exists(sftp: &SftpSession, path: &str) -> Result<bool> {
    match sftp.symlink_metadata(path).await {
        Ok(_) => Ok(true),
        Err(russh_sftp::client::error::Error::Status(status))
            if status.status_code == StatusCode::NoSuchFile =>
        {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

async fn read_file(
    session: &Session,
    id: u64,
    path: &str,
    offset: u64,
    length: u64,
    expected: Option<&str>,
) -> Result<Response> {
    if length > MAX_READ_BYTES {
        return Err(Failure::new(
            code::INVALID_PATH,
            "Read exceeds the protocol limit",
        ));
    }
    let mut file = session.sftp.open(path).await?;
    let attrs = file.metadata().await?;
    if !attrs.is_regular() {
        return Err(Failure::new(
            code::UNSUPPORTED,
            "Only regular SFTP files can be viewed",
        ));
    }
    let revision = revision(&session.connection, path, &attrs)?;
    if expected.is_some_and(|expected| expected != revision) {
        return Err(Failure::new("changed", "SFTP file changed"));
    }
    let size = attrs.size.unwrap();
    let count = length.min(size.saturating_sub(offset)) as usize;
    let mut bytes = vec![0; count];
    if count > 0 {
        file.seek(SeekFrom::Start(offset)).await?;
        file.read_exact(&mut bytes).await?;
    }
    let after = file.metadata().await?;
    if revision != self::revision(&session.connection, path, &after)? {
        return Err(Failure::new("changed", "SFTP file changed while reading"));
    }
    file.shutdown().await?;
    Ok(Response::Data {
        id,
        size,
        revision,
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

/// Sets the modification time (Unix seconds) of `path`; the access time
/// becomes the current time, as SFTP sets both together.
async fn set_times(sftp: &SftpSession, path: &str, mtime: i64) -> Result<()> {
    let mtime = u32::try_from(mtime).map_err(|_| {
        Failure::new(code::UNSUPPORTED, "SFTP cannot store this modification time")
    })?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|now| u32::try_from(now.as_secs()).ok())
        .unwrap_or(mtime);
    sftp.set_metadata(
        path,
        FileAttributes {
            atime: Some(now),
            mtime: Some(mtime),
            ..FileAttributes::empty()
        },
    )
    .await?;
    Ok(())
}

/// Where an upload to `path` goes first (`kind` "upload"), or the file it
/// replaces is kept meanwhile ("old"): next to it, with the unique name of
/// `stage`.
fn beside(path: &str, stage: &NamedTempFile, kind: &str) -> Result<String> {
    let (dir, _) = path
        .rsplit_once('/')
        .ok_or_else(|| Failure::new(code::INVALID_PATH, "Invalid destination"))?;
    let token = stage
        .path()
        .file_name()
        .ok_or_else(|| Failure::new("io", "Temporary filename unavailable"))?
        .to_string_lossy();
    Ok(format!("{dir}/.xcmd-{kind}-{token}"))
}

/// Writes `stage` into the new file `target` of the server.
async fn send_staged(mut target: russh_sftp::client::fs::File, stage: &mut NamedTempFile, job: &Job) -> Result<()> {
    stage.seek(SeekFrom::Start(0))?;
    let mut buffer = vec![0u8; 64 * 1024];
    let mut sent = 0;
    loop {
        job.check()?;
        let n = stage.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        target.write_all(&buffer[..n]).await?;
        sent += n as u64;
        job.sent(sent);
    }
    target.shutdown().await?;
    Ok(job.check()?)
}

/// `result` of an upload to `temporary`, which is removed if it failed.
async fn cleaned_up(sftp: &SftpSession, temporary: &str, result: Result<()>) -> Result<()> {
    if let Err(failure) = &result {
        if let Err(error) = sftp.remove_file(temporary).await {
            return Err(Failure::new(
                "sftp",
                format!("{}; temporary file {temporary} could not be removed: {error}", failure.message),
            ));
        }
    }
    result
}

/// Uploads a new file; `mtime` (Unix seconds) is applied best effort.
async fn upload(
    sftp: &SftpSession,
    path: &str,
    stage: &mut NamedTempFile,
    mtime: Option<i64>,
    job: &Job,
) -> Result<()> {
    if exists(sftp, path).await? {
        return Err(Failure::new(code::EXISTS, "Destination already exists"));
    }
    let temporary = beside(path, stage, "upload")?;
    let target = sftp
        .open_with_flags(
            &temporary,
            OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
        )
        .await?;
    let result = async {
        send_staged(target, stage, job).await?;
        if let Some(mtime) = mtime {
            // The bytes matter more than their date: a server that refuses
            // the time still gets the file. The rename keeps the time.
            let _ = set_times(sftp, &temporary, mtime).await;
        }
        // Standard SFTP v3 rename fails if the destination exists. Never use
        // OpenSSH's posix-rename extension here, which would overwrite it.
        sftp.rename(&temporary, path).await?;
        Ok(())
    }
    .await;
    cleaned_up(sftp, &temporary, result).await
}

/// Replaces file `path` if it still has revision `expected`, keeping its
/// permissions, and its owner and group where the server allows it.
///
/// SFTP can't compare and replace in one step, so the file is checked right
/// before: a change made in between (about one round trip) is lost. Where
/// the server can't replace a file in one step either, the old file is moved
/// aside, checked there, and put back if anything fails.
async fn replace(
    session: &Session,
    path: &str,
    expected: &str,
    stage: &mut NamedTempFile,
    mtime: Option<i64>,
    job: &Job,
) -> Result<()> {
    let sftp = &session.sftp;
    let changed = || Failure::new("changed", "The file changed on the server; it was not replaced");
    let unchanged = |attrs: &FileAttributes| Ok::<_, Failure>(revision(&session.connection, path, attrs)? == expected);
    // A link stays, and the file it leads to is replaced.
    let target: String = if sftp.symlink_metadata(path).await?.is_symlink() {
        sftp.canonicalize(path).await?.to_string()
    } else {
        path.to_owned()
    };
    let old = sftp.metadata(&target).await?;
    if !old.is_regular() {
        return Err(Failure::new(code::UNSUPPORTED, "Only regular SFTP files can be replaced"));
    }
    if !unchanged(&old)? {
        return Err(changed());
    }
    let temporary = beside(&target, stage, "upload")?;
    // Nobody else reads it before it has the old file's permissions.
    let private = FileAttributes { permissions: Some(0o600), ..FileAttributes::empty() };
    let file = sftp
        .open_with_flags_and_attributes(
            &temporary,
            OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
            private,
        )
        .await?;
    let result = async {
        send_staged(file, stage, job).await?;
        keep_attributes(sftp, &temporary, &old).await?;
        if let Some(mtime) = mtime {
            let _ = set_times(sftp, &temporary, mtime).await;
        }
        if !unchanged(&sftp.metadata(&target).await?)? {
            return Err(changed());
        }
        job.check()?;
        let aside = beside(&target, stage, "old")?;
        put_over(sftp, &temporary, &target, &aside, |attrs| if unchanged(attrs)? { Ok(()) } else { Err(changed()) }).await
    }
    .await;
    cleaned_up(sftp, &temporary, result).await
}

/// Renames `from` onto `target`, a file or link that is there. Where the
/// server can't in one step, `target` is moved to `aside` meanwhile, is
/// `check`ed there, and is put back if anything fails.
async fn put_over(
    sftp: &SftpSession,
    from: &str,
    target: &str,
    aside: &str,
    check: impl Fn(&FileAttributes) -> Result<()>,
) -> Result<()> {
    if sftp.posix_rename(from, target).await? {
        return Ok(());
    }
    // Two renames, neither of which overwrites.
    sftp.rename(target, aside).await?;
    let swapped = async {
        check(&sftp.symlink_metadata(aside).await?)?;
        sftp.rename(from, target).await?;
        Ok(())
    }
    .await;
    if let Err(failure) = swapped {
        return Err(match sftp.rename(aside, target).await {
            Ok(()) => failure,
            Err(error) => Failure::new(
                "sftp",
                format!("{}; the file is now at {aside} and could not be renamed back: {error}", failure.message),
            ),
        });
    }
    // It is replaced: a leftover isn't a reason to say it failed.
    let _ = sftp.remove_file(aside).await;
    Ok(())
}

/// Gives `path`, a new file, the owner, group and permissions of the file
/// it replaces (`old`). The owner and group are kept if the server allows
/// it; permissions that can't be are an error.
async fn keep_attributes(sftp: &SftpSession, path: &str, old: &FileAttributes) -> Result<()> {
    let new = sftp.metadata(path).await?;
    let mut owned = (new.uid, new.gid) == (old.uid, old.gid);
    if let (false, Some(uid), Some(gid)) = (owned, old.uid, old.gid) {
        let give = |uid| FileAttributes { uid: Some(uid), gid: Some(gid), ..FileAttributes::empty() };
        owned = sftp.set_metadata(path, give(uid)).await.is_ok();
        if let (false, Some(own)) = (owned, new.uid.filter(|_| new.gid != old.gid)) {
            // Only root gives files away; the group alone may still do.
            let _ = sftp.set_metadata(path, give(own)).await;
        }
    }
    let Some(mode) = old.permissions else { return Ok(()) };
    // Another owner's set-user-ID and set-group-ID bits don't carry over.
    let mode = mode & if owned { 0o7777 } else { 0o1777 };
    let set = FileAttributes { permissions: Some(mode), ..FileAttributes::empty() };
    let result = sftp.set_metadata(path, set).await;
    // Servers without Unix permissions may refuse, and show the same ones.
    let kept = sftp.metadata(path).await?.permissions.is_none_or(|now| now & 0o777 == mode & 0o777);
    match result {
        _ if kept => Ok(()),
        Err(error) => Err(Failure::new("sftp", format!("The file's permissions could not be kept: {error}"))),
        Ok(()) => Err(Failure::new("sftp", "The file's permissions could not be kept")),
    }
}

async fn delete_tree(sftp: &SftpSession, path: String, job: &Job) -> Result<()> {
    let mut stack = vec![(path, false)];
    while let Some((path, visited)) = stack.pop() {
        job.check()?;
        let metadata = sftp.symlink_metadata(&path).await?;
        if metadata.is_dir() {
            if visited {
                sftp.remove_dir(&path).await?;
            } else {
                stack.push((path.clone(), true));
                for item in sftp.read_dir(&path).await? {
                    child_name(&item.file_name())?;
                    stack.push((
                        format!("{}/{}", path.trim_end_matches('/'), item.file_name()),
                        false,
                    ));
                }
            }
        } else {
            sftp.remove_file(&path).await?;
        }
    }
    Ok(())
}

/// The item at `path` itself (not what a link leads to); None if there is
/// none.
async fn stat(sftp: &SftpSession, path: &str) -> Result<Option<FileAttributes>> {
    match sftp.symlink_metadata(path).await {
        Ok(attrs) => Ok(Some(attrs)),
        Err(russh_sftp::client::error::Error::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn inside(folder: &str, name: &str) -> String {
    format!("{}/{name}", folder.trim_end_matches('/'))
}

/// Adds up what copying `path` takes: its items and their bytes.
async fn count_tree(sftp: &SftpSession, path: String, job: &Job, total: &mut (u64, u64)) -> Result<()> {
    let mut stack = vec![path];
    while let Some(path) = stack.pop() {
        job.check()?;
        let attrs = sftp.symlink_metadata(&path).await?;
        total.0 += 1;
        if attrs.is_dir() {
            for item in sftp.read_dir(&path).await? {
                let attrs = item.metadata();
                if attrs.is_dir() {
                    stack.push(inside(&path, &item.file_name().to_string()));
                } else {
                    total.0 += 1;
                    total.1 += if attrs.is_regular() { attrs.size.unwrap_or(0) } else { 0 };
                }
            }
        } else if attrs.is_regular() {
            total.1 += attrs.size.unwrap_or(0);
        }
    }
    Ok(())
}

/// Copies or moves `source` to `destination` on the same server: folders are
/// merged with those there, and files there are asked about. False if
/// something was left out (and so, of a move, is still at the source).
async fn place(session: &Session, source: &str, destination: &str, moving: bool, job: &mut Job) -> Result<bool> {
    let sftp = &session.sftp;
    job.check()?;
    let attrs = sftp.symlink_metadata(source).await?;
    if let Some(copying) = &mut job.copying {
        copying.current = source.to_owned();
    }
    job.copied(0, false);
    let complete = match stat(sftp, destination).await? {
        None if moving => {
            sftp.rename(source, destination).await?;
            true
        }
        None => {
            if !attrs.is_dir() {
                copy_one(session, source, &attrs, destination, false, job).await?;
                true
            } else {
                sftp.create_dir(destination).await?;
                let complete = place_all(session, source, destination, moving, job).await?;
                // Once everything in it is copied.
                if let Some(mtime) = attrs.mtime {
                    let _ = set_times(sftp, destination, i64::from(mtime)).await;
                }
                complete
            }
        }
        Some(there) if attrs.is_dir() && there.is_dir() => {
            let complete = place_all(session, source, destination, moving, job).await?;
            if moving && complete {
                sftp.remove_dir(source).await?;
            }
            complete
        }
        Some(there) => {
            // What a link there leads to counts: a folder isn't replaced.
            let leads_to = if there.is_symlink() { sftp.metadata(destination).await.ok() } else { None };
            let info = |attrs: &FileAttributes| ItemInfo {
                is_dir: attrs.is_dir(),
                size: attrs.size.filter(|_| attrs.is_regular()),
                modified: attrs.mtime.map(i64::from),
            };
            let name = destination.rsplit('/').next().unwrap_or(destination);
            job.copied(0, true);
            if job.replaces(name, info(&attrs), info(leads_to.as_ref().unwrap_or(&there))).await? {
                if moving {
                    let id = |attrs: &FileAttributes| (attrs.size, attrs.mtime, attrs.permissions);
                    let same = |now: &FileAttributes| id(now) == id(&there);
                    let changed = || Failure::new("changed", format!("“{name}” changed in the destination; it was not replaced"));
                    if !same(&sftp.symlink_metadata(destination).await?) {
                        return Err(changed());
                    }
                    let stage = NamedTempFile::new()?;
                    let aside = beside(destination, &stage, "old")?;
                    put_over(sftp, source, destination, &aside, |now| if same(now) { Ok(()) } else { Err(changed()) }).await?;
                } else {
                    copy_one(session, source, &attrs, destination, true, job).await?;
                }
                true
            } else {
                if let Some(copying) = &mut job.copying {
                    copying.skipped += 1;
                }
                false
            }
        }
    };
    if let (Some(copying), false) = (&mut job.copying, moving) {
        copying.done += 1;
        copying.bytes += if attrs.is_regular() { attrs.size.unwrap_or(0) } else { 0 };
    }
    Ok(complete)
}

/// [`place`]s everything in folder `source` in folder `destination`.
async fn place_all(session: &Session, source: &str, destination: &str, moving: bool, job: &mut Job) -> Result<bool> {
    let mut complete = true;
    for item in session.sftp.read_dir(source).await? {
        let name = item.file_name().to_string();
        child_name(&name)?;
        complete &= Box::pin(place(session, &inside(source, &name), &inside(destination, &name), moving, job)).await?;
    }
    Ok(complete)
}

/// Makes symbolic link `link`, which leads to `target`.
///
/// OpenSSH takes the two the other way round than the standard says, and
/// keeps doing so for its clients' sake.
async fn make_link(session: &Session, link: &str, target: &str) -> Result<()> {
    let sftp = &session.sftp;
    if session.openssh.load(Ordering::Relaxed) {
        sftp.symlink(target, link).await?;
    } else {
        sftp.symlink(link, target).await?;
    }
    match stat(sftp, link).await? {
        Some(attrs) if attrs.is_symlink() => Ok(()),
        _ => Err(Failure::new("sftp", format!("The server didn't make the link {link}"))),
    }
}

/// Copies a file (through this computer) or a link; over the one there with
/// `over`.
async fn copy_one(session: &Session, source: &str, attrs: &FileAttributes, destination: &str, over: bool, job: &mut Job) -> Result<()> {
    let sftp = &session.sftp;
    let mut stage = NamedTempFile::new()?;
    if attrs.is_symlink() {
        let target = sftp.read_link(source).await?.to_string();
        if !over {
            return make_link(session, destination, &target).await;
        }
        let temporary = beside(destination, &stage, "upload")?;
        make_link(session, &temporary, &target).await?;
        let aside = beside(destination, &stage, "old")?;
        let result = put_over(sftp, &temporary, destination, &aside, |_| Ok(())).await;
        return cleaned_up(sftp, &temporary, result).await;
    }
    if !attrs.is_regular() {
        return Err(Failure::new(code::UNSUPPORTED, "Cannot copy a special SFTP file"));
    }
    let mut file = sftp.open(source).await?;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        job.check()?;
        let n = file.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        stage.write_all(&buffer[..n])?;
    }
    let after = file.metadata().await?;
    if attrs.size != after.size || attrs.mtime != after.mtime {
        return Err(Failure::new("changed", "Source changed while copying"));
    }
    file.shutdown().await?;
    let mtime = after.mtime.map(i64::from);
    if over {
        let expected = revision(&session.connection, destination, &sftp.metadata(destination).await?)?;
        replace(session, destination, &expected, &mut stage, mtime, job).await
    } else {
        upload(sftp, destination, &mut stage, mtime, job).await
    }
}

pub async fn handle(
    request: Request,
    clients: &Clients,
    writes: &Writes,
    job: &mut Job,
) -> Result<()> {
    job.check()?;
    let id = request.id();
    if let Request::ShellOpen {
        path, cols, rows, ..
    } = &request
    {
        return shell(path, *cols, *rows, clients, job).await;
    }
    match &request {
        Request::Roots { .. } => {
            send(Response::Roots {
                id,
                group: "SFTP".into(),
                path: Some(String::new()),
                items: connections::names()?
                    .into_iter()
                    .map(|name| Root::new(format!("/{name}"), name, xcmd_protocol::root::NETWORK))
                    .collect(),
                actions: vec![xcmd_protocol::RootAction::new(NEW_CONNECTION, "New connection…")],
            });
            done(id, None, None);
            return Ok(());
        }
        Request::List { path, base, .. } if normalize(path, base.as_deref())?.is_empty() => {
            send(Response::Location {
                id,
                path: String::new(),
                parent: None,
                layout: None,
            });
            send(Response::ShellContext {
                id,
                path: String::new(),
                key: None,
            });
            let saved = connections::load()?;
            let entries = connections::names()?
                .into_iter()
                .map(|name| {
                    // The top level's columns: Address, Server key, Login.
                    let values = saved.get(&name).map_or_else(Vec::new, |c| {
                        vec![
                            Value::Text(format!("{}@{}:{}", c.username, c.host, c.port)),
                            Value::Text(if c.host_key.is_some() { "Trusted" } else { "Not yet" }.into()),
                            Value::Text(c.login()),
                        ]
                    });
                    Entry { name, kind: Kind::Dir, hidden: false, link: false, values }
                })
                .collect();
            send(Response::Items { id, items: entries });
            done(id, Some(String::new()), None);
            return Ok(());
        }
        // New connection… from the drive menu: made, then shown.
        Request::RootAction { action, .. } if action == NEW_CONNECTION => {
            let name = connections::create_from_form(job).await?;
            done(id, Some(format!("/{name}")), None);
            return Ok(());
        }
        Request::RootAction { action, .. } => {
            return Err(Failure::new(code::UNSUPPORTED, format!("Unknown action {action:?}")));
        }
        // The connections in the order the user put them.
        Request::Reorder { path, names, .. } if normalize(path, None)?.is_empty() => {
            connections::reorder(names)?;
            done(id, Some(String::new()), None);
            return Ok(());
        }
        Request::Reorder { .. } => {
            return Err(Failure::new(code::UNSUPPORTED, "Only the saved connections can be reordered"));
        }
        Request::Mkdir { path, name, .. } if normalize(path, None)?.is_empty() => {
            connections::create(name, job).await?;
            done(id, Some(String::new()), Some(name.clone()));
            return Ok(());
        }
        Request::Rename { path, name, to, .. } if normalize(path, None)?.is_empty() => {
            connections::rename(name, to)?;
            clients.forget(name).await;
            done(id, Some(String::new()), Some(to.clone()));
            return Ok(());
        }
        Request::Copy {
            path,
            names,
            dst,
            rename_to,
            move_items,
            ..
        } if normalize(path, None)?.is_empty() => {
            if !move_items {
                return Err(Failure::new(
                    code::UNSUPPORTED,
                    "SFTP connection bookmarks cannot be copied",
                ));
            }
            let dst = normalize(dst, Some("/"))?;
            if !dst.is_empty() {
                return Err(Failure::new(
                    code::UNSUPPORTED,
                    "SFTP connection bookmarks can only be moved within the connections root",
                ));
            }
            if rename_to.is_some() && names.len() != 1 {
                return Err(Failure::new(
                    code::INVALID_NAME,
                    "A renamed move requires exactly one item",
                ));
            }
            for name in names {
                let to = rename_to.as_deref().unwrap_or(name);
                if to == name {
                    return Err(Failure::new(
                        code::INVALID_PATH,
                        "Cannot move an item into itself",
                    ));
                }
                connections::rename(name, to)?;
                clients.forget(name).await;
                send(Response::Item {
                    id,
                    name: name.clone(),
                    to: Some(to.to_owned()),
                });
            }
            done(id, Some(dst), None);
            return Ok(());
        }
        Request::Delete {
            path, names, trash, ..
        } if normalize(path, None)?.is_empty() => {
            if *trash {
                return Err(Failure::new(
                    code::UNSUPPORTED,
                    "SFTP connections have no trash",
                ));
            }
            for name in names {
                job.check()?;
                connections::remove(name).await?;
                clients.forget(name).await;
                send(Response::Item {
                    id,
                    name: name.clone(),
                    to: None,
                });
            }
            done(id, Some(String::new()), None);
            return Ok(());
        }
        Request::Details { .. } => {
            send(Response::Details {
                id,
                items: Vec::new(),
            });
            done(id, None, None);
            return Ok(());
        }
        // Saved connections: their settings, on the Connection tab.
        Request::Props { path, names, .. } if normalize(path, None)?.is_empty() => {
            let saved = connections::load()?;
            let items: Vec<PropItem> = names
                .iter()
                .filter_map(|n| saved.get(n).map(|c| PropItem { name: n.clone(), values: connection_values(c) }))
                .collect();
            if !items.is_empty() {
                send(Response::Props { id, items });
            }
            done(id, None, None);
            return Ok(());
        }
        Request::SetProps { path, names, set, .. } if normalize(path, None)?.is_empty() => {
            // Every change is checked before any is saved.
            let mut saved = connections::load()?;
            let mut edits = Vec::new();
            for name in names {
                let before = saved
                    .remove(name)
                    .ok_or_else(|| Failure::new(code::NOT_FOUND, format!("Connection “{name}” not found")))?;
                let after = edit_connection(&before, set)?;
                edits.push((name, before, after));
            }
            let total = edits.len() as u64;
            for (i, (name, before, after)) in edits.into_iter().enumerate() {
                job.check()?;
                if after != before {
                    connections::edit(name, &before, &after).await?;
                    // The next request connects with the new settings.
                    clients.forget(name).await;
                }
                send(Response::Progress {
                    id,
                    done: i as u64 + 1,
                    total: Some(total),
                    bytes: 0,
                    total_bytes: None,
                    current: Some(name.clone()),
                    skipped: 0,
                    waiting: None,
                });
                send(Response::Props { id, items: vec![PropItem { name: name.clone(), values: connection_values(&after) }] });
                send(Response::Item { id, name: name.clone(), to: None });
            }
            done(id, None, None);
            return Ok(());
        }
        _ => {}
    }
    let mut staged = if matches!(request, Request::WriteCommit { .. }) {
        Some(
            writes
                .lock()
                .unwrap()
                .remove(&id)
                .ok_or_else(|| Failure::new(code::NOT_FOUND, "Write transaction not found"))?,
        )
    } else {
        None
    };
    let virtual_path = match &request {
        Request::List { path, base, .. } => normalize(path, base.as_deref())?,
        Request::Mkdir { path, .. }
        | Request::Rename { path, .. }
        | Request::Delete { path, .. }
        | Request::Copy { path, .. }
        | Request::Read { path, .. }
        | Request::RemoveIfRevision { path, .. }
        | Request::RemoveEmptyDir { path, .. }
        | Request::SetMtime { path, .. }
        | Request::Props { path, .. }
        | Request::SetProps { path, .. } => normalize(path, None)?,
        Request::WriteCommit { .. } => normalize(&staged.as_ref().unwrap().path, None)?,
        _ => {
            return Err(Failure::new(
                code::UNSUPPORTED,
                "Operation is not supported by SFTP",
            ));
        }
    };
    let (name, remote) = split(&virtual_path)?;
    let connection = connections::load()?
        .remove(name)
        .ok_or_else(|| Failure::new(code::NOT_FOUND, "SFTP connection not found"))?;
    let mut session_guard = clients.session(name, &connection, job).await?;
    let session = session_guard.as_ref().unwrap();
    let sftp = &session.sftp;
    let remote = remote_path(remote);
    let result: Result<()> = async {
        match request {
            Request::List { .. } => {
                let canonical = sftp.canonicalize(&remote).await?;
                let normalized = normalize(&format!("/{name}/{canonical}"), None)?;
                send(Response::Location {
                    id,
                    path: normalized.clone(),
                    parent: parent(&normalized),
                    layout: None,
                });
                send(Response::ShellContext {
                    id,
                    path: normalized.clone(),
                    key: Some(shell_key(name, &session.connection)),
                });
                let mut entries = Vec::new();
                for item in sftp.read_dir(&canonical).await? {
                    job.check()?;
                    let filename = item.file_name();
                    child_name(&filename)?;
                    let mut attrs = item.metadata();
                    let link = attrs.is_symlink();
                    if attrs.is_symlink() {
                        match sftp
                            .metadata(format!("{}/{filename}", canonical.trim_end_matches('/')))
                            .await
                        {
                            Ok(target) => attrs = target,
                            Err(russh_sftp::client::error::Error::Status(status))
                                if status.status_code == StatusCode::NoSuchFile => {}
                            Err(error) => return Err(error.into()),
                        }
                    }
                    let mut item = entry(filename, &attrs);
                    item.link = link;
                    entries.push(item);
                    if entries.len() == 256 {
                        send(Response::Items {
                            id,
                            items: std::mem::take(&mut entries),
                        });
                    }
                }
                if !entries.is_empty() {
                    send(Response::Items { id, items: entries });
                }
                done(id, Some(normalized), None);
            }
            Request::Read {
                offset,
                length,
                revision: expected,
                ..
            } => {
                send(read_file(session, id, &remote, offset, length, expected.as_deref()).await?);
                done(id, None, None);
            }
            Request::Mkdir { name: new, .. } => {
                let parts: Vec<_> = new.split('/').collect();
                for part in &parts {
                    child_name(part)?;
                }
                let mut path = remote.trim_end_matches('/').to_owned();
                for (i, part) in parts.iter().enumerate() {
                    job.check()?;
                    path.push('/');
                    path.push_str(part);
                    if exists(sftp, &path).await? {
                        if i + 1 == parts.len() {
                            return Err(Failure::new(code::EXISTS, "Folder already exists"));
                        }
                        if !sftp.metadata(&path).await?.is_dir() {
                            return Err(Failure::new(
                                code::INVALID_PATH,
                                "A parent is not a directory",
                            ));
                        }
                    } else {
                        sftp.create_dir(&path).await?;
                    }
                }
                done(
                    id,
                    Some(virtual_path.clone()),
                    parts.first().map(|n| (*n).into()),
                );
            }
            Request::Rename { name: from, to, .. } => {
                let source = child(&remote, &from)?;
                let destination = child(&remote, &to)?;
                if exists(sftp, &destination).await? {
                    return Err(Failure::new(code::EXISTS, "Destination already exists"));
                }
                sftp.rename(source, destination).await?;
                done(id, Some(virtual_path.clone()), Some(to));
            }
            Request::Delete { names, trash, .. } => {
                if trash {
                    return Err(Failure::new(code::UNSUPPORTED, "SFTP has no trash"));
                }
                for name in names {
                    delete_tree(sftp, child(&remote, &name)?, job).await?;
                    send(Response::Item { id, name, to: None });
                }
                done(id, Some(virtual_path.clone()), None);
            }
            Request::Copy {
                names,
                dst,
                rename_to,
                move_items,
                ..
            } => {
                let dst = normalize(&dst, Some(&virtual_path))?;
                let (destination_connection, destination) = split(&dst)?;
                if destination_connection != name {
                    return Err(Failure::new(
                        code::UNSUPPORTED,
                        "Copy between SFTP connections via a local folder",
                    ));
                }
                if rename_to.is_some() && names.len() != 1 {
                    return Err(Failure::new(
                        code::INVALID_NAME,
                        "A renamed copy requires exactly one item",
                    ));
                }
                let mut total = (names.len() as u64, 0);
                if !move_items {
                    total = (0, 0);
                    for source_name in &names {
                        count_tree(sftp, child(&remote, source_name)?, job, &mut total).await?;
                    }
                }
                job.copying = Some(Copying {
                    done: 0,
                    total: total.0,
                    bytes: 0,
                    total_bytes: total.1,
                    skipped: 0,
                    current: String::new(),
                    last: Mutex::new(None),
                });
                for source_name in names {
                    let to = rename_to.as_deref().unwrap_or(&source_name);
                    let source = child(&remote, &source_name)?;
                    let destination = child(&remote_path(destination), to)?;
                    if destination == source || destination.starts_with(&format!("{source}/")) {
                        return Err(Failure::new(
                            code::INVALID_PATH,
                            "Cannot copy or move an item into itself",
                        ));
                    }
                    // An item with something left out isn't reported as done.
                    if place(session, &source, &destination, move_items, job).await? {
                        send(Response::Item {
                            id,
                            name: source_name.clone(),
                            to: (to != source_name).then(|| to.to_owned()),
                        });
                    }
                    if let (Some(copying), true) = (&mut job.copying, move_items) {
                        copying.done += 1;
                    }
                }
                job.copied(0, true);
                done(id, Some(dst), None);
            }
            Request::WriteCommit { progress, .. } => {
                let stage = staged.as_mut().unwrap();
                job.report_upload(progress.then(|| UploadProgress::new(id, stage.size)));
                if stage.offset != stage.size {
                    return Err(Failure::new(
                        code::INVALID_PATH,
                        "Write transaction is incomplete",
                    ));
                }
                match &stage.revision {
                    Some(revision) => replace(session, &remote, revision, &mut stage.file, stage.mtime, job).await?,
                    None => upload(sftp, &remote, &mut stage.file, stage.mtime, job).await?,
                }
                done(id, None, None);
            }
            Request::RemoveIfRevision { revision: expected, .. } => {
                // Checked right before, as SFTP can't do both in one step. A
                // link isn't what was read, but what it leads to.
                let attrs = sftp.symlink_metadata(&remote).await?;
                if !attrs.is_regular() || revision(&session.connection, &remote, &attrs)? != expected {
                    return Err(Failure::new("changed", "The file changed on the server; it was not removed"));
                }
                sftp.remove_file(&remote).await?;
                done(id, None, None);
            }
            Request::RemoveEmptyDir { .. } => {
                sftp.remove_dir(remote).await?;
                done(id, None, None);
            }
            Request::SetMtime { mtime, .. } => {
                set_times(sftp, &remote, mtime).await?;
                done(id, None, None);
            }
            Request::Props { names, .. } => {
                read_props(sftp, id, &remote, &names, job).await?;
                done(id, None, None);
            }
            Request::SetProps { names, set, recurse, .. } => {
                let changes = check_changes(&set)?;
                set_props(sftp, id, &remote, &names, &changes, recurse, job).await?;
                done(id, None, None);
            }
            _ => {
                return Err(Failure::new(
                    code::UNSUPPORTED,
                    "Operation is not supported by SFTP",
                ));
            }
        }
        Ok(())
    }
    .await;
    if result
        .as_ref()
        .is_err_and(|error| matches!(error.code, "sftp" | "connection"))
    {
        // Reconnect on the next request, never replay a possibly completed mutation.
        *session_guard = None;
    }
    result
}

fn shell_key(name: &str, connection: &Connection) -> String {
    let mut digest = Sha256::new();
    digest.update(connection.host.as_bytes());
    digest.update([0]);
    digest.update(connection.port.to_be_bytes());
    digest.update(connection.username.as_bytes());
    digest.update([0]);
    digest.update(
        connection
            .host_key
            .as_deref()
            .unwrap_or_default()
            .as_bytes(),
    );
    format!("{name}:{:x}", digest.finalize())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuietShell {
    Bash,
    Zsh,
}

struct ShellPrompt {
    cwd: xcmd_core::shell::Prompt,
    control: xcmd_core::shell::Prompt,
    quiet_cd: Option<QuietShell>,
    /// The line editor has started (and switched off echo) since the
    /// last directory report, so quiet control input is safe to send.
    ready: bool,
    pending_cd: Option<String>,
    zsh_payload: Option<Vec<u8>>,
    zsh_input_ready: bool,
    zsh_control_active: bool,
    deferred_input: Vec<u8>,
}

impl ShellPrompt {
    fn new() -> Self {
        Self {
            cwd: xcmd_core::shell::Prompt::new("XCMD_SHELL"),
            control: xcmd_core::shell::Prompt::new("XCMD_SHELL_CD"),
            quiet_cd: None,
            ready: false,
            pending_cd: None,
            zsh_payload: None,
            zsh_input_ready: false,
            zsh_control_active: false,
            deferred_input: Vec::new(),
        }
    }

    /// Input for a directory change, or `None` while quiet control waits for
    /// the line editor's prompt.
    fn cd(&mut self, path: String) -> Option<Vec<u8>> {
        if self.quiet_cd.is_none() {
            return Some(format!("cd -- {}\r", xcmd_core::shell::quote(&path)).into_bytes());
        }
        self.pending_cd = Some(path);
        self.ready_cd()
    }

    /// Sends at most one quiet change per prompt; a newer request replaces
    /// one still waiting.
    fn ready_cd(&mut self) -> Option<Vec<u8>> {
        if self.zsh_input_ready {
            self.zsh_input_ready = false;
            return self.zsh_payload.take();
        }
        if !self.ready {
            return None;
        }
        let path = self.pending_cd.take()?;
        self.ready = false;
        if self.quiet_cd == Some(QuietShell::Zsh) {
            self.zsh_payload = Some(
                format!("{}\n", base64::engine::general_purpose::STANDARD.encode(path)).into_bytes()
            );
            self.zsh_control_active = true;
            Some(xcmd_core::shell::QUIET_CD_KEY.as_bytes().to_vec())
        } else {
            Some(xcmd_core::shell::bash_cd(&path))
        }
    }

    // Keep user input out of the Zsh widget's control payload.
    fn ready_input(&mut self) -> Option<Vec<u8>> {
        if !self.zsh_control_active || !self.ready {
            return None;
        }
        self.zsh_control_active = false;
        if self.deferred_input.is_empty() {
            return None;
        }
        self.ready = false;
        Some(std::mem::take(&mut self.deferred_input))
    }
}

fn shell_output(id: u64, name: &str, bytes: &[u8], prompt: &mut ShellPrompt) -> Result<()> {
    for chunk in bytes.chunks(8192) {
        send(Response::ShellData {
            id,
            data: base64::engine::general_purpose::STANDARD.encode(chunk),
        });
        // Each OSC ends with BEL or ST, so splitting after them keeps the
        // directory and ready markers in stream order.
        for piece in chunk.split_inclusive(|&b| b == 7 || b == b'\\') {
            shell_markers(id, name, piece, prompt)?;
        }
    }
    Ok(())
}

fn shell_markers(id: u64, name: &str, chunk: &[u8], prompt: &mut ShellPrompt) -> Result<()> {
    for value in prompt.control.feed(chunk) {
        let mode = base64::engine::general_purpose::STANDARD
            .decode(value)
            .map_err(|_| Failure::new("shell", "Invalid shell directory control encoding"))?;
        match mode.as_slice() {
            b"bash" => {
                prompt.quiet_cd = Some(QuietShell::Bash);
                prompt.ready = false;
            }
            b"zsh" => {
                prompt.quiet_cd = Some(QuietShell::Zsh);
                prompt.ready = false;
            }
            b"ready" if prompt.quiet_cd.is_some() => prompt.ready = true,
            b"input" if prompt.quiet_cd == Some(QuietShell::Zsh)
                && prompt.zsh_payload.is_some() => {
                prompt.zsh_input_ready = true;
            }
            _ => return Err(Failure::new(
                "shell",
                "Invalid shell directory control mode",
            )),
        }
    }
    for value in prompt.cwd.feed(chunk) {
        prompt.ready = false;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(value)
            .map_err(|_| Failure::new("shell", "Invalid shell directory report"))?;
        let path = String::from_utf8(decoded)
            .map_err(|_| Failure::new("shell", "Shell directory is not UTF-8"))?;
        if !path.starts_with('/') {
            return Err(Failure::new("shell", "Shell directory is not absolute"));
        }
        send(Response::ShellCwd {
            id,
            path: normalize(&format!("/{name}{}", normalize(&path, None)?), None)?,
        });
    }
    Ok(())
}

async fn shell_reply(
    channel: &mut russh::Channel<client::Msg>,
    name: &str,
    prompt: &mut ShellPrompt,
    job: &mut Job,
) -> Result<()> {
    loop {
        let message = tokio::select! {
            result = tokio::time::timeout(TIMEOUT, channel.wait()) => result.map_err(|_| Failure::new("shell", "SSH shell request timed out"))?,
            _ = job.cancelled() => return Err(Failure::new(code::CANCELLED, "Cancelled")),
        };
        match message {
            Some(russh::ChannelMsg::Success) => return Ok(()),
            Some(russh::ChannelMsg::Failure) => {
                return Err(Failure::new(
                    code::UNSUPPORTED,
                    "SSH server refused an interactive shell or PTY",
                ))
            }
            Some(
                russh::ChannelMsg::Data { data } | russh::ChannelMsg::ExtendedData { data, .. },
            ) => shell_output(job.id, name, &data, prompt)?,
            None | Some(russh::ChannelMsg::Close | russh::ChannelMsg::Eof) => {
                return Err(Failure::new("shell", "SSH shell closed during startup"))
            }
            _ => {}
        }
    }
}

async fn shell(path: &str, cols: u16, rows: u16, clients: &Clients, job: &mut Job) -> Result<()> {
    let path = normalize(path, None)?;
    if path.chars().any(char::is_control) {
        return Err(Failure::new(
            code::INVALID_PATH,
            "Shell paths cannot contain control characters",
        ));
    }
    if path.is_empty() {
        return Err(Failure::new(
            code::UNSUPPORTED,
            "Terminal unavailable for this location",
        ));
    }
    if cols == 0 || rows == 0 {
        return Err(Failure::new(
            code::INVALID_PATH,
            "Terminal dimensions must be positive",
        ));
    }
    let (name, remote) = split(&path)?;
    let connection = connections::load()?
        .remove(name)
        .ok_or_else(|| Failure::new(code::NOT_FOUND, "SFTP connection not found"))?;
    let session = clients.session(name, &connection, job).await?;
    let mut channel = network(session.as_ref().unwrap().ssh.channel_open_session()).await?;
    drop(session);
    let mut commands = job
        .commands
        .take()
        .ok_or_else(|| Failure::new("shell", "Shell command receiver unavailable"))?;
    let mut prompt = ShellPrompt::new();
    let result = async {
        network(channel.request_pty(true, "xterm-256color", cols.into(), rows.into(), 0, 0, &[])).await?;
        shell_reply(&mut channel, name, &mut prompt, job).await?;
        network(channel.exec(true, xcmd_core::shell::remote_command(&remote_path(remote), "XCMD_SHELL"))).await?;
        shell_reply(&mut channel, name, &mut prompt, job).await?;
        loop {
            tokio::select! {
                _ = job.cancelled() => return Err(Failure::new(code::CANCELLED, "Cancelled")),
                command = commands.recv() => match command {
                    Some(Request::ShellInput { data, .. }) => {
                        if data.len() > 16384 { return Err(Failure::new("shell", "Shell input chunk is too large")); }
                        let bytes = base64::engine::general_purpose::STANDARD.decode(data).map_err(|_| Failure::new("shell", "Invalid shell input encoding"))?;
                        if bytes.len() > 8192 { return Err(Failure::new("shell", "Shell input chunk is too large")); }
                        if prompt.zsh_control_active {
                            if prompt.deferred_input.len() + bytes.len() > 65536 {
                                return Err(Failure::new("shell", "Too much terminal input while changing directory"));
                            }
                            prompt.deferred_input.extend_from_slice(&bytes);
                        } else {
                            network(channel.data_bytes(bytes)).await?;
                        }
                    }
                    Some(Request::ShellResize { cols, rows, .. }) => {
                        if cols == 0 || rows == 0 { return Err(Failure::new("shell", "Terminal dimensions must be positive")); }
                        network(channel.window_change(cols.into(), rows.into(), 0, 0)).await?;
                    }
                    Some(Request::ShellCd { path: dst, .. }) => {
                        if dst.chars().any(char::is_control) {
                            return Err(Failure::new(code::INVALID_PATH, "Shell paths cannot contain control characters"));
                        }
                        let dst = normalize(&dst, None)?;
                        let (destination, remote) = split(&dst)?;
                        if destination != name { return Err(Failure::new(code::INVALID_PATH, "Cannot change the connection of an existing shell")); }
                        if let Some(bytes) = prompt.cd(remote_path(remote)) {
                            network(channel.data_bytes(bytes)).await?;
                        }
                    }
                    // Of another request, finished meanwhile: sessions are
                    // told in case it is something they run.
                    Some(Request::Cancel { .. }) => {}
                    None => return Err(Failure::new(code::CANCELLED, "Shell control channel closed")),
                    _ => return Err(Failure::new("shell", "Invalid shell control request")),
                },
                message = channel.wait() => match message {
                    Some(russh::ChannelMsg::Data { data } | russh::ChannelMsg::ExtendedData { data, .. }) => {
                        shell_output(job.id, name, &data, &mut prompt)?;
                        if let Some(bytes) = prompt.ready_input() {
                            network(channel.data_bytes(bytes)).await?;
                        }
                        if let Some(bytes) = prompt.ready_cd() {
                            network(channel.data_bytes(bytes)).await?;
                        }
                    }
                    Some(russh::ChannelMsg::ExitStatus { exit_status }) if exit_status != 0 => return Err(Failure::new("shell", format!("SSH shell exited with status {exit_status}"))),
                    None | Some(russh::ChannelMsg::Close) => { done(job.id, None, None); return Ok(()); }
                    _ => {}
                }
            }
        }
    }.await;
    if let Err(error) = network(channel.close()).await {
        if result.is_ok() {
            return Err(error);
        }
        eprintln!("xcmd-plugin-sftp: shell cleanup failed: {}", error.message);
    }
    result
}

pub fn done(id: u64, path: Option<String>, name: Option<String>) {
    let parent = path.as_deref().and_then(parent);
    send(Response::Done {
        id,
        path,
        parent,
        name,
    });
}

#[cfg(test)]
#[path = "fixture.rs"]
mod fixture;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_directory_control_uses_the_bash_binding_after_the_prompt() {
        let mut prompt = ShellPrompt::new();
        shell_markers(1, "server", b"\x1b]1337;SetUserVar=XCMD_SHELL_CD=YmFzaA==\x07", &mut prompt).unwrap();
        assert!(prompt.cd("/one".into()).is_none());
        shell_markers(1, "server", b"\x1b]1337;SetUserVar=XCMD_SHELL_CD=cmVhZHk=\x07", &mut prompt).unwrap();
        assert_eq!(prompt.ready_cd().unwrap(), b"\x18\x1dL29uZQ==\n");
    }

    #[test]
    fn zsh_directory_control_waits_for_the_widget_before_sending_the_path() {
        let mut prompt = ShellPrompt::new();
        shell_markers(1, "server", b"\x1b]1337;SetUserVar=XCMD_SHELL_CD=enNo\x07", &mut prompt).unwrap();
        assert!(prompt.cd("/one ' \u{17d}".into()).is_none());
        shell_markers(1, "server", b"\x1b]1337;SetUserVar=XCMD_SHELL_CD=cmVhZHk=\x07", &mut prompt).unwrap();
        assert_eq!(prompt.ready_cd().unwrap(), xcmd_core::shell::QUIET_CD_KEY.as_bytes());
        assert!(prompt.ready_cd().is_none());
        assert!(prompt.cd("/new".into()).is_none());
        shell_markers(1, "server", b"\x1b]1337;SetUserVar=XCMD_SHELL_CD=aW5wdXQ=\x07", &mut prompt).unwrap();
        let payload = prompt.ready_cd().unwrap();
        assert_eq!(payload, format!("{}\n", base64::engine::general_purpose::STANDARD.encode("/one ' \u{17d}")).as_bytes());
        assert!(prompt.ready_cd().is_none());
        prompt.deferred_input.extend_from_slice(b"typed input");
        shell_markers(1, "server", b"\x1b]1337;SetUserVar=XCMD_SHELL_CD=cmVhZHk=\x07", &mut prompt).unwrap();
        assert_eq!(prompt.ready_input().unwrap(), b"typed input");
        assert!(prompt.ready_cd().is_none());
        shell_markers(1, "server", b"\x1b]1337;SetUserVar=XCMD_SHELL_CD=cmVhZHk=\x07", &mut prompt).unwrap();
        assert_eq!(prompt.ready_cd().unwrap(), xcmd_core::shell::QUIET_CD_KEY.as_bytes());
        shell_markers(1, "server", b"\x1b]1337;SetUserVar=XCMD_SHELL_CD=aW5wdXQ=\x07", &mut prompt).unwrap();
        assert_eq!(prompt.ready_cd().unwrap(), b"L25ldw==\n");
        assert!(shell_markers(1, "server", b"\x1b]1337;SetUserVar=XCMD_SHELL_CD=aW5wdXQ=\x07", &mut prompt).is_err());
    }

    #[test]
    fn paths_stay_in_virtual_namespace_and_child_names_are_safe() {
        assert_eq!(
            normalize("../other", Some("/server/home")).unwrap(),
            "/server/other"
        );
        assert_eq!(normalize("/../../server", None).unwrap(), "/server");
        assert_eq!(normalize("", None).unwrap(), "");
        assert_eq!(normalize("/", None).unwrap(), "");
        assert_eq!(normalize("server", Some("")).unwrap(), "/server");
        assert_eq!(normalize("..", Some("/server")).unwrap(), "");
        assert_eq!(split("/server/home/user").unwrap(), ("server", "home/user"));
        assert_eq!(remote_path(""), "/");
        assert!(child("/", "../escape").is_err());
        assert!(child("/", "nested/name").is_err());
        assert_eq!(parent("/server"), Some(String::new()));
    }

    #[test]
    fn staged_writes_reject_empty_revisions_bad_offsets_and_excess_data() {
        let writes = Writes::default();
        assert!(stage_write(
            &writes,
            1,
            "/server/file".into(),
            1,
            Some(String::new()),
            None
        )
        .is_err());
        stage_write(&writes, 1, "/server/file".into(), 1, None, Some(1_600_000_000)).unwrap();
        assert!(stage_chunk(&writes, 1, 1, "YQ==").is_err());
        assert!(stage_chunk(&writes, 1, 0, "YWI=").is_err());
        assert_eq!(stage_chunk(&writes, 1, 0, "YQ==").unwrap(), 1);
        assert!(stage_chunk(&writes, 1, 1, "YQ==").is_err());
    }
}
