//! A file system of files on servers (FTP, WebDAV…), one per saved
//! connection, as a whole plugin: [`Remote`] answers the protocol, and a
//! [`Backend`] connects and a [`Session`] does the file operations.
//!
//! Paths are `/<connection>/<path on the server>`; `""` is the top level,
//! the saved connections, which are made, renamed, reordered, removed and
//! edited (Properties) there. Passwords are asked for when the server wants
//! one and saved on request; a certificate that doesn't verify is shown and,
//! if the user trusts it, pinned in the connection's settings.

use std::collections::HashMap;
use std::future::Future;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use serde::{de::DeserializeOwned, Serialize};
use xcmd_protocol::props::{group, PropChange, PropDecl, PropItem, PropType, PropValue};
use xcmd_protocol::{code, item_icon, op, root, Choice, ColumnDef, ColumnType, Entry, FormField, Kind, NameRules, PluginInfo, Request, Response, Root, RootAction, Value, MAX_READ_BYTES, MAX_WRITE_BYTES, PROTOCOL_VERSION, UploadProgress, ItemInfo};

use crate::connections::{validate_name, Store};
use crate::credentials::Secret;
use crate::{send, Failure, Job, Plugin, Result};

/// The drive menu's action (and F7 at the top level).
pub const NEW_CONNECTION: &str = "new-connection";
/// The Properties tab of a saved connection's settings.
pub const CONNECTION: &str = "connection";
/// A file changed since its revision was read.
pub const CHANGED: &str = "changed";

/// An item of a folder on the server.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub directory: bool,
    /// Files: bytes, if known.
    pub size: Option<u64>,
    /// Unix seconds.
    pub mtime: Option<i64>,
    pub link: bool,
}

/// A file's size and revision (what a conditional write must still find).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Meta {
    pub size: u64,
    pub revision: String,
}

/// What a write expects at its destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expect {
    /// Nothing: creates the file only if there is none.
    Absent,
    /// The file at this revision (from [`Session::read`]).
    Revision(String),
}

/// Why connecting failed, where the user can help.
#[derive(Debug)]
pub enum ConnectError {
    /// A password is needed, or the one given was refused (the server's
    /// words, if any).
    Password(Option<String>),
    /// The server's certificate doesn't verify and isn't pinned.
    Certificate(crate::Refused),
    /// The server offers no encryption, and the connection asks for it.
    Unencrypted,
    Failed(Failure),
}

impl From<Failure> for ConnectError {
    fn from(failure: Failure) -> Self {
        ConnectError::Failed(failure)
    }
}

impl From<std::io::Error> for ConnectError {
    fn from(error: std::io::Error) -> Self {
        ConnectError::Failed(error.into())
    }
}

/// A connected server. Paths are absolute (`/`, `/docs/a.txt`).
pub trait Session: Send + Sync + 'static {
    /// Where the connection starts (`/`, or the user's home folder).
    fn home(&self) -> impl Future<Output = Result<String>> + Send;
    fn list(&self, path: &str, job: &Job) -> impl Future<Output = Result<Vec<RemoteEntry>>> + Send;
    /// The item at `path`; None if there is none.
    fn stat(&self, path: &str) -> impl Future<Output = Result<Option<RemoteEntry>>> + Send;
    /// The file's size and revision, and `length` bytes from `offset`
    /// (none for 0); `changed` if it isn't at revision `expected`.
    fn read(&self, path: &str, offset: u64, length: u64, expected: Option<&str>) -> impl Future<Output = Result<(Meta, Vec<u8>)>> + Send;
    /// Writes `size` bytes of `file` to `path` if it is as `expect`s
    /// (`changed` or `exists` if not), with modification time `mtime`
    /// where the server keeps one given. Tells `job` how much is
    /// [`uploaded`](Job::uploaded).
    fn write(&self, path: &str, file: std::fs::File, size: u64, expect: &Expect, mtime: Option<i64>, job: &Job) -> impl Future<Output = Result<()>> + Send;
    fn mkdir(&self, path: &str) -> impl Future<Output = Result<()>> + Send;
    /// Renames or moves; the destination doesn't exist (checked before).
    fn rename(&self, from: &str, to: &str) -> impl Future<Output = Result<()>> + Send;
    fn remove_file(&self, path: &str) -> impl Future<Output = Result<()>> + Send;
    /// Removes an empty folder.
    fn remove_dir(&self, path: &str) -> impl Future<Output = Result<()>> + Send;
    /// Removes a folder with everything in it, if the server does that in
    /// one request; false: it is removed item by item.
    fn remove_tree(&self, _path: &str) -> impl Future<Output = Result<bool>> + Send {
        async { Ok(false) }
    }
    /// Copies on the server, if it can; false: through this computer.
    fn copy(&self, _from: &str, _to: &str) -> impl Future<Output = Result<bool>> + Send {
        async { Ok(false) }
    }
    /// Sets the modification time; false if the server can't.
    fn set_mtime(&self, path: &str, mtime: i64) -> impl Future<Output = Result<bool>> + Send;
    /// Another server that what was asked for is on, where it would sign in
    /// if that were allowed (see [`Backend::allow_server`]): why the last
    /// request failed, once.
    fn refused_server(&self) -> Option<String> {
        None
    }
    /// The user allowed it to sign in to `server` too.
    fn allow_server(&self, _server: &str) {}
}

/// Connections a [`Backend`] found: their names and settings, in order.
pub type Found<C> = Vec<(String, C)>;

/// The protocol a [`Remote`] plugin speaks: its connections and how to
/// connect.
pub trait Backend: Send + Sync + 'static {
    type Config: Serialize + DeserializeOwned + Clone + PartialEq + Send + Sync + 'static;
    type Session: Session;
    const STORE: Store;

    /// Its name in messages on stderr (`xcmd-plugin-ftp`).
    fn program(&self) -> &'static str;
    /// What it says in `hello` (see [`info`]).
    fn info(&self) -> PluginInfo;
    /// Asks for a new connection's settings (and its name, unless given),
    /// until they are valid or the form is cancelled.
    fn ask_new(&self, name: Option<&str>, job: &mut Job) -> impl Future<Output = Result<(String, Self::Config)>> + Send;
    /// The values of the top level's columns for a connection.
    fn root_values(&self, config: &Self::Config) -> Vec<Value>;
    /// The connection's settings on its Properties tab.
    fn props(&self, config: &Self::Config) -> Vec<(String, PropValue)>;
    /// The connection with the Properties tab's changes.
    fn edit(&self, config: &Self::Config, set: &[(String, PropChange)]) -> Result<Self::Config>;
    /// Where its password is saved; None: it has none (anonymous).
    fn secret(&self, config: &Self::Config) -> Option<Secret>;
    /// Completes connection settings before connecting. Changes are saved
    /// only if the connection hasn't changed while the user was answering.
    fn prepare(&self, _config: &mut Self::Config, _job: &mut Job) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }
    fn connect(&self, config: &Self::Config, password: Option<&str>) -> impl Future<Output = std::result::Result<Self::Session, ConnectError>> + Send;
    /// The SSH server a connection goes through, if any.
    #[cfg(feature = "ssh")]
    fn ssh<'a>(&self, _config: &'a Self::Config) -> Option<&'a str> {
        None
    }
    /// [`Backend::connect`], through `client`.
    #[cfg(feature = "ssh")]
    fn connect_through(&self, _config: &Self::Config, _password: Option<&str>, _client: &Arc<crate::ssh::Client>) -> impl Future<Output = std::result::Result<Self::Session, ConnectError>> + Send {
        async { Err(Failure::new(code::UNSUPPORTED, "This can't go through an SSH tunnel").into()) }
    }
    /// The connection trusting a certificate (its fingerprint).
    fn trust(&self, config: &Self::Config, fingerprint: &str) -> Self::Config;
    /// The connection without encryption (the user agreed).
    fn allow_unencrypted(&self, config: &Self::Config) -> Self::Config {
        config.clone()
    }
    /// The connection allowed to sign in to `server` too, where a link on
    /// its server leads (the user agreed).
    fn allow_server(&self, config: &Self::Config, _server: &str) -> Self::Config {
        config.clone()
    }
    /// Signs in where the service's sign-in is in a browser (OAuth): the
    /// secret to connect with and save (a refresh token). None: a password
    /// is asked for.
    fn sign_in(&self, _config: &Self::Config, _job: &mut Job) -> impl Future<Output = Result<Option<String>>> + Send {
        async { Ok(None) }
    }
    /// The key of the terminal at connection `name`'s places (see
    /// plugin-owned shells in the protocol): None, no terminal there. A
    /// backend with terminals has `shell` in its `ops`.
    fn shell_key(&self, _name: &str) -> Option<String> {
        None
    }

    /// Runs a terminal (`shell_open`) of connection `name`, in its folder
    /// `remote`, `cols` × `rows`, until it closes: it sends its output and
    /// `done`, and takes input, resizes and `shell_cd` from `job`'s
    /// commands.
    fn shell(&self, _name: &str, _config: &Self::Config, _remote: &str, _cols: u16, _rows: u16, _job: Job) -> impl Future<Output = Result<()>> + Send {
        async { Err(Failure::new(code::UNSUPPORTED, "There's no terminal here")) }
    }

    /// Connections found rather than saved (attached devices), in order;
    /// None: the saved connections. Found ones can't be made, renamed,
    /// reordered, removed or edited.
    fn discover(&self) -> impl Future<Output = Result<Option<Found<Self::Config>>>> + Send {
        async { Ok(None) }
    }
}

/// `hello` of a server file system: `name` (`FTP`), its package, the top
/// level's columns after Name, the connection settings' declarations, and
/// whether files' times can be set.
pub fn info(name: &str, package: &str, root_columns: Vec<ColumnDef>, connection: Vec<PropDecl>, mtime: bool) -> PluginInfo {
    info_of(name, package, "files", root_columns, connection, mtime)
}

/// [`info`] of contribution `contribution` of its package.
pub fn info_of(name: &str, package: &str, contribution: &str, root_columns: Vec<ColumnDef>, connection: Vec<PropDecl>, mtime: bool) -> PluginInfo {
    let mut props = vec![if mtime { PropDecl::new("modified", "Modified", PropType::DateTime, group::TIMES).edit() } else { PropDecl::new("modified", "Modified", PropType::DateTime, group::TIMES) }];
    props.extend(connection);
    let mut ops = vec![op::ROOTS, op::REORDER, op::READ, op::WRITE, op::REMOVE_IF_REVISION, op::MKDIR, op::RENAME, op::DELETE, op::COPY, op::MOVE, op::SIZE, op::PROPS, op::SET_PROPS];
    if mtime {
        ops.push(op::MTIME);
    }
    let mut top = vec![ColumnDef::new("name", "Name", ColumnType::Name)];
    top.extend(root_columns);
    PluginInfo {
        props,
        layouts: Vec::new(),
        root_item_icon: Some(item_icon::SERVER.into()),
        root_columns: top,
        name: name.into(),
        version: Some(option_env!("XCMD_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")).into()),
        protocol: PROTOCOL_VERSION,
        sep: "/".into(),
        home: String::new(),
        root_name: Some(name.into()),
        root_icon: None,
        columns: vec![
            ColumnDef::new("name", "Name", ColumnType::Name),
            ColumnDef::new("ext", "Ext", ColumnType::Ext),
            ColumnDef::new("size", "Size", ColumnType::Size),
            ColumnDef::new("modified", "Modified", ColumnType::DateTime),
        ],
        ops: ops.into_iter().map(String::from).collect(),
        names: NameRules::basic("/"),
        local: false,
        container: None,
        package: Some(package.into()),
        contribution: Some(contribution.into()),
        roles: vec!["filesystem".into()],
        actions: Vec::new(),
    }
}

/// Whether `name` can be a new connection's: the reason if not.
pub fn new_name_problem(store: &Store, name: &str) -> Result<Option<String>> {
    if let Err(error) = validate_name(name) {
        return Ok(Some(error.message));
    }
    let taken = store.load::<toml::Value>()?.contains_key(name);
    Ok(taken.then(|| format!("A connection named “{name}” exists already.")))
}

/// A text field of a form that may stay empty.
pub fn optional(key: &str, label: &str, value: &str) -> FormField {
    FormField { required: false, ..crate::field(key, label, value) }
}

/// A Properties change's text (trimmed).
pub fn text(key: &str, change: &PropChange) -> Result<String> {
    match change {
        PropChange::Set(PropValue::Text(t)) => Ok(t.trim().to_owned()),
        _ => Err(Failure::new(code::INVALID_VALUE, format!("{key} must be text"))),
    }
}

/// A Properties change's port.
pub fn port(change: &PropChange) -> Result<u16> {
    let PropChange::Set(value) = change else { return Err(Failure::new(code::INVALID_VALUE, "The port must be a number")) };
    value
        .as_i64()
        .filter(|p| value.as_f64() == Some(*p as f64))
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p > 0)
        .ok_or_else(|| Failure::new(code::INVALID_VALUE, "The port must be a number from 1 to 65535"))
}

struct Stage {
    path: String,
    size: u64,
    offset: u64,
    revision: Option<String>,
    mtime: Option<i64>,
    file: std::fs::File,
}

/// An open session, and the SSH server it goes through.
struct Open<S> {
    session: Arc<S>,
    #[cfg(feature = "ssh")]
    through: Option<Arc<crate::ssh::Client>>,
}

impl<S> Open<S> {
    /// Not when the SSH server is gone: a session can't bring that back.
    fn usable(&self) -> bool {
        #[cfg(feature = "ssh")]
        return self.through.as_ref().is_none_or(|client| !client.handle.is_closed());
        #[cfg(not(feature = "ssh"))]
        true
    }
}

type Slot<S> = Arc<tokio::sync::Mutex<Option<Open<S>>>>;

/// The plugin: give it to [`crate::run`].
pub struct Remote<B: Backend> {
    pub backend: B,
    sessions: Mutex<HashMap<String, Slot<B::Session>>>,
    writes: Mutex<HashMap<u64, Stage>>,
    /// The backend has terminals (`shell` in its `ops`).
    shells: bool,
}

impl<B: Backend> Remote<B> {
    pub fn new(backend: B) -> Self {
        let shells = backend.info().supports(xcmd_protocol::op::SHELL);
        Self { backend, sessions: Mutex::new(HashMap::new()), writes: Mutex::new(HashMap::new()), shells }
    }
}

fn normalize(path: &str, base: Option<&str>) -> Result<String> {
    if path.contains(['\0', '\r', '\n']) {
        return Err(Failure::new(code::INVALID_PATH, "A path cannot contain NUL or line breaks"));
    }
    let combined = if path.is_empty() || path.starts_with('/') { path.to_owned() } else { format!("{}/{path}", base.unwrap_or("/")) };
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
    Ok(if parts.is_empty() { String::new() } else { format!("/{}", parts.join("/")) })
}

/// A path's connection and its path on the server (`/…`).
fn split(path: &str) -> Result<(String, String)> {
    let rest = path.strip_prefix('/').ok_or_else(|| Failure::new(code::INVALID_PATH, "Expected an absolute path"))?;
    let (name, remote) = rest.split_once('/').unwrap_or((rest, ""));
    validate_name(name)?;
    Ok((name.to_owned(), format!("/{remote}")))
}

fn parent(path: &str) -> Option<String> {
    (!path.is_empty()).then(|| path.rsplit_once('/').map_or("", |(p, _)| p).to_owned())
}

fn child(path: &str, name: &str) -> Result<String> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.chars().any(char::is_control) {
        return Err(Failure::new(code::INVALID_NAME, "Names must be nonempty and cannot contain / or control characters"));
    }
    Ok(format!("{}/{name}", path.trim_end_matches('/')))
}

fn done(id: u64, path: Option<String>, name: Option<String>) {
    let parent = path.as_deref().and_then(parent);
    send(Response::Done { id, path, parent, name });
}

fn entry(item: &RemoteEntry) -> Entry {
    Entry {
        name: item.name.clone(),
        kind: if item.directory { Kind::Dir } else { Kind::File },
        hidden: item.name.starts_with('.'),
        link: item.link,
        values: vec![
            match (item.directory, item.size) {
                (false, Some(size)) => Value::Int(size as i64),
                _ => Value::Null,
            },
            item.mtime.map_or(Value::Null, Value::Int),
        ],
    }
}

/// Throttled progress of a long operation.
struct Progress {
    id: u64,
    done: u64,
    bytes: u64,
    skipped: u64,
    last: Instant,
}

impl Progress {
    fn new(id: u64) -> Self {
        Self { id, done: 0, bytes: 0, skipped: 0, last: Instant::now() - Duration::from_secs(1) }
    }

    fn tick(&mut self, current: &str) {
        if self.last.elapsed() >= Duration::from_millis(200) {
            self.tell(current);
        }
    }

    fn tell(&mut self, current: &str) {
        self.last = Instant::now();
        send(Response::Progress { id: self.id, done: self.done, total: None, bytes: self.bytes, total_bytes: None, current: Some(current.to_owned()), skipped: self.skipped, waiting: None });
    }
}

impl<B: Backend> Remote<B> {
    fn slot(&self, name: &str) -> Slot<B::Session> {
        self.sessions.lock().unwrap().entry(name.to_owned()).or_default().clone()
    }

    /// Drops connection `name`'s session: the next request connects anew.
    async fn forget(&self, name: &str) {
        let slot = self.sessions.lock().unwrap().remove(name);
        if let Some(slot) = slot {
            *slot.lock().await = None;
        }
    }

    async fn connection(&self, name: &str) -> Result<B::Config> {
        let found = match self.backend.discover().await? {
            Some(found) => found.into_iter().find(|(n, _)| n == name).map(|(_, c)| c),
            None => B::STORE.load::<B::Config>()?.remove(name),
        };
        found.ok_or_else(|| Failure::new(code::NOT_FOUND, format!("{} connection “{name}” not found", B::STORE.label)))
    }

    /// The connections in their order: found ones, or the saved ones.
    async fn connections(&self) -> Result<(Vec<(String, B::Config)>, bool)> {
        if let Some(found) = self.backend.discover().await? {
            return Ok((found, true));
        }
        let mut saved = B::STORE.load::<B::Config>()?;
        let order = B::STORE.in_order(&saved)?;
        Ok((order.into_iter().filter_map(|n| saved.remove(&n).map(|c| (n, c))).collect(), false))
    }

    /// The session of connection `name`, connecting (and asking for a
    /// password, or whether to trust a certificate) if there is none.
    async fn session(&self, name: &str, job: &mut Job) -> Result<Arc<B::Session>> {
        let slot = self.slot(name);
        let mut guard = slot.lock().await;
        if let Some(open) = guard.as_ref().filter(|open| open.usable()) {
            return Ok(open.session.clone());
        }
        *guard = None;
        let mut config = self.connection(name).await?;
        let before = config.clone();
        self.backend.prepare(&mut config, job).await?;
        if config != before {
            B::STORE.replace(name, &before, &config, "The connection changed meanwhile; try again")?;
        }
        let secret = self.backend.secret(&config);
        let mut password = match &secret {
            Some(secret) => secret.get(job).await?,
            None => None,
        };
        let mut save = false;
        let label = B::STORE.label;
        #[cfg(feature = "ssh")]
        let through = match self.backend.ssh(&config) {
            Some(name) => Some(crate::ssh::tunnel::tunnel(name, job).await?),
            None => None,
        };
        loop {
            job.check()?;
            let given = password.as_deref().map(String::as_str);
            #[cfg(feature = "ssh")]
            let connected = match &through {
                Some(client) => self.backend.connect_through(&config, given, client).await,
                None => self.backend.connect(&config, given).await,
            };
            #[cfg(not(feature = "ssh"))]
            let connected = self.backend.connect(&config, given).await;
            match connected {
                Ok(session) => {
                    if let (true, Some(secret), Some(password)) = (save, &secret, &password) {
                        secret.set_or_confirm(password, job).await?;
                    }
                    let session = Arc::new(session);
                    *guard = Some(Open {
                        session: session.clone(),
                        #[cfg(feature = "ssh")]
                        through,
                    });
                    return Ok(session);
                }
                Err(ConnectError::Password(why)) => {
                    let Some(secret) = &secret else {
                        return Err(Failure::new(code::ACCESS_DENIED, why.unwrap_or_else(|| "The server refused the login".into())));
                    };
                    if let Some(token) = self.backend.sign_in(&config, job).await? {
                        password = Some(zeroize::Zeroizing::new(token));
                        save = true;
                        continue;
                    }
                    let why = match (why, password.is_some()) {
                        (Some(why), true) => format!("The password was refused: {why}\n"),
                        (None, true) => "The password was refused.\n".into(),
                        _ => String::new(),
                    };
                    let answer = job
                        .form(
                            &format!("{label} password"),
                            format!("{why}{}\nSaved passwords go to the OS credential store.", secret.account),
                            vec![FormField { secret: true, ..crate::field("password", "Password", "") }],
                            vec![Choice::new("save", "Save and connect"), Choice::new("connect", "Connect")],
                        )
                        .await?;
                    if !matches!(answer.choice.as_str(), "save" | "connect") {
                        return Err(Failure::cancelled());
                    }
                    save = answer.choice == "save";
                    password = Some(zeroize::Zeroizing::new(answer.values.get("password").cloned().unwrap_or_default()));
                }
                Err(ConnectError::Certificate(refused)) => {
                    let answer = job
                        .form(
                            "Untrusted certificate",
                            format!(
                                "The server's certificate can't be verified: {}.\n\nSHA-256 fingerprint:\n{}\n\nTrust it only if it is the one your server has. It is then accepted for this connection until it changes.",
                                refused.reason, refused.fingerprint
                            ),
                            Vec::new(),
                            vec![Choice::new("trust", "Trust and connect")],
                        )
                        .await?;
                    if answer.choice != "trust" {
                        return Err(Failure::cancelled());
                    }
                    let trusted = self.backend.trust(&config, &refused.fingerprint);
                    B::STORE.replace(name, &config, &trusted, "The connection changed meanwhile; try again")?;
                    config = trusted;
                }
                Err(ConnectError::Unencrypted) => {
                    let answer = job
                        .form(
                            "No encryption",
                            "The server doesn't offer encryption (TLS). Without it, your password and files cross the network as they are, readable on the way.\n\nConnect without encryption from now on?".into(),
                            Vec::new(),
                            vec![Choice::new("plain", "Connect without encryption")],
                        )
                        .await?;
                    if answer.choice != "plain" {
                        return Err(Failure::cancelled());
                    }
                    let plain = self.backend.allow_unencrypted(&config);
                    B::STORE.replace(name, &config, &plain, "The connection changed meanwhile; try again")?;
                    config = plain;
                }
                Err(ConnectError::Failed(failure)) => return Err(failure),
            }
        }
    }

    /// Folder `path`'s items. If it is on another server (a DFS link), the
    /// user is asked whether to sign in there, once for the connection.
    async fn list(&self, name: &str, session: &B::Session, path: &str, job: &mut Job) -> Result<Vec<RemoteEntry>> {
        loop {
            let _ = session.refused_server();
            let error = match session.list(path, job).await {
                Ok(items) => return Ok(items),
                Err(error) => error,
            };
            let Some(server) = session.refused_server() else { return Err(error) };
            let answer = job
                .form(
                    "Another server",
                    format!("This folder is on another server:\n{server}\n\nTo open it, this connection signs in there with the same username and password. Allow it only if you know the server: a link can lead anywhere."),
                    Vec::new(),
                    vec![Choice::new("allow", "Sign in there")],
                )
                .await?;
            if answer.choice != "allow" {
                return Err(Failure::cancelled());
            }
            let config = self.connection(name).await?;
            B::STORE.replace(name, &config, &self.backend.allow_server(&config, &server), "The connection changed meanwhile; try again")?;
            session.allow_server(&server);
        }
    }

    /// The top level: the saved connections.
    async fn top(&self, request: Request, mut job: Job) -> Result<bool> {
        let id = request.id();
        let at_top = |path: &str| normalize(path, None).is_ok_and(|p| p.is_empty());
        let store = B::STORE;
        match request {
            Request::Roots { .. } => {
                let (connections, found) = self.connections().await?;
                send(Response::Roots {
                    id,
                    group: store.label.into(),
                    path: Some(String::new()),
                    items: connections.into_iter().map(|(n, _)| Root::new(format!("/{n}"), n, root::NETWORK)).collect(),
                    actions: if found { Vec::new() } else { vec![RootAction::new(NEW_CONNECTION, "New connection…")] },
                });
                done(id, None, None);
            }
            Request::List { path, base, .. } if normalize(&path, base.as_deref())?.is_empty() => {
                send(Response::Location { id, path: String::new(), parent: None, layout: None });
                if self.shells {
                    send(Response::ShellContext { id, path: String::new(), key: None });
                }
                let items = self
                    .connections()
                    .await?
                    .0
                    .into_iter()
                    .map(|(name, config)| {
                        let values = self.backend.root_values(&config);
                        Entry { name, kind: Kind::Dir, hidden: false, link: false, values }
                    })
                    .collect();
                send(Response::Items { id, items });
                done(id, Some(String::new()), None);
            }
            Request::Props { path, names, .. } if at_top(&path) && self.backend.discover().await?.is_some() => {
                let found = self.backend.discover().await?.unwrap_or_default();
                let items: Vec<PropItem> = found.iter().filter(|(n, _)| names.contains(n)).map(|(n, c)| PropItem { name: n.clone(), values: self.backend.props(c) }).collect();
                if !items.is_empty() {
                    send(Response::Props { id, items });
                }
                done(id, None, None);
            }
            // Found connections stay as they are found.
            Request::RootAction { .. } | Request::Reorder { .. } | Request::Mkdir { .. } | Request::Rename { .. } | Request::Copy { .. } | Request::Delete { .. } | Request::SetProps { .. }
                if self.backend.discover().await?.is_some() =>
            {
                return Err(Failure::new(code::UNSUPPORTED, format!("{} devices are found, not made or changed here", store.label)));
            }
            Request::RootAction { action, .. } if action == NEW_CONNECTION => {
                let (name, config) = self.backend.ask_new(None, &mut job).await?;
                store.insert(&name, &config)?;
                done(id, Some(format!("/{name}")), None);
            }
            Request::RootAction { action, .. } => return Err(Failure::new(code::UNSUPPORTED, format!("Unknown action {action:?}"))),
            Request::Reorder { path, names, .. } if at_top(&path) => {
                store.reorder::<B::Config>(&names)?;
                done(id, Some(String::new()), None);
            }
            Request::Reorder { .. } => return Err(Failure::new(code::UNSUPPORTED, "Only the saved connections can be reordered")),
            Request::Mkdir { path, name, .. } if at_top(&path) => {
                if let Some(problem) = new_name_problem(&store, &name)? {
                    let code = if problem.contains("exists") { code::EXISTS } else { code::INVALID_NAME };
                    return Err(Failure::new(code, problem));
                }
                let (name, config) = self.backend.ask_new(Some(&name), &mut job).await?;
                store.insert(&name, &config)?;
                done(id, Some(String::new()), Some(name));
            }
            Request::Rename { path, name, to, .. } if at_top(&path) => {
                if name != to {
                    store.rename(&name, &to)?;
                    self.forget(&name).await;
                }
                done(id, Some(String::new()), Some(to));
            }
            Request::Copy { path, names, dst, rename_to, move_items, .. } if at_top(&path) => {
                if !move_items || !normalize(&dst, Some("/"))?.is_empty() {
                    return Err(Failure::new(code::UNSUPPORTED, "Saved connections can only be renamed"));
                }
                for name in names {
                    let to = rename_to.clone().unwrap_or_else(|| name.clone());
                    if to != name {
                        store.rename(&name, &to)?;
                        self.forget(&name).await;
                    }
                    send(Response::Item { id, name: name.clone(), to: (to != name).then_some(to) });
                }
                done(id, Some(String::new()), None);
            }
            Request::Delete { path, names, trash, .. } if at_top(&path) => {
                if trash {
                    return Err(Failure::new(code::UNSUPPORTED, "Saved connections have no trash"));
                }
                for name in names {
                    job.check()?;
                    let config = self.connection(&name).await?;
                    store.remove(&name)?;
                    self.forget(&name).await;
                    // Its password, unless another connection uses it.
                    if let Some(secret) = self.backend.secret(&config) {
                        let others = store.load::<B::Config>()?;
                        if !others.values().any(|c| self.backend.secret(c).as_ref() == Some(&secret)) {
                            let _ = secret.forget().await;
                        }
                    }
                    #[cfg(feature = "ssh")]
                    if let Some(ssh) = self.backend.ssh(&config) {
                        crate::ssh::tunnel::release(ssh).await?;
                    }
                    send(Response::Item { id, name, to: None });
                }
                done(id, Some(String::new()), None);
            }
            Request::Props { path, names, .. } if at_top(&path) => {
                let saved = store.load::<B::Config>()?;
                let items: Vec<PropItem> = names.iter().filter_map(|n| saved.get(n).map(|c| PropItem { name: n.clone(), values: self.backend.props(c) })).collect();
                if !items.is_empty() {
                    send(Response::Props { id, items });
                }
                done(id, None, None);
            }
            Request::SetProps { path, names, set, .. } if at_top(&path) => {
                // Every change is checked before any is saved.
                let mut saved = store.load::<B::Config>()?;
                let mut edits = Vec::new();
                for name in &names {
                    let before = saved.remove(name).ok_or_else(|| Failure::new(code::NOT_FOUND, format!("Connection “{name}” not found")))?;
                    let after = self.backend.edit(&before, &set)?;
                    edits.push((name.clone(), before, after));
                }
                for (name, before, after) in edits {
                    job.check()?;
                    if after != before {
                        #[cfg(feature = "ssh")]
                        if let Some(ssh) = self.backend.ssh(&after) {
                            crate::ssh::tunnel::adopt(&crate::ssh::tunnel::Hop::parse(ssh)?)?;
                        }
                        store.replace(&name, &before, &after, "The connection changed meanwhile; read it again")?;
                        self.forget(&name).await;
                        // Another account: the old one's password, unless
                        // another connection uses it.
                        if let Some(old) = self.backend.secret(&before).filter(|old| self.backend.secret(&after).as_ref() != Some(old)) {
                            if !store.load::<B::Config>()?.values().any(|c| self.backend.secret(c).as_ref() == Some(&old)) {
                                let _ = old.forget().await;
                            }
                        }
                    }
                    send(Response::Props { id, items: vec![PropItem { name: name.clone(), values: self.backend.props(&after) }] });
                    send(Response::Item { id, name, to: None });
                }
                done(id, None, None);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// Removes `path` and everything in it.
async fn remove_tree<S: Session>(session: &S, path: &str, item: &RemoteEntry, progress: &mut Progress, job: &Job) -> Result<()> {
    job.check()?;
    progress.tick(path);
    if !item.directory || item.link {
        session.remove_file(path).await?;
    } else if !session.remove_tree(path).await? {
        for child in session.list(path, job).await? {
            Box::pin(remove_tree(session, &format!("{}/{}", path.trim_end_matches('/'), child.name), &child, progress, job)).await?;
        }
        session.remove_dir(path).await?;
    }
    progress.done += 1;
    Ok(())
}

/// A file's bytes, read through this computer into a temporary file, with
/// its size and revision.
async fn download<S: Session>(session: &S, path: &str, progress: &mut Progress, job: &Job) -> Result<(std::fs::File, Meta)> {
    let mut file = tempfile::tempfile()?;
    let (meta, _) = session.read(path, 0, 0, None).await?;
    let mut offset = 0;
    while offset < meta.size {
        job.check()?;
        let (_, bytes) = session.read(path, offset, MAX_READ_BYTES.min(meta.size - offset), Some(&meta.revision)).await?;
        if bytes.is_empty() {
            return Err(Failure::new(CHANGED, "The file got shorter while it was read"));
        }
        file.write_all(&bytes)?;
        offset += bytes.len() as u64;
        progress.bytes += bytes.len() as u64;
        progress.tick(path);
    }
    file.seek(SeekFrom::Start(0))?;
    Ok((file, meta))
}

/// Copies `from` (of `source`) to `to` (of `target`), folders with all
/// in them; on the server where it can (the same session).
async fn copy_tree<S: Session>(source: &S, from: &str, item: &RemoteEntry, target: &S, to: &str, progress: &mut Progress, job: &Job) -> Result<()> {
    job.check()?;
    let same = std::ptr::eq(source, target);
    if same && target.copy(from, to).await? {
        progress.done += 1;
        return Ok(());
    }
    if item.directory {
        target.mkdir(to).await?;
        for child in source.list(from, job).await? {
            let (a, b) = (format!("{}/{}", from.trim_end_matches('/'), child.name), format!("{}/{}", to.trim_end_matches('/'), child.name));
            Box::pin(copy_tree(source, &a, &child, target, &b, progress, job)).await?;
        }
        if let Some(mtime) = item.mtime {
            let _ = target.set_mtime(to, mtime).await;
        }
    } else {
        let (file, meta) = download(source, from, progress, job).await?;
        target.write(to, file, meta.size, &Expect::Absent, item.mtime, job).await?;
    }
    progress.done += 1;
    Ok(())
}

/// Copies or moves `from` (of `source`) to `to` (of `target`): folders are
/// merged with those there, and files there are asked about. False if
/// something was left out (and so, of a move, is still at the source).
#[allow(clippy::too_many_arguments)]
async fn place<S: Session>(source: &S, from: &str, item: &RemoteEntry, target: &S, to: &str, moving: bool, progress: &mut Progress, job: &mut Job) -> Result<bool> {
    job.check()?;
    let same = std::ptr::eq(source, target);
    let Some(there) = target.stat(to).await? else {
        if moving && same {
            source.rename(from, to).await?;
            progress.done += 1;
        } else {
            copy_tree(source, from, item, target, to, progress, job).await?;
            if moving {
                remove_tree(source, from, item, &mut Progress::new(progress.id), job).await?;
            }
        }
        return Ok(true);
    };
    let real_dir = |item: &RemoteEntry| item.directory && !item.link;
    if real_dir(item) && real_dir(&there) {
        let mut complete = true;
        for child in source.list(from, job).await? {
            let (a, b) = (format!("{}/{}", from.trim_end_matches('/'), child.name), format!("{}/{}", to.trim_end_matches('/'), child.name));
            complete &= Box::pin(place(source, &a, &child, target, &b, moving, progress, job)).await?;
        }
        if moving && complete {
            source.remove_dir(from).await?;
        }
        progress.done += 1;
        return Ok(complete);
    }
    let info = |item: &RemoteEntry| ItemInfo { is_dir: item.directory, size: item.size.filter(|_| !item.directory), modified: item.mtime };
    progress.tell(from);
    if !job.replaces(&there.name, info(item), info(&there)).await? {
        progress.skipped += 1;
        return Ok(false);
    }
    // Replaced only as it is now, and of a move, removed only as it was read.
    let (now, _) = target.read(to, 0, 0, None).await?;
    let (file, meta) = download(source, from, progress, job).await?;
    target.write(to, file, meta.size, &Expect::Revision(now.revision), item.mtime, job).await?;
    if moving {
        source.read(from, 0, 0, Some(&meta.revision)).await?;
        source.remove_file(from).await?;
    }
    progress.done += 1;
    Ok(true)
}

/// Adds up a folder: (bytes, files, folders), sending the total so far.
async fn add_up<S: Session>(session: &S, path: &str, name: &str, id: u64, totals: &mut (u64, u64, u64), last: &mut Instant, job: &Job) -> Result<()> {
    for child in session.list(path, job).await? {
        job.check()?;
        if child.directory && !child.link {
            totals.2 += 1;
            Box::pin(add_up(session, &format!("{}/{}", path.trim_end_matches('/'), child.name), name, id, totals, last, job)).await?;
        } else {
            totals.0 += child.size.unwrap_or(0);
            totals.1 += 1;
        }
        if last.elapsed() >= Duration::from_millis(100) {
            *last = Instant::now();
            send(Response::Size { id, name: name.to_owned(), bytes: totals.0, files: totals.1, folders: totals.2, complete: false, partial: false });
        }
    }
    Ok(())
}

impl<B: Backend> Plugin for Remote<B> {
    fn program(&self) -> &'static str {
        self.backend.program()
    }

    fn info(&self) -> PluginInfo {
        self.backend.info()
    }

    /// Staged writes: begin, chunks and abort are answered at once.
    fn immediate(&self, request: Request) -> Option<Request> {
        match request {
            Request::WriteBegin { id, path, size, revision, mtime } => {
                let staged = (|| -> Result<Stage> {
                    if revision.as_deref() == Some("") {
                        return Err(Failure::new(code::INVALID_PATH, "A revision must not be empty"));
                    }
                    let path = normalize(&path, None)?;
                    split(&path)?;
                    Ok(Stage { path, size, offset: 0, revision, mtime, file: tempfile::tempfile()? })
                })();
                let mut writes = self.writes.lock().unwrap();
                match staged {
                    Ok(_) if writes.contains_key(&id) => send(Response::error(id, code::EXISTS, "Write transaction already exists")),
                    Ok(stage) => {
                        writes.insert(id, stage);
                        send(Response::WriteReady { id, offset: 0 });
                    }
                    Err(error) => send(error.response(id)),
                }
                None
            }
            Request::WriteChunk { id, offset, data } => {
                let result = (|| -> Result<u64> {
                    let bytes = base64::engine::general_purpose::STANDARD.decode(&data).map_err(|_| Failure::new(code::INVALID_PATH, "Invalid base64 write chunk"))?;
                    if bytes.len() as u64 > MAX_WRITE_BYTES {
                        return Err(Failure::new(code::INVALID_PATH, "Write chunk exceeds the protocol limit"));
                    }
                    let mut writes = self.writes.lock().unwrap();
                    let stage = writes.get_mut(&id).ok_or_else(|| Failure::new(code::NOT_FOUND, "Write transaction not found"))?;
                    if stage.offset != offset || bytes.len() as u64 > stage.size - offset {
                        return Err(Failure::new(code::INVALID_PATH, "Write offset or size does not match the transaction"));
                    }
                    stage.file.write_all(&bytes)?;
                    stage.offset += bytes.len() as u64;
                    Ok(stage.offset)
                })();
                match result {
                    Ok(offset) => send(Response::WriteReady { id, offset }),
                    Err(error) => {
                        self.writes.lock().unwrap().remove(&id);
                        send(error.response(id));
                    }
                }
                None
            }
            Request::WriteAbort { id } => {
                if self.writes.lock().unwrap().remove(&id).is_some() {
                    done(id, None, None);
                } else {
                    send(Response::error(id, code::NOT_FOUND, "Write transaction not found"));
                }
                None
            }
            other => Some(other),
        }
    }

    fn cancel_immediate(&self, target: u64) -> bool {
        self.writes.lock().unwrap().remove(&target).is_some()
    }

    async fn handle(self: Arc<Self>, request: Request, mut job: Job) -> Result<()> {
        let id = request.id();
        if let Request::Details { .. } = request {
            send(Response::Details { id, items: Vec::new() });
            done(id, None, None);
            return Ok(());
        }
        if let Request::ShellOpen { path, cols, rows, .. } = &request {
            let path = normalize(path, None)?;
            if path.is_empty() || !self.shells {
                return Err(Failure::new(code::UNSUPPORTED, "There's no terminal here"));
            }
            let (name, remote) = split(&path)?;
            let config = self.connection(&name).await?;
            return self.backend.shell(&name, &config, &remote, *cols, *rows, job).await;
        }
        let staged = match &request {
            Request::WriteCommit { .. } => Some(self.writes.lock().unwrap().remove(&id).ok_or_else(|| Failure::new(code::NOT_FOUND, "Write transaction not found"))?),
            _ => None,
        };
        let path = match &request {
            Request::List { path, base, .. } => normalize(path, base.as_deref())?,
            Request::WriteCommit { .. } => staged.as_ref().unwrap().path.clone(),
            Request::Mkdir { path, .. }
            | Request::Rename { path, .. }
            | Request::Delete { path, .. }
            | Request::Copy { path, .. }
            | Request::Read { path, .. }
            | Request::Size { path, .. }
            | Request::RemoveIfRevision { path, .. }
            | Request::RemoveEmptyDir { path, .. }
            | Request::SetMtime { path, .. }
            | Request::Props { path, .. }
            | Request::SetProps { path, .. }
            | Request::Reorder { path, .. } => normalize(path, None)?,
            Request::Roots { .. } | Request::RootAction { .. } => String::new(),
            _ => return Err(Failure::new(code::UNSUPPORTED, format!("This operation is not supported by {}", B::STORE.label))),
        };
        if path.is_empty() {
            if self.top(request, job).await? {
                return Ok(());
            }
            return Err(Failure::new(code::UNSUPPORTED, "Not at the top level of saved connections"));
        }
        let (name, remote) = split(&path)?;
        let session = self.session(&name, &mut job).await?;
        let virtual_of = |remote: &str| normalize(&format!("/{name}{remote}"), None);
        match request {
            Request::List { .. } => {
                let remote = if remote == "/" && path == format!("/{name}") { session.home().await? } else { remote };
                let shown = virtual_of(&remote)?;
                send(Response::Location { id, path: shown.clone(), parent: parent(&shown), layout: None });
                if self.shells {
                    send(Response::ShellContext { id, path: shown.clone(), key: self.backend.shell_key(&name) });
                }
                let items = self.list(&name, &session, &remote, &mut job).await?;
                for batch in items.chunks(256) {
                    send(Response::Items { id, items: batch.iter().map(entry).collect() });
                }
                done(id, Some(shown), None);
            }
            Request::Read { offset, length, revision, .. } => {
                if length > MAX_READ_BYTES {
                    return Err(Failure::new(code::INVALID_PATH, "Read exceeds the protocol limit"));
                }
                let (meta, bytes) = session.read(&remote, offset, length, revision.as_deref()).await?;
                send(Response::Data { id, size: meta.size, revision: meta.revision, data: base64::engine::general_purpose::STANDARD.encode(bytes) });
                done(id, None, None);
            }
            Request::WriteCommit { progress, .. } => {
                let mut stage = staged.unwrap();
                if stage.offset != stage.size {
                    return Err(Failure::new(code::INVALID_PATH, "Write transaction is incomplete"));
                }
                stage.file.seek(SeekFrom::Start(0))?;
                let expect = stage.revision.map_or(Expect::Absent, Expect::Revision);
                job.upload = progress.then(|| UploadProgress::new(id, stage.size));
                session.write(&remote, stage.file, stage.size, &expect, stage.mtime, &job).await?;
                done(id, None, None);
            }
            Request::Mkdir { name: new, .. } => {
                let parts: Vec<&str> = new.split('/').filter(|p| !p.is_empty()).collect();
                if parts.is_empty() {
                    return Err(Failure::new(code::INVALID_NAME, "A folder needs a name"));
                }
                let mut at = remote.clone();
                for (i, part) in parts.iter().enumerate() {
                    job.check()?;
                    at = child(&at, part)?;
                    match session.stat(&at).await? {
                        Some(_) if i + 1 == parts.len() => return Err(Failure::new(code::EXISTS, "Folder already exists")),
                        Some(item) if !item.directory => return Err(Failure::new(code::EXISTS, "A file is in the way")),
                        Some(_) => {}
                        None => session.mkdir(&at).await?,
                    }
                }
                done(id, Some(path.clone()), parts.first().map(|n| (*n).to_owned()));
            }
            Request::Rename { name: from, to, .. } => {
                if from != to {
                    let (source, target) = (child(&remote, &from)?, child(&remote, &to)?);
                    if session.stat(&target).await?.is_some() && !from.eq_ignore_ascii_case(&to) {
                        return Err(Failure::new(code::EXISTS, "Destination already exists"));
                    }
                    session.rename(&source, &target).await?;
                }
                done(id, Some(path.clone()), Some(to));
            }
            Request::Delete { names, trash, .. } => {
                if trash {
                    return Err(Failure::new(code::UNSUPPORTED, format!("{} has no trash", B::STORE.label)));
                }
                let mut progress = Progress::new(id);
                for item_name in names {
                    let target = child(&remote, &item_name)?;
                    if let Some(item) = session.stat(&target).await? {
                        remove_tree(&*session, &target, &item, &mut progress, &job).await?;
                    }
                    send(Response::Item { id, name: item_name, to: None });
                }
                done(id, Some(path.clone()), None);
            }
            Request::Copy { names, dst, rename_to, move_items, .. } => {
                let dst = normalize(&dst, Some(&path))?;
                let (other, destination) = split(&dst)?;
                let same = other == name;
                let target = if same { session.clone() } else { self.session(&other, &mut job).await? };
                if rename_to.is_some() && names.len() != 1 {
                    return Err(Failure::new(code::INVALID_NAME, "A renamed copy needs exactly one item"));
                }
                match target.stat(&destination).await? {
                    Some(item) if item.directory => {}
                    _ => return Err(Failure::new(code::NOT_FOUND, "The destination folder doesn't exist")),
                }
                let mut progress = Progress::new(id);
                for source_name in names {
                    let to = rename_to.clone().unwrap_or_else(|| source_name.clone());
                    let (from, into) = (child(&remote, &source_name)?, child(&destination, &to)?);
                    if same && (into == from || into.starts_with(&format!("{from}/"))) {
                        return Err(Failure::new(code::INVALID_PATH, "Cannot copy or move an item into itself"));
                    }
                    let item = session.stat(&from).await?.ok_or_else(|| Failure::new(code::NOT_FOUND, format!("“{source_name}” is gone")))?;
                    // An item with something left out isn't reported as done.
                    if place(&*session, &from, &item, &*target, &into, move_items, &mut progress, &mut job).await? {
                        send(Response::Item { id, name: source_name.clone(), to: (to != source_name).then_some(to) });
                    }
                }
                progress.tell("");
                done(id, Some(dst), None);
            }
            Request::Size { names, .. } => {
                let mut last = Instant::now();
                for folder in names {
                    let mut totals = (0, 0, 0);
                    let at = child(&remote, &folder)?;
                    if session.stat(&at).await?.is_some_and(|i| i.directory) {
                        add_up(&*session, &at, &folder, id, &mut totals, &mut last, &job).await?;
                    }
                    send(Response::Size { id, name: folder, bytes: totals.0, files: totals.1, folders: totals.2, complete: true, partial: false });
                }
                done(id, None, None);
            }
            Request::RemoveIfRevision { revision, .. } => {
                // `changed` if it isn't at that revision (checked right
                // before: few servers do both in one step).
                session.read(&remote, 0, 0, Some(&revision)).await?;
                session.remove_file(&remote).await?;
                done(id, None, None);
            }
            Request::RemoveEmptyDir { .. } => {
                if !session.list(&remote, &job).await?.is_empty() {
                    return Err(Failure::new(code::INVALID_PATH, "The folder isn't empty"));
                }
                session.remove_dir(&remote).await?;
                done(id, None, None);
            }
            Request::SetMtime { mtime, .. } => {
                if !session.set_mtime(&remote, mtime).await? {
                    return Err(Failure::new(code::UNSUPPORTED, "The server can't set modification times"));
                }
                done(id, None, None);
            }
            Request::Props { names, .. } => {
                let mut items = Vec::new();
                for item_name in names {
                    if let Some(item) = session.stat(&child(&remote, &item_name)?).await? {
                        let values = item.mtime.map(|t| ("modified".to_owned(), PropValue::Int(t))).into_iter().collect();
                        items.push(PropItem { name: item_name, values });
                    }
                }
                if !items.is_empty() {
                    send(Response::Props { id, items });
                }
                done(id, None, None);
            }
            Request::SetProps { names, set, .. } => {
                let mut mtime = None;
                for (key, change) in &set {
                    match (key.as_str(), change) {
                        ("modified", PropChange::Set(value)) => mtime = Some(value.as_f64().ok_or_else(|| Failure::new(code::INVALID_VALUE, "Modified must be a date"))? as i64),
                        _ => return Err(Failure::new(code::INVALID_VALUE, format!("{key} can't be changed here"))),
                    }
                }
                for item_name in names {
                    job.check()?;
                    let at = child(&remote, &item_name)?;
                    if let Some(mtime) = mtime {
                        if !session.set_mtime(&at, mtime).await? {
                            return Err(Failure::new(code::UNSUPPORTED, "The server can't set modification times"));
                        }
                    }
                    if let Some(item) = session.stat(&at).await? {
                        let values = item.mtime.map(|t| ("modified".to_owned(), PropValue::Int(t))).into_iter().collect();
                        send(Response::Props { id, items: vec![PropItem { name: item_name.clone(), values }] });
                    }
                    send(Response::Item { id, name: item_name, to: None });
                }
                done(id, None, None);
            }
            Request::Reorder { .. } => return Err(Failure::new(code::UNSUPPORTED, "Only the saved connections can be reordered")),
            _ => return Err(Failure::new(code::UNSUPPORTED, format!("This operation is not supported by {}", B::STORE.label))),
        }
        Ok(())
    }
}

/// Reads all of a file the server sends as a stream into memory (tests).
#[doc(hidden)]
pub fn read_all(mut file: std::fs::File) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(0))?;
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
