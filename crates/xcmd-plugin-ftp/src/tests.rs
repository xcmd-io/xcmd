//! The client and session against a small FTP server in the test: with
//! MLSD/MLST/MFMT (as vsftpd lacks and ProFTPD, Pure-FTPd and FileZilla
//! Server have), and with LIST only.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use xcmd_plugin_kit::server::{Backend, ConnectError, Expect, Remote, Session, CHANGED};
use xcmd_plugin_kit::ssh::{testing::TestServer, tunnel::tunnel};
use xcmd_plugin_kit::{Job, Plugin};
use xcmd_protocol::{code, PropChange, PropValue, Request};

use crate::backend::{Backend_, Config, Encryption};
use crate::session::Ftp;

/// Path → (folder, bytes, Unix time).
type Files = Arc<Mutex<BTreeMap<String, (bool, Vec<u8>, i64)>>>;

#[derive(Clone)]
struct Server {
    files: Files,
    mlst: bool,
    /// RNTO onto an existing file is refused (as on Windows).
    no_replace: bool,
    logins: Arc<Mutex<u32>>,
    /// No UTF8 feature, and names sent and taken as Latin-1.
    latin1: bool,
    /// EPSV names a port nothing listens on (a firewall): EPRT works.
    passive_blocked: bool,
    /// The next RETR's data connection breaks off half way.
    drop_once: Arc<std::sync::atomic::AtomicBool>,
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

fn stamp(t: i64) -> String {
    crate::listing::format_timeval(t)
}

async fn serve(server: Server, socket: TcpStream) {
    let (read, mut write) = socket.into_split();
    let mut reader = BufReader::new(read);
    write.write_all(b"220 test server ready\r\n").await.unwrap();
    let mut cwd = "/".to_owned();
    let mut user = String::new();
    let mut passive: Option<TcpListener> = None;
    let mut active: Option<String> = None;
    let mut rest = 0usize;
    let mut rename_from = None;
    let abs = |cwd: &str, p: &str| if p.starts_with('/') { p.to_owned() } else { format!("{}/{p}", cwd.trim_end_matches('/')) };
    loop {
        let mut raw = Vec::new();
        if reader.read_until(b'\n', &mut raw).await.unwrap_or(0) == 0 {
            break;
        }
        let raw = &raw[..raw.len() - 2];
        let line = if server.latin1 { latin1(raw) } else { String::from_utf8(raw.to_vec()).unwrap() };
        let (verb, arg) = line.split_once(' ').unwrap_or((&line, ""));
        let verb = verb.to_ascii_uppercase();
        let files = server.files.clone();
        let reply: String = match verb.as_str() {
            "AUTH" => "502 TLS not here".into(),
            "USER" => {
                user = arg.to_owned();
                if user == "anonymous" { "230 Welcome, guest".into() } else { "331 Password please".into() }
            }
            "PASS" if user == "me" && arg == "secret" => {
                *server.logins.lock().unwrap() += 1;
                "230 Logged in".into()
            }
            "PASS" => "530 Login incorrect.".into(),
            "FEAT" if server.latin1 => "211-Features:\r\n MLST type*;size*;modify*;\r\n211 End".into(),
            "FEAT" if server.mlst => "211-Features:\r\n MLST type*;size*;modify*;\r\n MFMT\r\n UTF8\r\n211 End".into(),
            "FEAT" => "211-Features:\r\n UTF8\r\n211 End".into(),
            "OPTS" | "TYPE" | "NOOP" => "200 OK".into(),
            "PWD" => "257 \"/home\" is the current directory".into(),
            "CWD" => {
                let to = abs(&cwd, arg);
                if to == "/" || files.lock().unwrap().get(&to).is_some_and(|f| f.0) {
                    cwd = to;
                    "250 OK".into()
                } else {
                    "550 No such directory.".into()
                }
            }
            "EPSV" if server.passive_blocked => {
                let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
                format!("229 Entering Extended Passive Mode (|||{closed}|)")
            }
            "EPRT" => {
                let parts: Vec<&str> = arg.split('|').collect();
                active = Some(format!("{}:{}", parts[2], parts[3]));
                "200 EPRT command successful".into()
            }
            "EPSV" => {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                passive = Some(listener);
                format!("229 Entering Extended Passive Mode (|||{port}|)")
            }
            "REST" => {
                rest = arg.parse().unwrap();
                "350 Restarting".into()
            }
            "MLSD" | "LIST" | "RETR" | "STOR" => {
                write.write_all(b"150 Opening data connection\r\n").await.unwrap();
                let mut data = match (active.take(), passive.take()) {
                    (Some(address), _) => TcpStream::connect(address).await.unwrap(),
                    (None, Some(listener)) => listener.accept().await.unwrap().0,
                    _ => panic!("EPSV or EPRT first"),
                };
                match verb.as_str() {
                    "RETR" => {
                        let bytes = files.lock().unwrap().get(&abs(&cwd, arg)).map(|f| f.1.clone());
                        match bytes {
                            Some(b) => {
                                let mut part = &b[rest.min(b.len())..];
                                if server.drop_once.swap(false, std::sync::atomic::Ordering::SeqCst) {
                                    part = &part[..part.len() / 2];
                                }
                                let _ = data.write_all(part).await;
                            }
                            None => {
                                drop(data);
                                write.write_all(b"550 No such file.\r\n").await.unwrap();
                                continue;
                            }
                        }
                        rest = 0;
                    }
                    "STOR" => {
                        let mut bytes = Vec::new();
                        data.read_to_end(&mut bytes).await.unwrap();
                        files.lock().unwrap().insert(abs(&cwd, arg), (false, bytes, 1_600_000_000));
                    }
                    _ => {
                        let prefix = format!("{}/", cwd.trim_end_matches('/'));
                        let mut text = String::new();
                        for (path, (dir, bytes, time)) in files.lock().unwrap().iter() {
                            let Some(name) = path.strip_prefix(&prefix).filter(|n| !n.contains('/')) else { continue };
                            if verb == "MLSD" {
                                text += &format!("type={};size={};modify={}; {name}\r\n", if *dir { "dir" } else { "file" }, bytes.len(), stamp(*time));
                            } else {
                                text += &format!("{}rw-r--r-- 1 me me {} Jan  2  2020 {name}\r\n", if *dir { 'd' } else { '-' }, bytes.len());
                            }
                        }
                        let bytes: Vec<u8> = if server.latin1 { text.chars().map(|c| c as u8).collect() } else { text.into_bytes() };
                        data.write_all(&bytes).await.unwrap();
                    }
                }
                drop(data);
                "226 Transfer complete".into()
            }
            "MLST" => match files.lock().unwrap().get(&abs(&cwd, arg)) {
                Some((dir, bytes, time)) => format!("250-Listing\r\n type={};size={};modify={}; {arg}\r\n250 End", if *dir { "dir" } else { "file" }, bytes.len(), stamp(*time)),
                None => "550 No such file or directory.".into(),
            },
            "MKD" => {
                files.lock().unwrap().insert(abs(&cwd, arg), (true, Vec::new(), 1_600_000_000));
                format!("257 \"{arg}\" created")
            }
            "DELE" | "RMD" => match files.lock().unwrap().remove(&abs(&cwd, arg)) {
                Some(_) => "250 Deleted".into(),
                None => "550 No such file.".into(),
            },
            "RNFR" => {
                rename_from = Some(abs(&cwd, arg));
                "350 Ready".into()
            }
            "RNTO" => {
                let to = abs(&cwd, arg);
                let mut files = files.lock().unwrap();
                if server.no_replace && files.contains_key(&to) {
                    "553 Cannot rename onto an existing file".into()
                } else {
                    let from = rename_from.take().unwrap();
                    let moved: Vec<String> = files.keys().filter(|k| **k == from || k.starts_with(&format!("{from}/"))).cloned().collect();
                    for k in moved {
                        let v = files.remove(&k).unwrap();
                        files.insert(format!("{to}{}", &k[from.len()..]), v);
                    }
                    "250 Renamed".into()
                }
            }
            "MFMT" if server.mlst => {
                let (time, path) = arg.split_once(' ').unwrap();
                match files.lock().unwrap().get_mut(&abs(&cwd, path)) {
                    Some(f) => {
                        f.2 = crate::listing::timeval(time).unwrap();
                        format!("213 Modify={time}; {path}")
                    }
                    None => "550 No such file".into(),
                }
            }
            "QUIT" => break,
            _ => "502 Command not implemented".into(),
        };
        let reply = format!("{reply}\r\n");
        let bytes: Vec<u8> = if server.latin1 { reply.chars().map(|c| c as u8).collect() } else { reply.into_bytes() };
        write.write_all(&bytes).await.unwrap();
    }
}

async fn start(mlst: bool, no_replace: bool) -> (Server, Config) {
    start_with(mlst, no_replace, false, false).await
}

async fn start_with(mlst: bool, no_replace: bool, latin1: bool, passive_blocked: bool) -> (Server, Config) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut files = BTreeMap::new();
    files.insert("/home".to_owned(), (true, Vec::new(), 1_600_000_000));
    files.insert("/home/a file.txt".to_owned(), (false, b"0123456789".to_vec(), 1_700_000_000));
    let server = Server { files: Arc::new(Mutex::new(files)), mlst, no_replace, logins: Default::default(), latin1, passive_blocked, drop_once: Default::default() };
    let accepting = server.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(serve(accepting.clone(), socket));
        }
    });
    let config = Config { host: "127.0.0.1".into(), port, username: "me".into(), encryption: Encryption::None, certificate: None, ssh: None };
    (server, config)
}

fn job() -> Job {
    Job::detached(1).0
}

fn staged(bytes: &[u8]) -> std::fs::File {
    let mut file = tempfile::tempfile().unwrap();
    std::io::Write::write_all(&mut file, bytes).unwrap();
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0)).unwrap();
    file
}

#[tokio::test]
async fn logins_need_the_password_and_tls_when_asked() {
    let (_, config) = start(true, false).await;
    assert!(matches!(Backend_.connect(&config, None).await, Err(ConnectError::Password(None))));
    assert!(matches!(Backend_.connect(&config, Some("wrong")).await, Err(ConnectError::Password(Some(why))) if why.contains("incorrect")));
    assert!(Backend_.connect(&config, Some("secret")).await.is_ok());
    let anonymous = Config { username: String::new(), ..config.clone() };
    assert!(Backend_.connect(&anonymous, None).await.is_ok());
    // A server without AUTH TLS: the user is asked first.
    let tls = Config { encryption: Encryption::Explicit, ..config };
    assert!(matches!(Backend_.connect(&tls, Some("secret")).await, Err(ConnectError::Unencrypted)));
}

async fn files_and_folders(mlst: bool) {
    let (server, config) = start(mlst, !mlst).await;
    let ftp = Backend_.connect(&config, Some("secret")).await.unwrap();
    all_work(&server, &ftp, mlst).await;
}

async fn all_work(server: &Server, ftp: &Ftp, mlst: bool) {
    let job = job();
    assert_eq!(ftp.home().await.unwrap(), "/home");
    let listed = ftp.list("/home", &job).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].name.as_str(), listed[0].size), ("a file.txt", Some(10)));
    // Reads continue the download at the next offset; a revision that
    // changed is refused.
    let (meta, none) = ftp.read("/home/a file.txt", 0, 0, None).await.unwrap();
    assert!(none.is_empty() && meta.size == 10);
    let (_, first) = ftp.read("/home/a file.txt", 0, 4, Some(&meta.revision)).await.unwrap();
    let (_, second) = ftp.read("/home/a file.txt", 4, 4, Some(&meta.revision)).await.unwrap();
    let (_, other) = ftp.read("/home/a file.txt", 2, 3, Some(&meta.revision)).await.unwrap();
    let (_, last) = ftp.read("/home/a file.txt", 8, 10, Some(&meta.revision)).await.unwrap();
    assert_eq!((first.as_slice(), second.as_slice(), other.as_slice(), last.as_slice()), (&b"0123"[..], &b"4567"[..], &b"234"[..], &b"89"[..]));
    assert_eq!(ftp.read("/home/a file.txt", 0, 1, Some("1:2")).await.unwrap_err().code, CHANGED);
    assert_eq!(ftp.read("/home/nothing", 0, 1, None).await.unwrap_err().code, code::NOT_FOUND);
    // Writes: created only where there is nothing, replaced at its revision.
    ftp.write("/home/new.bin", staged(b"fresh"), 5, &Expect::Absent, Some(1_650_000_000), &job).await.unwrap();
    assert_eq!(server.files.lock().unwrap()["/home/new.bin"].1, b"fresh");
    assert!(!server.files.lock().unwrap().keys().any(|k| k.contains("xcmd-part")));
    assert_eq!(ftp.write("/home/new.bin", staged(b"x"), 1, &Expect::Absent, None, &job).await.unwrap_err().code, code::EXISTS);
    let (meta, _) = ftp.read("/home/new.bin", 0, 0, None).await.unwrap();
    ftp.write("/home/new.bin", staged(b"newer"), 5, &Expect::Revision(meta.revision.clone()), None, &job).await.unwrap();
    assert_eq!(server.files.lock().unwrap()["/home/new.bin"].1, b"newer");
    if mlst {
        // MFMT kept the time; the replaced file has another revision.
        assert_eq!(ftp.write("/home/new.bin", staged(b"z"), 1, &Expect::Revision(meta.revision), None, &job).await.unwrap_err().code, CHANGED);
        assert_eq!(ftp.stat("/home/a file.txt").await.unwrap().unwrap().mtime, Some(1_700_000_000));
        assert!(ftp.set_mtime("/home/new.bin", 1_234_567_890).await.unwrap());
        assert_eq!(server.files.lock().unwrap()["/home/new.bin"].2, 1_234_567_890);
    } else {
        assert!(!ftp.set_mtime("/home/new.bin", 1_234_567_890).await.unwrap());
    }
    // Folders, renames, removal.
    ftp.mkdir("/home/sub").await.unwrap();
    assert!(ftp.stat("/home/sub").await.unwrap().unwrap().directory);
    assert!(ftp.stat("/home/missing").await.unwrap().is_none());
    ftp.rename("/home/new.bin", "/home/sub/moved.bin").await.unwrap();
    assert!(ftp.stat("/home/sub/moved.bin").await.unwrap().is_some());
    ftp.remove_file("/home/sub/moved.bin").await.unwrap();
    ftp.remove_dir("/home/sub").await.unwrap();
    assert_eq!(ftp.list("/home", &job).await.unwrap().len(), 1);
    assert_eq!(ftp.list("/nowhere", &job).await.unwrap_err().code, code::NOT_FOUND);
    // One login served it all (the pool reuses connections).
    assert!(*server.logins.lock().unwrap() <= 3, "{} logins", server.logins.lock().unwrap());
}

#[tokio::test]
async fn files_and_folders_with_mlsd() {
    files_and_folders(true).await;
}

#[tokio::test]
async fn files_and_folders_with_list_only() {
    files_and_folders(false).await;
}

#[tokio::test]
async fn latin1_names_go_back_as_they_came() {
    let (server, config) = start_with(true, false, true, false).await;
    server.files.lock().unwrap().insert("/home/Ume\u{e5}.txt".into(), (false, b"sv".to_vec(), 1_700_000_000));
    server.files.lock().unwrap().insert("/home/caf\u{e9}".into(), (true, Vec::new(), 1_700_000_000));
    let ftp = Backend_.connect(&config, Some("secret")).await.unwrap();
    let names: Vec<String> = ftp.list("/home", &job()).await.unwrap().into_iter().map(|e| e.name).collect();
    assert!(names.contains(&"Ume\u{e5}.txt".to_owned()) && names.contains(&"caf\u{e9}".to_owned()), "{names:?}");
    // Back in Latin-1: the server finds them.
    assert_eq!(ftp.read("/home/Ume\u{e5}.txt", 0, 10, None).await.unwrap().1, b"sv");
    assert!(ftp.list("/home/caf\u{e9}", &job()).await.unwrap().is_empty());
}

#[tokio::test]
async fn active_mode_where_passive_ports_are_blocked() {
    let (_, config) = start_with(true, false, false, true).await;
    let ftp = Backend_.connect(&config, Some("secret")).await.unwrap();
    assert_eq!(ftp.list("/home", &job()).await.unwrap().len(), 1);
    assert_eq!(ftp.read("/home/a file.txt", 0, 10, None).await.unwrap().1, b"0123456789");
}

#[tokio::test]
async fn a_download_that_breaks_off_resumes_where_it_stopped() {
    let (server, config) = start(true, false).await;
    let ftp = Backend_.connect(&config, Some("secret")).await.unwrap();
    server.drop_once.store(true, std::sync::atomic::Ordering::SeqCst);
    let (meta, bytes) = ftp.read("/home/a file.txt", 0, 10, None).await.unwrap();
    assert_eq!((meta.size, bytes.as_slice()), (10, &b"0123456789"[..]));
}

/// Runs `request`, with `answers` to its forms.
async fn run(plugin: &Arc<Remote<Backend_>>, request: Request, answers: &[(&str, &[(&str, &str)])]) -> xcmd_plugin_kit::Result<u64> {
    let (job, handle) = Job::detached(request.id());
    for (n, (choice, values)) in answers.iter().enumerate() {
        handle.answer(n as u64 + 1, choice, values);
    }
    handle.leave();
    plugin.clone().handle(request, job).await.map(|_| answers.len() as u64)
}

fn list(path: &str) -> Request {
    Request::List { id: 5, path: path.into(), base: None }
}

/// In a process of its own, with its own settings and saved passwords.
#[test]
fn a_server_behind_an_ssh_server() {
    const CHILD: &str = "XCMD_TEST_TUNNEL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let data = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::a_server_behind_an_ssh_server", "--nocapture"])
            .env(CHILD, "1")
            .env("XCMD_CONFIG_DIR", data.path())
            .env("XCMD_SECRETS", "file")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let (server, direct) = start(true, false).await;
        let mut bastion = TestServer::start(&[("ftp.internal", 21, direct.port), ("ftp.internal", 0, 0)]).await;
        // On the way to it, a line that can be cut.
        let cut = Arc::new(tokio::sync::Notify::new());
        let (relay, to, cutting) = (TcpListener::bind("127.0.0.1:0").await.unwrap(), bastion.port, cut.clone());
        bastion.port = relay.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut near, _)) = relay.accept().await {
                let cut = cutting.clone();
                tokio::spawn(async move {
                    let mut far = TcpStream::connect(("127.0.0.1", to)).await.unwrap();
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut near, &mut far) => {}
                        () = cut.notified() => {}
                    }
                });
            }
        });
        let file = std::path::PathBuf::from(std::env::var_os("XCMD_CONFIG_DIR").unwrap()).join("settings.toml");
        std::fs::write(&file, bastion.settings()).unwrap();
        let settings = || std::fs::read_to_string(&file).unwrap();
        let port = bastion.port.to_string();

        // Entered in the form, and saved.
        let (mut job, handle) = Job::detached(1);
        let entered = [("name", "files"), ("host", "ftp.internal"), ("username", "me"), ("ssh_host", "127.0.0.1"), ("ssh_port", &port), ("ssh_username", "tester")];
        handle.answer(1, "save", &[&entered[..5], &[("ssh_username", "")]].concat());
        handle.answer(2, "save", &entered);
        handle.leave();
        let (name, config) = Backend_.ask_new(None, &mut job).await.unwrap();
        assert_eq!((name.as_str(), config.ssh.as_deref(), job.asked()), ("files", Some(bastion.name().as_str()), 2));
        assert_eq!(Backend_.secret(&config).unwrap().account, format!("me@ftp.internal:21 via {}", bastion.name()));
        crate::backend::STORE.insert(&name, &config).unwrap();

        // Data connections go through it too, and large ones both ways.
        let config = Config { encryption: Encryption::None, ..config };
        let client = tunnel(&bastion.name(), &mut job).await.unwrap();
        let ftp = Backend_.connect_through(&config, Some("secret"), &client).await.unwrap();
        all_work(&server, &ftp, true).await;
        let large: Vec<u8> = (0..3_000_000u32).map(|n| (n % 251) as u8).collect();
        ftp.write("/home/large", staged(&large), large.len() as u64, &Expect::Absent, None, &job).await.unwrap();
        assert!(server.files.lock().unwrap()["/home/large"].1 == large);
        let (meta, _) = ftp.read("/home/large", 0, 0, None).await.unwrap();
        assert!(ftp.read("/home/large", 0, meta.size, Some(&meta.revision)).await.unwrap().1 == large);
        // Where its passive ports aren't reachable, there is no other way.
        let blocked = Config { host: "lost.internal".into(), ..config.clone() };
        assert!(matches!(Backend_.connect_through(&blocked, Some("secret"), &client).await, Err(ConnectError::Failed(e)) if e.message.contains("can't connect to lost.internal:21")));
        drop((ftp, client));

        // As the program opens it; again after the SSH server was lost.
        let plugin = Arc::new(Remote::new(Backend_));
        let password: &[(&str, &str)] = &[("password", "secret")];
        run(&plugin, list("/files/home"), &[("plain", &[]), ("connect", password)]).await.unwrap();
        let logins = bastion.logins.load(std::sync::atomic::Ordering::Relaxed);
        run(&plugin, list("/files/home"), &[]).await.unwrap();
        assert_eq!(bastion.logins.load(std::sync::atomic::Ordering::Relaxed), logins);
        cut.notify_waiters();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        run(&plugin, list("/files/home"), &[("connect", password)]).await.unwrap();
        assert_eq!(bastion.logins.load(std::sync::atomic::Ordering::Relaxed), logins + 1);

        // Another tunnel: another server, so its certificate is checked anew.
        let trusted = Config { certificate: Some("AA".into()), ..config };
        let change = |text: &str| vec![("ssh".to_owned(), PropChange::Set(PropValue::Text(text.into())))];
        let moved = Backend_.edit(&trusted, &change("bob@other.example.com")).unwrap();
        assert_eq!((moved.ssh.as_deref(), moved.certificate), (Some("bob@other.example.com"), None));
        assert_eq!(Backend_.edit(&trusted, &change("")).unwrap().ssh, None);
        assert!(Backend_.edit(&trusted, &change("other.example.com")).is_err());

        // The SSH server is forgotten with the last connection to it.
        assert!(settings().contains("[ssh."));
        run(&plugin, Request::Delete { id: 6, path: String::new(), names: vec!["files".into()], trash: false }, &[]).await.unwrap();
        assert!(!settings().contains("[ssh."), "{}", settings());
    });
}
