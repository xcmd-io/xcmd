//! The services against fakes of Graph, the Dropbox API and the Drive API
//! (and an OAuth token endpoint), run in the test.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use xcmd_plugin_kit::server::{Expect, Session, CHANGED};
use xcmd_plugin_kit::Job;
use xcmd_protocol::code;

use crate::api::Api;
use crate::oauth::{self, Client, Endpoints, Redirect};

pub struct Request {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_default()
    }
    pub fn path(&self) -> String {
        let path = self.target.split('?').next().unwrap();
        percent_encoding::percent_decode_str(path).decode_utf8_lossy().into_owned()
    }
    pub fn query(&self, key: &str) -> Option<String> {
        let q = self.target.split_once('?')?.1;
        q.split('&').find_map(|p| {
            let (k, v) = p.split_once('=')?;
            (k == key).then(|| percent_encoding::percent_decode_str(v).decode_utf8_lossy().into_owned())
        })
    }
}

pub type Answer = (u16, Vec<(String, String)>, Vec<u8>);

fn json_answer(status: u16, value: Value) -> Answer {
    (status, vec![("Content-Type".into(), "application/json".into())], value.to_string().into_bytes())
}

fn read(reader: &mut BufReader<TcpStream>) -> Option<Request> {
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
    let mut request = Request { method, target, headers, body: Vec::new() };
    if let Some(n) = request.header("content-length").and_then(|n| n.parse().ok()) {
        request.body = vec![0; n];
        reader.read_exact(&mut request.body).ok()?;
    }
    Some(request)
}

/// A server answering with `handle`; its address (`http://127.0.0.1:port`).
pub fn serve(handle: impl Fn(Request) -> Answer + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let handle = Arc::new(handle);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let handle = handle.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                if let Some(request) = read(&mut reader) {
                    let (status, headers, body) = handle(request);
                    let mut out = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
                    for (k, v) in headers {
                        out += &format!("{k}: {v}\r\n");
                    }
                    out += "\r\n";
                    let _ = stream.write_all(out.as_bytes());
                    let _ = stream.write_all(&body);
                }
            });
        }
    });
    address
}

/// A token endpoint: refresh tokens `r1` (rotated to `r2`) and `r2` work;
/// codes `good` work. Access tokens are `a<n>`.
fn token_server(count: Arc<Mutex<u32>>) -> String {
    serve(move |r| {
        let body = String::from_utf8_lossy(&r.body).into_owned();
        let field = |k: &str| body.split('&').find_map(|p| p.strip_prefix(&format!("{k}="))).map(|v| percent_encoding::percent_decode_str(v).decode_utf8_lossy().into_owned());
        let mut n = count.lock().unwrap();
        *n += 1;
        let ok = |refresh: Option<&str>| json_answer(200, json!({ "access_token": format!("a{}", *n), "expires_in": 3600, "refresh_token": refresh }));
        match (field("grant_type").as_deref(), field("refresh_token").as_deref(), field("code").as_deref()) {
            (Some("refresh_token"), Some("r1"), _) => ok(Some("r2")),
            (Some("refresh_token"), Some("r2"), _) => ok(None),
            (Some("authorization_code"), _, Some("good")) if field("code_verifier").is_some() => ok(Some("r-new")),
            _ => json_answer(400, json!({ "error": "invalid_grant", "error_description": "Token has been expired or revoked." })),
        }
    })
}

fn endpoints(token: &str) -> Endpoints {
    Endpoints { name: "Test", authorize: "http://127.0.0.1:9/auth".into(), token: format!("{token}/token"), scope: "files", redirect: Redirect::Loopback, extra: &[] }
}

fn settings() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("XCMD_CONFIG_DIR", dir.path());
    std::env::set_var("XCMD_SECRETS", "file");
    dir
}

async fn api(token: &str) -> Arc<Api> {
    let client = Client { id: "test".into(), secret: None };
    let Ok(api) = Api::connect(endpoints(token), client, None, "r1").await else { panic!("not connected") };
    Arc::new(api)
}

fn staged(bytes: &[u8]) -> std::fs::File {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(bytes).unwrap();
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0)).unwrap();
    file
}

fn job() -> Job {
    Job::detached(1).0
}

#[tokio::test(flavor = "multi_thread")]
async fn tokens_are_refreshed_rotated_and_renewed_on_401() {
    let _dir = settings();
    let count = Arc::new(Mutex::new(0));
    let token = token_server(count.clone());
    let client = Client { id: "test".into(), secret: None };
    assert!(matches!(Api::connect(endpoints(&token), client.clone(), None, "revoked").await, Err(xcmd_plugin_kit::server::ConnectError::Password(Some(_)))));
    let api = api(&token).await;
    // A 401 once: a new token, and the request again.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let service = serve(move |r| {
        let auth = r.header("authorization").unwrap_or_default().to_owned();
        log.lock().unwrap().push(auth.clone());
        if log.lock().unwrap().len() == 1 { (401, vec![], vec![]) } else { json_answer(200, json!({ "ok": true })) }
    });
    let reply = api.json("GET", &format!("{service}/x"), None).await.unwrap();
    assert_eq!(reply.status, 200);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_ne!(seen[0], seen[1], "a fresh token the second time");
    // The rotated refresh token (r2) refreshed it: r1 would have rotated again.
    assert!(*count.lock().unwrap() >= 2);
}

fn browser_returns(url: &str, delay: std::time::Duration) -> bool {
    let find = |k: &str| url.split('&').find_map(|p| p.strip_prefix(&format!("{k}="))).map(|v| percent_encoding::percent_decode_str(v).decode_utf8_lossy().into_owned()).unwrap();
    let (redirect, state) = (find("redirect_uri"), find("state"));
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        let address = redirect.trim_start_matches("http://");
        let mut s = TcpStream::connect(address).unwrap();
        for piece in ["GET /?code=good&state=".to_owned(), format!("{state} HTTP/1.1\r\n"), "Host: x\r\n\r\n".to_owned()] {
            s.write_all(piece.as_bytes()).unwrap();
            s.flush().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let mut page = String::new();
        let _ = s.read_to_string(&mut page);
        assert!(page.contains("signed in"), "{page}");
    });
    true
}

#[tokio::test(flavor = "multi_thread")]
async fn signing_in_through_the_loopback_redirect() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let token = token_server(Arc::new(Mutex::new(0)));
    let e = endpoints(&token);
    let (mut job, _handle) = Job::detached(1);
    let _sink = xcmd_plugin_kit::capture();
    let open = |url: &str| browser_returns(url, std::time::Duration::ZERO);
    let signing = tokio::spawn(async move { oauth::sign_in(&e, &Client { id: "test".into(), secret: None }, &mut job, open).await });
    let tokens = tokio::time::timeout(std::time::Duration::from_secs(5), signing).await.unwrap().unwrap().unwrap();
    assert_eq!(tokens.refresh.as_deref(), Some("r-new"));
}

#[tokio::test(flavor = "multi_thread")]
async fn continuing_before_browser_sign_in_keeps_waiting() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let token = token_server(Arc::new(Mutex::new(0)));
    let e = endpoints(&token);
    let (mut job, handle) = Job::detached(1);
    let sink = xcmd_plugin_kit::capture();
    handle.answer(1, "continue", &[]);
    let open = |url: &str| browser_returns(url, std::time::Duration::from_millis(5500));
    let signing = tokio::spawn(async move { oauth::sign_in(&e, &Client { id: "test".into(), secret: None }, &mut job, open).await });
    let tokens = tokio::time::timeout(std::time::Duration::from_secs(15), signing).await.unwrap().unwrap().unwrap();
    assert_eq!(tokens.refresh.as_deref(), Some("r-new"));
    assert!(sink.lock().unwrap().iter().any(|r| matches!(r, xcmd_protocol::Response::Form { message, .. } if message.contains("Still waiting"))));
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_for_browser_sign_in_can_be_cancelled() {
    let _lock = xcmd_plugin_kit::capture_lock();
    let e = endpoints("http://127.0.0.1:9");
    let (mut job, handle) = Job::detached(1);
    let sink = xcmd_plugin_kit::capture();
    handle.answer(1, "continue", &[]);
    let address = Arc::new(Mutex::new(String::new()));
    let found = address.clone();
    let open = move |url: &str| {
        let redirect = url.split('&').find_map(|p| p.strip_prefix("redirect_uri=")).unwrap();
        *found.lock().unwrap() = percent_encoding::percent_decode_str(redirect).decode_utf8_lossy().trim_start_matches("http://").to_owned();
        true
    };
    let signing = tokio::spawn(async move { oauth::sign_in(&e, &Client { id: "test".into(), secret: None }, &mut job, open).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !sink.lock().unwrap().iter().any(|r| matches!(r, xcmd_protocol::Response::Form { message, .. } if message.contains("Still waiting"))) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    handle.cancel();
    assert_eq!(signing.await.unwrap().unwrap_err().code, code::CANCELLED);
    let address = address.lock().unwrap().clone();
    assert!(tokio::net::TcpStream::connect(address).await.is_err(), "cancelled sign-in must close its listener");
}

/// Upload sessions: id → (the file's path, bytes so far, what else it has).
type Uploads<T> = Arc<Mutex<BTreeMap<String, (String, Vec<u8>, T)>>>;

/// Path → (folder, bytes, mtime, rev).
type Files = Arc<Mutex<BTreeMap<String, (bool, Vec<u8>, i64, u64)>>>;

fn files() -> Files {
    let mut map = BTreeMap::new();
    map.insert("/Documents".to_owned(), (true, Vec::new(), 1_600_000_000, 1));
    map.insert("/Documents/R&D notes.txt".to_owned(), (false, b"0123456789".to_vec(), 1_700_000_000, 2));
    Arc::new(Mutex::new(map))
}

fn under(path: &str, key: &str) -> bool {
    key == path || key.starts_with(&format!("{path}/"))
}

fn ranged(r: &Request, bytes: &[u8]) -> Answer {
    match r.header("range").and_then(|v| v.strip_prefix("bytes=")).and_then(|v| v.split_once('-')) {
        Some((a, b)) => {
            let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse::<usize>().unwrap().min(bytes.len() - 1));
            (206, vec![], bytes[a..=b].to_vec())
        }
        None => (200, vec![], bytes.to_vec()),
    }
}

/// The checks every service passes.
async fn common(session: &impl Session, files: &Files, times: bool) {
    let job = job();
    let docs = session.list("/Documents", &job).await.unwrap();
    assert_eq!((docs[0].name.as_str(), docs[0].size, docs[0].mtime), ("R&D notes.txt", Some(10), Some(1_700_000_000)));
    assert!(session.list("/", &job).await.unwrap().iter().any(|e| e.name == "Documents" && e.directory));
    assert!(session.stat("/Documents").await.unwrap().unwrap().directory);
    assert!(session.stat("/nothing").await.unwrap().is_none());
    let path = "/Documents/R&D notes.txt";
    let (meta, _) = session.read(path, 0, 0, None).await.unwrap();
    assert_eq!(meta.size, 10);
    assert_eq!(session.read(path, 3, 4, Some(&meta.revision)).await.unwrap().1, b"3456");
    assert_eq!(session.read(path, 0, 1, Some("stale")).await.unwrap_err().code, CHANGED);
    // New files; one where there is one; a replacement at its revision.
    session.write("/Documents/new.bin", staged(b"fresh"), 5, &Expect::Absent, Some(1_234_567_890), &job).await.unwrap();
    let node = files.lock().unwrap()["/Documents/new.bin"].clone();
    assert_eq!(node.1, b"fresh");
    if times {
        assert_eq!(node.2, 1_234_567_890);
    }
    assert_eq!(session.write("/Documents/new.bin", staged(b"x"), 1, &Expect::Absent, None, &job).await.unwrap_err().code, code::EXISTS);
    let (meta, _) = session.read("/Documents/new.bin", 0, 0, None).await.unwrap();
    session.write("/Documents/new.bin", staged(b"newer"), 5, &Expect::Revision(meta.revision.clone()), None, &job).await.unwrap();
    assert_eq!(files.lock().unwrap()["/Documents/new.bin"].1, b"newer");
    assert_eq!(session.write("/Documents/new.bin", staged(b"z"), 1, &Expect::Revision(meta.revision), None, &job).await.unwrap_err().code, CHANGED);
    // A big file goes in parts.
    let big: Vec<u8> = (0..20_000_000u32).map(|i| (i % 251) as u8).collect();
    session.write("/big.bin", staged(&big), big.len() as u64, &Expect::Absent, None, &job).await.unwrap();
    assert!(files.lock().unwrap()["/big.bin"].1 == big, "the big file arrived whole");
    // Folders, moves, copies, removal.
    session.mkdir("/Archive").await.unwrap();
    assert_eq!(session.mkdir("/Archive").await.unwrap_err().code, code::EXISTS);
    session.rename("/Documents/new.bin", "/Archive/moved.bin").await.unwrap();
    assert!(files.lock().unwrap().contains_key("/Archive/moved.bin"));
    if session.copy("/Archive/moved.bin", "/Archive/copy.bin").await.unwrap() {
        assert_eq!(files.lock().unwrap()["/Archive/copy.bin"].1, b"newer");
    }
    assert!(session.remove_tree("/Archive").await.unwrap());
    assert!(!files.lock().unwrap().keys().any(|k| k.starts_with("/Archive")));
}

fn onedrive_server(files: Files) -> String {
    let sessions: Uploads<String> = Default::default();
    let address = Arc::new(Mutex::new(String::new()));
    let me = address.clone();
    let url = serve(move |r| {
        let path = r.path();
        let base = me.lock().unwrap().clone();
        let mut files = files.lock().unwrap();
        let item = |p: &str, f: &(bool, Vec<u8>, i64, u64)| {
            let name = p.rsplit('/').next().unwrap();
            let mut v = json!({ "id": p, "name": name, "eTag": format!("\"{},{}\"", p, f.3), "size": f.1.len(), "fileSystemInfo": { "lastModifiedDateTime": crate::api::format_time(f.2) } });
            if f.0 { v["folder"] = json!({}) } else { v["file"] = json!({}) }
            v
        };
        if let Some(rest) = path.strip_prefix("/upload/") {
            let (target, mut bytes, conflict) = sessions.lock().unwrap()[rest].clone();
            bytes.extend(&r.body);
            let total: usize = r.header("content-range").unwrap().rsplit('/').next().unwrap().parse().unwrap();
            if bytes.len() < total {
                sessions.lock().unwrap().insert(rest.to_owned(), (target, bytes, conflict));
                return json_answer(202, json!({}));
            }
            let rev = files.get(&target).map_or(1, |f| f.3 + 1);
            files.insert(target.clone(), (false, bytes, 1_650_000_000, rev));
            return json_answer(201, item(&target, &files[&target]));
        }
        if path.starts_with("/monitor") {
            return json_answer(200, json!({ "status": "completed" }));
        }
        let rest = path.strip_prefix("/me/drive/").unwrap();
        let (target, op) = if let Some(after) = rest.strip_prefix("root:") {
            let (p, op) = after.split_once(':').unwrap_or((after, ""));
            (p.to_owned(), op.to_owned())
        } else {
            (String::new(), rest.strip_prefix("root").unwrap().to_owned())
        };
        let exists = target.is_empty() || files.contains_key(&target);
        match (r.method.as_str(), op.as_str()) {
            ("GET", "/children") => {
                let prefix = format!("{target}/");
                let value: Vec<Value> = files.iter().filter(|(k, _)| k.strip_prefix(&prefix).is_some_and(|n| !n.contains('/'))).map(|(k, f)| item(k, f)).collect();
                json_answer(200, json!({ "value": value }))
            }
            ("GET", "") if target.is_empty() => json_answer(200, json!({ "id": "root", "name": "root", "folder": {} })),
            ("GET", "") => match files.get(&target) {
                Some(f) => json_answer(200, item(&target, f)),
                None => json_answer(404, json!({ "error": { "message": "itemNotFound" } })),
            },
            ("GET", "/content") => ranged(&r, &files[&target].1),
            ("PUT", "/content") => {
                if r.query("@microsoft.graph.conflictBehavior").as_deref() == Some("fail") && exists {
                    return json_answer(409, json!({ "error": { "message": "nameAlreadyExists" } }));
                }
                if let Some(m) = r.header("if-match") {
                    if files.get(&target).is_none_or(|f| item(&target, f)["eTag"] != m) {
                        return json_answer(412, json!({ "error": { "message": "precondition failed" } }));
                    }
                }
                let rev = files.get(&target).map_or(1, |f| f.3 + 1);
                files.insert(target.clone(), (false, r.body.clone(), 1_650_000_000, rev));
                json_answer(201, item(&target, &files[&target]))
            }
            ("POST", "/createUploadSession") => {
                let behavior = r.json()["item"]["@microsoft.graph.conflictBehavior"].as_str().unwrap_or_default().to_owned();
                if behavior == "fail" && exists {
                    return json_answer(409, json!({ "error": { "message": "nameAlreadyExists" } }));
                }
                let id = format!("s{}", sessions.lock().unwrap().len());
                sessions.lock().unwrap().insert(id.clone(), (target, Vec::new(), behavior));
                json_answer(200, json!({ "uploadUrl": format!("{base}/upload/{id}") }))
            }
            ("POST", "/children") => {
                let name = r.json()["name"].as_str().unwrap().to_owned();
                let p = format!("{target}/{name}");
                if files.contains_key(&p) {
                    return json_answer(409, json!({ "error": { "message": "nameAlreadyExists" } }));
                }
                files.insert(p.clone(), (true, Vec::new(), 1_650_000_000, 1));
                json_answer(201, item(&p, &files[&p]))
            }
            ("PATCH", "") => {
                let body = r.json();
                if let Some(t) = body["fileSystemInfo"]["lastModifiedDateTime"].as_str() {
                    files.get_mut(&target).unwrap().2 = crate::api::parse_time(t).unwrap();
                }
                if let Some(name) = body["name"].as_str() {
                    let parent = body["parentReference"]["path"].as_str().unwrap().trim_start_matches("/drive/root:").to_owned();
                    let to = format!("{parent}/{name}");
                    if files.contains_key(&to) {
                        return json_answer(409, json!({ "error": { "message": "nameAlreadyExists" } }));
                    }
                    let moved: Vec<String> = files.keys().filter(|k| under(&target, k)).cloned().collect();
                    for k in moved {
                        let v = files.remove(&k).unwrap();
                        files.insert(format!("{to}{}", &k[target.len()..]), v);
                    }
                }
                json_answer(200, json!({}))
            }
            ("POST", "/copy") => {
                let body = r.json();
                let to = format!("{}/{}", body["parentReference"]["path"].as_str().unwrap().trim_start_matches("/drive/root:"), body["name"].as_str().unwrap());
                let copied: Vec<(String, _)> = files.iter().filter(|(k, _)| under(&target, k)).map(|(k, v)| (format!("{to}{}", &k[target.len()..]), v.clone())).collect();
                files.extend(copied);
                (202, vec![("Location".into(), format!("{base}/monitor/1"))], vec![])
            }
            ("DELETE", "") => {
                files.retain(|k, _| !under(&target, k));
                (204, vec![], vec![])
            }
            other => panic!("unexpected {other:?} {}", r.target),
        }
    });
    *address.lock().unwrap() = url.clone();
    url
}

#[tokio::test(flavor = "multi_thread")]
async fn onedrive() {
    let _dir = settings();
    let token = token_server(Arc::new(Mutex::new(0)));
    let files = files();
    let graph = onedrive_server(files.clone());
    let session = crate::onedrive::OneDrive::with_base(api(&token).await, &format!("{graph}/me/drive"));
    common(&session, &files, true).await;
}

fn dropbox_server(files: Files) -> String {
    let sessions: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Default::default();
    serve(move |r| {
        let path = r.path();
        let mut files = files.lock().unwrap();
        let arg: Value = r.header("dropbox-api-arg").map(|a| serde_json::from_str(a).unwrap()).unwrap_or_else(|| r.json());
        let meta = |p: &str, f: &(bool, Vec<u8>, i64, u64)| {
            let name = p.rsplit('/').next().unwrap();
            if f.0 { json!({ ".tag": "folder", "name": name, "path_display": p }) } else { json!({ ".tag": "file", "name": name, "size": f.1.len(), "rev": format!("r{}", f.3), "client_modified": crate::api::format_time(f.2) }) }
        };
        let error = |summary: &str| json_answer(409, json!({ "error_summary": summary }));
        let mut commit = |commit: &Value, bytes: Vec<u8>| -> Answer {
            let p = commit["path"].as_str().unwrap().to_owned();
            let current = files.get(&p).cloned();
            match (commit["mode"][".tag"].as_str(), &current) {
                (Some("add"), Some(_)) => return error("path/conflict/file/"),
                (Some("update"), Some(f)) if commit["mode"]["update"] != format!("r{}", f.3) => return error("path/conflict/file/"),
                (Some("update"), None) => return error("path/conflict/file/"),
                _ => {}
            }
            let mtime = commit["client_modified"].as_str().and_then(crate::api::parse_time).unwrap_or(1_650_000_000);
            files.insert(p.clone(), (false, bytes, mtime, current.map_or(1, |f| f.3 + 1)));
            json_answer(200, meta(&p, &files[&p]))
        };
        match path.as_str() {
            "/2/files/list_folder" => {
                let prefix = format!("{}/", arg["path"].as_str().unwrap());
                let entries: Vec<Value> = files.iter().filter(|(k, _)| k.strip_prefix(&prefix).is_some_and(|n| !n.contains('/'))).map(|(k, f)| meta(k, f)).collect();
                json_answer(200, json!({ "entries": entries, "has_more": false }))
            }
            "/2/files/get_metadata" => match files.get(arg["path"].as_str().unwrap()) {
                Some(f) => json_answer(200, meta(arg["path"].as_str().unwrap(), f)),
                None => error("path/not_found/"),
            },
            "/2/files/download" => {
                let rev = arg["path"].as_str().unwrap().strip_prefix("rev:r").unwrap().parse::<u64>().unwrap();
                match files.values().find(|f| f.3 == rev && !f.0) {
                    Some(f) => ranged(&r, &f.1.clone()),
                    None => error("path/not_found/"),
                }
            }
            "/2/files/upload" => commit(&arg, r.body.clone()),
            "/2/files/upload_session/start" => {
                let id = format!("s{}", sessions.lock().unwrap().len());
                sessions.lock().unwrap().insert(id.clone(), r.body.clone());
                json_answer(200, json!({ "session_id": id }))
            }
            "/2/files/upload_session/append_v2" => {
                let id = arg["cursor"]["session_id"].as_str().unwrap();
                sessions.lock().unwrap().get_mut(id).unwrap().extend(&r.body);
                json_answer(200, json!(null))
            }
            "/2/files/upload_session/finish" => {
                let id = arg["cursor"]["session_id"].as_str().unwrap();
                let mut bytes = sessions.lock().unwrap().remove(id).unwrap();
                bytes.extend(&r.body);
                commit(&arg["commit"], bytes)
            }
            "/2/files/create_folder_v2" => {
                let p = arg["path"].as_str().unwrap().to_owned();
                if files.contains_key(&p) {
                    return error("path/conflict/folder/");
                }
                files.insert(p.clone(), (true, Vec::new(), 0, 1));
                json_answer(200, json!({ "metadata": meta(&p, &files[&p]) }))
            }
            "/2/files/move_v2" | "/2/files/copy_v2" => {
                let (from, to) = (arg["from_path"].as_str().unwrap().to_owned(), arg["to_path"].as_str().unwrap().to_owned());
                if files.contains_key(&to) {
                    return error("to/conflict/file/");
                }
                let items: Vec<(String, _)> = files.iter().filter(|(k, _)| under(&from, k)).map(|(k, v)| (k.clone(), v.clone())).collect();
                for (k, v) in items {
                    if path.ends_with("move_v2") {
                        files.remove(&k);
                    }
                    files.insert(format!("{to}{}", &k[from.len()..]), v);
                }
                json_answer(200, json!({ "metadata": {} }))
            }
            "/2/files/delete_v2" => {
                let p = arg["path"].as_str().unwrap().to_owned();
                files.retain(|k, _| !under(&p, k));
                json_answer(200, json!({ "metadata": {} }))
            }
            other => panic!("unexpected {other}"),
        }
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn dropbox() {
    let _dir = settings();
    let token = token_server(Arc::new(Mutex::new(0)));
    let files = files();
    let server = dropbox_server(files.clone());
    let session = crate::dropbox::Dropbox::with_base(api(&token).await, &format!("{server}/2"), &format!("{server}/2"));
    common(&session, &files, true).await;
}

fn gdrive_server(files: Files) -> String {
    let uploads: Uploads<Option<i64>> = Default::default();
    let address = Arc::new(Mutex::new(String::new()));
    let me = address.clone();
    let url = serve(move |r| {
        let path = r.path();
        let base = me.lock().unwrap().clone();
        let mut files = files.lock().unwrap();
        // Ids are the paths, "root" the top.
        let id_of = |p: &str| if p.is_empty() { "root".to_owned() } else { p.to_owned() };
        let path_of = |id: &str| if id == "root" { String::new() } else { id.to_owned() };
        let file = |p: &str, f: &(bool, Vec<u8>, i64, u64)| {
            json!({ "id": id_of(p), "name": p.rsplit('/').next().unwrap(), "mimeType": if f.0 { "application/vnd.google-apps.folder" } else { "application/octet-stream" }, "size": f.1.len().to_string(), "modifiedTime": crate::api::format_time(f.2), "version": f.3.to_string() })
        };
        if let Some(id) = path.strip_prefix("/session/") {
            let (target, mut bytes, mtime) = uploads.lock().unwrap()[id].clone();
            bytes.extend(&r.body);
            let total: usize = r.header("content-range").unwrap().rsplit('/').next().unwrap().parse().unwrap();
            if bytes.len() < total {
                uploads.lock().unwrap().insert(id.to_owned(), (target, bytes, mtime));
                return (308, vec![], vec![]);
            }
            let rev = files.get(&target).map_or(1, |f| f.3 + 1);
            files.insert(target.clone(), (false, bytes, mtime.unwrap_or(1_650_000_000), rev));
            return json_answer(200, json!({ "id": target }));
        }
        if path == "/upload/drive/v3/files" || path.starts_with("/upload/drive/v3/files/") {
            let body = r.json();
            let target = match path.strip_prefix("/upload/drive/v3/files/") {
                Some(id) => path_of(id),
                None => format!("{}/{}", path_of(body["parents"][0].as_str().unwrap()), body["name"].as_str().unwrap()),
            };
            let id = format!("u{}", uploads.lock().unwrap().len());
            uploads.lock().unwrap().insert(id.clone(), (target, Vec::new(), body["modifiedTime"].as_str().and_then(crate::api::parse_time)));
            return (200, vec![("Location".into(), format!("{base}/session/{id}"))], vec![]);
        }
        let rest = path.strip_prefix("/drive/v3/files").unwrap();
        match (r.method.as_str(), rest) {
            ("GET", "") => {
                let q = r.query("q").unwrap();
                let parent = path_of(q.split('\'').nth(1).unwrap());
                let prefix = format!("{parent}/");
                let list: Vec<Value> = files.iter().filter(|(k, _)| k.strip_prefix(&prefix).is_some_and(|n| !n.contains('/'))).map(|(k, f)| file(k, f)).collect();
                json_answer(200, json!({ "files": list }))
            }
            ("POST", "") => {
                let body = r.json();
                let p = format!("{}/{}", path_of(body["parents"][0].as_str().unwrap()), body["name"].as_str().unwrap());
                files.insert(p.clone(), (true, Vec::new(), 1_650_000_000, 1));
                json_answer(200, json!({ "id": p }))
            }
            ("GET", id) if r.query("alt").as_deref() == Some("media") => ranged(&r, &files[&path_of(&id[1..])].1.clone()),
            ("GET", id) => match files.get(&path_of(&id[1..])) {
                Some(f) => json_answer(200, file(&path_of(&id[1..]), f)),
                None => json_answer(404, json!({ "error": { "message": "File not found" } })),
            },
            ("PATCH", id) => {
                let target = path_of(&id[1..]);
                let body = r.json();
                if body["trashed"] == true {
                    files.retain(|k, _| !under(&target, k));
                    return json_answer(200, json!({ "id": target }));
                }
                if let Some(t) = body["modifiedTime"].as_str() {
                    files.get_mut(&target).unwrap().2 = crate::api::parse_time(t).unwrap();
                }
                if let Some(name) = body["name"].as_str() {
                    let parent = r.query("addParents").map(|p| path_of(&p)).unwrap_or_else(|| target.rsplit_once('/').unwrap().0.to_owned());
                    let to = format!("{parent}/{name}");
                    let moved: Vec<String> = files.keys().filter(|k| under(&target, k)).cloned().collect();
                    for k in moved {
                        let v = files.remove(&k).unwrap();
                        files.insert(format!("{to}{}", &k[target.len()..]), v);
                    }
                }
                json_answer(200, json!({}))
            }
            ("POST", id) if id.ends_with("/copy") => {
                let from = path_of(id[1..].strip_suffix("/copy").unwrap());
                let body = r.json();
                let to = format!("{}/{}", path_of(body["parents"][0].as_str().unwrap()), body["name"].as_str().unwrap());
                let v = files[&from].clone();
                files.insert(to.clone(), v);
                json_answer(200, json!({ "id": to }))
            }
            other => panic!("unexpected {other:?}"),
        }
    });
    *address.lock().unwrap() = url.clone();
    url
}

#[tokio::test(flavor = "multi_thread")]
async fn google_drive() {
    let _dir = settings();
    let token = token_server(Arc::new(Mutex::new(0)));
    let files = files();
    let server = gdrive_server(files.clone());
    let session = crate::gdrive::GoogleDrive::with_base(api(&token).await, &format!("{server}/drive/v3"), &format!("{server}/upload/drive/v3"));
    common(&session, &files, true).await;
}

struct TestDrive;

impl crate::Service for TestDrive {
    const STORE: xcmd_plugin_kit::connections::Store = xcmd_plugin_kit::connections::Store { id: "testdrive", label: "Google Drive" };
    const PROGRAM: &'static str = "test";
    const PACKAGE: &'static str = "testdrive";
    const BUILT_IN: Option<&'static str> = Some("built-in-id");
    const BUILT_IN_SECRET: Option<&'static str> = Some("built-in-secret");
    const REQUIRES_CLIENT_SECRET: bool = true;
    const HELP: &'static str = "Register an app";
    type Session = crate::gdrive::GoogleDrive;

    fn endpoints() -> Endpoints {
        unreachable!()
    }

    fn session(_: Arc<Api>) -> Self::Session {
        unreachable!()
    }
}

#[test]
fn google_client_secret_prompt_and_existing_settings() {
    const CHILD: &str = "XCMD_TEST_CLIENT_SECRET_PROMPT";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::google_client_secret_prompt_and_existing_settings", "--nocapture"])
            .env(CHILD, "1")
            .env("XCMD_CONFIG_DIR", dir.path())
            .status().unwrap();
        assert!(status.success());
        return;
    }

    use crate::{Cloud, Config};
    use std::marker::PhantomData;
    use xcmd_plugin_kit::server::Backend;
    use xcmd_protocol::{PropChange, PropValue, Response};

    let _lock = xcmd_plugin_kit::capture_lock();
    let sink = xcmd_plugin_kit::capture();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let cloud = Cloud::<TestDrive>(PhantomData);
    let mut config = Config { key: "key".into(), client_id: None, client_secret: None, client_secret_id: None };

    let (mut job, _handle) = Job::detached(1);
    runtime.block_on(cloud.prepare(&mut config, &mut job)).unwrap();
    assert!(sink.lock().unwrap().is_empty(), "the built-in app needs no prompt");

    config.client_id = Some("custom-id".into());
    assert!(Cloud::<TestDrive>::client(&config).unwrap().secret.is_none(), "a built-in secret belongs only to its own app");
    let (mut job, handle) = Job::detached(2);
    handle.answer(1, "cancel", &[]);
    let before = config.clone();
    assert_eq!(runtime.block_on(cloud.prepare(&mut config, &mut job)).unwrap_err().code, code::CANCELLED);
    assert_eq!(config, before);
    sink.lock().unwrap().clear();

    let (mut job, handle) = Job::detached(3);
    handle.answer(1, "save", &[("client_secret", "  ")]);
    handle.answer(2, "save", &[("client_secret", "custom-secret")]);
    runtime.block_on(cloud.prepare(&mut config, &mut job)).unwrap();
    let forms = sink.lock().unwrap();
    assert_eq!(forms.len(), 2);
    assert!(forms.iter().all(|r| matches!(r, Response::Form { fields, message, .. }
        if fields.len() == 1 && fields[0].secret && message.contains("plaintext"))));
    drop(forms);
    assert_eq!(Cloud::<TestDrive>::client(&config).unwrap().secret.as_deref(), Some("custom-secret"));
    assert!(!format!("{config:?}").contains("custom-secret"));
    assert!(!format!("{:?}", Cloud::<TestDrive>::client(&config).unwrap()).contains("custom-secret"));
    let store = <TestDrive as crate::Service>::STORE;
    store.insert("account", &config).unwrap();
    config = store.load::<Config>().unwrap().remove("account").unwrap();
    sink.lock().unwrap().clear();
    let (mut job, _handle) = Job::detached(4);
    runtime.block_on(cloud.prepare(&mut config, &mut job)).unwrap();
    assert!(sink.lock().unwrap().is_empty(), "a saved secret needs no prompt");

    let changed = cloud.edit(&config, &[("client_id".into(), PropChange::Set(PropValue::Text("another-id".into())))]).unwrap();
    assert!(changed.client_secret.is_none() && changed.client_secret_id.is_none());
    assert!(Cloud::<TestDrive>::client(&changed).unwrap().secret.is_none());
    let mut inherited = config.clone();
    inherited.client_id = Some("another-id".into());
    assert!(Cloud::<TestDrive>::client(&inherited).unwrap().secret.is_none(), "a saved secret belongs only to its app");

    let file = std::path::Path::new(&std::env::var_os("XCMD_CONFIG_DIR").unwrap()).join("settings.toml");
    std::fs::write(file, "[plugin.testdrive]\nclient_secret = \"legacy-secret\"\n").unwrap();
    assert_eq!(Cloud::<TestDrive>::client(&changed).unwrap().secret.as_deref(), Some("legacy-secret"));
    assert_eq!(Cloud::<TestDrive>::client(&config).unwrap().secret.as_deref(), Some("custom-secret"));
    let file = std::path::Path::new(&std::env::var_os("XCMD_CONFIG_DIR").unwrap()).join("settings.toml");
    std::fs::write(file, "[plugin.testdrive]\nclient_id = \"global-id\"\nclient_secret = \"global-secret\"\n").unwrap();
    assert!(Cloud::<TestDrive>::client(&changed).unwrap().secret.is_none(), "a plugin-wide secret belongs to its configured app");
}
