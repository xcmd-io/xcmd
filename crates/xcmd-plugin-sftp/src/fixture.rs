//! Loopback SSH/SFTP fixture; credentials and configuration are isolated.
use super::*;
use keyring_core::api::{CredentialApi, CredentialStoreApi};
use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::Duration;

use xcmd_protocol::Choice;

use russh::server::{Auth, ChannelOpenHandle, Msg, Server as _, Session as SshSession};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{Attrs, Data, File, Handle, Name, SftpHandle, Status, Version};

type Secrets = Arc<Mutex<HashMap<(String, String), Vec<u8>>>>;

#[derive(Debug, Default)]
struct TestCredentials {
    secrets: Secrets,
    fail_writes: Arc<AtomicBool>,
}
#[derive(Debug)]
struct TestCredential {
    key: (String, String),
    secrets: Secrets,
    fail_writes: Arc<AtomicBool>,
}

impl CredentialApi for TestCredential {
    fn set_secret(&self, secret: &[u8]) -> keyring_core::Result<()> {
        if self.fail_writes.load(Ordering::Relaxed) {
            return Err(keyring_core::Error::NoStorageAccess(Box::new(
                std::io::Error::other("Synthetic credential store write failure"),
            )));
        }
        self.secrets.lock().unwrap().insert(self.key.clone(), secret.to_vec());
        Ok(())
    }
    fn get_secret(&self) -> keyring_core::Result<Vec<u8>> {
        self.secrets.lock().unwrap().get(&self.key).cloned().ok_or(keyring_core::Error::NoEntry)
    }
    fn delete_credential(&self) -> keyring_core::Result<()> {
        self.secrets.lock().unwrap().remove(&self.key).map(drop).ok_or(keyring_core::Error::NoEntry)
    }
    fn get_credential(&self) -> keyring_core::Result<Option<Arc<keyring_core::Credential>>> {
        self.get_secret().map(|_| None)
    }
    fn get_specifiers(&self) -> Option<(String, String)> {
        Some(self.key.clone())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl CredentialStoreApi for TestCredentials {
    fn vendor(&self) -> String {
        "test".into()
    }
    fn id(&self) -> String {
        "test".into()
    }
    fn build(&self, service: &str, user: &str, _: Option<&HashMap<&str, &str>>) -> keyring_core::Result<keyring_core::Entry> {
        Ok(keyring_core::Entry::new_with_credential(Arc::new(TestCredential {
            key: (service.into(), user.into()),
            secrets: self.secrets.clone(),
            fail_writes: self.fail_writes.clone(),
        })))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[derive(Clone, Default)]
struct Fixture {
    files: Arc<Mutex<BTreeMap<String, Option<Vec<u8>>>>>,
    /// Modification times set with `setstat` (others are 1).
    times: Arc<Mutex<BTreeMap<String, u32>>>,
    /// Permission bits set with `setstat` (others are 755 and 644).
    modes: Arc<Mutex<BTreeMap<String, u32>>>,
    /// Symbolic links: where they lead.
    links: Arc<Mutex<BTreeMap<String, String>>>,
    /// The server has OpenSSH's `posix-rename`.
    posix_rename: Arc<AtomicBool>,
    /// A rename of an upload to this path fails (once), after changing
    /// nothing.
    refuse_rename_to: Arc<Mutex<Option<String>>>,
    passwords: Arc<AtomicUsize>,
    reads: Arc<AtomicUsize>,
    shell_commands: Arc<Mutex<Vec<String>>>,
    shell_input: Arc<Mutex<Vec<Vec<u8>>>>,
    pty_sizes: Arc<Mutex<Vec<(u32, u32)>>>,
    shell_started: Arc<tokio::sync::Notify>,
    users: Arc<Mutex<Vec<String>>>,
    native_auth: Arc<AtomicBool>,
    /// Public keys `publickey` accepts.
    keys: Arc<Mutex<Vec<russh::keys::PublicKey>>>,
    /// Signatures checked, with their algorithm (`ssh-ed25519`, `rsa-sha2-512`…).
    signatures: Arc<Mutex<Vec<String>>>,
    /// An accepted key is only half: a password must follow.
    key_then_password: Arc<AtomicBool>,
    /// Where it forwards to: the port on this computer for each host and
    /// port it knows.
    forwards: Arc<Mutex<HashMap<(String, u32), u16>>>,
    refuse_forwarding: Arc<AtomicBool>,
}

impl russh::server::Server for Fixture {
    type Handler = Ssh;
    fn new_client(&mut self, _: Option<SocketAddr>) -> Ssh {
        Ssh {
            fixture: self.clone(),
            channels: HashMap::new(),
        }
    }
}

struct Ssh {
    fixture: Fixture,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl russh::server::Handler for Ssh {
    type Error = russh::Error;

    async fn auth_none(&mut self, user: &str) -> std::result::Result<Auth, Self::Error> {
        Ok(if self.fixture.native_auth.load(Ordering::Relaxed) {
            self.fixture.users.lock().unwrap().push(user.into());
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: russh::server::VerifiedPublicKey<'_>,
    ) -> std::result::Result<Auth, Self::Error> {
        self.fixture.users.lock().unwrap().push(user.into());
        self.fixture
            .signatures
            .lock()
            .unwrap()
            .push(key.algorithm.as_str().to_owned());
        let known = self
            .fixture
            .keys
            .lock()
            .unwrap()
            .iter()
            .any(|k| k.key_data() == key.public_key.key_data());
        Ok(if !known {
            Auth::reject()
        } else if self.fixture.key_then_password.load(Ordering::Relaxed) {
            Auth::Reject {
                proceed_with_methods: Some([russh::MethodKind::Password].as_slice().into()),
                partial_success: true,
            }
        } else {
            Auth::Accept
        })
    }

    async fn auth_password(
        &mut self,
        user: &str,
        password: &str,
    ) -> std::result::Result<Auth, Self::Error> {
        self.fixture.passwords.fetch_add(1, Ordering::Relaxed);
        self.fixture.users.lock().unwrap().push(user.into());
        Ok(if password == "fixture-password" {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _: &mut SshSession,
    ) -> std::result::Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: ChannelOpenHandle,
        _: &mut SshSession,
    ) -> std::result::Result<(), Self::Error> {
        use russh::ChannelOpenFailure::{AdministrativelyProhibited, ConnectFailed};
        if self.fixture.refuse_forwarding.load(Ordering::Relaxed) {
            reply.reject(AdministrativelyProhibited).await;
            return Ok(());
        }
        let known = self.fixture.forwards.lock().unwrap().get(&(host.to_owned(), port)).copied();
        let Some(port) = known else {
            reply.reject(ConnectFailed).await;
            return Ok(());
        };
        let mut target = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        reply.accept().await;
        tokio::spawn(async move {
            let _ = tokio::io::copy_bidirectional(&mut channel.into_stream(), &mut target).await;
        });
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        id: ChannelId,
        name: &str,
        session: &mut SshSession,
    ) -> std::result::Result<(), Self::Error> {
        assert_eq!(name, "sftp");
        session.channel_success(id)?;
        let channel = self.channels.remove(&id).unwrap();
        let handler = Fs {
            fixture: self.fixture.clone(),
            listed: HashSet::new(),
        };
        tokio::spawn(russh_sftp::server::run(channel.into_stream(), handler));
        Ok(())
    }

    async fn pty_request(
        &mut self,
        id: ChannelId,
        term: &str,
        cols: u32,
        rows: u32,
        _: u32,
        _: u32,
        _: &[(russh::Pty, u32)],
        session: &mut SshSession,
    ) -> std::result::Result<(), Self::Error> {
        assert_eq!(term, "xterm-256color");
        self.fixture.pty_sizes.lock().unwrap().push((cols, rows));
        session.channel_success(id)?;
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        _: ChannelId,
        cols: u32,
        rows: u32,
        _: u32,
        _: u32,
        _: &mut SshSession,
    ) -> std::result::Result<(), Self::Error> {
        self.fixture.pty_sizes.lock().unwrap().push((cols, rows));
        Ok(())
    }

    async fn exec_request(
        &mut self,
        id: ChannelId,
        command: &[u8],
        session: &mut SshSession,
    ) -> std::result::Result<(), Self::Error> {
        self.fixture
            .shell_commands
            .lock()
            .unwrap()
            .push(String::from_utf8(command.to_vec()).unwrap());
        session.channel_success(id)?;
        let mut channel = self.channels.remove(&id).unwrap();
        let fixture = self.fixture.clone();
        tokio::spawn(async move {
            let native = fixture.native_auth.load(Ordering::Relaxed);
            if native {
                channel
                    .data_bytes(b"\x1b]1337;SetUserVar=XCMD_SHELL_CD=YmF".to_vec())
                    .await
                    .unwrap();
                channel.data_bytes(b"zaA==\x07".to_vec()).await.unwrap();
            }
            channel
                .data_bytes(b"SSH fixture\r\n\x1b]1337;SetUserVar=XCMD_SHELL=Lw==\x07$ ".to_vec())
                .await
                .unwrap();
            if native {
                channel
                    .data_bytes(b"\x1b]1337;SetUserVar=XCMD_SHELL_CD=cmVh".to_vec())
                    .await
                    .unwrap();
                channel.data_bytes(b"ZHk=\x07".to_vec()).await.unwrap();
            }
            fixture.shell_started.notify_one();
            while let Some(message) = channel.wait().await {
                match message {
                    russh::ChannelMsg::Data { data } => {
                        // (What was waiting comes as one.)
                        for line in data.split_inclusive(|b| *b == b'\r') {
                            fixture.shell_input.lock().unwrap().push(line.to_vec());
                            if line == b"exit\r" {
                                channel.exit_status(0).await.unwrap();
                                channel.close().await.unwrap();
                                return;
                            }
                            let path = if line.starts_with(b"cd -- ")
                                || line.starts_with(xcmd_core::shell::BASH_CD_KEY.as_bytes())
                            {
                                "/changed"
                            } else {
                                "/"
                            };
                            let prompt = format!(
                                "\r\n\x1b]1337;SetUserVar=XCMD_SHELL={}\x07$ {}",
                                base64::engine::general_purpose::STANDARD.encode(path),
                                if native {
                                    "\x1b]1337;SetUserVar=XCMD_SHELL_CD=cmVhZHk=\x07"
                                } else {
                                    ""
                                }
                            );
                            channel.data_bytes(prompt.into_bytes()).await.unwrap();
                        }
                    }
                    russh::ChannelMsg::Close => break,
                    _ => {}
                }
            }
        });
        Ok(())
    }
}

struct Fs {
    fixture: Fixture,
    listed: HashSet<String>,
}

fn ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: String::new(),
        language_tag: String::new(),
    }
}

fn attrs(data: &Option<Vec<u8>>) -> FileAttributes {
    FileAttributes {
        size: data.as_ref().map(|d| d.len() as u64),
        permissions: Some(if data.is_none() { 0o40755 } else { 0o100644 }),
        atime: Some(1),
        mtime: Some(1),
        ..Default::default()
    }
}

impl Fs {
    fn attrs_of(&self, path: &str, data: &Option<Vec<u8>>) -> FileAttributes {
        let mut attrs = attrs(data);
        if let Some(&mtime) = self.fixture.times.lock().unwrap().get(path) {
            attrs.mtime = Some(mtime);
        }
        if let Some(&mode) = self.fixture.modes.lock().unwrap().get(path) {
            attrs.permissions = attrs.permissions.map(|p| (p & !0o7777) | mode);
        }
        attrs.uid = Some(1000);
        attrs.gid = Some(1000);
        attrs
    }

    /// `from` becomes `to`, replacing what is there.
    fn renamed(&self, from: &str, to: String) -> std::result::Result<(), StatusCode> {
        let refused = self.fixture.refuse_rename_to.lock().unwrap().take_if(|path| *path == to && from.contains(".xcmd-upload-"));
        if refused.is_some() {
            return Err(StatusCode::Failure);
        }
        let mut files = self.fixture.files.lock().unwrap();
        let data = files.remove(from).ok_or(StatusCode::NoSuchFile)?;
        for kept in [&self.fixture.times, &self.fixture.modes] {
            let mut kept = kept.lock().unwrap();
            match kept.remove(from) {
                Some(value) => kept.insert(to.clone(), value),
                None => kept.remove(&to),
            };
        }
        // What is in a folder goes with it.
        let inside = format!("{from}/");
        let moved: Vec<_> = files.keys().filter(|path| path.starts_with(&inside)).cloned().collect();
        for path in moved {
            let data = files.remove(&path).unwrap();
            files.insert(format!("{to}/{}", &path[inside.len()..]), data);
        }
        files.insert(to, data);
        Ok(())
    }
}

fn path(handle: &SftpHandle) -> String {
    String::from_utf8(handle.as_bytes().to_vec()).unwrap()
}

impl russh_sftp::server::Handler for Fs {
    type Error = StatusCode;
    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }
    async fn init(
        &mut self,
        _: u32,
        _: HashMap<String, String>,
    ) -> std::result::Result<Version, StatusCode> {
        let mut version = Version::new();
        if self.fixture.posix_rename.load(Ordering::Relaxed) {
            version.extensions.insert("posix-rename@openssh.com".into(), "1".into());
        }
        Ok(version)
    }
    async fn open(
        &mut self,
        id: u32,
        filename: String,
        flags: OpenFlags,
        attrs: FileAttributes,
    ) -> std::result::Result<Handle, StatusCode> {
        let mut files = self.fixture.files.lock().unwrap();
        if flags.contains(OpenFlags::EXCLUDE) && files.contains_key(&filename) {
            return Err(StatusCode::Failure);
        }
        if flags.contains(OpenFlags::CREATE) {
            files.insert(filename.clone(), Some(Vec::new()));
            if let Some(mode) = attrs.permissions {
                self.fixture.modes.lock().unwrap().insert(filename.clone(), mode & 0o7777);
            }
        }
        if !files.contains_key(&filename) {
            return Err(StatusCode::NoSuchFile);
        }
        Ok(Handle {
            id,
            handle: filename.into(),
        })
    }
    async fn close(&mut self, id: u32, _: SftpHandle) -> std::result::Result<Status, StatusCode> {
        Ok(ok(id))
    }
    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> std::result::Result<Data, StatusCode> {
        let files = self.fixture.files.lock().unwrap();
        let data = files
            .get(&path(&handle))
            .and_then(Option::as_ref)
            .ok_or(StatusCode::NoSuchFile)?;
        let start = (offset as usize).min(data.len());
        let end = start.saturating_add(len as usize).min(data.len());
        if start == end {
            return Err(StatusCode::Eof);
        }
        self.fixture.reads.fetch_add(end - start, Ordering::Relaxed);
        Ok(Data {
            id,
            data: data[start..end].to_vec(),
        })
    }
    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> std::result::Result<Status, StatusCode> {
        let mut files = self.fixture.files.lock().unwrap();
        let target = files
            .get_mut(&path(&handle))
            .and_then(Option::as_mut)
            .ok_or(StatusCode::NoSuchFile)?;
        let start = offset as usize;
        target.resize(target.len().max(start + data.len()), 0);
        target[start..start + data.len()].copy_from_slice(&data);
        Ok(ok(id))
    }
    async fn stat(&mut self, id: u32, path: String) -> std::result::Result<Attrs, StatusCode> {
        let path = self.fixture.links.lock().unwrap().get(&path).cloned().unwrap_or(path);
        let files = self.fixture.files.lock().unwrap();
        Ok(Attrs {
            id,
            attrs: self.attrs_of(&path, files.get(&path).ok_or(StatusCode::NoSuchFile)?),
        })
    }
    async fn lstat(&mut self, id: u32, path: String) -> std::result::Result<Attrs, StatusCode> {
        if self.fixture.links.lock().unwrap().contains_key(&path) {
            return Ok(Attrs { id, attrs: FileAttributes { permissions: Some(0o120777), ..Default::default() } });
        }
        self.stat(id, path).await
    }
    async fn fstat(
        &mut self,
        id: u32,
        handle: SftpHandle,
    ) -> std::result::Result<Attrs, StatusCode> {
        self.stat(id, path(&handle)).await
    }
    async fn realpath(&mut self, id: u32, path: String) -> std::result::Result<Name, StatusCode> {
        Ok(Name {
            id,
            files: vec![File::dummy(self.fixture.links.lock().unwrap().get(&path).cloned().unwrap_or(path))],
        })
    }
    /// As the standard has it: the link, then what it leads to.
    async fn symlink(&mut self, id: u32, link: String, target: String) -> std::result::Result<Status, StatusCode> {
        self.fixture.links.lock().unwrap().insert(link, target);
        Ok(ok(id))
    }
    async fn opendir(&mut self, id: u32, path: String) -> std::result::Result<Handle, StatusCode> {
        self.listed.remove(&path);
        Ok(Handle {
            id,
            handle: path.into(),
        })
    }
    async fn readdir(
        &mut self,
        id: u32,
        handle: SftpHandle,
    ) -> std::result::Result<Name, StatusCode> {
        let path = path(&handle);
        if !self.listed.insert(path.clone()) {
            return Err(StatusCode::Eof);
        }
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let files = self.fixture.files.lock().unwrap();
        let entries = files
            .iter()
            .filter_map(|(p, data)| {
                let name = p.strip_prefix(&prefix)?;
                (!name.is_empty() && !name.contains('/')).then(|| File::new(name, self.attrs_of(p, data)))
            })
            .collect();
        Ok(Name { id, files: entries })
    }
    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        _: FileAttributes,
    ) -> std::result::Result<Status, StatusCode> {
        let mut files = self.fixture.files.lock().unwrap();
        if files.contains_key(&path) {
            return Err(StatusCode::Failure);
        }
        files.insert(path, None);
        Ok(ok(id))
    }
    async fn rename(
        &mut self,
        id: u32,
        from: String,
        to: String,
    ) -> std::result::Result<Status, StatusCode> {
        if self.fixture.files.lock().unwrap().contains_key(&to) {
            return Err(StatusCode::Failure);
        }
        self.renamed(&from, to)?;
        Ok(ok(id))
    }
    async fn extended(
        &mut self,
        id: u32,
        request: String,
        data: Vec<u8>,
    ) -> std::result::Result<russh_sftp::protocol::Packet, StatusCode> {
        assert_eq!(request, "posix-rename@openssh.com");
        // Two strings, each after its length.
        let string = |at: usize| {
            let length = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
            String::from_utf8(data[at + 4..at + 4 + length].to_vec()).unwrap()
        };
        let from = string(0);
        let to = string(4 + from.len());
        self.renamed(&from, to)?;
        Ok(russh_sftp::protocol::Packet::Status(ok(id)))
    }
    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> std::result::Result<Status, StatusCode> {
        if !self.fixture.files.lock().unwrap().contains_key(&path) {
            return Err(StatusCode::NoSuchFile);
        }
        if let Some(mode) = attrs.permissions {
            self.fixture.modes.lock().unwrap().insert(path.clone(), mode & 0o7777);
        }
        if let Some(mtime) = attrs.mtime {
            self.fixture.times.lock().unwrap().insert(path, mtime);
        }
        Ok(ok(id))
    }
    async fn remove(&mut self, id: u32, path: String) -> std::result::Result<Status, StatusCode> {
        self.fixture
            .files
            .lock()
            .unwrap()
            .remove(&path)
            .ok_or(StatusCode::NoSuchFile)?;
        Ok(ok(id))
    }
    async fn rmdir(&mut self, id: u32, path: String) -> std::result::Result<Status, StatusCode> {
        let mut files = self.fixture.files.lock().unwrap();
        if files.keys().any(|p| p.starts_with(&format!("{path}/"))) {
            return Err(StatusCode::Failure);
        }
        files.remove(&path).ok_or(StatusCode::NoSuchFile)?;
        Ok(ok(id))
    }
}

/// Replacing a file: in one step where the server can, else by two renames.
async fn replaces_files(fixture: &Fixture, session: &Session, connection: &Connection, job: &mut Job) {
    let staged = |text: &[u8]| {
        let mut stage = NamedTempFile::new().unwrap();
        stage.write_all(text).unwrap();
        stage
    };
    let text = |path: &str| fixture.files.lock().unwrap().get(path).cloned().flatten().map(|b| String::from_utf8(b).unwrap());
    let nothing_left = || !fixture.files.lock().unwrap().keys().any(|p| p.contains(".xcmd-"));
    async fn revision_of(session: &Session, path: &str) -> String {
        match read_file(session, 2, path, 0, 0, None).await.unwrap() {
            Response::Data { revision, .. } => revision,
            _ => panic!("Expected Data"),
        }
    }
    fixture.posix_rename.store(true, Ordering::Relaxed);
    let known = Connection { host_key: session.connection.host_key.clone(), ..connection.clone() };
    let posix = connect("server", &known, job).await.unwrap();
    fixture.posix_rename.store(false, Ordering::Relaxed);
    for (session, one_step) in [(&posix, true), (session, false)] {
        fixture.files.lock().unwrap().insert("/doc".into(), Some(b"old".to_vec()));
        fixture.modes.lock().unwrap().insert("/doc".into(), 0o640);
        let revision = revision_of(session, "/doc").await;
        replace(session, "/doc", &revision, &mut staged(b"new"), Some(1_600_000_000), job).await.unwrap();
        assert_eq!(text("/doc").as_deref(), Some("new"), "one step: {one_step}");
        assert_eq!(fixture.modes.lock().unwrap().get("/doc"), Some(&0o640), "permissions are kept");
        assert_eq!(fixture.times.lock().unwrap().get("/doc"), Some(&1_600_000_000));
        assert!(nothing_left());

        // The revision is of the file before: refused, and left as it is.
        let failure = replace(session, "/doc", &revision, &mut staged(b"late"), None, job).await.unwrap_err();
        assert_eq!(failure.code, "changed");
        assert_eq!(text("/doc").as_deref(), Some("new"));
        assert!(nothing_left());

        // Through a link: the link stays, the file it leads to is replaced.
        fixture.links.lock().unwrap().insert("/link".into(), "/doc".into());
        let through = fixture.files.lock().unwrap()["/doc"].clone();
        fixture.files.lock().unwrap().insert("/link".into(), through);
        let attrs = session.sftp.metadata("/link").await.unwrap();
        let revision = self::revision(&session.connection, "/link", &attrs).unwrap();
        replace(session, "/link", &revision, &mut staged(b"linked"), None, job).await.unwrap();
        assert_eq!(text("/doc").as_deref(), Some("linked"));
        assert!(fixture.links.lock().unwrap().contains_key("/link"));
        fixture.links.lock().unwrap().clear();
        fixture.files.lock().unwrap().remove("/link");

        // A link is made as the server wants it: OpenSSH takes the two the
        // other way round (which this one doesn't).
        make_link(session, "/new-link", "doc").await.unwrap();
        assert_eq!(fixture.links.lock().unwrap().get("/new-link").map(String::as_str), Some("doc"));
        fixture.links.lock().unwrap().clear();
        session.client.openssh.store(true, Ordering::Relaxed);
        make_link(session, "/new-link", "doc").await.unwrap_err();
        assert_eq!(fixture.links.lock().unwrap().get("doc").map(String::as_str), Some("/new-link"));
        session.client.openssh.store(false, Ordering::Relaxed);
        fixture.links.lock().unwrap().clear();

        // The last rename fails: the old file is there as before.
        let revision = revision_of(session, "/doc").await;
        *fixture.refuse_rename_to.lock().unwrap() = Some("/doc".into());
        replace(session, "/doc", &revision, &mut staged(b"never"), None, job).await.unwrap_err();
        assert!(fixture.refuse_rename_to.lock().unwrap().is_none());
        assert_eq!(text("/doc").as_deref(), Some("linked"));
        assert_eq!(fixture.modes.lock().unwrap().get("/doc"), Some(&0o640));
        assert!(nothing_left());
    }
    // Through the protocol: begin with a revision, a chunk, commit.
    let clients = Clients::default();
    *clients.slot("server").await.lock().await = Some(posix);
    let revision = match clients.slot("server").await.lock().await.as_ref() {
        Some(session) => revision_of(session, "/doc").await,
        None => unreachable!(),
    };
    let writes = Writes::default();
    stage_write(&writes, 70, "/server/doc".into(), 4, Some(revision), None).unwrap();
    stage_chunk(&writes, 70, 0, "ZG9uZQ==").unwrap();
    handle(Request::WriteCommit { id: 70, progress: true }, &clients, &writes, job).await.unwrap();
    assert_eq!(text("/doc").as_deref(), Some("done"));
    // Removed (the end of a move elsewhere) only as it was read.
    let revision = match clients.slot("server").await.lock().await.as_ref() {
        Some(session) => revision_of(session, "/doc").await,
        None => unreachable!(),
    };
    let remove = |revision: String| Request::RemoveIfRevision { id: 71, path: "/server/doc".into(), revision };
    fixture.files.lock().unwrap().insert("/doc".into(), Some(b"longer now".to_vec()));
    assert_eq!(handle(remove(revision), &clients, &writes, job).await.unwrap_err().code, "changed");
    assert_eq!(text("/doc").as_deref(), Some("longer now"));
    let revision = match clients.slot("server").await.lock().await.as_ref() {
        Some(session) => revision_of(session, "/doc").await,
        None => unreachable!(),
    };
    handle(remove(revision), &clients, &writes, job).await.unwrap();
    assert_eq!(text("/doc"), None);
}

/// Copies and moves on the same server: merged folders, and questions.
async fn copies_and_moves_within(fixture: &Fixture, session: &Session, connection: &Connection, job: &mut Job) {
    let set = |items: &[(&str, Option<&str>)]| {
        let mut files = fixture.files.lock().unwrap();
        files.retain(|path, _| !path.starts_with("/in/") && !path.starts_with("/out/"));
        fixture.times.lock().unwrap().retain(|path, _| !path.starts_with("/in/") && !path.starts_with("/out/"));
        for (path, text) in items {
            files.insert((*path).to_owned(), text.map(|text| text.as_bytes().to_vec()));
        }
    };
    let state = || -> Vec<String> {
        let files = fixture.files.lock().unwrap();
        files
            .iter()
            .filter(|(path, _)| path.starts_with("/in/") || path.starts_with("/out/"))
            .map(|(path, data)| data.as_ref().map_or_else(|| format!("{path}/"), |data| format!("{path}={}", String::from_utf8_lossy(data))))
            .collect()
    };
    let before = [
        ("/in", None), ("/in/docs", None), ("/in/docs/a", Some("new a")), ("/in/docs/b", Some("b")), ("/in/docs/sub", None), ("/in/docs/sub/c", Some("c")),
        ("/out", None), ("/out/docs", None), ("/out/docs/a", Some("old a")), ("/out/docs/mine", Some("mine")),
    ];
    fixture.posix_rename.store(true, Ordering::Relaxed);
    let known = Connection { host_key: session.connection.host_key.clone(), ..connection.clone() };
    let posix = connect("server", &known, job).await.unwrap();
    fixture.posix_rename.store(false, Ordering::Relaxed);
    let clients = Clients::default();
    *clients.slot("server").await.lock().await = Some(posix);
    let plain = Clients::default();
    *plain.slot("server").await.lock().await = Some(connect("server", &known, job).await.unwrap());
    for (clients, one_step) in [(&clients, true), (&plain, false)] {
        for (moving, choice) in [(false, "skip"), (false, "overwrite"), (false, "overwrite_older"), (true, "skip"), (true, "overwrite")] {
            set(&before);
            fixture.times.lock().unwrap().extend([("/in/docs/a".to_owned(), 5), ("/out/docs/a".to_owned(), 9)]);
            let (mut job, handle_of) = detached(72);
            handle_of.choose(1, choice, true);
            let request = Request::Copy { id: 72, path: "/server/in".into(), names: vec!["docs".into()], dst: "/server/out".into(), rename_to: None, move_items: moving };
            handle(request, clients, &Writes::default(), &mut job).await.unwrap();
            assert_eq!(job.asked(), 1, "only a is there already");
            let replaced = choice == "overwrite";
            let copying = job.copying.unwrap();
            assert_eq!(copying.skipped, u64::from(!replaced));
            assert_eq!(copying.done, copying.total);
            let a = if replaced { "/out/docs/a=new a" } else { "/out/docs/a=old a" };
            let out = ["/out/docs/", a, "/out/docs/b=b", "/out/docs/mine=mine", "/out/docs/sub/", "/out/docs/sub/c=c"];
            let kept: &[&str] = match (moving, replaced) {
                (false, _) => &["/in/docs/", "/in/docs/a=new a", "/in/docs/b=b", "/in/docs/sub/", "/in/docs/sub/c=c"],
                // What was skipped stays, in its folder.
                (true, false) => &["/in/docs/", "/in/docs/a=new a"],
                (true, true) => &[],
            };
            assert_eq!(state(), [kept, &out].concat(), "moving: {moving}, {choice}, one step: {one_step}");
        }
        // A file in the way of a folder: only skipped, with all in it.
        set(&[("/in", None), ("/in/docs", None), ("/in/docs/a", Some("a")), ("/out", None), ("/out/docs", Some("a file"))]);
        let (mut job, handle_of) = detached(73);
        handle_of.choose(1, "overwrite", false);
        let request = Request::Copy { id: 73, path: "/server/in".into(), names: vec!["docs".into()], dst: "/server/out".into(), rename_to: None, move_items: true };
        handle(request, clients, &Writes::default(), &mut job).await.unwrap();
        assert_eq!(state(), ["/in/docs/", "/in/docs/a=a", "/out/docs=a file"]);
    }
    set(&[]);
    let mut files = fixture.files.lock().unwrap();
    files.remove("/in");
    files.remove("/out");
}

#[test]
fn live_sftp_authentication_ranges_upload_and_mutations() {
    if std::env::var_os("XCMD_SFTP_FIXTURE_CHILD").is_none() {
        let directory = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sftp::fixture::live_sftp_authentication_ranges_upload_and_mutations",
                "--nocapture",
            ])
            .env("XCMD_SFTP_FIXTURE_CHILD", "1")
            .env("APPDATA", directory.path())
            .env("HOME", directory.path())
            .env("XDG_CONFIG_HOME", directory.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let props: Vec<_> = stdout
            .lines()
            .filter_map(|line| Response::from_line(line).ok())
            .filter_map(|r| match r {
                Response::Props { id: 92, items } => Some(items),
                _ => None,
            })
            .collect();
        assert_eq!(props.len(), 1, "one answer, without the missing item");
        // The write that asked for it told how far its upload was.
        let uploads = stdout.lines().filter_map(|line| Response::from_line(line).ok());
        assert!(uploads.into_iter().any(|r| matches!(r, Response::Progress { id: 70, bytes: 4, total_bytes: Some(4), .. })));
        assert_eq!(props[0].len(), 1);
        assert_eq!(props[0][0].get("mode"), Some(&PropValue::Int(0o600)));
        assert_eq!(props[0][0].get("modified"), Some(&PropValue::Int(1_400_000_000)));
        assert!(matches!(props[0][0].get("owner"), Some(PropValue::Principal { id, .. }) if id == "1000"));
        if std::env::var_os("XCMD_TEST_NATIVE_SFTP").is_some() {
            assert!(stdout.contains("XCMD_NATIVE_SHELL_OK"));
        }
        let shell_responses: Vec<_> = stdout
            .lines()
            .filter_map(|line| Response::from_line(line).ok())
            .filter(|r| matches!(r, Response::ShellData { .. } | Response::ShellCwd { .. }))
            .collect();
        for (id, name) in [(80, "server"), (81, "other")] {
            assert!(shell_responses.iter().any(|r| matches!(r, Response::ShellCwd { id: actual, path } if *actual == id && path == &format!("/{name}/changed"))));
            assert!(shell_responses.iter().any(|r| matches!(r, Response::ShellData { id: actual, data } if *actual == id && base64::engine::general_purpose::STANDARD.decode(data).unwrap().starts_with(b"SSH fixture"))));
        }
        let roots: Vec<_> = stdout
            .lines()
            .filter_map(|line| Response::from_line(line).ok())
            .filter_map(|response| match response {
                Response::Roots {
                    group, path, items, ..
                } => Some((group, path, items)),
                _ => None,
            })
            .collect();
        assert_eq!(roots.len(), 3);
        assert!(roots
            .iter()
            .all(|(group, path, _)| group == "SFTP" && path.as_deref() == Some("")));
        let responses: Vec<_> = stdout.lines().filter_map(|line| Response::from_line(line).ok()).collect();
        assert!(responses.iter().any(|r| matches!(r, Response::Location { id: 50, path, parent: None, .. } if path.is_empty())));
        assert!(responses.iter().any(|r| matches!(r, Response::Items { id: 50, items } if items.iter().any(|entry| entry.name == "server"))));
        assert!(responses.iter().any(|r| matches!(r, Response::ShellContext { id: 50, path, key: None } if path.is_empty())));
        assert!(responses.iter().any(|r| matches!(r, Response::Done { id: 50, path: Some(path), parent: None, .. } if path.is_empty())));
        assert!(roots[0].2.is_empty());
        assert_eq!(
            roots[1].2,
            vec![Root::new("/server", "server", xcmd_protocol::root::NETWORK)]
        );
        assert_eq!(
            roots[2].2,
            vec![Root::new(
                "/los@hosting.poradna.net",
                "los@hosting.poradna.net",
                xcmd_protocol::root::NETWORK
            )]
        );
        let warnings: Vec<_> = stdout
            .lines()
            .filter_map(|line| Response::from_line(line).ok())
            .filter(|response| matches!(response, Response::Form { title, .. } if title == "Password could not be saved"))
            .collect();
        assert_eq!(warnings.len(), 2);
        for warning in warnings {
            let Response::Form {
                message,
                fields,
                choices,
                ..
            } = warning
            else {
                unreachable!()
            };
            assert!(message.contains("Signed in, but"));
            assert!(!message.contains("fixture-password"));
            assert!(fields.is_empty());
            assert_eq!(
                choices,
                vec![Choice::new("continue", "Continue without saving")]
            );
        }
        return;
    }
    let fail_writes = Arc::new(AtomicBool::new(false));
    keyring_core::set_default_store(Arc::new(TestCredentials {
        fail_writes: fail_writes.clone(),
        ..Default::default()
    }));
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let key =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap();
        let fingerprint = key
            .public_key()
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let fixture = Fixture::default();
        fixture.files.lock().unwrap().insert("/".into(), None);
        let mut contents = b"0123456789".to_vec();
        contents.resize(8 * 1024 * 1024, b'x');
        fixture
            .files
            .lock()
            .unwrap()
            .insert("/file".into(), Some(contents));
        let mut server = fixture.clone();
        let server_task = tokio::spawn(async move {
            server
                .run_on_socket(
                    server_config(key, &[russh::MethodKind::Password]),
                    &listener,
                )
                .await
                .unwrap();
        });
        let connection = Connection {
            host: "127.0.0.1".into(),
            port,
            username: "fixture".into(),
            host_key: None,
            identity_file: None,
            agent: None,
            ssh: None,
        };
        let (mut create_job, create) = detached(0);
        for (q, configured_port) in [(1, 0), (2, port)] {
            let port = configured_port.to_string();
            create.answer(q, "save", &[("host", "127.0.0.1"), ("port", &port), ("username", "fixture")]);
        }
        handle(
            Request::Roots { id: 0 },
            &Clients::default(),
            &Writes::default(),
            &mut create_job,
        )
        .await
        .unwrap();
        handle(
            Request::Mkdir {
                id: 0,
                path: String::new(),
                name: "server".into(),
            },
            &Clients::default(),
            &Writes::default(),
            &mut create_job,
        )
        .await
        .unwrap();
        handle(
            Request::List { id: 50, path: String::new(), base: None },
            &Clients::default(),
            &Writes::default(),
            &mut create_job,
        )
        .await
        .unwrap();
        assert_eq!(
            create_job.asked(), 2,
            "Invalid port must be reported and the form offered again"
        );
        assert_eq!(connections::load().unwrap()["server"], connection);
        handle(
            Request::Roots { id: 0 },
            &Clients::default(),
            &Writes::default(),
            &mut create_job,
        )
        .await
        .unwrap();
        let (mut job, answers) = detached(1);
        answers.answer(1, "trust", &[]);
        answers.answer(2, "connect", &[("password", "fixture-password")]);
        let session = connect("server", &connection, &mut job).await.unwrap();
        assert_eq!(job.asked(), 2);
        assert_eq!(
            connections::load().unwrap()["server"].host_key,
            Some(fingerprint)
        );
        assert!(
            !std::fs::read_to_string(xcmd_core::config::config_file().unwrap())
                .unwrap()
                .contains("fixture-password")
        );
        assert_eq!(
            saved_password(&session.connection).await
                .unwrap()
                .as_str(),
            "fixture-password"
        );
        let (revision, data) = match read_file(&session, 2, "/file", 3, 4, None).await.unwrap() {
            Response::Data {
                size,
                revision,
                data,
                ..
            } => {
                assert_eq!(size, 8 * 1024 * 1024);
                (revision, data)
            }
            _ => panic!("Expected Data"),
        };
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap(),
            b"3456"
        );
        let downloaded = fixture.reads.load(Ordering::Relaxed);
        assert!(
            (4..=256 * 1024).contains(&downloaded),
            "Range read downloaded {downloaded} bytes"
        );
        match read_file(&session, 2, "/file", 0, 0, Some(&revision))
            .await
            .unwrap()
        {
            Response::Data { data, .. } => assert!(data.is_empty()),
            _ => panic!("Expected Data"),
        }
        assert_eq!(fixture.reads.load(Ordering::Relaxed), downloaded);
        fixture
            .files
            .lock()
            .unwrap()
            .insert("/file".into(), Some(b"changed-size".to_vec()));
        assert_eq!(
            read_file(&session, 2, "/file", 0, 4, Some(&revision))
                .await
                .unwrap_err()
                .code,
            "changed"
        );
        let mut stage = NamedTempFile::new().unwrap();
        stage.write_all(b"uploaded").unwrap();
        upload(&session.sftp, "/upload", &mut stage, Some(1_600_000_000), &job)
            .await
            .unwrap();
        assert_eq!(
            fixture.files.lock().unwrap()["/upload"].as_deref(),
            Some(b"uploaded".as_slice())
        );
        assert_eq!(
            session.sftp.metadata("/upload").await.unwrap().mtime,
            Some(1_600_000_000),
            "An upload keeps the given modification time"
        );
        assert_eq!(
            upload(&session.sftp, "/upload", &mut stage, None, &job)
                .await
                .unwrap_err()
                .code,
            code::EXISTS
        );
        replaces_files(&fixture, &session, &connection, &mut job).await;
        assert!(place(&session, "/upload", "/copy", false, &mut job).await.unwrap());
        copies_and_moves_within(&fixture, &session, &connection, &mut job).await;
        assert_eq!(fixture.times.lock().unwrap().get("/copy"), Some(&1_600_000_000));
        session.sftp.create_dir("/folder").await.unwrap();
        set_times(&session.sftp, "/folder", 1_500_000_000).await.unwrap();
        assert_eq!(fixture.times.lock().unwrap().get("/folder"), Some(&1_500_000_000));
        assert_eq!(
            set_times(&session.sftp, "/folder", -1).await.unwrap_err().code,
            code::UNSUPPORTED
        );
        session.sftp.rename("/copy", "/folder/copy").await.unwrap();
        // Properties: exact modes for files and folders, inside the folder
        // too, each folder after its contents.
        let change = xcmd_protocol::ModeChange {
            files: xcmd_protocol::ModeOp::Set(0o600),
            dirs: xcmd_protocol::ModeOp::Set(0o700),
            x_only: false,
        };
        let changes = check_changes(&[("mode".into(), PropChange::Mode(change))]).unwrap();
        set_props(&session.sftp, 90, "/", &["folder".into()], &changes, true, &job).await.unwrap();
        assert_eq!(fixture.modes.lock().unwrap().get("/folder"), Some(&0o700));
        assert_eq!(fixture.modes.lock().unwrap().get("/folder/copy"), Some(&0o600));
        // Times are only for the items themselves; names can't be looked up.
        let changes = check_changes(&[("modified".into(), PropChange::Set(PropValue::Int(1_400_000_000)))]).unwrap();
        set_props(&session.sftp, 91, "/folder", &["copy".into()], &changes, false, &job).await.unwrap();
        assert_eq!(fixture.times.lock().unwrap().get("/folder/copy"), Some(&1_400_000_000));
        assert_eq!(
            check_changes(&[("owner".into(), PropChange::Set(PropValue::Text("root".into())))]).err().unwrap().code,
            code::INVALID_VALUE
        );
        read_props(&session.sftp, 92, "/folder", &["copy".into(), "gone".into()], &job).await.unwrap();
        delete_tree(&session.sftp, "/folder".into(), &job)
            .await
            .unwrap();
        assert!(!fixture.files.lock().unwrap().contains_key("/folder/copy"));
        assert!(!fixture
            .files
            .lock()
            .unwrap()
            .keys()
            .any(|p| p.contains(".xcmd-upload-")));
        let auth_count = fixture.passwords.load(Ordering::Relaxed);
        let changed_key = Connection {
            host_key: Some("SHA256:wrong".into()),
            ..session.connection.clone()
        };
        let error = connect("server", &changed_key, &mut job)
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, "host_key_changed");
        assert_eq!(fixture.passwords.load(Ordering::Relaxed), auth_count);
        let cached = connect("server", &session.connection, &mut job)
            .await
            .unwrap();
        assert_eq!(
            job.asked(), 2,
            "Reconnecting should use the saved password without a form"
        );
        session.sftp.close().await.unwrap();
        let clients = Clients::default();
        let slot = clients.slot("server").await;
        *slot.lock().await = Some(session);
        let request = Request::Read {
            id: 1,
            path: "/server/upload".into(),
            offset: 0,
            length: 1,
            revision: None,
        };
        assert!(
            handle(request.clone(), &clients, &Writes::default(), &mut job)
                .await
                .is_err()
        );
        assert!(
            slot.lock().await.is_none(),
            "A failed SFTP channel must not remain cached"
        );
        handle(request, &clients, &Writes::default(), &mut job)
            .await
            .unwrap();
        assert!(slot.lock().await.is_some());
        assert_eq!(job.asked(), 2);
        let auth_count = fixture.passwords.load(Ordering::Relaxed);
        assert_eq!(
            handle(
                Request::ShellOpen {
                    id: 80,
                    path: "/".into(),
                    cols: 80,
                    rows: 24
                },
                &clients,
                &Writes::default(),
                &mut job
            )
            .await
            .unwrap_err()
            .code,
            code::UNSUPPORTED
        );
        for (id, name) in [(80, "server"), (81, "other")] {
            if name == "other" {
                let other = Connection {
                    username: "other-user".into(),
                    ..cached.connection.clone()
                };
                connections::insert(name, &other).unwrap();
                save_password(&other, "fixture-password").await;
            }
            let (mut shell_job, controls) = detached(id);
            for command in [
                Request::ShellInput {
                    id,
                    data: base64::engine::general_purpose::STANDARD.encode("hello\r"),
                },
                Request::ShellResize {
                    id,
                    cols: 120,
                    rows: 40,
                },
                Request::ShellCd {
                    id,
                    path: format!("/{name}/a 'quote'"),
                },
                // Of a request that finished meanwhile: not the shell's.
                Request::Cancel { id: 900, target: 899 },
                Request::ShellInput {
                    id,
                    data: base64::engine::general_purpose::STANDARD.encode("exit\r"),
                },
            ] {
                controls.command(command);
            }
            tokio::time::timeout(
                Duration::from_secs(5),
                handle(
                    Request::ShellOpen {
                        id,
                        path: format!("/{name}"),
                        cols: 80,
                        rows: 24,
                    },
                    &clients,
                    &Writes::default(),
                    &mut shell_job,
                ),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                shell_job.asked(), 0,
                "Shell must reuse SFTP configuration, trust and credentials"
            );
            if name == "server" {
                assert_eq!(
                    fixture.passwords.load(Ordering::Relaxed),
                    auth_count,
                    "An SSH PTY must reuse the authenticated SFTP connection"
                );
            } else {
                assert_eq!(fixture.users.lock().unwrap().last().unwrap(), "other-user");
                connections::remove("other").await.unwrap();
            }
        }
        assert!(fixture.pty_sizes.lock().unwrap().contains(&(120, 40)));
        assert_eq!(
            fixture.shell_commands.lock().unwrap().as_slice(),
            &[
                xcmd_core::shell::remote_command("/", "XCMD_SHELL"),
                xcmd_core::shell::remote_command("/", "XCMD_SHELL"),
            ]
        );
        assert!(fixture
            .shell_input
            .lock()
            .unwrap()
            .iter()
            .any(|data| data.as_slice() == b"cd -- '/a '\"'\"'quote'\"'\"''\r"));
        let (mut shell_job, controls) = detached(82);
        // Consume earlier starts before waiting for the channel being cancelled.
        tokio::time::timeout(Duration::from_secs(5), fixture.shell_started.notified())
            .await
            .unwrap();
        let started = fixture.shell_started.notified();
        let request = Request::ShellOpen {
            id: 82,
            path: "/server".into(),
            cols: 80,
            rows: 24,
        };
        let writes = Writes::default();
        let running = handle(request, &clients, &writes, &mut shell_job);
        tokio::pin!(running);
        tokio::select! {
            _ = started => {}
            result = &mut running => panic!("Shell exited before cancellation: {result:?}"),
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("Shell never started"),
        }
        controls.cancel();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), &mut running)
                .await
                .unwrap()
                .unwrap_err()
                .code,
            code::CANCELLED
        );
        assert!(
            slot.lock().await.is_some(),
            "Cancelling a shell must not discard the SFTP session"
        );
        if let Some(executable) = std::env::var_os("XCMD_TEST_NATIVE_SFTP") {
            // This fixture-only authentication avoids touching the real OS credential store.
            fixture.native_auth.store(true, Ordering::Relaxed);
            let host = Arc::new(
                xcmd_core::host::PluginHost::spawn(
                    std::process::Command::new(executable),
                    Arc::new(|| {}),
                )
                .unwrap(),
            );
            assert!(host.info.supports(op::SHELL));
            let id = host.next_id();
            let mut listed = host
                .request(&Request::List {
                    id,
                    path: "/server".into(),
                    base: None,
                })
                .unwrap();
            let mut context = None;
            loop {
                match listed.recv_timeout(Duration::from_secs(5)).unwrap() {
                    Response::ShellContext { key, .. } => context = key,
                    Response::Done { .. } => break,
                    Response::Error { message, .. } => panic!("{message}"),
                    _ => {}
                }
            }
            assert!(context.is_some());
            let id = host.next_id();
            let mut replies = host
                .request(&Request::ShellOpen {
                    id,
                    path: "/server".into(),
                    cols: 90,
                    rows: 25,
                })
                .unwrap();
            loop {
                match replies.recv_timeout(Duration::from_secs(5)).unwrap() {
                    Response::ShellCwd { path, .. } => {
                        assert_eq!(path, "/server");
                        break;
                    }
                    Response::ShellData { .. } => {}
                    other => panic!("Unexpected shell startup: {other:?}"),
                }
            }
            host.send(&Request::ShellInput {
                id,
                data: base64::engine::general_purpose::STANDARD.encode("native\r"),
            })
            .unwrap();
            host.send(&Request::ShellResize {
                id,
                cols: 110,
                rows: 35,
            })
            .unwrap();
            host.send(&Request::ShellCd {
                id,
                path: "/server/changed".into(),
            })
            .unwrap();
            loop {
                match replies.recv_timeout(Duration::from_secs(5)).unwrap() {
                    Response::ShellCwd { path, .. } if path == "/server/changed" => break,
                    Response::ShellData { .. } | Response::ShellCwd { .. } => {}
                    other => panic!("Unexpected shell response: {other:?}"),
                }
            }
            assert!(fixture.pty_sizes.lock().unwrap().contains(&(110, 35)));
            assert!(fixture
                .shell_input
                .lock()
                .unwrap()
                .iter()
                .any(|data| data.as_slice() == b"native\r"));
            assert!(
                fixture
                    .shell_input
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|data| data == &xcmd_core::shell::bash_cd("/changed")),
                "The native plugin must use the advertised quiet directory control"
            );
            host.cancel(id);
            loop {
                match replies.recv_timeout(Duration::from_secs(5)).unwrap() {
                    Response::Error { code, .. } => {
                        assert_eq!(code.as_deref(), Some(code::CANCELLED));
                        break;
                    }
                    Response::ShellData { .. } | Response::ShellCwd { .. } => {}
                    other => panic!("Unexpected cancellation: {other:?}"),
                }
            }
            let id = host.next_id();
            let mut read = host
                .request(&Request::Read {
                    id,
                    path: "/server/upload".into(),
                    offset: 0,
                    length: 1,
                    revision: None,
                })
                .unwrap();
            assert!(matches!(
                read.recv_timeout(Duration::from_secs(5)).unwrap(),
                Response::Data { .. }
            ));
            assert!(matches!(
                read.recv_timeout(Duration::from_secs(5)).unwrap(),
                Response::Done { .. }
            ));
            xcmd_core::config::update(|table| {
                table.get_mut("plugin").unwrap()["sftp"]["connections"]["server"]["username"] =
                    "native-other".into();
                Ok(())
            })
            .unwrap();
            let id = host.next_id();
            let mut changed = host
                .request(&Request::List {
                    id,
                    path: "/server".into(),
                    base: None,
                })
                .unwrap();
            let mut new_context = None;
            loop {
                match changed.recv_timeout(Duration::from_secs(5)).unwrap() {
                    Response::ShellContext { key, .. } => new_context = key,
                    Response::Done { .. } => break,
                    Response::Error { message, .. } => panic!("{message}"),
                    _ => {}
                }
            }
            assert!(new_context.is_some());
            assert_ne!(
                new_context, context,
                "Changing connection settings must select a different terminal"
            );
            assert_eq!(
                fixture.users.lock().unwrap().last().unwrap(),
                "native-other"
            );
            drop((changed, read, replies, listed, host));
            xcmd_core::config::update(|table| {
                table.get_mut("plugin").unwrap()["sftp"]["connections"]["server"]["username"] =
                    cached.connection.username.clone().into();
                Ok(())
            })
            .unwrap();
            fixture.native_auth.store(false, Ordering::Relaxed);
            println!("XCMD_NATIVE_SHELL_OK");
        }
        let rename = Request::Rename {
            id: 1,
            path: String::new(),
            name: "server".into(),
            to: "hosting.poradna.net".into(),
        };
        handle(
            Request::from_line(&rename.to_line()).unwrap(),
            &clients,
            &Writes::default(),
            &mut job,
        )
        .await
        .unwrap();
        let before = connections::load().unwrap();
        assert_eq!(before["hosting.poradna.net"], cached.connection);
        for (move_items, dst, names, rename_to, expected) in [
            (
                false,
                "/",
                vec!["hosting.poradna.net"],
                Some("los@hosting.poradna.net"),
                code::UNSUPPORTED,
            ),
            (
                true,
                "/hosting.poradna.net/folder",
                vec!["hosting.poradna.net"],
                Some("los@hosting.poradna.net"),
                code::UNSUPPORTED,
            ),
            (
                true,
                "/",
                vec!["hosting.poradna.net", "other"],
                Some("los@hosting.poradna.net"),
                code::INVALID_NAME,
            ),
            (
                true,
                "/",
                vec!["hosting.poradna.net"],
                Some("bad/name"),
                code::INVALID_NAME,
            ),
            (
                true,
                "/",
                vec!["hosting.poradna.net"],
                None,
                code::INVALID_PATH,
            ),
        ] {
            let request = Request::Copy {
                id: 1,
                path: "/".into(),
                names: names.into_iter().map(str::to_owned).collect(),
                dst: dst.into(),
                rename_to: rename_to.map(str::to_owned),
                move_items,
            };
            let error = handle(
                Request::from_line(&request.to_line()).unwrap(),
                &clients,
                &Writes::default(),
                &mut job,
            )
            .await
            .unwrap_err();
            assert_eq!(error.code, expected);
            assert_eq!(connections::load().unwrap(), before);
        }
        let move_request = Request::Copy {
            id: 1,
            path: String::new(),
            names: vec!["hosting.poradna.net".into()],
            dst: String::new(),
            rename_to: Some("los@hosting.poradna.net".into()),
            move_items: true,
        };
        let auth_count = fixture.passwords.load(Ordering::Relaxed);
        handle(
            Request::from_line(&move_request.to_line()).unwrap(),
            &clients,
            &Writes::default(),
            &mut job,
        )
        .await
        .unwrap();
        assert_eq!(
            connections::load().unwrap(),
            BTreeMap::from([("los@hosting.poradna.net".into(), cached.connection.clone())])
        );
        assert_eq!(
            fixture.passwords.load(Ordering::Relaxed),
            auth_count,
            "Moving a bookmark must not access the server"
        );
        handle(
            Request::Roots { id: 1 },
            &clients,
            &Writes::default(),
            &mut job,
        )
        .await
        .unwrap();
        assert!(saved_password(&cached.connection).await
            .is_some());
        handle(
            Request::Delete {
                id: 1,
                path: String::new(),
                names: vec!["los@hosting.poradna.net".into()],
                trash: false,
            },
            &clients,
            &Writes::default(),
            &mut job,
        )
        .await
        .unwrap();
        assert!(saved_password(&cached.connection).await
            .is_none());
        fail_writes.store(true, Ordering::Relaxed);
        for choice in ["continue", "cancel"] {
            let (mut job, answers) = detached(3);
            answers.answer(1, "connect", &[("password", "fixture-password")]);
            answers.answer(2, choice, &[]);
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                connect("unsaved", &cached.connection, &mut job),
            )
            .await
            .unwrap();
            assert_eq!(job.asked(), 2, "Saving failure must require an explicit choice");
            if choice == "continue" {
                let unsaved = result.unwrap();
                let response = read_file(&unsaved, 3, "/upload", 0, 1, None).await.unwrap();
                assert!(matches!(response, Response::Data { .. }));
            } else {
                assert_eq!(result.err().unwrap().code, code::CANCELLED);
            }
            assert!(saved_password(&cached.connection).await
                .is_none());
            assert!(
                !std::fs::read_to_string(xcmd_core::config::config_file().unwrap())
                    .unwrap()
                    .contains("fixture-password")
            );
        }
        server_task.abort();
        let _ = server_task.await;
    });
}

/// A job whose forms get `answers` (choice, then field values) in order.
fn answering(answers: &[(&str, &[(&str, &str)])]) -> Job {
    let (job, handle) = detached(7);
    for (i, (choice, values)) in answers.iter().enumerate() {
        handle.answer(i as u64 + 1, choice, values);
    }
    handle.leave(); // An unexpected form then ends as cancelled.
    job
}

/// A job, and what cancels it and answers its forms.
fn detached(id: u64) -> (Job, xcmd_plugin_kit::JobHandle) {
    let (job, handle) = xcmd_plugin_kit::Job::detached(id);
    (Job::new(job), handle)
}

/// The saved password of `connection`.
async fn saved_password(connection: &Connection) -> Option<zeroize::Zeroizing<String>> {
    connection.secret().get(&mut detached(0).0).await.unwrap()
}

async fn save_password(connection: &Connection, password: &str) {
    connection.secret().set(password, &mut detached(0).0).await.unwrap();
}

fn server_config(host: russh::keys::PrivateKey, methods: &[russh::MethodKind]) -> Arc<russh::server::Config> {
    let mut config = russh::server::Config::default();
    config.keys = vec![host];
    config.methods = methods.into();
    config.auth_rejection_time = Duration::ZERO;
    Arc::new(config)
}

/// Starts the fixture server taking `methods`; returns its port.
async fn serve(fixture: &Fixture, host: russh::keys::PrivateKey, methods: &[russh::MethodKind]) -> u16 {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut server = fixture.clone();
    let config = server_config(host, methods);
    tokio::spawn(async move { server.run_on_socket(config, &listener).await.unwrap() });
    port
}

fn write_key(path: &std::path::Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[test]
fn live_key_and_agent_authentication() {
    const TEST: &str = "sftp::fixture::live_key_and_agent_authentication";
    if std::env::var_os("XCMD_SFTP_FIXTURE_CHILD").is_none() {
        let directory = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env("XCMD_SFTP_FIXTURE_CHILD", "1")
            .env("APPDATA", directory.path())
            .env("HOME", directory.path())
            .env("USERPROFILE", directory.path())
            .env("XDG_CONFIG_HOME", directory.path())
            .env_remove("SSH_AUTH_SOCK")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("KEY_AUTH_TESTS_DONE"), "{stdout}");
        // Passphrases are never shown.
        assert!(!stdout.contains("correct horse"));
        return;
    }
    use russh::keys::{Algorithm, EcdsaCurve, HashAlg, PrivateKey};
    use russh::MethodKind::{Password, PublicKey as Key};
    keyring_core::set_default_store(Arc::new(TestCredentials::default()));
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    let rng = &mut rand::rng();
    let openssh = |key: &PrivateKey| key.to_openssh(russh::keys::ssh_key::LineEnding::LF).unwrap().to_string();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        // The agent: a socket on Unix, and on Windows a pipe nobody serves,
        // so the user's own agent is never asked.
        #[cfg(unix)]
        let agent_path = home.join("agent.sock").to_string_lossy().into_owned();
        #[cfg(not(unix))]
        let agent_path = r"\\.\pipe\xcmd-sftp-test-no-agent".to_owned();
        let configured = agent_path.clone();
        xcmd_core::config::update(move |config| {
            let mut sftp = toml::Table::new();
            sftp.insert("agent_path".into(), toml::Value::String(configured));
            let mut plugin = toml::Table::new();
            plugin.insert("sftp".into(), toml::Value::Table(sftp));
            config.insert("plugin".into(), toml::Value::Table(plugin));
            Ok(())
        })
        .unwrap();
        assert_eq!(xcmd_plugin_kit::ssh::agent_path().unwrap().as_deref(), Some(agent_path.as_str()));

        let host = PrivateKey::random(rng, Algorithm::Ed25519).unwrap();
        let host_key = host.public_key().fingerprint(HashAlg::Sha256).to_string();
        let fixture = Fixture::default();
        fixture.files.lock().unwrap().insert("/".into(), None);
        let both = serve(&fixture, host.clone(), &[Key, Password]).await;
        let keys_only = serve(&fixture, host, &[Key]).await;
        let at = |port: u16| Connection {
            host: "127.0.0.1".into(),
            port,
            username: "fixture".into(),
            host_key: Some(host_key.clone()),
            identity_file: None,
            agent: Some(false),
            ssh: None,
        };
        let accept = |keys: &[&PrivateKey]| {
            *fixture.keys.lock().unwrap() = keys.iter().map(|k| k.public_key().clone()).collect();
            fixture.signatures.lock().unwrap().clear();
        };
        let signatures = || fixture.signatures.lock().unwrap().clone();

        // A default key without a passphrase: no forms at all.
        let ed25519 = PrivateKey::random(rng, Algorithm::Ed25519).unwrap();
        write_key(&home.join(".ssh/id_ed25519"), &openssh(&ed25519));
        accept(&[&ed25519]);
        let mut job = answering(&[]);
        connect("c", &at(both), &mut job).await.unwrap();
        assert_eq!(job.asked(), 0);
        assert_eq!(signatures(), ["ssh-ed25519"]);
        assert_eq!(fixture.passwords.load(Ordering::Relaxed), 0);

        // Key, then password (`AuthenticationMethods publickey,password`).
        fixture.key_then_password.store(true, Ordering::Relaxed);
        let mut job = answering(&[("connect", &[("password", "fixture-password")])]);
        connect("c", &at(both), &mut job).await.unwrap();
        assert_eq!(job.asked(), 1, "the password form after the key");
        assert_eq!(fixture.passwords.load(Ordering::Relaxed), 1);
        fixture.key_then_password.store(false, Ordering::Relaxed);

        // Nothing accepted: the message says what was tried.
        accept(&[]);
        let error = connect("c", &at(keys_only), &mut answering(&[])).await.err().unwrap();
        assert_eq!(error.code, code::ACCESS_DENIED);
        assert!(error.message.contains("Tried: ~/.ssh/id_ed25519."), "{}", error.message);
        assert!(error.message.contains("The server accepts: publickey."), "{}", error.message);

        // A key others can read isn't used (as OpenSSH does).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = home.join(".ssh/id_ed25519");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            accept(&[&ed25519]);
            let error = connect("c", &at(keys_only), &mut answering(&[])).await.err().unwrap();
            assert!(error.message.contains("others can read it"), "{}", error.message);
            assert!(signatures().is_empty());
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        // A named key with a passphrase: a wrong one asks again; Unlock and
        // save remembers it; only that key is offered.
        let ecdsa = PrivateKey::random(rng, Algorithm::Ecdsa { curve: EcdsaCurve::NistP256 }).unwrap();
        let locked = ecdsa.encrypt(rng, "correct horse").unwrap();
        write_key(&home.join("keys/work"), &openssh(&locked));
        accept(&[&ecdsa]);
        let work = Connection { identity_file: Some("~/keys/work".into()), ..at(keys_only) };
        let mut job = answering(&[
            ("unlock", &[("passphrase", "wrong")]),
            ("save", &[("passphrase", "correct horse")]),
        ]);
        connect("c", &work, &mut job).await.unwrap();
        assert_eq!(job.asked(), 2);
        assert_eq!(signatures(), ["ecdsa-sha2-nistp256"], "the default key isn't offered");
        // Unlocked for the plugin's life…
        let mut job = answering(&[]);
        connect("c", &work, &mut job).await.unwrap();
        assert_eq!(job.asked(), 0);
        // …and saved for the next one.
        xcmd_plugin_kit::ssh::forget_unlocked_keys();
        let mut job = answering(&[]);
        connect("c", &work, &mut job).await.unwrap();
        assert_eq!(job.asked(), 0);
        // Cancelling the passphrase form cancels connecting.
        xcmd_plugin_kit::ssh::forget_unlocked_keys();
        let other = PrivateKey::random(rng, Algorithm::Ed25519).unwrap().encrypt(rng, "x").unwrap();
        write_key(&home.join("keys/other"), &openssh(&other));
        let error = connect(
            "c",
            &Connection { identity_file: Some(home.join("keys/other").to_string_lossy().into_owned()), ..at(keys_only) },
            &mut answering(&[("cancel", &[])]),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(error.code, code::CANCELLED);

        // RSA signs with SHA-2. A relative path is in ~/.ssh.
        let rsa = PrivateKey::random(rng, Algorithm::Rsa { hash: None }).unwrap();
        write_key(&home.join(".ssh/deploy"), &openssh(&rsa));
        accept(&[&rsa]);
        connect("c", &Connection { identity_file: Some("deploy".into()), ..at(keys_only) }, &mut answering(&[]))
            .await
            .unwrap();
        assert!(signatures()[0].starts_with("rsa-sha2-"), "{:?}", signatures());

        // PuTTY keys, version 3 and 2, with passphrases (examples from the
        // ssh-key crate; the passphrase is "123").
        for (name, text) in [
            ("ed25519.ppk", include_str!("testdata/id_ed25519_enc.ppk")),
            ("rsa.ppk", include_str!("testdata/id_rsa_3072_enc.ppk2")),
        ] {
            let key = PrivateKey::from_ppk(text, Some("123".into())).unwrap();
            write_key(&home.join("keys").join(name), text);
            accept(&[&key]);
            let mut job = answering(&[("unlock", &[("passphrase", "123")])]);
            let putty = Connection { identity_file: Some(format!("~/keys/{name}")), ..at(keys_only) };
            connect("c", &putty, &mut job).await.unwrap();
            assert_eq!(job.asked(), 1, "{name}");
        }

        // The agent (Unix): its keys first, then the files.
        #[cfg(unix)]
        {
            let listener = tokio::net::UnixListener::bind(&agent_path).unwrap();
            let incoming = futures::stream::unfold(listener, |listener| async move {
                Some((listener.accept().await.map(|(stream, _)| stream), listener))
            });
            tokio::spawn(russh::keys::agent::server::serve(Box::pin(incoming), ()));
            let mut client = russh::keys::agent::client::AgentClient::connect_uds(&agent_path).await.unwrap();
            let first = PrivateKey::random(rng, Algorithm::Ed25519).unwrap();
            let second = PrivateKey::random(rng, Algorithm::Ed25519).unwrap();
            client.add_identity(&first, &[]).await.unwrap();
            client.add_identity(&second, &[]).await.unwrap();
            let agent = Connection { agent: None, ..at(keys_only) };
            // russh's agent keeps its keys in a HashMap, so it lists them in
            // any order, not the order they were added: accept the one it
            // lists last, so that both are tried.
            let listed = client.request_identities().await.unwrap();
            assert_eq!(listed.len(), 2);
            let last = [&first, &second]
                .into_iter()
                .find(|k| k.public_key().key_data() == listed[1].public_key().key_data())
                .unwrap();

            accept(&[last]);
            let mut job = answering(&[]);
            connect("c", &agent, &mut job).await.unwrap();
            assert_eq!(job.asked(), 0);
            assert_eq!(signatures().len(), 2, "both agent keys, in the agent's order");

            // Nothing accepted: the agent's keys, then the default file.
            accept(&[]);
            let error = connect("c", &agent, &mut answering(&[])).await.err().unwrap();
            assert!(
                error.message.contains("Tried: 2 keys from the SSH agent, ~/.ssh/id_ed25519."),
                "{}",
                error.message
            );

            // A named key the agent holds: only the agent's copy, and no
            // passphrase form even though the file has one.
            write_key(&home.join("keys/held"), &openssh(&second.encrypt(rng, "never asked").unwrap()));
            accept(&[&second]);
            let mut job = answering(&[]);
            connect("c", &Connection { identity_file: Some("~/keys/held".into()), ..agent.clone() }, &mut job)
                .await
                .unwrap();
            assert_eq!(job.asked(), 0);
            assert_eq!(signatures().len(), 1, "the other agent key isn't offered");

            // agent = false: never asked.
            accept(&[&second]);
            let error = connect("c", &at(keys_only), &mut answering(&[])).await.err().unwrap();
            assert!(!error.message.contains("agent"), "{}", error.message);
        }
        println!("KEY_AUTH_TESTS_DONE");
    });
}

#[test]
fn connection_properties() {
    const TEST: &str = "sftp::fixture::connection_properties";
    if std::env::var_os("XCMD_SFTP_FIXTURE_CHILD").is_none() {
        let directory = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env("XCMD_SFTP_FIXTURE_CHILD", "1")
            .env("APPDATA", directory.path())
            .env("HOME", directory.path())
            .env("USERPROFILE", directory.path())
            .env("XDG_CONFIG_HOME", directory.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
        assert!(stdout.contains("CONNECTION_PROPERTIES_DONE"), "{stdout}");
        // The Connection tab's values, read from the saved connection.
        let props: Vec<_> = stdout
            .lines()
            .filter_map(|l| Response::from_line(l).ok())
            .filter_map(|r| match r {
                Response::Props { id: 1, items } => Some(items),
                _ => None,
            })
            .collect();
        assert_eq!(props.len(), 1, "one answer, and nothing for a name that isn't saved");
        let item = &props[0][0];
        assert_eq!(item.name, "a");
        assert_eq!(item.get("host"), Some(&PropValue::Text("h.example".into())));
        assert_eq!(item.get("port"), Some(&PropValue::Int(22)));
        assert_eq!(item.get("identity_file"), Some(&PropValue::Text(String::new())));
        assert_eq!(item.get("agent"), Some(&PropValue::Bool(true)));
        assert_eq!(item.get("host_key"), Some(&PropValue::Text("SHA256:a".into())));
        assert!(item.get("mode").is_none(), "no file properties on a connection");
        return;
    }
    keyring_core::set_default_store(Arc::new(TestCredentials::default()));
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let account = Connection {
            host: "h.example".into(),
            port: 22,
            username: "u".into(),
            host_key: Some("SHA256:a".into()),
            ..Default::default()
        };
        connections::insert("a", &account).unwrap();
        connections::insert("b", &account).unwrap();
        save_password(&account, "pw").await;
        let get = |name: &str| connections::load().unwrap().remove(name).unwrap();
        let set = |names: &[&str], set: &[(&str, PropValue)]| Request::SetProps {
            id: 2,
            path: String::new(),
            names: names.iter().map(|n| n.to_string()).collect(),
            set: set.iter().map(|(k, v)| (k.to_string(), PropChange::Set(v.clone()))).collect(),
            recurse: false,
        };
        let run = |request: Request| async move {
            handle(request, &Clients::default(), &Writes::default(), &mut answering(&[])).await
        };

        run(Request::Props { id: 1, path: String::new(), names: vec!["a".into(), "gone".into()] }).await.unwrap();

        // Key and agent: saved as written; the server key stays.
        run(set(&["a"], &[("identity_file", PropValue::Text(" ~/k ".into())), ("agent", PropValue::Bool(false))]))
            .await
            .unwrap();
        let a = get("a");
        assert_eq!((a.identity_file.as_deref(), a.agent), (Some("~/k"), Some(false)));
        assert_eq!(a.host_key.as_deref(), Some("SHA256:a"));
        // Back to the defaults, which aren't written.
        run(set(&["a"], &[("identity_file", PropValue::Text(String::new())), ("agent", PropValue::Bool(true))]))
            .await
            .unwrap();
        assert_eq!(get("a"), account);

        // Invalid values change nothing, and say why.
        for (key, value) in [
            ("port", PropValue::Int(0)),
            ("port", PropValue::Int(70000)),
            ("port", PropValue::Float(22.5)),
            ("host", PropValue::Text("two words".into())),
            ("username", PropValue::Text(" ".into())),
            ("mode", PropValue::Int(0o644)),
        ] {
            let error = run(set(&["a"], &[(key, value.clone())])).await.unwrap_err();
            assert_eq!(error.code, code::INVALID_VALUE, "{key} = {value:?}: {}", error.message);
            assert_eq!(get("a"), account);
        }
        // A name that isn't saved: nothing at all is written.
        let error = run(set(&["a", "gone"], &[("port", PropValue::Int(2222))])).await.unwrap_err();
        assert_eq!(error.code, code::NOT_FOUND);
        assert_eq!(get("a"), account);

        // Another port is another server: its key is verified again. "b"
        // still uses the account, so the password stays.
        run(set(&["a"], &[("port", PropValue::Int(2222))])).await.unwrap();
        let a = get("a");
        assert_eq!((a.port, a.host_key.as_deref()), (2222, None));
        assert!(saved_password(&account).await.is_some());

        // A host differing only in case is the same server.
        run(set(&["b"], &[("host", PropValue::Text("H.EXAMPLE".into()))])).await.unwrap();
        assert_eq!(get("b").host_key.as_deref(), Some("SHA256:a"));
        assert!(saved_password(&account).await.is_some(), "the same account");

        // Now nothing uses the account: its saved password is forgotten.
        run(set(&["b"], &[("username", PropValue::Text("v".into()))])).await.unwrap();
        assert_eq!(get("b").username, "v");
        assert!(saved_password(&account).await.is_none());

        // Several at once.
        run(set(&["a", "b"], &[("agent", PropValue::Bool(false))])).await.unwrap();
        assert_eq!((get("a").agent, get("b").agent), (Some(false), Some(false)));
        println!("CONNECTION_PROPERTIES_DONE");
    });
}

/// Two servers: one reached only through the other, by a name only that one
/// knows.
#[test]
fn live_connections_through_an_ssh_server() {
    const TEST: &str = "sftp::fixture::live_connections_through_an_ssh_server";
    if std::env::var_os("XCMD_SFTP_FIXTURE_CHILD").is_none() {
        let directory = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env("XCMD_SFTP_FIXTURE_CHILD", "1")
            .env("APPDATA", directory.path())
            .env("HOME", directory.path())
            .env("USERPROFILE", directory.path())
            .env("XDG_CONFIG_HOME", directory.path())
            .env_remove("SSH_AUTH_SOCK")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
        assert!(stdout.contains("TUNNEL_TESTS_DONE"), "{stdout}");
        let forms: Vec<_> = stdout
            .lines()
            .filter_map(|l| Response::from_line(l).ok())
            .filter_map(|r| if let Response::Form { title, message, sections, .. } = r { Some((title, message, sections)) } else { None })
            .collect();
        // The section opens by itself for what is wrong in it.
        assert_eq!(forms[0].2.iter().map(|s| s.open).collect::<Vec<_>>(), [false]);
        assert_eq!(forms[1].2.iter().map(|s| s.open).collect::<Vec<_>>(), [true]);
        assert!(forms[1].1.contains("The SSH tunnel needs"), "{}", forms[1].1);
        let titles: Vec<&str> = forms[2..6].iter().map(|f| f.0.as_str()).collect();
        assert_eq!(titles, ["Verify SSH tunnel server", "SSH tunnel authentication", "Verify SFTP server", "SFTP authentication"]);
        assert!(forms[4].1.contains("fixture@inner.example:2200 via fixture@127.0.0.1:"), "{}", forms[4].1);
        assert_eq!(forms.iter().filter(|f| f.1.contains("trusts this server with a different key")).count(), 1);
        return;
    }
    use russh::keys::{Algorithm, PrivateKey};
    use russh::MethodKind::Password;
    use xcmd_plugin_kit::ssh;
    keyring_core::set_default_store(Arc::new(TestCredentials::default()));
    let rng = &mut rand::rng();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        // The user's own agent is never asked.
        xcmd_core::config::update(|config| {
            let missing = if cfg!(windows) { r"\\.\pipe\xcmd-sftp-test-no-agent" } else { "/nonexistent/agent.sock" };
            *config = format!("[plugin.sftp]\nagent_path = '{missing}'\n").parse().unwrap();
            Ok(())
        })
        .unwrap();
        let (bastion, inner) = (Fixture::default(), Fixture::default());
        inner.files.lock().unwrap().extend([("/".to_owned(), None), ("/f".to_owned(), Some(b"inside".to_vec()))]);
        bastion.files.lock().unwrap().insert("/".into(), None);
        let inner_port = serve(&inner, PrivateKey::random(rng, Algorithm::Ed25519).unwrap(), &[Password]).await;
        let port = serve(&bastion, PrivateKey::random(rng, Algorithm::Ed25519).unwrap(), &[Password]).await;
        bastion.forwards.lock().unwrap().insert(("inner.example".into(), 2200), inner_port);
        let hop = format!("fixture@127.0.0.1:{port}");
        let port = port.to_string();
        let get = |name: &str| connections::load().unwrap().remove(name).unwrap();
        let saved_hop = || xcmd_core::config::load().unwrap().get("ssh").and_then(|t| t.get(&hop)).cloned();
        let logins = |fixture: &Fixture| fixture.passwords.load(Ordering::Relaxed);
        let make = |name: &str| Request::Mkdir { id: 5, path: String::new(), name: name.into() };
        let remove = |name: &str| Request::Delete { id: 6, path: String::new(), names: vec![name.into()], trash: false };

        // Entered in the form, wrong at first.
        let base = [("host", "inner.example"), ("port", "2200"), ("username", "fixture"), ("ssh_host", "127.0.0.1"), ("ssh_port", port.as_str())];
        let with = |more: &[(&'static str, &'static str)]| [&base[..], more].concat();
        let clients = Clients::default();
        let mut job = answering(&[("save", &base), ("save", &with(&[("ssh_username", "fixture")]))]);
        handle(make("a"), &clients, &Writes::default(), &mut job).await.unwrap();
        let a = get("a");
        assert_eq!(a.ssh.as_deref(), Some(hop.as_str()));
        assert!(saved_hop().is_some());

        // Both servers are verified and logged in to.
        let password: (&str, &[(&str, &str)]) = ("connect", &[("password", "fixture-password")]);
        let mut job = answering(&[("trust", &[]), password, ("trust", &[]), password]);
        let session = connect("a", &a, &mut job).await.unwrap();
        assert_eq!(job.asked(), 4);
        assert!(matches!(read_file(&session, 2, "/f", 0, 6, None).await.unwrap(), Response::Data { size: 6, .. }));
        assert!(get("a").host_key.is_some());
        let hop_key = saved_hop().unwrap()["host_key"].as_str().unwrap().to_owned();
        assert_ne!(get("a").host_key, Some(hop_key.clone()));
        // Its password isn't for the same address reached straight.
        assert!(saved_password(&get("a")).await.is_some());
        assert!(saved_password(&Connection { ssh: None, ..get("a") }).await.is_none());

        // Another through the same one shares its connection.
        connections::insert("b", &get("a")).unwrap();
        let before = logins(&bastion);
        let mut job = answering(&[]);
        let second = connect("b", &get("b"), &mut job).await.unwrap();
        assert_eq!((logins(&bastion), logins(&inner)), (before, 2));
        drop((session, second));

        // An SFTP connection to the SSH server itself: its key is trusted
        // already, and its password saved.
        let straight = Connection { host: "127.0.0.1".into(), port: port.parse().unwrap(), username: "fixture".into(), ..Default::default() };
        connections::insert("c", &straight).unwrap();
        connect("c", &straight, &mut answering(&[])).await.unwrap();
        assert_eq!(get("c").host_key.as_deref(), Some(hop_key.as_str()));
        // With only another key known for it, that is said.
        let other = |config: &mut toml::Table, key: &str| {
            config["ssh"][&hop]["host_key"] = key.into();
            config["plugin"]["sftp"]["connections"]["c"]["host_key"] = key.into();
            Ok(())
        };
        xcmd_core::config::update(|config| other(config, "SHA256:other")).unwrap();
        let error = connect("d", &straight, &mut answering(&[("cancel", &[])])).await.err().unwrap();
        assert_eq!(error.code, code::CANCELLED);
        // The SSH server's own key changed: nothing goes through it.
        let error = connect("a", &get("a"), &mut answering(&[])).await.err().unwrap();
        assert_eq!(error.code, "host_key_changed");
        assert!(error.message.starts_with(&format!("SSH tunnel through {hop}: ")), "{}", error.message);
        xcmd_core::config::update(|config| other(config, &hop_key)).unwrap();

        // Why it can't go on from there.
        let nowhere = Connection { host: "nowhere.example".into(), ..get("a") };
        let error = connect("a", &nowhere, &mut answering(&[])).await.err().unwrap();
        assert!(error.message.contains("can't connect to nowhere.example:2200"), "{}", error.message);
        bastion.refuse_forwarding.store(true, Ordering::Relaxed);
        let error = connect("a", &get("a"), &mut answering(&[])).await.err().unwrap();
        assert!(error.message.contains("AllowTcpForwarding"), "{}", error.message);
        bastion.refuse_forwarding.store(false, Ordering::Relaxed);

        // Another key for an SSH server others use is asked about.
        let changed = with(&[("ssh_username", "fixture"), ("ssh_identity_file", "~/k")]);
        let error = handle(make("e"), &clients, &Writes::default(), &mut answering(&[("save", &changed), ("back", &[]), ("cancel", &[])])).await.unwrap_err();
        assert_eq!(error.code, code::CANCELLED);
        assert!(saved_hop().unwrap().get("identity_file").is_none() && !connections::load().unwrap().contains_key("e"));
        handle(make("e"), &clients, &Writes::default(), &mut answering(&[("save", &changed), ("change", &[])])).await.unwrap();
        assert_eq!(saved_hop().unwrap()["identity_file"].as_str(), Some("~/k"));

        // Properties: another way there is another server.
        let set = |value: &str| Request::SetProps {
            id: 7, path: String::new(), names: vec!["e".into()], recurse: false,
            set: vec![("ssh".into(), PropChange::Set(PropValue::Text(value.into())))],
        };
        connections::trust("e", &get("e"), "SHA256:e").unwrap();
        let error = handle(set("bastion"), &clients, &Writes::default(), &mut answering(&[])).await.unwrap_err();
        assert_eq!(error.code, code::INVALID_VALUE);
        handle(set("me@Bastion.example"), &clients, &Writes::default(), &mut answering(&[])).await.unwrap();
        assert_eq!((get("e").ssh.as_deref(), get("e").host_key), (Some("me@bastion.example"), None));
        assert!(xcmd_core::config::load().unwrap()["ssh"].get("me@bastion.example").is_some());

        // The SSH server is forgotten with the last connection through it,
        // its password with the last use of the account.
        for name in ["e", "a"] {
            handle(remove(name), &clients, &Writes::default(), &mut answering(&[])).await.unwrap();
        }
        assert!(saved_hop().is_some());
        handle(remove("b"), &clients, &Writes::default(), &mut answering(&[])).await.unwrap();
        assert!(xcmd_core::config::load().unwrap()["ssh"].as_table().unwrap().is_empty());
        assert!(!ssh::tunnel::is_hop(&straight.credential_id()).unwrap());
        assert!(saved_password(&straight).await.is_some(), "c still has it");
        handle(remove("c"), &clients, &Writes::default(), &mut answering(&[])).await.unwrap();
        assert!(saved_password(&straight).await.is_none());
        println!("TUNNEL_TESTS_DONE");
    });
}
