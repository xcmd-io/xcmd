//! The session against a small WebDAV server in the test (Apache-like:
//! folders without their `/` are redirected), signing in with Basic or
//! Digest.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use md5::{Digest as _, Md5};
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use xcmd_plugin_kit::server::{Backend, ConnectError, Expect, Session, CHANGED};
use xcmd_plugin_kit::ssh::{testing::TestServer, tunnel::tunnel};
use xcmd_plugin_kit::Job;
use xcmd_protocol::code;

use crate::backend::{Backend_, Config};

#[derive(Clone)]
struct Node {
    dir: bool,
    bytes: Vec<u8>,
    etag: u64,
    mtime: i64,
}

#[derive(Default)]
struct State {
    files: BTreeMap<String, Node>,
    next: u64,
    requests: Vec<String>,
}

#[derive(Clone)]
struct Server {
    state: Arc<Mutex<State>>,
    digest: bool,
    /// The next request's connection is closed without an answer.
    drop_next: Arc<std::sync::atomic::AtomicBool>,
}

fn md5(text: &str) -> String {
    Md5::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn encode(path: &str) -> String {
    path.split('/').map(|p| utf8_percent_encode(p, NON_ALPHANUMERIC).to_string()).collect::<Vec<_>>().join("/")
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

fn read_request(reader: &mut BufReader<TcpStream>) -> Option<Request> {
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next()?.to_owned(), parts.next()?.to_owned());
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).ok()?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':')?;
        headers.push((k.trim().to_owned(), v.trim().to_owned()));
    }
    let mut request = Request { method, path: target, headers, body: Vec::new() };
    if request.header("transfer-encoding").is_some_and(|t| t.eq_ignore_ascii_case("chunked")) {
        loop {
            let mut size = String::new();
            reader.read_line(&mut size).ok()?;
            let n = usize::from_str_radix(size.trim(), 16).ok()?;
            let mut chunk = vec![0; n + 2];
            reader.read_exact(&mut chunk).ok()?;
            if n == 0 {
                break;
            }
            request.body.extend_from_slice(&chunk[..n]);
        }
    } else if let Some(n) = request.header("content-length").and_then(|n| n.parse().ok()) {
        request.body = vec![0; n];
        reader.read_exact(&mut request.body).ok()?;
    }
    Some(request)
}

fn respond(stream: &mut TcpStream, status: u16, headers: &[(&str, String)], body: &[u8]) {
    let mut out = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
    for (k, v) in headers {
        out += &format!("{k}: {v}\r\n");
    }
    out += "\r\n";
    let _ = stream.write_all(out.as_bytes());
    let _ = stream.write_all(body);
}

const BASE: &str = "/dav";

impl Server {
    fn authorized(&self, request: &Request) -> bool {
        let Some(auth) = request.header("authorization") else { return false };
        if let Some(basic) = auth.strip_prefix("Basic ") {
            return !self.digest && basic == "bWU6c2VjcmV0"; // me:secret
        }
        let Some(digest) = auth.strip_prefix("Digest ") else { return false };
        let get = |k: &str| digest.split(", ").find_map(|p| p.strip_prefix(&format!("{k}="))).map(|v| v.trim_matches('"').to_owned()).unwrap_or_default();
        let ha1 = md5("me:test:secret");
        let ha2 = md5(&format!("{}:{}", request.method, get("uri")));
        let expected = md5(&format!("{ha1}:n0nce:{}:{}:auth:{ha2}", get("nc"), get("cnonce")));
        self.digest && get("response") == expected && get("uri") == request.path
    }

    fn handle(&self, request: Request, stream: &mut TcpStream) {
        if self.drop_next.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        self.state.lock().unwrap().requests.push(format!("{} {}", request.method, request.path));
        if !self.authorized(&request) {
            let challenge = if self.digest { "Digest realm=\"test\", qop=\"auth\", nonce=\"n0nce\", algorithm=MD5".to_owned() } else { "Basic realm=\"test\"".to_owned() };
            return respond(stream, 401, &[("WWW-Authenticate", challenge)], b"");
        }
        let decoded = percent_decode_str(&request.path).decode_utf8_lossy().into_owned();
        let Some(rest) = decoded.strip_prefix(BASE) else { return respond(stream, 404, &[], b"") };
        let slash = rest.ends_with('/');
        let path = rest.trim_end_matches('/').to_owned();
        let mut state = self.state.lock().unwrap();
        let exists = path.is_empty() || state.files.contains_key(&path);
        let is_dir = path.is_empty() || state.files.get(&path).is_some_and(|n| n.dir);
        let parent_ok = |state: &State, p: &str| p.rsplit_once('/').is_none_or(|(parent, _)| parent.is_empty() || state.files.get(parent).is_some_and(|n| n.dir));
        let etag = |n: &Node| format!("\"{}\"", n.etag);
        match request.method.as_str() {
            "PROPFIND" => {
                if !exists {
                    return respond(stream, 404, &[], b"");
                }
                if is_dir && !slash && !path.is_empty() {
                    return respond(stream, 301, &[("Location", format!("{}/", request.path))], b"");
                }
                let mut items = vec![path.clone()];
                if request.header("depth") == Some("1") && is_dir {
                    let prefix = format!("{path}/");
                    items.extend(state.files.keys().filter(|k| k.strip_prefix(&prefix).is_some_and(|n| !n.contains('/'))).cloned());
                }
                let mut xml = String::from(r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">"#);
                for item in items {
                    let node = state.files.get(&item).cloned().unwrap_or(Node { dir: true, bytes: Vec::new(), etag: 0, mtime: 1_700_000_000 });
                    let href = format!("{BASE}{}{}", encode(&item), if node.dir { "/" } else { "" });
                    let kind = if node.dir { "<D:collection/>" } else { "" };
                    let time = httpdate::fmt_http_date(std::time::UNIX_EPOCH + std::time::Duration::from_secs(node.mtime as u64));
                    let size = if node.dir { String::new() } else { format!("<D:getcontentlength>{}</D:getcontentlength><D:getetag>{}</D:getetag>", node.bytes.len(), etag(&node).replace('"', "&quot;")) };
                    xml += &format!("<D:response><D:href>{href}</D:href><D:propstat><D:prop><D:resourcetype>{kind}</D:resourcetype>{size}<D:getlastmodified>{time}</D:getlastmodified></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>");
                }
                xml += "</D:multistatus>";
                respond(stream, 207, &[("Content-Type", "application/xml".into())], xml.as_bytes())
            }
            "GET" => {
                let Some(node) = state.files.get(&path).filter(|n| !n.dir).cloned() else { return respond(stream, 404, &[], b"") };
                if request.header("if-match").is_some_and(|m| m != etag(&node)) {
                    return respond(stream, 412, &[], b"");
                }
                match request.header("range").and_then(|r| r.strip_prefix("bytes=")).and_then(|r| r.split_once('-')) {
                    Some((a, b)) => {
                        let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse::<usize>().unwrap().min(node.bytes.len() - 1));
                        respond(stream, 206, &[("ETag", etag(&node)), ("Content-Range", format!("bytes {a}-{b}/{}", node.bytes.len()))], &node.bytes[a..=b])
                    }
                    None => respond(stream, 200, &[("ETag", etag(&node))], &node.bytes),
                }
            }
            "PUT" => {
                let current = state.files.get(&path).cloned();
                if request.header("if-none-match") == Some("*") && current.is_some() {
                    return respond(stream, 412, &[], b"");
                }
                if let Some(m) = request.header("if-match") {
                    if current.as_ref().is_none_or(|n| etag(n) != m) {
                        return respond(stream, 412, &[], b"");
                    }
                }
                if !parent_ok(&state, &path) {
                    return respond(stream, 409, &[], b"");
                }
                state.next += 1;
                let given = request.header("x-oc-mtime").and_then(|t| t.parse().ok()).filter(|_| !self.digest);
                let node = Node { dir: false, bytes: request.body.clone(), etag: state.next, mtime: given.unwrap_or(1_650_000_000) };
                state.files.insert(path, node);
                // As Nextcloud does (the Digest server here doesn't).
                let accepted: Vec<(&str, String)> = given.map(|_| ("X-OC-MTime", "accepted".to_owned())).into_iter().collect();
                respond(stream, if current.is_some() { 204 } else { 201 }, &accepted, b"")
            }
            "MKCOL" => {
                if exists {
                    return respond(stream, 405, &[], b"");
                }
                if !parent_ok(&state, &path) {
                    return respond(stream, 409, &[], b"");
                }
                state.files.insert(path, Node { dir: true, bytes: Vec::new(), etag: 0, mtime: 1_650_000_000 });
                respond(stream, 201, &[], b"")
            }
            "MOVE" | "COPY" => {
                let destination = request.header("destination").unwrap().to_owned();
                let destination = url::Url::parse(&destination).unwrap();
                let to = percent_decode_str(destination.path()).decode_utf8_lossy().strip_prefix(BASE).unwrap().trim_end_matches('/').to_owned();
                if !exists {
                    return respond(stream, 404, &[], b"");
                }
                if state.files.contains_key(&to) && request.header("overwrite") == Some("F") {
                    return respond(stream, 412, &[], b"");
                }
                let moved: Vec<(String, Node)> = state.files.iter().filter(|(k, _)| **k == path || k.starts_with(&format!("{path}/"))).map(|(k, v)| (k.clone(), v.clone())).collect();
                for (k, v) in moved {
                    if request.method == "MOVE" {
                        state.files.remove(&k);
                    }
                    state.files.insert(format!("{to}{}", &k[path.len()..]), v);
                }
                respond(stream, 201, &[], b"")
            }
            "DELETE" => {
                if !exists {
                    return respond(stream, 404, &[], b"");
                }
                state.files.retain(|k, _| *k != path && !k.starts_with(&format!("{path}/")));
                respond(stream, 204, &[], b"")
            }
            "PROPPATCH" => {
                let body = String::from_utf8_lossy(&request.body).into_owned();
                let time = body.split("lastmodified>").nth(1).and_then(|t| t.split('<').next()).and_then(|t| t.parse().ok());
                match (state.files.get_mut(&path), time) {
                    (Some(node), Some(time)) => {
                        node.mtime = time;
                        let xml = format!(r#"<d:multistatus xmlns:d="DAV:"><d:response><d:href>{}</d:href><d:propstat><d:prop><d:lastmodified/></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#, request.path);
                        respond(stream, 207, &[], xml.as_bytes())
                    }
                    _ => respond(stream, 404, &[], b""),
                }
            }
            _ => respond(stream, 405, &[], b""),
        }
    }
}

fn start(digest: bool) -> (Server, Config) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut state = State::default();
    state.files.insert("/docs".into(), Node { dir: true, bytes: Vec::new(), etag: 0, mtime: 1_600_000_000 });
    state.files.insert("/R&D notes.txt".into(), Node { dir: false, bytes: b"0123456789".to_vec(), etag: 1, mtime: 1_700_000_000 });
    state.next = 1;
    let server = Server { state: Arc::new(Mutex::new(state)), digest, drop_next: Default::default() };
    let serving = server.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let server = serving.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                if let Some(request) = read_request(&mut reader) {
                    server.handle(request, &mut stream);
                }
            });
        }
    });
    let config = Config { url: format!("http://127.0.0.1:{port}{BASE}/"), username: "me".into(), certificate: None, unencrypted: true, ssh: None };
    (server, config)
}

fn staged(bytes: &[u8]) -> std::fs::File {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(bytes).unwrap();
    file
}

#[tokio::test(flavor = "multi_thread")]
async fn sign_in_with_basic_or_digest_and_only_encrypted_unless_agreed() {
    for digest in [false, true] {
        let (_, config) = start(digest);
        assert!(matches!(Backend_.connect(&config, None).await, Err(ConnectError::Password(None))), "digest {digest}");
        assert!(matches!(Backend_.connect(&config, Some("wrong")).await, Err(ConnectError::Password(Some(_)))), "digest {digest}");
        let dav = Backend_.connect(&config, Some("secret")).await.unwrap();
        let names: Vec<String> = dav.list("/", &Job::detached(1).0).await.unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["R&D notes.txt", "docs"], "digest {digest}");
        let plain = Config { unencrypted: false, ..config };
        assert!(matches!(Backend_.connect(&plain, Some("secret")).await, Err(ConnectError::Unencrypted)));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files_and_folders() {
    let (server, config) = start(false);
    let dav = Backend_.connect(&config, Some("secret")).await.unwrap();
    let job = Job::detached(1).0;
    let listed = dav.list("/", &job).await.unwrap();
    let notes = listed.iter().find(|e| e.name == "R&D notes.txt").unwrap();
    assert_eq!((notes.size, notes.mtime, notes.directory), (Some(10), Some(1_700_000_000), false));
    assert!(listed.iter().any(|e| e.name == "docs" && e.directory));
    // A folder named without its `/` (redirected), and nothing.
    assert!(dav.stat("/docs").await.unwrap().unwrap().directory);
    assert!(dav.stat("/nothing").await.unwrap().is_none());
    // Ranges, at the file's ETag.
    let (meta, _) = dav.read("/R&D notes.txt", 0, 0, None).await.unwrap();
    assert_eq!((meta.size, meta.revision.as_str()), (10, "\"1\""));
    assert_eq!(dav.read("/R&D notes.txt", 3, 4, Some("\"1\"")).await.unwrap().1, b"3456");
    assert_eq!(dav.read("/R&D notes.txt", 8, 100, Some("\"1\"")).await.unwrap().1, b"89");
    assert_eq!(dav.read("/R&D notes.txt", 0, 1, Some("\"7\"")).await.unwrap_err().code, CHANGED);
    // Writes: created only where nothing is, replaced at the ETag read.
    dav.write("/docs/new file.txt", staged(b"fresh"), 5, &Expect::Absent, Some(1_234_567_890), &job).await.unwrap();
    let node = server.state.lock().unwrap().files["/docs/new file.txt"].clone();
    assert_eq!((node.bytes.as_slice(), node.mtime), (&b"fresh"[..], 1_234_567_890));
    assert_eq!(dav.write("/docs/new file.txt", staged(b"x"), 1, &Expect::Absent, None, &job).await.unwrap_err().code, code::EXISTS);
    let (meta, _) = dav.read("/docs/new file.txt", 0, 0, None).await.unwrap();
    dav.write("/docs/new file.txt", staged(b"newer"), 5, &Expect::Revision(meta.revision.clone()), None, &job).await.unwrap();
    assert_eq!(dav.write("/docs/new file.txt", staged(b"z"), 1, &Expect::Revision(meta.revision), None, &job).await.unwrap_err().code, CHANGED);
    assert_eq!(dav.write("/gone/f", staged(b"z"), 1, &Expect::Absent, None, &job).await.unwrap_err().code, code::NOT_FOUND);
    // Folders, moves, copies on the server, times, removal.
    dav.mkdir("/docs/sub").await.unwrap();
    assert_eq!(dav.mkdir("/docs/sub").await.unwrap_err().code, code::EXISTS);
    dav.rename("/docs/new file.txt", "/docs/sub/moved.txt").await.unwrap();
    assert!(dav.copy("/docs/sub", "/copy").await.unwrap());
    assert_eq!(server.state.lock().unwrap().files["/copy/moved.txt"].bytes, b"newer");
    assert_eq!(dav.rename("/copy", "/docs").await.unwrap_err().code, code::EXISTS);
    assert!(dav.set_mtime("/copy/moved.txt", 1_111_111_111).await.unwrap());
    assert_eq!(dav.stat("/copy/moved.txt").await.unwrap().unwrap().mtime, Some(1_111_111_111));
    assert!(dav.remove_tree("/copy").await.unwrap());
    dav.remove_file("/docs/sub/moved.txt").await.unwrap();
    dav.remove_dir("/docs/sub").await.unwrap();
    let left: Vec<String> = server.state.lock().unwrap().files.keys().cloned().collect();
    assert_eq!(left, ["/R&D notes.txt", "/docs"]);
    // Collections were addressed with their `/`.
    assert!(server.state.lock().unwrap().requests.iter().any(|r| r == "DELETE /dav/copy/"));
}

#[tokio::test(flavor = "multi_thread")]
async fn times_are_set_after_an_upload_where_x_oc_mtime_is_not_taken() {
    let (server, config) = start(true);
    let dav = Backend_.connect(&config, Some("secret")).await.unwrap();
    dav.write("/t.txt", staged(b"t"), 1, &Expect::Absent, Some(1_222_333_444), &Job::detached(1).0).await.unwrap();
    assert_eq!(server.state.lock().unwrap().files["/t.txt"].mtime, 1_222_333_444);
    assert!(server.state.lock().unwrap().requests.iter().any(|r| r.starts_with("PROPPATCH")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_connection_is_asked_again_where_that_is_safe() {
    let (server, config) = start(false);
    let dav = Backend_.connect(&config, Some("secret")).await.unwrap();
    server.drop_next.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(dav.list("/", &Job::detached(1).0).await.unwrap().len(), 2);
    server.drop_next.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(dav.read("/R&D notes.txt", 0, 4, None).await.unwrap().1, b"0123");
    // An upload isn't sent twice: the error is shown.
    server.drop_next.store(true, std::sync::atomic::Ordering::SeqCst);
    let (meta, _) = dav.read("/R&D notes.txt", 0, 0, None).await.unwrap();
    server.drop_next.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(dav.write("/R&D notes.txt", staged(b"x"), 1, &Expect::Revision(meta.revision), None, &Job::detached(1).0).await.unwrap_err().code, "io");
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
            // A proxy that isn't there: the tunnel is the way.
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let (server, direct) = start(true);
        let to = url::Url::parse(&direct.url).unwrap().port().unwrap();
        let bastion = TestServer::start(&[("cloud.internal", 8080, to)]).await;
        let file = std::path::PathBuf::from(std::env::var_os("XCMD_CONFIG_DIR").unwrap()).join("settings.toml");
        std::fs::write(&file, bastion.settings()).unwrap();
        let port = bastion.port.to_string();
        let (mut job, handle) = Job::detached(1);
        let url = format!("http://cloud.internal:8080{BASE}");
        handle.answer(1, "save", &[("name", "cloud"), ("url", &url), ("username", "me"), ("ssh_host", "127.0.0.1"), ("ssh_port", &port), ("ssh_username", "tester")]);
        handle.leave();
        let (_, config) = Backend_.ask_new(None, &mut job).await.unwrap();
        assert_eq!(Backend_.ssh(&config), Some(bastion.name().as_str()));
        assert_eq!(Backend_.secret(&config).unwrap().account, format!("me@cloud.internal:8080 via {}", bastion.name()));

        let client = tunnel(&bastion.name(), &mut job).await.unwrap();
        assert!(matches!(Backend_.connect_through(&config, Some("secret"), &client).await, Err(ConnectError::Unencrypted)));
        let config = Config { unencrypted: true, ..config };
        let dav = Backend_.connect_through(&config, Some("secret"), &client).await.unwrap();
        let large: Vec<u8> = (0..3_000_000u32).map(|n| (n % 251) as u8).collect();
        dav.write("/docs/large", staged(&large), large.len() as u64, &Expect::Absent, None, &job).await.unwrap();
        assert!(server.state.lock().unwrap().files["/docs/large"].bytes == large);
        let (meta, _) = dav.read("/docs/large", 0, 0, None).await.unwrap();
        assert!(dav.read("/docs/large", 0, meta.size, Some(&meta.revision)).await.unwrap().1 == large);
        dav.rename("/docs/large", "/moved").await.unwrap();
        assert_eq!(dav.list("/", &job).await.unwrap().len(), 3);
        assert!(bastion.forwarded.load(std::sync::atomic::Ordering::Relaxed) > 1);

        let lost = Config { url: "https://lost.internal/".into(), ..config };
        assert!(matches!(Backend_.connect_through(&lost, None, &client).await, Err(ConnectError::Failed(e)) if e.message.contains("can't connect to lost.internal:443")));
    });
}

/// A certificate for `dav.test` signed by itself, and its key: for this
/// test only.
const CERTIFICATE: &str = "MIIBkzCCATigAwIBAgIUT5a6fzBMHmyg61wE3tDnpffXl3AwCgYIKoZIzj0EAwIwEzERMA8GA1UEAwwIZGF2LnRlc3QwIBcNMjYxMjI1MTMxMDQ0WhgPMjEyNjEyMDExMzEwNDRaMBMxETAPBgNVBAMMCGRhdi50ZXN0MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE5KvQEVvlQQKw2UdvIA2hORqy7EGt2L91HM4lJ6Hb4NX/1TRfn7s01r+/HXJeXIbcK8griOdl/Bi9B7iDeBHbH6NoMGYwHQYDVR0OBBYEFPVqmk8viYpWLqYC+ex6fNdGTPR7MB8GA1UdIwQYMBaAFPVqmk8viYpWLqYC+ex6fNdGTPR7MA8GA1UdEwEB/wQFMAMBAf8wEwYDVR0RBAwwCoIIZGF2LnRlc3QwCgYIKoZIzj0EAwIDSQAwRgIhAKCrApFH6uROFEIcLIng0+0fr5RWx9wjOtXz1n1HE7N6AiEA/9LGcrhVUdDvSFSvO7tg2WehKG4DlLDcVKT/5y+SAe4=";
const KEY: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgOZ8gS3LR6+gYFaZkTcIEBWKP4/aZWGy1RcQPzT9MCWehRANCAATkq9ARW+VBArDZR28gDaE5GrLsQa3Yv3UcziUnodvg1f/VNF+fuzTWv78dcl5chtwryCuI52X8GL0HuIN4Edsf";

#[tokio::test(flavor = "multi_thread")]
async fn https_with_a_certificate_the_user_trusts() {
    use base64::Engine;
    use xcmd_plugin_kit::tls::{self, rustls};
    let der = |text: &str| base64::engine::general_purpose::STANDARD.decode(text).unwrap();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(der(KEY).into());
    let served = rustls::ServerConfig::builder_with_provider(tls::provider()).with_safe_default_protocol_versions().unwrap().with_no_client_auth().with_single_cert(vec![der(CERTIFICATE).into()], key).unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(served));
    // TLS in front of the plain server.
    let (_, plain) = start(true);
    let to = url::Url::parse(&plain.url).unwrap().port().unwrap();
    let front = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = front.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((near, _)) = front.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut near) = acceptor.accept(near).await else { return };
                let mut far = tokio::net::TcpStream::connect(("127.0.0.1", to)).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
            });
        }
    });
    let config = Config { url: format!("https://127.0.0.1:{port}{BASE}/"), unencrypted: false, ..plain };
    let Err(ConnectError::Certificate(refused)) = Backend_.connect(&config, Some("secret")).await else { panic!("trusted a certificate nobody vouches for") };
    assert_eq!(refused.fingerprint, tls::fingerprint(&der(CERTIFICATE)));
    // Another one trusted: not this.
    let other = Backend_.trust(&config, "AB:CD");
    assert!(matches!(Backend_.connect(&other, Some("secret")).await, Err(ConnectError::Certificate(_))));
    let dav = Backend_.connect(&Backend_.trust(&config, &refused.fingerprint), Some("secret")).await.unwrap();
    let job = Job::detached(1).0;
    let large: Vec<u8> = (0..3_000_000u32).map(|n| (n % 251) as u8).collect();
    dav.write("/docs/large", staged(&large), large.len() as u64, &Expect::Absent, None, &job).await.unwrap();
    let (meta, _) = dav.read("/docs/large", 0, 0, None).await.unwrap();
    assert!(dav.read("/docs/large", 0, meta.size, Some(&meta.revision)).await.unwrap().1 == large);
}
