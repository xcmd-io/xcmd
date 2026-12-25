//! The driver against a server in memory.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use xcmd_protocol::{Request, Response};

use super::*;
use crate::{capture, capture_lock, Job};

/// Files and folders by path (`/a/b`): folder, bytes, time, revision.
#[derive(Default)]
struct Disk {
    items: BTreeMap<String, (bool, Vec<u8>, i64, u64)>,
    next: u64,
    copies: u64,
}

static DISK: Mutex<Option<Disk>> = Mutex::new(None);

fn disk<T>(f: impl FnOnce(&mut Disk) -> T) -> T {
    f(DISK.lock().unwrap().get_or_insert_with(Disk::default))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Config {
    host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pin: Option<String>,
}

struct Memory;

#[derive(Default)]
struct Mem {
    copies: bool,
    /// `/home/linked` is on another server: whether it may go there, and
    /// whether it was asked to.
    onward: Mutex<(bool, bool)>,
}

fn missing() -> Failure {
    Failure::new(code::NOT_FOUND, "No such item")
}

impl Session for Mem {
    async fn home(&self) -> Result<String> {
        Ok("/home".into())
    }
    async fn list(&self, path: &str, _: &Job) -> Result<Vec<RemoteEntry>> {
        if path == "/home/linked" {
            let mut onward = self.onward.lock().unwrap();
            if !onward.0 {
                onward.1 = true;
                return Err(Failure::new("dfs", "On another server"));
            }
            return Ok(Vec::new());
        }
        disk(|d| {
            if path != "/" && !d.items.get(path).is_some_and(|i| i.0) {
                return Err(missing());
            }
            let prefix = format!("{}/", path.trim_end_matches('/'));
            Ok(d.items
                .iter()
                .filter_map(|(p, (dir, bytes, mtime, _))| {
                    let name = p.strip_prefix(&prefix)?;
                    (!name.contains('/')).then(|| RemoteEntry { name: name.into(), directory: *dir, size: Some(bytes.len() as u64), mtime: Some(*mtime), link: false })
                })
                .collect())
        })
    }
    async fn stat(&self, path: &str) -> Result<Option<RemoteEntry>> {
        if path == "/" {
            return Ok(Some(RemoteEntry { name: String::new(), directory: true, ..Default::default() }));
        }
        Ok(disk(|d| {
            d.items.get(path).map(|(dir, bytes, mtime, _)| RemoteEntry { name: path.rsplit('/').next().unwrap().into(), directory: *dir, size: Some(bytes.len() as u64), mtime: Some(*mtime), link: false })
        }))
    }
    async fn read(&self, path: &str, offset: u64, length: u64, expected: Option<&str>) -> Result<(Meta, Vec<u8>)> {
        disk(|d| {
            let (_, bytes, _, revision) = d.items.get(path).filter(|i| !i.0).ok_or_else(missing)?;
            let meta = Meta { size: bytes.len() as u64, revision: revision.to_string() };
            if expected.is_some_and(|e| e != meta.revision) {
                return Err(Failure::new(CHANGED, "changed"));
            }
            let start = (offset as usize).min(bytes.len());
            let end = (start + length as usize).min(bytes.len());
            Ok((meta, bytes[start..end].to_vec()))
        })
    }
    async fn write(&self, path: &str, file: std::fs::File, size: u64, expect: &Expect, mtime: Option<i64>, job: &Job) -> Result<()> {
        job.uploaded(size);
        let bytes = read_all(file)?;
        assert_eq!(bytes.len() as u64, size);
        disk(|d| {
            match (expect, d.items.get(path)) {
                (Expect::Absent, Some(_)) => return Err(Failure::new(code::EXISTS, "exists")),
                (Expect::Revision(r), Some(item)) if item.3.to_string() != *r => return Err(Failure::new(CHANGED, "changed")),
                (Expect::Revision(_), None) => return Err(Failure::new(CHANGED, "gone")),
                _ => {}
            }
            d.next += 1;
            let revision = d.next;
            d.items.insert(path.into(), (false, bytes, mtime.unwrap_or(0), revision));
            Ok(())
        })
    }
    async fn mkdir(&self, path: &str) -> Result<()> {
        disk(|d| d.items.insert(path.into(), (true, Vec::new(), 0, 0)));
        Ok(())
    }
    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        disk(|d| {
            let moved: Vec<String> = d.items.keys().filter(|p| *p == from || p.starts_with(&format!("{from}/"))).cloned().collect();
            for p in moved {
                let item = d.items.remove(&p).unwrap();
                d.items.insert(format!("{to}{}", &p[from.len()..]), item);
            }
        });
        Ok(())
    }
    async fn remove_file(&self, path: &str) -> Result<()> {
        disk(|d| d.items.remove(path)).map(|_| ()).ok_or_else(missing)
    }
    async fn remove_dir(&self, path: &str) -> Result<()> {
        disk(|d| {
            assert!(!d.items.keys().any(|p| p.starts_with(&format!("{path}/"))), "{path} isn't empty");
            d.items.remove(path)
        })
        .map(|_| ())
        .ok_or_else(missing)
    }
    async fn copy(&self, from: &str, to: &str) -> Result<bool> {
        if !self.copies {
            return Ok(false);
        }
        disk(|d| {
            d.copies += 1;
            let copied: Vec<(String, _)> = d.items.iter().filter(|(p, _)| *p == from || p.starts_with(&format!("{from}/"))).map(|(p, i)| (format!("{to}{}", &p[from.len()..]), i.clone())).collect();
            d.items.extend(copied);
        });
        Ok(true)
    }
    async fn set_mtime(&self, path: &str, mtime: i64) -> Result<bool> {
        disk(|d| d.items.get_mut(path).map(|i| i.2 = mtime));
        Ok(true)
    }
    fn refused_server(&self) -> Option<String> {
        std::mem::take(&mut self.onward.lock().unwrap().1).then(|| "files2".into())
    }
    fn allow_server(&self, server: &str) {
        assert_eq!(server, "files2");
        self.onward.lock().unwrap().0 = true;
    }
}

impl Mem {
    fn allowed(self, config: &Config) -> Mem {
        self.onward.lock().unwrap().0 = config.pin.as_deref() == Some("files2");
        self
    }
}

impl Backend for Memory {
    type Config = Config;
    type Session = Mem;
    const STORE: Store = Store { id: "memtest", label: "Memory" };

    fn program(&self) -> &'static str {
        "test"
    }
    fn info(&self) -> PluginInfo {
        info("Memory", "memtest", vec![ColumnDef::new("host", "Host", ColumnType::Text)], vec![PropDecl::new("host", "Host", PropType::Text, CONNECTION).edit().only(Kind::Dir)], true)
    }
    async fn ask_new(&self, name: Option<&str>, job: &mut Job) -> Result<(String, Config)> {
        let answer = job.form("New", String::new(), vec![crate::field("name", "Name", ""), crate::field("host", "Host", "")], vec![Choice::new("save", "Save")]).await?;
        let name = name.map_or_else(|| answer.values["name"].clone(), str::to_owned);
        Ok((name, Config { host: answer.values["host"].clone(), pin: None }))
    }
    fn root_values(&self, config: &Config) -> Vec<Value> {
        vec![Value::Text(config.host.clone())]
    }
    fn props(&self, config: &Config) -> Vec<(String, PropValue)> {
        vec![("host".into(), PropValue::Text(config.host.clone()))]
    }
    fn edit(&self, config: &Config, set: &[(String, PropChange)]) -> Result<Config> {
        let mut new = config.clone();
        for (key, change) in set {
            match key.as_str() {
                "host" => new.host = text(key, change)?,
                _ => return Err(Failure::new(code::INVALID_VALUE, "no")),
            }
        }
        Ok(new)
    }
    fn secret(&self, config: &Config) -> Option<Secret> {
        matches!(config.host.as_str(), "locked" | "oauth").then(|| Secret::new("xcmd.memtest", format!("me@{}", config.host)))
    }
    async fn prepare(&self, config: &mut Config, job: &mut Job) -> Result<()> {
        if config.host == "setup" {
            let answer = job.form("Complete settings", String::new(), Vec::new(), vec![Choice::new("continue", "Continue")]).await?;
            if answer.choice != "continue" {
                return Err(Failure::cancelled());
            }
            config.host = "plain".into();
        }
        Ok(())
    }
    async fn connect(&self, config: &Config, password: Option<&str>) -> std::result::Result<Mem, ConnectError> {
        match (config.host.as_str(), password, config.pin.as_deref()) {
            ("locked", Some("open sesame"), _) | ("oauth", Some("refresh-token"), _) | ("plain", ..) | ("selfsigned", _, Some("AA:BB")) => Ok(Mem::default().allowed(config)),
            ("oauth", ..) => Err(ConnectError::Password(None)),
            ("locked", ..) => Err(ConnectError::Password(None)),
            ("selfsigned", ..) => Err(ConnectError::Certificate(crate::Refused { fingerprint: "AA:BB".into(), reason: "self-signed".into() })),
            ("copies", ..) => Ok(Mem { copies: true, ..Default::default() }),
            _ => Err(ConnectError::Failed(Failure::new("io", "No route to host"))),
        }
    }
    async fn sign_in(&self, config: &Config, _: &mut Job) -> Result<Option<String>> {
        Ok((config.host == "oauth").then(|| "refresh-token".to_owned()))
    }

    fn allow_server(&self, config: &Config, server: &str) -> Config {
        self.trust(config, server)
    }

    fn trust(&self, config: &Config, fingerprint: &str) -> Config {
        Config { pin: Some(fingerprint.into()), ..config.clone() }
    }
}

/// A settings folder with connections `files` (host `plain`) and `dav`
/// (host `copies`), and an empty disk but for `/home`.
fn setup() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var(xcmd_core::config::CONFIG_DIR_VAR, dir.path());
    // Passwords in the settings folder, not this computer's keyring.
    std::env::set_var(xcmd_core::secrets::SECRETS_VAR, "file");
    let file = xcmd_core::config::config_file().unwrap();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, "[plugin.memtest.connections.files]\nhost = \"plain\"\n\n[plugin.memtest.connections.dav]\nhost = \"copies\"\n").unwrap();
    *DISK.lock().unwrap() = Some(Disk::default());
    disk(|d| d.items.insert("/home".into(), (true, Vec::new(), 0, 0)));
    dir
}

/// Runs `request` (answering forms with `answers`, in order); the responses.
fn ask(plugin: &Arc<Remote<Memory>>, request: Request, answers: &[(&str, &[(&str, &str)])]) -> Vec<Response> {
    let sink = capture();
    let request = match plugin.immediate(request) {
        Some(request) => request,
        None => return std::mem::take(&mut *sink.lock().unwrap()),
    };
    let (job, handle) = Job::detached(request.id());
    for (q, (choice, values)) in answers.iter().enumerate() {
        handle.answer(q as u64 + 1, choice, values);
    }
    // Forms beyond the answers are cancelled.
    for q in answers.len()..answers.len() + 4 {
        handle.answer(q as u64 + 1, "cancel", &[]);
    }
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    if let Err(e) = runtime.block_on(plugin.clone().handle(request.clone(), job)) {
        send(e.response(request.id()));
    }
    let responses = std::mem::take(&mut *sink.lock().unwrap());
    responses
}

fn names(responses: &[Response]) -> Vec<String> {
    responses.iter().filter_map(|r| if let Response::Items { items, .. } = r { Some(items.iter().map(|i| i.name.clone())) } else { None }).flatten().collect()
}

fn error(responses: &[Response]) -> Option<String> {
    responses.iter().find_map(|r| if let Response::Error { code, .. } = r { Some(code.clone().unwrap_or_default()) } else { None })
}

fn put(plugin: &Arc<Remote<Memory>>, id: u64, path: &str, bytes: &[u8], revision: Option<&str>) -> Vec<Response> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    let mut all = ask(plugin, Request::WriteBegin { id, path: path.into(), size: bytes.len() as u64, revision: revision.map(str::to_owned), mtime: Some(1_700_000_000) }, &[]);
    if !bytes.is_empty() {
        all.extend(ask(plugin, Request::WriteChunk { id, offset: 0, data: b64 }, &[]));
    }
    all.extend(ask(plugin, Request::WriteCommit { id, progress: false }, &[]));
    all
}

fn read(plugin: &Arc<Remote<Memory>>, path: &str, revision: Option<&str>) -> (u64, String, Vec<u8>) {
    let responses = ask(plugin, Request::Read { id: 9, path: path.into(), offset: 0, length: if revision.is_some() { 1024 } else { 0 }, revision: revision.map(str::to_owned) }, &[]);
    responses
        .iter()
        .find_map(|r| if let Response::Data { size, revision, data, .. } = r { Some((*size, revision.clone(), base64::engine::general_purpose::STANDARD.decode(data).unwrap())) } else { None })
        .unwrap_or_else(|| panic!("{responses:?}"))
}

#[test]
fn the_top_level_lists_connections_and_opens_at_home() {
    let _lock = capture_lock();
    let _dir = setup();
    let plugin = Arc::new(Remote::new(Memory));
    let top = ask(&plugin, Request::List { id: 1, path: String::new(), base: None }, &[]);
    assert_eq!(names(&top), ["dav", "files"]);
    let home = ask(&plugin, Request::List { id: 2, path: "/files".into(), base: None }, &[]);
    assert!(matches!(&home[0], Response::Location { path, parent: Some(p), .. } if path == "/files/home" && p == "/files"), "{home:?}");
    let roots = ask(&plugin, Request::Roots { id: 3 }, &[]);
    assert!(matches!(&roots[0], Response::Roots { items, actions, .. } if items.len() == 2 && actions[0].id == NEW_CONNECTION));
}

#[test]
fn completing_connection_settings_is_saved_and_cancellation_does_not_save() {
    let _lock = capture_lock();
    let _dir = setup();
    Memory::STORE.insert("setup", &Config { host: "setup".into(), pin: None }).unwrap();
    let plugin = Arc::new(Remote::new(Memory));
    let request = || Request::List { id: 8, path: "/setup".into(), base: None };
    let cancelled = ask(&plugin, request(), &[("cancel", &[])]);
    assert_eq!(error(&cancelled).as_deref(), Some(code::CANCELLED));
    assert_eq!(Memory::STORE.load::<Config>().unwrap()["setup"].host, "setup");
    let opened = ask(&plugin, request(), &[("continue", &[])]);
    assert_eq!(error(&opened), None);
    assert_eq!(Memory::STORE.load::<Config>().unwrap()["setup"].host, "plain");
    let reopened = ask(&Arc::new(Remote::new(Memory)), request(), &[]);
    assert_eq!(error(&reopened), None);
    assert!(!reopened.iter().any(|r| matches!(r, Response::Form { .. })));
}

#[test]
fn files_are_written_read_and_replaced_only_at_their_revision() {
    let _lock = capture_lock();
    let _dir = setup();
    let plugin = Arc::new(Remote::new(Memory));
    assert_eq!(error(&put(&plugin, 10, "/files/home/a.txt", b"one", None)), None);
    let (size, revision, _) = read(&plugin, "/files/home/a.txt", None);
    assert_eq!(size, 3);
    assert_eq!(read(&plugin, "/files/home/a.txt", Some(&revision)).2, b"one");
    // A create where there is a file, and a replace of an older revision.
    assert_eq!(error(&put(&plugin, 11, "/files/home/a.txt", b"x", None)).as_deref(), Some(code::EXISTS));
    assert_eq!(error(&put(&plugin, 12, "/files/home/a.txt", b"two", Some(&revision))), None);
    assert_eq!(error(&put(&plugin, 13, "/files/home/a.txt", b"three", Some(&revision))).as_deref(), Some(CHANGED));
    let (_, now, bytes) = read(&plugin, "/files/home/a.txt", Some(&read(&plugin, "/files/home/a.txt", None).1));
    assert_eq!(bytes, b"two");
    assert_ne!(now, revision);
    let stale = ask(&plugin, Request::Read { id: 9, path: "/files/home/a.txt".into(), offset: 0, length: 3, revision: Some(revision) }, &[]);
    assert_eq!(error(&stale).as_deref(), Some(CHANGED));
    // How far the upload is, only if xcmd asks.
    for progress in [false, true] {
        let revision = read(&plugin, "/files/home/a.txt", None).1;
        ask(&plugin, Request::WriteBegin { id: 17, path: "/files/home/a.txt".into(), size: 3, revision: Some(revision), mtime: None }, &[]);
        ask(&plugin, Request::WriteChunk { id: 17, offset: 0, data: "dHdv".into() }, &[]);
        let told = ask(&plugin, Request::WriteCommit { id: 17, progress }, &[]);
        assert_eq!(told.iter().any(|r| matches!(r, Response::Progress { bytes: 3, total_bytes: Some(3), .. })), progress, "{told:?}");
        assert!(matches!(told.last(), Some(Response::Done { .. })));
    }
    let now = read(&plugin, "/files/home/a.txt", None).1;
    // Removed (the end of a move elsewhere) only at its revision.
    let remove = |revision: &str| Request::RemoveIfRevision { id: 16, path: "/files/home/a.txt".into(), revision: revision.into() };
    assert_eq!(error(&ask(&plugin, remove("old"), &[])).as_deref(), Some(CHANGED));
    assert!(disk(|d| d.items.contains_key("/home/a.txt")));
    assert_eq!(error(&ask(&plugin, remove(&now), &[])), None);
    assert!(disk(|d| !d.items.contains_key("/home/a.txt")));
    // Empty files, and a staged write that is aborted or out of order.
    assert_eq!(error(&put(&plugin, 14, "/files/home/empty", b"", None)), None);
    ask(&plugin, Request::WriteBegin { id: 15, path: "/files/home/b".into(), size: 4, revision: None, mtime: None }, &[]);
    let wrong = ask(&plugin, Request::WriteChunk { id: 15, offset: 2, data: "YWI=".into() }, &[]);
    assert_eq!(error(&wrong).as_deref(), Some(code::INVALID_PATH));
    assert_eq!(error(&ask(&plugin, Request::WriteCommit { id: 15, progress: false }, &[])).as_deref(), Some(code::NOT_FOUND));
}

#[test]
fn folders_are_made_renamed_copied_moved_sized_and_deleted() {
    let _lock = capture_lock();
    let _dir = setup();
    let plugin = Arc::new(Remote::new(Memory));
    let made = ask(&plugin, Request::Mkdir { id: 1, path: "/files/home".into(), name: "a/b".into() }, &[]);
    assert!(matches!(made.last(), Some(Response::Done { name: Some(n), .. }) if n == "a"), "{made:?}");
    assert_eq!(error(&ask(&plugin, Request::Mkdir { id: 2, path: "/files/home".into(), name: "a/b".into() }, &[])).as_deref(), Some(code::EXISTS));
    put(&plugin, 3, "/files/home/a/b/f.txt", b"12345", None);
    put(&plugin, 4, "/files/home/a/g.txt", b"67", None);
    // Copied through this computer (no server copy), with its time.
    let copied = ask(&plugin, Request::Copy { id: 5, path: "/files/home".into(), names: vec!["a".into()], dst: "/files/home".into(), rename_to: Some("c".into()), move_items: false }, &[]);
    assert_eq!(error(&copied), None, "{copied:?}");
    assert_eq!(disk(|d| d.items["/files/home/c/b/f.txt".strip_prefix("/files").unwrap()].1.clone()), b"12345");
    assert_eq!(disk(|d| d.items["/home/c/g.txt"].2), 1_700_000_000);
    // Into itself.
    let into = ask(&plugin, Request::Copy { id: 6, path: "/files/home".into(), names: vec!["a".into()], dst: "/files/home/a/b".into(), rename_to: None, move_items: false }, &[]);
    assert_eq!(error(&into).as_deref(), Some(code::INVALID_PATH));
    let renamed = ask(&plugin, Request::Rename { id: 8, path: "/files/home".into(), name: "c".into(), to: "d".into() }, &[]);
    assert_eq!(error(&renamed), None);
    assert_eq!(error(&ask(&plugin, Request::Rename { id: 9, path: "/files/home".into(), name: "d".into(), to: "a".into() }, &[])).as_deref(), Some(code::EXISTS));
    let sized = ask(&plugin, Request::Size { id: 10, path: "/files/home".into(), names: vec!["d".into()], subfolders: None }, &[]);
    assert!(sized.iter().any(|r| matches!(r, Response::Size { bytes: 7, files: 2, folders: 1, complete: true, .. })), "{sized:?}");
    let deleted = ask(&plugin, Request::Delete { id: 11, path: "/files/home".into(), names: vec!["d".into(), "gone".into()], trash: false }, &[]);
    assert_eq!(error(&deleted), None);
    assert!(disk(|d| !d.items.keys().any(|p| p.starts_with("/home/d"))));
    let listed = ask(&plugin, Request::List { id: 12, path: "/files/home".into(), base: None }, &[]);
    assert_eq!(names(&listed), ["a"]);
}

/// Runs `request`, answering its question with `choice` for the rest.
fn choosing(plugin: &Arc<Remote<Memory>>, request: Request, choice: &str) -> Vec<Response> {
    let sink = capture();
    let (job, handle) = Job::detached(request.id());
    handle.choose(1, choice, true);
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(plugin.clone().handle(request, job)).unwrap();
    let responses = std::mem::take(&mut *sink.lock().unwrap());
    responses
}

#[test]
fn copies_and_moves_merge_folders_and_ask_about_files() {
    let _lock = capture_lock();
    let _dir = setup();
    let plugin = Arc::new(Remote::new(Memory));
    // The same connection (a move renames), and two (it copies, then removes).
    for other in ["files", "dav"] {
        for (moving, choice) in [(false, "skip"), (false, "overwrite"), (true, "skip"), (true, "overwrite")] {
            for folder in ["in/docs/sub", "out/docs"] {
                ask(&plugin, Request::Mkdir { id: 1, path: "/files/home".into(), name: folder.into() }, &[]);
            }
            for (path, text) in [("in/docs/a", "new a"), ("in/docs/sub/c", "c"), ("out/docs/a", "old"), ("out/docs/mine", "mine")] {
                assert_eq!(error(&put(&plugin, 2, &format!("/files/home/{path}"), text.as_bytes(), None)), None);
            }
            let copy = Request::Copy { id: 3, path: "/files/home/in".into(), names: vec!["docs".into()], dst: format!("/{other}/home/out"), rename_to: None, move_items: moving };
            let sent = choosing(&plugin, copy, choice);
            let asked: Vec<_> = sent.iter().filter_map(|r| if let Response::Ask { name, src, dst, .. } = r { Some((name.as_str(), src.unwrap().size, dst.unwrap().size)) } else { None }).collect();
            assert_eq!(asked, [("a", Some(5), Some(3))], "{sent:?}");
            let replaced = choice == "overwrite";
            assert_eq!(sent.iter().any(|r| matches!(r, Response::Item { .. })), replaced, "done only if nothing was left out");
            assert!(matches!(sent.last(), Some(Response::Done { .. })));
            let mut state: Vec<String> = disk(|d| {
                let inside = d.items.iter().filter(|(path, _)| path.starts_with("/home/in/") || path.starts_with("/home/out/"));
                inside.map(|(path, item)| if item.0 { format!("{path}/") } else { format!("{path}={}", String::from_utf8_lossy(&item.1)) }).collect()
            });
            state.sort();
            let a = if replaced { "/home/out/docs/a=new a" } else { "/home/out/docs/a=old" };
            let kept: &[&str] = match (moving, replaced) {
                (false, _) => &["/home/in/docs/", "/home/in/docs/a=new a", "/home/in/docs/sub/", "/home/in/docs/sub/c=c"],
                (true, false) => &["/home/in/docs/", "/home/in/docs/a=new a"],
                (true, true) => &[],
            };
            let mut expected = [kept, &["/home/out/docs/", a, "/home/out/docs/mine=mine", "/home/out/docs/sub/", "/home/out/docs/sub/c=c"]].concat();
            expected.sort();
            assert_eq!(state, expected, "to {other}, moving: {moving}, {choice}");
            ask(&plugin, Request::Delete { id: 4, path: "/files/home".into(), names: vec!["in".into(), "out".into()], trash: false }, &[]);
        }
    }
}

#[test]
fn copies_between_connections_and_on_the_server() {
    let _lock = capture_lock();
    let _dir = setup();
    let plugin = Arc::new(Remote::new(Memory));
    put(&plugin, 1, "/files/home/f", b"data", None);
    // `dav` copies on the server (the same disk here).
    let server = ask(&plugin, Request::Copy { id: 2, path: "/dav/home".into(), names: vec!["f".into()], dst: "/dav/home".into(), rename_to: Some("g".into()), move_items: false }, &[]);
    assert_eq!(error(&server), None);
    assert_eq!(disk(|d| d.copies), 1);
    // A move to another connection: copied, then removed.
    ask(&plugin, Request::Mkdir { id: 3, path: "/files/home".into(), name: "sub".into() }, &[]);
    let moved = ask(&plugin, Request::Copy { id: 4, path: "/files/home".into(), names: vec!["g".into()], dst: "/dav/home/sub".into(), rename_to: None, move_items: true }, &[]);
    assert_eq!(error(&moved), None, "{moved:?}");
    assert!(disk(|d| d.items.contains_key("/home/sub/g") && !d.items.contains_key("/home/g")));
}

#[test]
fn passwords_are_asked_for_and_certificates_trusted() {
    let _lock = capture_lock();
    let _dir = setup();
    let plugin = Arc::new(Remote::new(Memory));
    let created = ask(&plugin, Request::RootAction { id: 1, action: NEW_CONNECTION.into() }, &[("save", &[("name", "vault"), ("host", "locked")])]);
    assert!(matches!(created.last(), Some(Response::Done { path: Some(p), .. }) if p == "/vault"), "{created:?}");
    // A wrong password, then the right one (not saved).
    let listed = ask(&plugin, Request::List { id: 2, path: "/vault".into(), base: None }, &[("connect", &[("password", "nope")]), ("connect", &[("password", "open sesame")])]);
    assert_eq!(error(&listed), None, "{listed:?}");
    let forms = listed.iter().filter(|r| matches!(r, Response::Form { .. })).count();
    assert_eq!(forms, 2);
    // Cancelled: no connection.
    plugin.sessions.lock().unwrap().clear();
    let cancelled = ask(&plugin, Request::List { id: 3, path: "/vault".into(), base: None }, &[]);
    assert!(cancelled.iter().any(|r| matches!(r, Response::Form { .. })));
    // A certificate: trusted once, pinned in the settings.
    ask(&plugin, Request::Mkdir { id: 4, path: String::new(), name: "tls".into() }, &[("save", &[("name", ""), ("host", "selfsigned")])]);
    let trusted = ask(&plugin, Request::List { id: 5, path: "/tls".into(), base: None }, &[("trust", &[])]);
    assert_eq!(error(&trusted), None, "{trusted:?}");
    assert_eq!(Memory::STORE.load::<Config>().unwrap()["tls"].pin.as_deref(), Some("AA:BB"));
    // Unreachable: the error.
    ask(&plugin, Request::SetProps { id: 6, path: String::new(), names: vec!["tls".into()], set: vec![("host".into(), PropChange::Set(PropValue::Text("nowhere".into())))], recurse: false }, &[]);
    assert_eq!(error(&ask(&plugin, Request::List { id: 7, path: "/tls".into(), base: None }, &[])).as_deref(), Some("io"));
}

#[test]
fn connections_are_renamed_reordered_and_removed() {
    let _lock = capture_lock();
    let _dir = setup();
    let plugin = Arc::new(Remote::new(Memory));
    ask(&plugin, Request::Rename { id: 1, path: String::new(), name: "files".into(), to: "ftp".into() }, &[]);
    ask(&plugin, Request::Reorder { id: 2, path: String::new(), names: vec!["ftp".into(), "dav".into()] }, &[]);
    assert_eq!(names(&ask(&plugin, Request::List { id: 3, path: String::new(), base: None }, &[])), ["ftp", "dav"]);
    let props = ask(&plugin, Request::Props { id: 4, path: String::new(), names: vec!["ftp".into()] }, &[]);
    assert!(matches!(&props[0], Response::Props { items, .. } if items[0].values == [("host".to_owned(), PropValue::Text("plain".into()))]));
    ask(&plugin, Request::Delete { id: 5, path: String::new(), names: vec!["dav".into()], trash: false }, &[]);
    assert_eq!(names(&ask(&plugin, Request::List { id: 6, path: String::new(), base: None }, &[])), ["ftp"]);
    assert_eq!(error(&ask(&plugin, Request::List { id: 7, path: "/dav".into(), base: None }, &[])).as_deref(), Some(code::NOT_FOUND));
}

#[test]
fn a_backend_that_signs_in_is_not_asked_for_a_password() {
    let _lock = capture_lock();
    let _dir = setup();
    let plugin = Arc::new(Remote::new(Memory));
    ask(&plugin, Request::Mkdir { id: 1, path: String::new(), name: "cloud".into() }, &[("save", &[("name", ""), ("host", "oauth")])]);
    let listed = ask(&plugin, Request::List { id: 2, path: "/cloud".into(), base: None }, &[]);
    assert_eq!(error(&listed), None, "{listed:?}");
    assert!(!listed.iter().any(|r| matches!(r, Response::Form { .. })), "{listed:?}");
}

#[test]
fn a_folder_on_another_server_is_opened_once_the_user_allows_it() {
    let _lock = capture_lock();
    let _dir = setup();
    let plugin = Arc::new(Remote::new(Memory));
    let list = |id| Request::List { id, path: "/files/home/linked".into(), base: None };
    let refused = ask(&plugin, list(1), &[]);
    assert!(refused.iter().any(|r| matches!(r, Response::Form { message, .. } if message.contains("files2"))), "{refused:?}");
    assert_eq!(error(&refused).as_deref(), Some(code::CANCELLED));
    assert_eq!(Memory::STORE.load::<Config>().unwrap()["files"].pin, None);
    assert_eq!(error(&ask(&plugin, list(2), &[("allow", &[])])), None);
    // Remembered: by the session, and by the connection.
    let asked = |responses: Vec<Response>| (error(&responses), responses.iter().any(|r| matches!(r, Response::Form { .. })));
    assert_eq!(asked(ask(&plugin, list(3), &[])), (None, false));
    assert_eq!(asked(ask(&Arc::new(Remote::new(Memory)), list(4), &[])), (None, false));
}
