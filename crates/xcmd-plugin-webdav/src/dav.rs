//! A WebDAV server (RFC 4918) over HTTP(S), with Basic or Digest
//! (RFC 7616, MD5) sign-in. ureq is blocking: each request runs on a
//! blocking thread, and an upload stops when its job is cancelled.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use md5::{Digest as _, Md5};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, CONTROLS};
use xcmd_plugin_kit::server::{ConnectError, Expect, Meta, RemoteEntry, Session, CHANGED};
use xcmd_plugin_kit::ssh::tunnel::Forward;
use xcmd_plugin_kit::tls::Verifier;
use xcmd_plugin_kit::{Failure, Job, Result};
use xcmd_protocol::code;
use zeroize::Zeroizing;

use crate::backend::Config;
use crate::{http, xml};

/// What a path segment keeps as it is (RFC 3986 unreserved, and a few
/// sub-delimiters servers accept).
const SEGMENT: &AsciiSet = &CONTROLS.add(b' ').add(b'"').add(b'#').add(b'%').add(b'<').add(b'>').add(b'?').add(b'`').add(b'{').add(b'}').add(b'/').add(b'\\').add(b'^').add(b'|').add(b'[').add(b']').add(b';').add(b'&').add(b'+').add(b'=');

const PROPFIND: &str = r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:getcontentlength/><d:getlastmodified/><d:getetag/></d:prop></d:propfind>"#;

/// The longest PROPFIND answer read (a folder of very many items).
const MAX_ANSWER: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug)]
struct DigestChallenge {
    realm: String,
    nonce: String,
    opaque: Option<String>,
    qop: bool,
    count: u32,
}

#[derive(Clone, Debug)]
enum Auth {
    None,
    Basic,
    Digest(DigestChallenge),
}

pub struct Inner {
    agent: ureq::Agent,
    verifier: Option<Arc<Verifier>>,
    /// `https://host:port`.
    origin: String,
    /// The base URL's path, encoded as given, without the last `/`.
    base: String,
    user: String,
    password: Option<Zeroizing<String>>,
    auth: Mutex<Auth>,
    /// The way to it through an SSH server, kept while this is used.
    _forward: Option<Forward>,
}

pub struct Dav {
    inner: Arc<Inner>,
}

enum Body<'a> {
    None,
    Text(&'a str),
    /// The file, its size, whether to stop, and how much was sent.
    File(&'a mut std::fs::File, u64, &'a AtomicBool, &'a AtomicU64),
}

/// A file being sent, stopped when `cancel` is set.
struct Cancellable<'a> {
    file: &'a mut std::fs::File,
    cancel: &'a AtomicBool,
    sent: &'a AtomicU64,
}

impl Read for Cancellable<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
        }
        let n = self.file.read(buffer)?;
        self.sent.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn md5(text: &str) -> String {
    hex(&Md5::digest(text.as_bytes()))
}

/// The `key="value"` pairs of a challenge.
fn params(challenge: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = challenge;
    while let Some((key, after)) = rest.split_once('=') {
        let key = key.trim().trim_start_matches(',').trim().to_ascii_lowercase();
        let after = after.trim_start();
        let (value, next) = if let Some(quoted) = after.strip_prefix('"') {
            let end = quoted.find('"').unwrap_or(quoted.len());
            (&quoted[..end], quoted.get(end + 1..).unwrap_or(""))
        } else {
            let end = after.find(',').unwrap_or(after.len());
            (after[..end].trim(), &after[end..])
        };
        out.push((key, value.to_owned()));
        rest = next;
    }
    out
}

fn status_failure(status: u16, what: &str) -> Failure {
    let (code, why) = match status {
        401 => (code::ACCESS_DENIED, "the server wants another sign-in"),
        403 => (code::ACCESS_DENIED, "not allowed"),
        404 | 410 => (code::NOT_FOUND, "not found"),
        405 | 501 => (code::UNSUPPORTED, "the server doesn't allow it here"),
        409 => (code::NOT_FOUND, "the folder it goes in doesn't exist"),
        412 => (CHANGED, "it changed on the server"),
        423 => ("locked", "it is locked"),
        507 => ("full", "the server has no room for it"),
        _ => ("http", "the server refused it"),
    };
    Failure::new(code, format!("{what}: {why} (HTTP {status})"))
}

type Response = ureq::http::Response<ureq::Body>;

/// A header of an answer.
fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response.headers().get(name).and_then(|v| v.to_str().ok())
}

fn transport(error: ureq::Error, what: &str) -> Failure {
    Failure::new("io", format!("{what}: {error}"))
}

/// A file's revision: its ETag, else its size and time.
fn revision(item: &RemoteEntry, etag: Option<&str>) -> String {
    etag.map(str::to_owned).unwrap_or_else(|| format!("{}:{}", item.size.unwrap_or(0), item.mtime.unwrap_or(0)))
}

/// An ETag a server compares in `If-Match` (a weak one never matches).
fn strong(revision: &str) -> bool {
    revision.starts_with('"')
}

impl Inner {
    pub fn new(config: &Config, password: Option<&str>, forward: Option<Forward>) -> std::result::Result<Inner, ConnectError> {
        let url = url::Url::parse(&config.url).map_err(|e| Failure::new(code::INVALID_PATH, format!("{}: {e}", config.url)))?;
        let mut agent = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(20)))
            .timeout_per_read(Some(Duration::from_secs(120)))
            .timeout_per_write(Some(Duration::from_secs(120)))
            .max_redirects(0)
            .user_agent("xcmd-plugin-webdav")
            .http_status_as_error(false)
            .allow_non_standard_methods(true);
        if forward.is_some() {
            // (Whatever proxy the environment names.)
            agent = agent.proxy(None);
        }
        let local = forward.as_ref().map(|f| f.port);
        let (mut tls, mut verifier) = (None, None);
        if url.scheme() == "https" {
            let (client, check) = xcmd_plugin_kit::tls::client(config.certificate.as_deref()).map_err(|e| Failure::new("tls", e.to_string()))?;
            tls = Some(client);
            verifier = Some(check);
        }
        let origin = url.origin().ascii_serialization();
        Ok(Inner {
            agent: http::agent(agent.build(), tls, local),
            verifier,
            origin,
            base: url.path().trim_end_matches('/').to_owned(),
            user: config.username.clone(),
            password: password.map(|p| Zeroizing::new(p.to_owned())),
            auth: Mutex::new(Auth::None),
            _forward: forward,
        })
    }

    /// The URL of `path` (`/a b/c`), with a `/` after a folder's.
    fn url(&self, path: &str, folder: bool) -> String {
        let mut url = format!("{}{}", self.origin, self.base);
        for part in path.split('/').filter(|p| !p.is_empty()) {
            url.push('/');
            url.extend(utf8_percent_encode(part, SEGMENT));
        }
        if folder || path.trim_matches('/').is_empty() {
            url.push('/');
        }
        url
    }

    /// The path (`/a b`) of an href the server sent, if it is under the base.
    fn path_of(&self, href: &str) -> Option<String> {
        let path = match url::Url::parse(href) {
            Ok(url) => url.path().to_owned(),
            Err(_) => href.to_owned(),
        };
        let decoded = percent_decode_str(&path).decode_utf8_lossy().into_owned();
        let base = percent_decode_str(&self.base).decode_utf8_lossy().into_owned();
        let rest = decoded.strip_prefix(&base)?;
        (rest.is_empty() || rest.starts_with('/')).then(|| format!("/{}", rest.trim_matches('/')))
    }

    fn authorization(&self, method: &str, url: &str) -> Option<String> {
        let password = self.password.as_deref().map_or("", String::as_str);
        let mut auth = self.auth.lock().unwrap();
        match &mut *auth {
            Auth::None => None,
            Auth::Basic => Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{}:{password}", self.user)))),
            Auth::Digest(challenge) => {
                challenge.count += 1;
                let uri = url.strip_prefix(&self.origin).unwrap_or(url);
                let ha1 = Zeroizing::new(md5(&format!("{}:{}:{password}", self.user, challenge.realm)));
                let ha2 = md5(&format!("{method}:{uri}"));
                let cnonce = hex(&Md5::digest(format!("{:?}{}", std::time::SystemTime::now(), challenge.count).as_bytes())[..8]);
                let nc = format!("{:08x}", challenge.count);
                let response = if challenge.qop { md5(&format!("{}:{}:{nc}:{cnonce}:auth:{ha2}", *ha1, challenge.nonce)) } else { md5(&format!("{}:{}:{ha2}", *ha1, challenge.nonce)) };
                let mut header = format!("Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{uri}\", response=\"{response}\", algorithm=MD5", self.user, challenge.realm, challenge.nonce);
                if challenge.qop {
                    header += &format!(", qop=auth, nc={nc}, cnonce=\"{cnonce}\"");
                }
                if let Some(opaque) = &challenge.opaque {
                    header += &format!(", opaque=\"{opaque}\"");
                }
                Some(header)
            }
        }
    }

    /// Takes a 401's challenge; true if signing in again could help.
    fn challenged(&self, response: &Response) -> bool {
        if self.user.is_empty() || self.password.is_none() {
            return false;
        }
        let headers: Vec<&str> = response.headers().get_all("www-authenticate").iter().filter_map(|v| v.to_str().ok()).collect();
        let mut auth = self.auth.lock().unwrap();
        let before = matches!(&*auth, Auth::None) || matches!(&*auth, Auth::Digest(_));
        if let Some(digest) = headers.iter().find_map(|h| h.strip_prefix("Digest ").or_else(|| h.strip_prefix("digest "))) {
            let p = params(digest);
            let get = |k: &str| p.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
            let stale = get("stale").is_some_and(|s| s.eq_ignore_ascii_case("true"));
            let algorithm_ok = get("algorithm").is_none_or(|a| a.eq_ignore_ascii_case("md5"));
            let fresh = !matches!(&*auth, Auth::Digest(_)) || stale;
            if algorithm_ok && fresh {
                *auth = Auth::Digest(DigestChallenge {
                    realm: get("realm").unwrap_or_default(),
                    nonce: get("nonce").unwrap_or_default(),
                    opaque: get("opaque"),
                    qop: get("qop").is_some_and(|q| q.split(',').any(|q| q.trim() == "auth")),
                    count: 0,
                });
                return true;
            }
            return false;
        }
        if headers.iter().any(|h| h.to_ascii_lowercase().starts_with("basic")) && matches!(&*auth, Auth::None) {
            *auth = Auth::Basic;
            return before;
        }
        false
    }

    /// Sends a request (signing in once more on a challenge); the status
    /// and the answer, also for statuses of 400 and above.
    fn send(&self, method: &str, url: &str, headers: &[(&str, String)], mut body: Body<'_>, what: &str) -> Result<(u16, Response)> {
        for attempt in 0..3 {
            let mut request = ureq::http::Request::builder().method(method).uri(url);
            for (name, value) in headers {
                request = request.header(*name, value);
            }
            if let Some(authorization) = self.authorization(method, url) {
                request = request.header("Authorization", authorization);
            }
            let invalid = |e: ureq::http::Error| Failure::new("http", format!("{what}: {e}"));
            let result = match &mut body {
                Body::None => self.agent.run(request.body(()).map_err(invalid)?),
                Body::Text(text) => self.agent.run(request.header("Content-Type", "application/xml; charset=utf-8").body(*text).map_err(invalid)?),
                Body::File(file, size, cancel, sent) => {
                    sent.store(0, Ordering::Relaxed);
                    file.seek(SeekFrom::Start(0))?;
                    let mut file = Cancellable { file, cancel, sent };
                    let body = ureq::SendBody::from_reader(&mut file);
                    self.agent.run(request.header("Content-Length", size.to_string()).body(body).map_err(invalid)?)
                }
            };
            let (status, response) = match result {
                Ok(response) => (response.status().as_u16(), response),
                Err(error) => {
                    if matches!(&body, Body::File(_, _, cancel, _) if cancel.load(Ordering::Relaxed)) {
                        return Err(Failure::cancelled());
                    }
                    // A dropped connection (a server's idle timeout, a
                    // network change): asked again once, where asking again
                    // can't do anything twice.
                    let again = matches!(method, "PROPFIND" | "GET" | "HEAD") && attempt == 0 && !matches!(error, ureq::Error::HostNotFound | ureq::Error::BadUri(_) | ureq::Error::Timeout(_));
                    if again {
                        continue;
                    }
                    return Err(transport(error, what));
                }
            };
            if status == 401 && attempt < 2 && self.challenged(&response) {
                continue;
            }
            return Ok((status, response));
        }
        unreachable!("the loop returns")
    }

    fn propfind(&self, path: &str, folder: bool, depth: &str) -> Result<(u16, Vec<xml::Item>)> {
        let (status, response) = self.send("PROPFIND", &self.url(path, folder), &[("Depth", depth.to_owned())], Body::Text(PROPFIND), "Reading the folder")?;
        if status != 207 {
            return Ok((status, Vec::new()));
        }
        let mut text = String::new();
        response.into_body().into_reader().take(MAX_ANSWER).read_to_string(&mut text)?;
        Ok((status, xml::multistatus(&text).map_err(|e| Failure::new("http", e))?))
    }

    fn entry(&self, item: &xml::Item) -> Option<(String, RemoteEntry)> {
        let path = self.path_of(&item.href)?;
        let name = path.rsplit('/').next().unwrap_or_default().to_owned();
        let size = if item.collection { None } else { Some(item.size.unwrap_or(0)) };
        Some((path, RemoteEntry { name, directory: item.collection, size, mtime: item.mtime, link: false }))
    }

    /// The item at `path` and its ETag; None if there is none.
    fn stat(&self, path: &str) -> Result<Option<(RemoteEntry, Option<String>)>> {
        let mut folder = false;
        loop {
            let (status, items) = self.propfind(path, folder, "0")?;
            match status {
                207 => {
                    let item = items.first().ok_or_else(|| Failure::new("http", "The server's answer named no item"))?;
                    let (_, entry) = self.entry(item).ok_or_else(|| Failure::new("http", "The server answered for another place"))?;
                    return Ok(Some((entry, item.etag.clone())));
                }
                // A folder named without its `/`.
                301 | 302 | 307 | 308 if !folder => folder = true,
                404 | 410 => return Ok(None),
                status => return Err(status_failure(status, "Reading"))?,
            }
        }
    }

    /// Checks the sign-in and that the URL is a folder (connecting).
    pub fn check(&self) -> std::result::Result<(), ConnectError> {
        let result = self.propfind("/", true, "0");
        let (status, _) = match result {
            Err(error) if error.code == "io" => {
                if let Some(refused) = self.verifier.as_ref().and_then(|v| v.refused()) {
                    return Err(ConnectError::Certificate(refused));
                }
                return Err(ConnectError::Failed(error));
            }
            other => other?,
        };
        match status {
            207 => Ok(()),
            401 => Err(ConnectError::Password(self.password.is_some().then(|| "the server refused the sign-in".to_owned()))),
            404 => Err(ConnectError::Failed(Failure::new(code::NOT_FOUND, "Nothing at this URL: check its path"))),
            405 | 501 => Err(ConnectError::Failed(Failure::new(code::UNSUPPORTED, "This URL isn't a WebDAV folder"))),
            status => Err(ConnectError::Failed(status_failure(status, "Connecting"))),
        }
    }
}

impl Dav {
    pub fn new(inner: Inner) -> Dav {
        Dav { inner: Arc::new(inner) }
    }

    async fn blocking<T: Send + 'static>(&self, f: impl FnOnce(&Inner) -> Result<T> + Send + 'static) -> Result<T> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || f(&inner)).await.map_err(|_| Failure::new("io", "The request failed"))?
    }
}

impl Session for Dav {
    async fn home(&self) -> Result<String> {
        Ok("/".into())
    }

    async fn list(&self, path: &str, _: &Job) -> Result<Vec<RemoteEntry>> {
        let path = path.to_owned();
        self.blocking(move |dav| {
            let (status, items) = dav.propfind(&path, true, "1")?;
            if status != 207 {
                return Err(status_failure(status, "Reading the folder"));
            }
            let me = path.trim_end_matches('/');
            Ok(items
                .iter()
                .filter_map(|item| dav.entry(item))
                .filter(|(at, entry)| at.trim_end_matches('/') != me && at.rsplit_once('/').map(|(p, _)| p) == Some(me) && !entry.name.is_empty())
                .map(|(_, entry)| entry)
                .collect())
        })
        .await
    }

    async fn stat(&self, path: &str) -> Result<Option<RemoteEntry>> {
        let path = path.to_owned();
        self.blocking(move |dav| Ok(dav.stat(&path)?.map(|(e, _)| e))).await
    }

    async fn read(&self, path: &str, offset: u64, length: u64, expected: Option<&str>) -> Result<(Meta, Vec<u8>)> {
        let (path, expected) = (path.to_owned(), expected.map(str::to_owned));
        self.blocking(move |dav| {
            let (entry, etag) = dav.stat(&path)?.ok_or_else(|| Failure::new(code::NOT_FOUND, "The file doesn't exist"))?;
            if entry.directory {
                return Err(Failure::new(code::UNSUPPORTED, "A folder can't be read as a file"));
            }
            let meta = Meta { size: entry.size.unwrap_or(0), revision: revision(&entry, etag.as_deref()) };
            if expected.as_ref().is_some_and(|e| *e != meta.revision) {
                return Err(Failure::new(CHANGED, "The file changed on the server"));
            }
            if length == 0 || offset >= meta.size {
                return Ok((meta, Vec::new()));
            }
            let end = (offset + length).min(meta.size) - 1;
            let mut headers = vec![("Range", format!("bytes={offset}-{end}"))];
            if strong(&meta.revision) {
                headers.push(("If-Match", meta.revision.clone()));
            }
            let (status, response) = dav.send("GET", &dav.url(&path, false), &headers, Body::None, "Downloading")?;
            let skip = match status {
                206 => 0,
                // The whole file (no ranges here): the part asked for.
                200 => offset,
                status => return Err(status_failure(status, "Downloading")),
            };
            if let Some(etag) = header(&response, "etag").filter(|_| strong(&meta.revision)) {
                if etag != meta.revision {
                    return Err(Failure::new(CHANGED, "The file changed on the server"));
                }
            }
            let mut reader = response.into_body().into_reader();
            io::copy(&mut (&mut reader).take(skip), &mut io::sink())?;
            let mut bytes = Vec::with_capacity((end + 1 - offset) as usize);
            reader.take(end + 1 - offset).read_to_end(&mut bytes)?;
            Ok((meta, bytes))
        })
        .await
    }

    async fn write(&self, path: &str, mut file: std::fs::File, size: u64, expect: &Expect, mtime: Option<i64>, job: &Job) -> Result<()> {
        let (path, expect) = (path.to_owned(), expect.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let sent = Arc::new(AtomicU64::new(0));
        let count = sent.clone();
        let upload = self.blocking(move |dav| {
            let mut headers = Vec::new();
            match &expect {
                Expect::Absent => headers.push(("If-None-Match", "*".to_owned())),
                Expect::Revision(r) if strong(r) => headers.push(("If-Match", r.clone())),
                // No ETag to give the server: compared here first.
                Expect::Revision(r) => match dav.stat(&path)? {
                    Some((e, etag)) if revision(&e, etag.as_deref()) == *r => {}
                    _ => return Err(Failure::new(CHANGED, "The file changed on the server")),
                },
            }
            if let Some(mtime) = mtime {
                // Nextcloud and ownCloud keep it.
                headers.push(("X-OC-Mtime", mtime.to_string()));
            }
            let (status, response) = dav.send("PUT", &dav.url(&path, false), &headers, Body::File(&mut file, size, &flag, &count), "Uploading")?;
            match status {
                200..=299 => {
                    // Elsewhere the time is set after (best effort).
                    if let Some(mtime) = mtime.filter(|_| !header(&response, "x-oc-mtime").is_some_and(|a| a.eq_ignore_ascii_case("accepted"))) {
                        let _ = proppatch_mtime(dav, &path, false, mtime);
                    }
                    Ok(())
                }
                412 if expect == Expect::Absent => Err(Failure::new(code::EXISTS, "The file already exists")),
                status => Err(status_failure(status, "Uploading")),
            }
        });
        tokio::pin!(upload);
        loop {
            tokio::select! {
                result = &mut upload => return result,
                _ = tokio::time::sleep(Duration::from_millis(200)) => {
                    job.uploaded(sent.load(Ordering::Relaxed));
                    if job.is_cancelled() {
                        cancel.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        let path = path.to_owned();
        self.blocking(move |dav| match dav.send("MKCOL", &dav.url(&path, true), &[], Body::None, "Making the folder")?.0 {
            200..=299 => Ok(()),
            405 => Err(Failure::new(code::EXISTS, "Something of that name exists already")),
            status => Err(status_failure(status, "Making the folder")),
        })
        .await
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let (from, to) = (from.to_owned(), to.to_owned());
        self.blocking(move |dav| transfer(dav, "MOVE", &from, &to).map(drop)).await
    }

    async fn remove_file(&self, path: &str) -> Result<()> {
        let path = path.to_owned();
        self.blocking(move |dav| delete(dav, &path, false)).await
    }

    async fn remove_dir(&self, path: &str) -> Result<()> {
        let path = path.to_owned();
        self.blocking(move |dav| delete(dav, &path, true)).await
    }

    async fn remove_tree(&self, path: &str) -> Result<bool> {
        let path = path.to_owned();
        self.blocking(move |dav| delete(dav, &path, true).map(|()| true)).await
    }

    async fn copy(&self, from: &str, to: &str) -> Result<bool> {
        let (from, to) = (from.to_owned(), to.to_owned());
        self.blocking(move |dav| transfer(dav, "COPY", &from, &to)).await
    }

    async fn set_mtime(&self, path: &str, mtime: i64) -> Result<bool> {
        let path = path.to_owned();
        self.blocking(move |dav| {
            let folder = dav.stat(&path)?.is_some_and(|(e, _)| e.directory);
            proppatch_mtime(dav, &path, folder, mtime)
        })
        .await
    }
}

/// Sets `lastmodified` as Nextcloud, ownCloud and others take it; true
/// only if the file's time is that afterwards (a server may keep it as a
/// property of its own and change nothing).
fn proppatch_mtime(dav: &Inner, path: &str, folder: bool, mtime: i64) -> Result<bool> {
    let body = format!(r#"<?xml version="1.0" encoding="utf-8"?><d:propertyupdate xmlns:d="DAV:"><d:set><d:prop><d:lastmodified>{mtime}</d:lastmodified></d:prop></d:set></d:propertyupdate>"#);
    let (status, response) = dav.send("PROPPATCH", &dav.url(path, folder), &[], Body::Text(&body), "Setting the time")?;
    if status != 207 {
        return Ok(false);
    }
    let mut text = String::new();
    response.into_body().into_reader().take(MAX_ANSWER).read_to_string(&mut text)?;
    if !xml::multistatus(&text).is_ok_and(|items| items.iter().any(|i| i.ok.iter().any(|p| p == "lastmodified"))) {
        return Ok(false);
    }
    Ok(dav.stat(path)?.and_then(|(e, _)| e.mtime).is_some_and(|t| (t - mtime).abs() <= 1))
}

/// MOVE or COPY, never onto something; true when done.
fn transfer(dav: &Inner, method: &str, from: &str, to: &str) -> Result<bool> {
    let folder = dav.stat(from)?.is_some_and(|(e, _)| e.directory);
    let mut headers = vec![("Destination", dav.url(to, folder)), ("Overwrite", "F".to_owned())];
    if method == "COPY" {
        headers.push(("Depth", "infinity".to_owned()));
    }
    let what = if method == "MOVE" { "Moving" } else { "Copying" };
    match dav.send(method, &dav.url(from, folder), &headers, Body::None, what)?.0 {
        200..=299 => Ok(true),
        412 => Err(Failure::new(code::EXISTS, "Destination already exists")),
        // A server that copies only through the client.
        405 | 501 if method == "COPY" => Ok(false),
        status => Err(status_failure(status, what)),
    }
}

fn delete(dav: &Inner, path: &str, folder: bool) -> Result<()> {
    match dav.send("DELETE", &dav.url(path, folder), &[], Body::None, "Deleting")?.0 {
        200..=299 | 404 => Ok(()),
        status => Err(status_failure(status, "Deleting")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenges_and_urls() {
        let p = params(r#"realm="files@example.com", qop="auth,auth-int", nonce="dcd98b", opaque="5ccc", algorithm=MD5, stale=FALSE"#);
        assert_eq!(p[0], ("realm".to_owned(), "files@example.com".to_owned()));
        assert_eq!(p[1].1, "auth,auth-int");
        assert_eq!(p[4], ("algorithm".to_owned(), "MD5".to_owned()));
        assert_eq!(p[5].1, "FALSE");
        let config = Config { url: "https://cloud.example.com/remote.php/dav/files/me/".into(), username: "me".into(), certificate: None, unencrypted: false, ssh: None };
        let dav = Inner::new(&config, None, None).ok().unwrap();
        assert_eq!(dav.url("/R&D notes/a b#1.txt", false), "https://cloud.example.com/remote.php/dav/files/me/R%26D%20notes/a%20b%231.txt");
        assert_eq!(dav.url("/", false), "https://cloud.example.com/remote.php/dav/files/me/");
        assert_eq!(dav.url("/docs", true), "https://cloud.example.com/remote.php/dav/files/me/docs/");
        assert_eq!(dav.path_of("/remote.php/dav/files/me/R%26D%20notes/").as_deref(), Some("/R&D notes"));
        assert_eq!(dav.path_of("https://cloud.example.com/remote.php/dav/files/me/").as_deref(), Some("/"));
        assert_eq!(dav.path_of("/elsewhere/x"), None);
    }

    #[test]
    fn digest_answers_as_rfc_2617_shows() {
        // RFC 2617's example (MD5, qop=auth), with its cnonce.
        let ha1 = md5("Mufasa:testrealm@host.com:Circle Of Life");
        let ha2 = md5("GET:/dir/index.html");
        let response = md5(&format!("{ha1}:dcd98b7102dd2f0e8b11d0f600bfb0c093:00000001:0a4f113b:auth:{ha2}"));
        assert_eq!(response, "6629fae49393a05397450978507c4ef1");
    }
}
