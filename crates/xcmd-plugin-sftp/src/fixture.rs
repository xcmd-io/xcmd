//! Loopback SSH/SFTP fixture; credentials and configuration are isolated.
use super::*;
use keyring::credential::{CredentialApi, CredentialBuilderApi};
use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use russh::server::{Auth, ChannelOpenHandle, Msg, Server as _, Session as SshSession};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{Attrs, Data, File, Handle, Name, SftpHandle, Status, Version};

#[derive(Default)]
struct TestCredentials {
    credentials: Mutex<HashMap<String, Arc<keyring::mock::MockCredential>>>,
    fail_writes: Arc<AtomicBool>,
}
struct TestCredential {
    credential: Arc<keyring::mock::MockCredential>,
    fail_writes: Arc<AtomicBool>,
}

impl CredentialApi for TestCredential {
    fn set_secret(&self, secret: &[u8]) -> keyring::Result<()> {
        if self.fail_writes.load(Ordering::Relaxed) {
            return Err(keyring::Error::NoStorageAccess(Box::new(
                std::io::Error::other("Synthetic credential store write failure"),
            )));
        }
        self.credential.set_secret(secret)
    }
    fn get_secret(&self) -> keyring::Result<Vec<u8>> {
        self.credential.get_secret()
    }
    fn delete_credential(&self) -> keyring::Result<()> {
        self.credential.delete_credential()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl CredentialBuilderApi for TestCredentials {
    fn build(
        &self,
        _: Option<&str>,
        service: &str,
        user: &str,
    ) -> keyring::Result<Box<keyring::credential::Credential>> {
        let credential = self
            .credentials
            .lock()
            .unwrap()
            .entry(format!("{service}/{user}"))
            .or_default()
            .clone();
        Ok(Box::new(TestCredential {
            credential,
            fail_writes: self.fail_writes.clone(),
        }))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[derive(Clone, Default)]
struct Fixture {
    files: Arc<Mutex<BTreeMap<String, Option<Vec<u8>>>>>,
    passwords: Arc<AtomicUsize>,
    reads: Arc<AtomicUsize>,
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

    async fn auth_password(
        &mut self,
        _: &str,
        password: &str,
    ) -> std::result::Result<Auth, Self::Error> {
        self.fixture.passwords.fetch_add(1, Ordering::Relaxed);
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
        Ok(Version::new())
    }
    async fn open(
        &mut self,
        id: u32,
        filename: String,
        flags: OpenFlags,
        _: FileAttributes,
    ) -> std::result::Result<Handle, StatusCode> {
        let mut files = self.fixture.files.lock().unwrap();
        if flags.contains(OpenFlags::EXCLUDE) && files.contains_key(&filename) {
            return Err(StatusCode::Failure);
        }
        if flags.contains(OpenFlags::CREATE) {
            files.insert(filename.clone(), Some(Vec::new()));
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
        let files = self.fixture.files.lock().unwrap();
        Ok(Attrs {
            id,
            attrs: attrs(files.get(&path).ok_or(StatusCode::NoSuchFile)?),
        })
    }
    async fn lstat(&mut self, id: u32, path: String) -> std::result::Result<Attrs, StatusCode> {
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
            files: vec![File::dummy(path)],
        })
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
                (!name.is_empty() && !name.contains('/')).then(|| File::new(name, attrs(data)))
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
        let mut files = self.fixture.files.lock().unwrap();
        if files.contains_key(&to) {
            return Err(StatusCode::Failure);
        }
        let data = files.remove(&from).ok_or(StatusCode::NoSuchFile)?;
        files.insert(to, data);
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
            .all(|(group, path, _)| group == "SFTP" && path.as_deref() == Some("/")));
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
            assert!(message.contains("Authentication succeeded"));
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
    keyring::set_default_credential_builder(Box::new(TestCredentials {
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
                    Arc::new(russh::server::Config {
                        keys: vec![key],
                        methods: [russh::MethodKind::Password].as_slice().into(),
                        auth_rejection_time: Duration::ZERO,
                        ..Default::default()
                    }),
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
        };
        let (_create_cancel, create_cancelled) = tokio::sync::watch::channel(false);
        let (create_answers, create_receiver) = mpsc::unbounded_channel();
        for (q, configured_port) in [(1, 0), (2, port)] {
            create_answers
                .send(crate::Answer {
                    q,
                    choice: "save".into(),
                    values: BTreeMap::from([
                        ("host".into(), "127.0.0.1".into()),
                        ("port".into(), configured_port.to_string()),
                        ("username".into(), "fixture".into()),
                    ]),
                })
                .unwrap();
        }
        let mut create_job = Job {
            id: 0,
            cancelled: create_cancelled,
            answers: create_receiver,
            q: 0,
        };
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
                path: "/".into(),
                name: "server".into(),
            },
            &Clients::default(),
            &Writes::default(),
            &mut create_job,
        )
        .await
        .unwrap();
        assert_eq!(
            create_job.q, 2,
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
        let (_cancel, cancelled) = tokio::sync::watch::channel(false);
        let (answers, receiver) = mpsc::unbounded_channel();
        answers
            .send(crate::Answer {
                q: 1,
                choice: "trust".into(),
                values: BTreeMap::new(),
            })
            .unwrap();
        answers
            .send(crate::Answer {
                q: 2,
                choice: "connect".into(),
                values: BTreeMap::from([("password".into(), "fixture-password".into())]),
            })
            .unwrap();
        let mut job = Job {
            id: 1,
            cancelled,
            answers: receiver,
            q: 0,
        };
        let session = connect("server", &connection, &mut job).await.unwrap();
        assert_eq!(job.q, 2);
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
            connections::password(&session.connection)
                .await
                .unwrap()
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
        upload(&session.sftp, "/upload", &mut stage, &job)
            .await
            .unwrap();
        assert_eq!(
            fixture.files.lock().unwrap()["/upload"].as_deref(),
            Some(b"uploaded".as_slice())
        );
        assert_eq!(
            upload(&session.sftp, "/upload", &mut stage, &job)
                .await
                .unwrap_err()
                .code,
            code::EXISTS
        );
        copy_tree(&session.sftp, "/upload".into(), "/copy".into(), &job)
            .await
            .unwrap();
        session.sftp.create_dir("/folder").await.unwrap();
        session.sftp.rename("/copy", "/folder/copy").await.unwrap();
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
            job.q, 2,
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
        assert_eq!(job.q, 2);
        let rename = Request::Rename {
            id: 1,
            path: "/".into(),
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
            path: "/".into(),
            names: vec!["hosting.poradna.net".into()],
            dst: "/".into(),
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
        assert!(connections::password(&cached.connection)
            .await
            .unwrap()
            .is_some());
        connections::remove("los@hosting.poradna.net")
            .await
            .unwrap();
        assert!(connections::password(&cached.connection)
            .await
            .unwrap()
            .is_none());
        fail_writes.store(true, Ordering::Relaxed);
        for choice in ["continue", "cancel"] {
            let (_cancel, cancelled) = tokio::sync::watch::channel(false);
            let (answers, receiver) = mpsc::unbounded_channel();
            answers
                .send(crate::Answer {
                    q: 1,
                    choice: "connect".into(),
                    values: BTreeMap::from([("password".into(), "fixture-password".into())]),
                })
                .unwrap();
            answers
                .send(crate::Answer {
                    q: 2,
                    choice: choice.into(),
                    values: BTreeMap::new(),
                })
                .unwrap();
            let mut job = Job {
                id: 3,
                cancelled,
                answers: receiver,
                q: 0,
            };
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                connect("unsaved", &cached.connection, &mut job),
            )
            .await
            .unwrap();
            assert_eq!(job.q, 2, "Saving failure must require an explicit choice");
            if choice == "continue" {
                let unsaved = result.unwrap();
                let response = read_file(&unsaved, 3, "/upload", 0, 1, None).await.unwrap();
                assert!(matches!(response, Response::Data { .. }));
            } else {
                assert_eq!(result.err().unwrap().code, code::CANCELLED);
            }
            assert!(connections::password(&cached.connection)
                .await
                .unwrap()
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
