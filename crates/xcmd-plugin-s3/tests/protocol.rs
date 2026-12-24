use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use xcmd_core::host::{HostEvent, PluginHost};
use xcmd_core::view::loader::{FileState, Loader};
use xcmd_core::view::source::{ByteSource, MemSource, PluginFile};
use xcmd_protocol::{code, op, Request, Response, MAX_READ_BYTES};

type Store = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;
type Requests = Arc<Mutex<Vec<(String, String, HashMap<String, String>)>>>;
type Uploads = Arc<Mutex<HashMap<String, Vec<u8>>>>;

struct FakeS3 {
    address: String,
    store: Store,
    requests: Requests,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    profile_dir: std::path::PathBuf,
}

impl FakeS3 {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let store = Arc::new(Mutex::new(BTreeMap::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let uploads = Arc::new(Mutex::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let data = store.clone();
        let recorded = requests.clone();
        let stopped = stop.clone();
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let profile_dir = std::env::temp_dir().join(format!(
            "xcmd-s3-profiles-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&profile_dir).unwrap();
        std::fs::write(
            profile_dir.join("config"),
            "[default]\nregion=us-east-1\n[profile other]\nregion=us-east-1\n",
        )
        .unwrap();
        std::fs::write(profile_dir.join("credentials"),
            "[default]\naws_access_key_id=test-default\naws_secret_access_key=test\n[other]\naws_access_key_id=test-other\naws_secret_access_key=test\n").unwrap();
        let thread = thread::spawn(move || {
            for connection in listener.incoming() {
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                serve(connection.unwrap(), &data, &recorded, &uploads);
            }
        });
        Self {
            address,
            store,
            requests,
            stop,
            thread: Some(thread),
            profile_dir,
        }
    }

    fn put(&self, key: &str, data: &[u8]) {
        self.store.lock().unwrap().insert(key.into(), data.into());
    }

    fn start(&self) -> PluginHost {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-s3"));
        cmd.env("XCMD_S3_ENDPOINT", format!("http://{}", self.address))
            .env("AWS_REGION", "us-east-1")
            .env("AWS_CONFIG_FILE", self.profile_dir.join("config"))
            .env(
                "AWS_SHARED_CREDENTIALS_FILE",
                self.profile_dir.join("credentials"),
            )
            .env("AWS_PROFILE", "other")
            .env("AWS_ACCESS_KEY_ID", "test-env")
            .env("AWS_SECRET_ACCESS_KEY", "test")
            .env("AWS_EC2_METADATA_DISABLED", "true");
        PluginHost::spawn(cmd, Arc::new(|| {})).expect("plugin starts")
    }
}

impl Drop for FakeS3 {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(&self.address);
        self.thread.take().unwrap().join().unwrap();
        std::fs::remove_file(self.profile_dir.join("config")).unwrap();
        std::fs::remove_file(self.profile_dir.join("credentials")).unwrap();
        std::fs::remove_dir(&self.profile_dir).unwrap();
    }
}

fn etag(data: &[u8]) -> String {
    format!(
        "\"{:x}\"",
        data.iter()
            .fold(0u64, |sum, b| sum.wrapping_mul(31).wrapping_add(*b as u64))
    )
}

#[test]
fn zip_range_fixture() {
    if std::env::var_os("XCMD_TEST_ZIP_RANGES").is_some() {
        println!();
        xcmd_plugin_zip::run(None).unwrap();
        std::process::exit(0);
    }
}

#[test]
fn zip_browsing_over_s3_fetches_only_pinned_ranges() {
    let filler = vec![19u8; 2 * 1024 * 1024];
    let mut bytes = Vec::new();
    {
        let mut writer = rawzip::ZipArchiveWriter::new(&mut bytes);
        for (name, data) in [("first.txt", b"first".as_slice()), ("padding.bin", filler.as_slice()), ("later.txt", b"later".as_slice()), ("more.bin", filler.as_slice())] {
            let (mut output, config) = writer.new_file(name).start().unwrap();
            let mut sink = config.wrap(&mut output);
            sink.write_all(data).unwrap();
            let (_, descriptor) = sink.finish().unwrap();
            output.finish(descriptor).unwrap();
        }
        writer.finish().unwrap();
    }
    let s3 = FakeS3::new();
    s3.put("archive.zip", &bytes);
    let source_host = Arc::new(s3.start());
    let cancelled = Arc::new(AtomicBool::new(false));
    let source = PluginFile::open(source_host, "/@default/bucket/archive.zip".into(), cancelled.clone()).unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "zip_range_fixture", "--nocapture", "--"]);
    command.env("XCMD_TEST_ZIP_RANGES", "1");
    let host = Arc::new(PluginHost::spawn_with_ranges(command, source, cancelled, Arc::new(|| {})).unwrap());
    let id = host.next_id();
    let mut replies = host.request(&Request::List { id, path: "/".into(), base: None }).unwrap();
    let mut found = false;
    loop {
        match replies.recv_timeout(Duration::from_secs(10)).unwrap() {
            Response::Items { items, .. } => found |= items.iter().any(|entry| entry.name == "first.txt"),
            Response::Done { .. } => break,
            Response::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
    assert!(found);
    let transferred = || -> u64 {
        s3.requests.lock().unwrap().iter().filter(|(method, path, _)| method == "GET" && path.split('?').next() == Some("/bucket/archive.zip"))
            .map(|(_, _, headers)| {
                assert_eq!(headers.get("if-match"), Some(&etag(&bytes)));
                let (start, end) = headers.get("range").unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                end.parse::<u64>().unwrap() - start.parse::<u64>().unwrap() + 1
            }).sum()
    };
    assert!(transferred() > 0 && transferred() < bytes.len() as u64 / 5);
    let mut first = PluginFile::open(host.clone(), "/first.txt".into(), Arc::new(AtomicBool::new(false))).unwrap();
    let mut data = [0; 5];
    first.read_at(0, &mut data).unwrap();
    assert_eq!(&data, b"first");
    assert!(transferred() < bytes.len() as u64 / 5);

    s3.put("archive.zip", b"changed");
    let mut later = PluginFile::open(host, "/later.txt".into(), Arc::new(AtomicBool::new(false))).unwrap();
    assert!(later.read_at(0, &mut data).is_err());
}

#[test]
fn zip_with_many_entries_uses_few_s3_range_requests() {
    let mut bytes = Vec::new();
    {
        let mut writer = rawzip::ZipArchiveWriter::new(&mut bytes);
        let (mut output, config) = writer.new_file("payload.bin").start().unwrap();
        let mut sink = config.wrap(&mut output);
        sink.write_all(&vec![19; 6 * 1024 * 1024]).unwrap();
        let (_, descriptor) = sink.finish().unwrap();
        output.finish(descriptor).unwrap();
        for index in 0..12_000 {
            let (mut output, config) = writer
                .new_file(format!("folder/file{index:05}.txt"))
                .start()
                .unwrap();
            let (_, descriptor) = config.wrap(&mut output).finish().unwrap();
            output.finish(descriptor).unwrap();
        }
        writer.finish().unwrap();
    }
    let s3 = FakeS3::new();
    s3.put("many.zip", &bytes);
    let cancelled = Arc::new(AtomicBool::new(false));
    let source = PluginFile::open(
        Arc::new(s3.start()),
        "/@default/bucket/many.zip".into(),
        cancelled.clone(),
    ).unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "zip_range_fixture", "--nocapture", "--"]);
    command.env("XCMD_TEST_ZIP_RANGES", "1");
    let _host =
        PluginHost::spawn_with_ranges(command, source, cancelled, Arc::new(|| {})).unwrap();
    let requests = s3.requests.lock().unwrap();
    let ranges: Vec<_> = requests
        .iter()
        .filter(|(method, path, _)| {
            method == "GET" && path.split('?').next() == Some("/bucket/many.zip")
        })
        .collect();
    println!("ZIP opening used {} S3 range requests", ranges.len());
    assert!(ranges.len() <= 7, "opening required {} S3 range requests", ranges.len());
    let revision = etag(&bytes);
    let transferred: u64 = ranges
        .iter()
        .map(|(_, _, headers)| {
            assert_eq!(headers.get("if-match"), Some(&revision));
            let (start, end) = headers
                .get("range")
                .unwrap()
                .strip_prefix("bytes=")
                .unwrap()
                .split_once('-')
                .unwrap();
            end.parse::<u64>().unwrap() - start.parse::<u64>().unwrap() + 1
        })
        .sum();
    assert!(transferred > 0 && transferred < bytes.len() as u64 / 3);
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn mock_size(key: &str, data: &[u8]) -> u64 {
    match key {
        "large" => 5 * 1024 * 1024 * 1024 + 1,
        "exact-limit" => 5 * 1024 * 1024 * 1024,
        _ => data.len() as u64,
    }
}

fn serve(mut stream: TcpStream, store: &Store, requests: &Requests, uploads: &Uploads) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut bytes = Vec::new();
    let header_end = loop {
        let mut buffer = [0; 4096];
        let count = stream.read(&mut buffer).unwrap();
        assert_ne!(count, 0);
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8(bytes[..header_end].to_vec()).unwrap();
    let mut lines = headers.lines();
    let mut request = lines.next().unwrap().split_whitespace();
    let method = request.next().unwrap();
    let uri = request.next().unwrap();
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    requests
        .lock()
        .unwrap()
        .push((method.into(), uri.into(), headers.clone()));
    let body_len = headers
        .get("content-length")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    while bytes.len() < header_end + body_len {
        let mut buffer = [0; 4096];
        let count = stream.read(&mut buffer).unwrap();
        assert_ne!(count, 0);
        bytes.extend_from_slice(&buffer[..count]);
    }
    let encoded_body = &bytes[header_end..header_end + body_len];
    let decoded;
    let body = if headers
        .get("content-encoding")
        .is_some_and(|v| v.contains("aws-chunked"))
    {
        let mut offset = 0;
        let mut result = Vec::new();
        loop {
            let end = offset
                + encoded_body[offset..]
                    .windows(2)
                    .position(|w| w == b"\r\n")
                    .unwrap();
            let line = std::str::from_utf8(&encoded_body[offset..end]).unwrap();
            let length = usize::from_str_radix(line.split(';').next().unwrap(), 16).unwrap();
            offset = end + 2;
            if length == 0 {
                break;
            }
            result.extend_from_slice(&encoded_body[offset..offset + length]);
            offset += length;
            assert_eq!(&encoded_body[offset..offset + 2], b"\r\n");
            offset += 2;
        }
        assert_eq!(
            headers
                .get("x-amz-decoded-content-length")
                .unwrap()
                .parse::<usize>()
                .unwrap(),
            result.len()
        );
        decoded = result;
        decoded.as_slice()
    } else {
        encoded_body
    };
    let (path, raw_query) = uri.split_once('?').unwrap_or((uri, ""));
    let path = urlencoding::decode(path).unwrap().into_owned();
    let query: HashMap<String, String> = raw_query
        .split('&')
        .filter_map(|s| s.split_once('='))
        .map(|(k, v)| (k.to_owned(), urlencoding::decode(v).unwrap().into_owned()))
        .collect();
    let key = path.strip_prefix("/bucket/").unwrap_or("");
    let mut extra = String::new();
    let mut data = store.lock().unwrap();
    let (status, response) = match (method, path.as_str()) {
        ("GET", "/") => (200, "<ListAllMyBucketsResult><Buckets><Bucket><Name>bucket</Name></Bucket></Buckets></ListAllMyBucketsResult>".to_owned()),
        ("HEAD", "/bucket" | "/bucket/") => {
            extra = "x-amz-bucket-region: us-west-2\r\nContent-Length: 0\r\n".into();
            (200, String::new())
        }
        ("GET", "/bucket" | "/bucket/") => {
            let prefix = query.get("prefix").map(String::as_str).unwrap_or("");
            if prefix == "slow/" {
                thread::sleep(Duration::from_secs(3));
            }
            let delimiter = query.get("delimiter").map(String::as_str);
            let mut rows = BTreeMap::new();
            for (key, value) in data.iter().filter(|(key, _)| key.starts_with(prefix)) {
                let suffix = &key[prefix.len()..];
                if delimiter == Some("/") && suffix.contains('/') {
                    let common = format!("{prefix}{}", &suffix[..=suffix.find('/').unwrap()]);
                    rows.insert(common, None);
                } else {
                    rows.insert(key.clone(), Some(value));
                }
            }
            let start: usize = query.get("continuation-token").and_then(|v| v.parse().ok()).unwrap_or(0);
            let max = query.get("max-keys").and_then(|v| v.parse::<usize>().ok()).unwrap_or(2).min(2);
            let end = (start + max).min(rows.len());
            let mut out = format!("<ListBucketResult><IsTruncated>{}</IsTruncated>", end < rows.len());
            if end < rows.len() {
                out.push_str(&format!("<NextContinuationToken>{end}</NextContinuationToken>"));
            }
            for (key, value) in rows.iter().skip(start).take(max) {
                let encoded = xml(&urlencoding::encode(key));
                match value {
                    None => out.push_str(&format!("<CommonPrefixes><Prefix>{encoded}</Prefix></CommonPrefixes>")),
                    Some(value) => out.push_str(&format!(
                        "<Contents><Key>{encoded}</Key><Size>{}</Size><ETag>{}</ETag><LastModified>2024-01-01T00:00:00.000Z</LastModified></Contents>",
                        mock_size(key, value), xml(&etag(value))
                    )),
                }
            }
            out.push_str("</ListBucketResult>");
            (200, out)
        }
        ("GET", _) if path.starts_with("/bucket/") && raw_query.starts_with("tagging") => {
            (200, "<Tagging><TagSet><Tag><Key>old</Key><Value>1</Value></Tag></TagSet></Tagging>".into())
        }
        ("PUT", _) if path.starts_with("/bucket/") && raw_query.starts_with("tagging") => {
            assert!(String::from_utf8_lossy(body).contains("<Key>env</Key>"));
            (200, String::new())
        }
        ("GET", _) if path.starts_with("/bucket/") => {
            if let Some(value) = data.get(key) {
                if headers.get("if-match") != Some(&etag(value)) {
                    let body = "<Error><Code>PreconditionFailed</Code><Message>Changed</Message></Error>";
                    let _ = write!(stream, "HTTP/1.1 412 test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                } else if key == "ignore-range" {
                    let _ = write!(stream, "HTTP/1.1 200 test\r\nContent-Length: {}\r\nETag: {}\r\nConnection: close\r\n\r\n", value.len(), etag(value));
                    let _ = stream.write_all(value);
                } else if value.is_empty() && !headers.contains_key("range") {
                    let _ = write!(stream, "HTTP/1.1 200 test\r\nContent-Length: 0\r\nETag: {}\r\nConnection: close\r\n\r\n", etag(value));
                } else {
                    let range = headers.get("range").unwrap().strip_prefix("bytes=").unwrap();
                    let (start, end) = range.split_once('-').unwrap();
                    let start: usize = start.parse().unwrap();
                    let end: usize = end.parse().unwrap();
                    let body = &value[start..=end];
                    let _ = write!(stream, "HTTP/1.1 206 test\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nETag: {}\r\nConnection: close\r\n\r\n", body.len(), value.len(), etag(value));
                    let _ = stream.write_all(body);
                }
            } else {
                let _ = write!(stream, "HTTP/1.1 404 test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
            return;
        }
        ("HEAD", _) if path.starts_with("/bucket/") => match data.get(key) {
            Some(value) => {
                if key == "slow.txt" {
                    thread::sleep(Duration::from_secs(3));
                }
                if headers.get("if-match").is_some_and(|expected| *expected != etag(value)) {
                    return {
                        let _ = write!(stream, "HTTP/1.1 412 test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    };
                }
                extra = format!("ETag: {}\r\nContent-Length: {}\r\nLast-Modified: Mon, 01 Jan 2024 00:00:00 GMT\r\n", etag(value), mock_size(key, value));
                if key == "race.zip" && headers.contains_key("if-match") {
                    data.insert(key.to_owned(), b"concurrent".to_vec());
                }
                (200, String::new())
            }
            None => (404, String::new()),
        },
        ("POST", _) if path.starts_with("/bucket/") && raw_query.starts_with("uploads") => {
            (200, "<InitiateMultipartUploadResult><Bucket>bucket</Bucket><Key>dest/large</Key><UploadId>upload</UploadId></InitiateMultipartUploadResult>".into())
        }
        ("PUT", _) if path.starts_with("/bucket/") && query.contains_key("uploadId") => {
            if key == "dest/fail-upload.bin" {
                (403, "<Error><Code>AccessDenied</Code><Message>Upload denied</Message></Error>".into())
            } else if headers.contains_key("x-amz-copy-source") {
                assert!(headers.contains_key("x-amz-copy-source-if-match"));
                assert!(headers.contains_key("x-amz-copy-source-range"));
                (200, "<CopyPartResult><ETag>&quot;part&quot;</ETag></CopyPartResult>".into())
            } else {
                uploads.lock().unwrap().entry(key.to_owned()).or_default().extend_from_slice(body);
                extra = "ETag: \"part\"\r\n".into();
                (200, String::new())
            }
        }
        ("POST", _) if path.starts_with("/bucket/") && query.contains_key("uploadId") => {
            let existing = data.get(key);
            let precondition_ok = headers.get("if-none-match").map_or(true, |_| existing.is_none())
                && headers.get("if-match").map_or(true, |expected| existing.is_some_and(|v| etag(v) == *expected));
            assert!(headers.contains_key("if-none-match") || headers.contains_key("if-match"));
            if precondition_ok {
                let value = uploads.lock().unwrap().remove(key).unwrap_or_else(|| data.get("large").unwrap().clone());
                data.insert(key.to_owned(), value);
                (200, "<CompleteMultipartUploadResult><ETag>&quot;complete&quot;</ETag></CompleteMultipartUploadResult>".into())
            } else {
                (412, "<Error><Code>PreconditionFailed</Code><Message>Changed</Message></Error>".into())
            }
        }
        ("PUT", _) if path.starts_with("/bucket/") => {
            let source = headers.get("x-amz-copy-source").map(|source| {
                let source = urlencoding::decode(source).unwrap().into_owned();
                source.strip_prefix("/bucket/").unwrap().to_owned()
            });
            let existing = data.get(key);
            assert!(headers.contains_key("if-none-match") || headers.contains_key("if-match"));
            let precondition_ok = headers.get("if-none-match").map_or(true, |_| existing.is_none())
                && headers.get("if-match").map_or(true, |expected| existing.is_some_and(|v| etag(v) == *expected));
            let source_value = source.as_ref().and_then(|source| data.get(source)).cloned();
            let source_ok = match &source_value {
                Some(value) => headers.get("x-amz-copy-source-if-match").is_some_and(|expected| *expected == etag(value)),
                None => source.is_none(),
            };
            if !precondition_ok || !source_ok {
                (412, "<Error><Code>PreconditionFailed</Code><Message>Changed</Message></Error>".into())
            } else {
                let value = source_value.unwrap_or_else(|| body.to_vec());
                let tag = etag(&value);
                data.insert(key.to_owned(), value);
                extra = format!("ETag: {tag}\r\n");
                (200, format!("<CopyObjectResult><ETag>{}</ETag></CopyObjectResult>", xml(&tag)))
            }
        }
        ("DELETE", _) if path.starts_with("/bucket/") && query.contains_key("uploadId") => {
            uploads.lock().unwrap().remove(key);
            (204, String::new())
        }
        ("DELETE", _) if path.starts_with("/bucket/") => {
            let matches = data.get(key).is_some_and(|value| {
                headers.get("if-match").is_some_and(|expected| *expected == etag(value))
            });
            if matches {
                data.remove(key);
                (204, String::new())
            } else {
                (412, "<Error><Code>PreconditionFailed</Code><Message>Changed</Message></Error>".into())
            }
        }
        _ => (500, format!("<Error><Code>Unexpected</Code><Message>{method} {}</Message></Error>", xml(uri))),
    };
    let length = if method == "HEAD" && !extra.is_empty() {
        String::new()
    } else {
        format!("Content-Length: {}\r\n", response.len())
    };
    let _ = write!(stream, "HTTP/1.1 {status} test\r\nContent-Type: application/xml\r\n{length}{extra}Connection: close\r\n\r\n{response}");
}

fn collect(host: &PluginHost, id: u64, answer: Option<&str>) -> Vec<Response> {
    let until = Instant::now() + Duration::from_secs(30);
    let mut result = Vec::new();
    while Instant::now() < until {
        match host.wait(Duration::from_millis(100)) {
            Some(HostEvent::Response(response)) if response.id() == id => {
                if let Response::Ask { q, .. } = &response {
                    host.send(&Request::Answer {
                        id: host.next_id(),
                        target: id,
                        q: *q,
                        choice: answer.expect("unexpected question").into(),
                        all: false,
                    })
                    .unwrap();
                }
                let done = matches!(response, Response::Done { .. } | Response::Error { .. } | Response::WriteReady { .. });
                result.push(response);
                if done {
                    return result;
                }
            }
            Some(HostEvent::Exited) => panic!("plugin exited"),
            _ => {}
        }
    }
    panic!("timed out waiting for {id}: {result:?}");
}

fn request(
    host: &PluginHost,
    make: impl FnOnce(u64) -> Request,
    answer: Option<&str>,
) -> Vec<Response> {
    let id = host.next_id();
    host.send(&make(id)).unwrap();
    collect(host, id, answer)
}

fn success(responses: &[Response]) {
    assert!(
        matches!(responses.last(), Some(Response::Done { .. })),
        "{responses:?}"
    );
}

#[test]
fn conditional_removal_preserves_changed_files_and_nonempty_folders() {
    let s3 = FakeS3::new();
    s3.put("file", b"before");
    s3.put("empty/", b"");
    s3.put("populated/", b"");
    s3.put("populated/child", b"child");
    s3.put("marker/", b"marker data");
    let host = s3.start();
    assert!(host.info.supports(op::REMOVE_IF_REVISION));

    let wildcard = request(&host, |id| Request::RemoveIfRevision {
        id, path: "/@default/bucket/file".into(), revision: "*".into(),
    }, None);
    assert!(matches!(wildcard.last(), Some(Response::Error { .. })));
    assert_eq!(s3.store.lock().unwrap()["file"], b"before");
    s3.put("file", b"after");
    let stale = request(&host, |id| Request::RemoveIfRevision {
        id, path: "/@default/bucket/file".into(), revision: etag(b"before"),
    }, None);
    assert!(matches!(stale.last(), Some(Response::Error { .. })));
    assert_eq!(s3.store.lock().unwrap()["file"], b"after");
    success(&request(&host, |id| Request::RemoveIfRevision {
        id, path: "/@default/bucket/file".into(), revision: etag(b"after"),
    }, None));
    success(&request(&host, |id| Request::RemoveEmptyDir {
        id, path: "/@default/bucket/empty".into(),
    }, None));
    for folder in ["populated", "marker"] {
        let response = request(&host, |id| Request::RemoveEmptyDir {
            id, path: format!("/@default/bucket/{folder}"),
        }, None);
        assert!(matches!(response.last(), Some(Response::Error { .. })), "{response:?}");
    }
    let store = s3.store.lock().unwrap();
    assert!(!store.contains_key("file"));
    assert!(!store.contains_key("empty/"));
    assert!(store.contains_key("populated/child"));
    assert_eq!(store["marker/"], b"marker data");
}

#[test]
fn staged_writes_are_conditional_and_reject_invalid_sequences() {
    let s3 = FakeS3::new();
    s3.put("old.zip", b"old");
    s3.put("race.zip", b"old");
    let host = s3.start();
    assert!(host.info.supports(op::WRITE));

    let begin = |path: &str, size, revision: Option<String>| {
        let id = host.next_id();
        host.send(&Request::WriteBegin {
            id,
            path: format!("/@default/bucket/{path}"),
            size,
            revision,
            mtime: None,
        })
        .unwrap();
        assert!(matches!(collect(&host, id, None).last(), Some(Response::WriteReady { offset: 0, .. })));
        id
    };
    let chunk = |target, offset, data: &str| {
        host.send(&Request::WriteChunk { id: target, offset, data: data.into() }).unwrap();
        collect(&host, target, None)
    };
    let commit = |target| {
        host.send(&Request::WriteCommit { id: target, progress: false }).unwrap();
        collect(&host, target, None)
    };
    let abort = |target| {
        host.send(&Request::WriteAbort { id: target }).unwrap();
        collect(&host, target, None)
    };

    let id = begin("old.zip", 3, Some(etag(b"old")));
    assert!(matches!(
        chunk(id, 0, "not base64").last(),
        Some(Response::Error { .. })
    ));
    let id = begin("old.zip", 3, Some(etag(b"old")));
    assert!(matches!(
        chunk(id, 0, "").last(),
        Some(Response::Error { .. })
    ));
    let id = begin("old.zip", 3, Some(etag(b"old")));
    assert!(matches!(
        chunk(id, 1, "bmV3").last(),
        Some(Response::Error { .. })
    ));
    let id = begin("old.zip", 3, Some(etag(b"old")));
    assert!(matches!(commit(id).last(), Some(Response::Error { .. })));
    let id = begin("old.zip", 3, Some(etag(b"old")));
    assert!(matches!(chunk(id, 0, "bmV3").last(), Some(Response::WriteReady { offset: 3, .. })));
    success(&commit(id));
    assert_eq!(s3.store.lock().unwrap().get("old.zip").unwrap(), b"new");

    let id = begin("race.zip", 3, Some(etag(b"old")));
    assert!(matches!(chunk(id, 0, "bmV3").last(), Some(Response::WriteReady { offset: 3, .. })));
    assert!(
        matches!(commit(id).last(), Some(Response::Error { code: Some(code), .. }) if code == xcmd_protocol::code::EXISTS)
    );
    assert_eq!(
        s3.store.lock().unwrap().get("race.zip").unwrap(),
        b"concurrent"
    );

    let id = begin("old.zip", 0, Some(etag(b"old")));
    assert!(matches!(commit(id).last(), Some(Response::Error { .. })));
    assert_eq!(s3.store.lock().unwrap().get("old.zip").unwrap(), b"new");

    let id = begin("created", 0, None);
    success(&commit(id));
    assert_eq!(s3.store.lock().unwrap().get("created").unwrap(), b"");
    let id = begin("created", 0, None);
    assert!(matches!(commit(id).last(), Some(Response::Error { .. })));

    let id = begin("aborted", 3, None);
    assert!(matches!(chunk(id, 0, "bmV3").last(), Some(Response::WriteReady { offset: 3, .. })));
    success(&abort(id));
    assert!(matches!(commit(id).last(), Some(Response::Error { .. })));
    assert!(!s3.store.lock().unwrap().contains_key("aborted"));
}

#[test]
fn staged_writes_use_conditional_multipart_completion() {
    let s3 = FakeS3::new();
    s3.put("large.zip", b"old");
    let host = s3.start();
    let size = 16 * 1024 * 1024 + 17;
    let transaction = host.next_id();
    host.send(&Request::WriteBegin {
        id: transaction,
        path: "/@default/bucket/large.zip".into(),
        size: size as u64,
        revision: Some(etag(b"old")),
        mtime: None,
    })
    .unwrap();
    assert!(matches!(collect(&host, transaction, None).last(), Some(Response::WriteReady { offset: 0, .. })));
    let contents = vec![37u8; size];
    for (index, bytes) in contents
        .chunks(xcmd_protocol::MAX_WRITE_BYTES as usize)
        .enumerate()
    {
        let offset = (index as u64) * xcmd_protocol::MAX_WRITE_BYTES;
        host.send(&Request::WriteChunk { id: transaction, offset, data: STANDARD.encode(bytes) }).unwrap();
        assert!(matches!(collect(&host, transaction, None).last(), Some(Response::WriteReady { offset: actual, .. }) if *actual == offset + bytes.len() as u64));
    }
    host.send(&Request::WriteCommit { id: transaction, progress: true }).unwrap();
    let committed = collect(&host, transaction, None);
    success(&committed);
    // Told how much was uploaded, after its first part of 16 MiB.
    let told = |r: &Response| matches!(r, Response::Progress { bytes, total_bytes: Some(total), .. } if *bytes == 16 << 20 && *total == size as u64);
    assert!(committed.iter().any(told), "{committed:?}");
    assert_eq!(
        s3.store.lock().unwrap().get("large.zip").unwrap(),
        &contents
    );
    assert!(s3
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|(method, uri, headers)| {
            method == "POST"
                && uri.contains("uploadId=")
                && headers.get("if-match") == Some(&etag(b"old"))
        }));
}

#[test]
fn host_streams_conditional_writes_and_aborts_failed_sources() {
    let s3 = FakeS3::new();
    s3.put("file", b"before");
    let host = Arc::new(s3.start());
    let cancelled = AtomicBool::new(false);
    let mut source = MemSource(vec![5; xcmd_protocol::MAX_WRITE_BYTES as usize + 19]);
    xcmd_core::transfer::write(
        &host, "/@default/bucket/file", Some(&etag(b"before")), &mut source, &cancelled,
    ).unwrap();
    assert_eq!(s3.store.lock().unwrap()["file"], source.0);
    let mut source = MemSource(b"unexpected".to_vec());
    assert!(xcmd_core::transfer::write(
        &host, "/@default/bucket/file", Some(&etag(b"before")), &mut source, &cancelled,
    ).is_err());
    assert_ne!(s3.store.lock().unwrap()["file"], source.0);

    struct ShortSource;
    impl ByteSource for ShortSource {
        fn len(&self) -> u64 { 1 }
        fn read_at(&mut self, _: u64, _: &mut [u8]) -> std::io::Result<usize> { Ok(0) }
    }
    let error = xcmd_core::transfer::write(
        &host, "/@default/bucket/failed", None, &mut ShortSource, &cancelled,
    ).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    assert!(!s3.store.lock().unwrap().contains_key("failed"));

    struct CancellingSource<'a>(&'a AtomicBool);
    impl ByteSource for CancellingSource<'_> {
        fn len(&self) -> u64 { 1 }
        fn read_at(&mut self, _: u64, buffer: &mut [u8]) -> std::io::Result<usize> {
            buffer[0] = 9;
            self.0.store(true, Ordering::Release);
            Ok(1)
        }
    }
    let cancelled = AtomicBool::new(false);
    let error = xcmd_core::transfer::write(
        &host, "/@default/bucket/cancelled", None, &mut CancellingSource(&cancelled), &cancelled,
    ).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
    assert!(!s3.store.lock().unwrap().contains_key("cancelled"));
}

#[test]
fn roots_list_profiles_and_use_the_selected_credentials() {
    let s3 = FakeS3::new();
    let host = s3.start();
    let roots = request(&host, |id| Request::Roots { id }, None);
    success(&roots);
    assert!(
        s3.requests.lock().unwrap().is_empty(),
        "listing profiles must not contact S3"
    );
    let items = roots
        .iter()
        .find_map(|r| match r {
            Response::Roots { group, path, items, .. } => {
                assert_eq!(group, "AWS S3");
                assert_eq!(path.as_deref(), Some(""));
                Some(items)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(host.info.home, "");
    assert_eq!(host.info.root_name.as_deref(), Some("AWS S3"));
    assert_eq!(host.info.root_icon.as_deref(), Some(xcmd_protocol::root_icon::BUCKET));
    for path in ["", "/"] {
        let listing = request(&host, |id| Request::List { id, path: path.into(), base: None }, None);
        success(&listing);
        assert!(listing.iter().any(|r| matches!(r, Response::Location { path, parent: None, .. } if path.is_empty())));
        assert!(listing.iter().any(|r| matches!(r, Response::Items { items, .. } if items.iter().any(|i| i.name == "@default"))));
    }
    assert_eq!(
        items
            .iter()
            .map(|r| (r.name.as_str(), r.path.as_str()))
            .collect::<Vec<_>>(),
        [("default", "/@default"), ("other", "/@other")]
    );
    for profile in ["default", "other"] {
        let listing = request(
            &host,
            |id| Request::List {
                id,
                path: format!("/@{profile}"),
                base: None,
            },
            None,
        );
        success(&listing);
        assert!(listing.iter().any(|r| matches!(r, Response::Location { parent: Some(parent), .. } if parent.is_empty())));
        assert!(listing.iter().any(|r| matches!(r, Response::Items { items, .. } if items.iter().any(|i| i.name == "bucket"))));
    }
    let requests = s3.requests.lock().unwrap();
    let credentials: Vec<_> = requests
        .iter()
        .filter(|(method, path, _)| method == "GET" && path.split('?').next() == Some("/"))
        .map(|(_, _, headers)| headers.get("authorization").unwrap())
        .collect();
    assert!(
        credentials
            .iter()
            .any(|auth| auth.contains("Credential=test-default/")),
        "{credentials:?}"
    );
    assert!(
        credentials
            .iter()
            .any(|auth| auth.contains("Credential=test-other/")),
        "{credentials:?}"
    );
    assert!(credentials
        .iter()
        .all(|auth| !auth.contains("Credential=test-env/")));
}

#[test]
fn copies_and_moves_across_profiles_using_source_and_destination_credentials() {
    let s3 = FakeS3::new();
    s3.put("src/binary", b"\x00\xffhello");
    s3.put("src/empty", b"");
    s3.put("src/folder/", b"marker");
    s3.put("src/folder/item", b"nested");
    s3.put("dest/", b"");
    let host = s3.start();
    success(&request(
        &host,
        |id| Request::Copy {
            id,
            path: "/@default/bucket/src".into(),
            names: vec!["binary".into(), "empty".into()],
            dst: "/@other/bucket/dest".into(),
            rename_to: None,
            move_items: false,
        },
        None,
    ));
    assert_eq!(
        s3.store.lock().unwrap().get("dest/binary").unwrap(),
        b"\x00\xffhello"
    );
    assert_eq!(s3.store.lock().unwrap().get("dest/empty").unwrap(), b"");
    success(&request(
        &host,
        |id| Request::Copy {
            id,
            path: "/@default/bucket/src".into(),
            names: vec!["folder".into()],
            dst: "/@other/bucket/dest".into(),
            rename_to: None,
            move_items: false,
        },
        None,
    ));
    assert_eq!(
        s3.store.lock().unwrap().get("dest/folder/").unwrap(),
        b"marker"
    );
    assert_eq!(
        s3.store.lock().unwrap().get("dest/folder/item").unwrap(),
        b"nested"
    );
    let requests = s3.requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .any(|(method, path, headers)| method == "GET"
                && path.split('?').next() == Some("/bucket/src/binary")
                && headers["authorization"].contains("Credential=test-default/")
                && headers.contains_key("if-match")),
        "{requests:?}"
    );
    assert!(requests
        .iter()
        .any(|(method, path, headers)| method == "PUT"
            && path.split('?').next() == Some("/bucket/dest/binary")
            && headers["authorization"].contains("Credential=test-other/")
            && headers.get("if-none-match").is_some()));
    drop(requests);
    success(&request(
        &host,
        |id| Request::Copy {
            id,
            path: "/@other/bucket/dest".into(),
            names: vec!["binary".into()],
            dst: "/@default/bucket/src".into(),
            rename_to: Some("moved".into()),
            move_items: true,
        },
        None,
    ));
    let store = s3.store.lock().unwrap();
    assert!(!store.contains_key("dest/binary"));
    assert_eq!(store.get("src/moved").unwrap(), b"\x00\xffhello");
}

#[test]
fn transfers_large_objects_across_profiles_with_multipart_upload() {
    let s3 = FakeS3::new();
    let bytes = vec![0xA5; 16 * 1024 * 1024 + 5];
    s3.put("src/large.bin", &bytes);
    s3.put("dest/", b"");
    let host = s3.start();
    success(&request(
        &host,
        |id| Request::Copy {
            id,
            path: "/@default/bucket/src".into(),
            names: vec!["large.bin".into()],
            dst: "/@other/bucket/dest".into(),
            rename_to: None,
            move_items: false,
        },
        None,
    ));
    assert_eq!(
        s3.store.lock().unwrap().get("dest/large.bin").unwrap(),
        &bytes
    );
    let requests = s3.requests.lock().unwrap();
    let parts: Vec<_> = requests
        .iter()
        .filter(|(method, path, _)| method == "PUT" && path.contains("uploadId="))
        .collect();
    assert_eq!(parts.len(), 2);
    assert!(parts
        .iter()
        .all(|(_, _, headers)| headers["authorization"].contains("Credential=test-other/")));
}

#[test]
fn failed_cross_profile_multipart_move_aborts_and_keeps_source() {
    let s3 = FakeS3::new();
    s3.put("src/fail-upload.bin", &vec![0xA5; 16 * 1024 * 1024 + 1]);
    s3.put("dest/", b"");
    let host = s3.start();
    let responses = request(
        &host,
        |id| Request::Copy {
            id,
            path: "/@default/bucket/src".into(),
            names: vec!["fail-upload.bin".into()],
            dst: "/@other/bucket/dest".into(),
            rename_to: None,
            move_items: true,
        },
        None,
    );
    assert_eq!(
        responses.last().unwrap().error_code(),
        Some(code::ACCESS_DENIED)
    );
    let requests = s3.requests.lock().unwrap();
    assert!(requests
        .iter()
        .any(|(method, path, headers)| method == "DELETE"
            && path.contains("uploadId=")
            && headers["authorization"].contains("Credential=test-other/")));
    drop(requests);
    let data = s3.store.lock().unwrap();
    assert!(data.contains_key("src/fail-upload.bin"));
    assert!(!data.contains_key("dest/fail-upload.bin"));
}

#[test]
fn no_profiles_returns_an_empty_menu_without_contacting_s3() {
    let s3 = FakeS3::new();
    std::fs::write(s3.profile_dir.join("config"), "").unwrap();
    std::fs::write(s3.profile_dir.join("credentials"), "").unwrap();
    let host = s3.start();
    let roots = request(&host, |id| Request::Roots { id }, None);
    success(&roots);
    assert!(roots
        .iter()
        .any(|r| matches!(r, Response::Roots { items, .. } if items.is_empty())));
    assert!(s3.requests.lock().unwrap().is_empty());
}

#[test]
fn profile_paths_encode_names_and_reject_unknown_profiles() {
    let s3 = FakeS3::new();
    std::fs::write(
        s3.profile_dir.join("config"),
        "[profile work@team]\nregion=us-east-1\n",
    )
    .unwrap();
    std::fs::write(
        s3.profile_dir.join("credentials"),
        "[work@team]\naws_access_key_id=test-work\naws_secret_access_key=test\n",
    )
    .unwrap();
    let host = s3.start();
    let roots = request(&host, |id| Request::Roots { id }, None);
    assert!(roots
        .iter()
        .any(|r| matches!(r, Response::Roots { items, .. }
        if items.iter().any(|item| item.name == "work@team" && item.path == "/@work%40team"))));
    success(&request(
        &host,
        |id| Request::List {
            id,
            path: "/@work%40team".into(),
            base: None,
        },
        None,
    ));
    let unknown = request(
        &host,
        |id| Request::List {
            id,
            path: "/@missing".into(),
            base: None,
        },
        None,
    );
    assert_eq!(unknown.last().unwrap().error_code(), Some(code::NOT_FOUND));
}

#[test]
fn cross_profile_move_preserves_both_objects_if_destination_changes() {
    let s3 = FakeS3::new();
    s3.put("source", b"source");
    s3.put("dest/", b"");
    s3.put("dest/source", b"existing");
    let host = s3.start();
    let id = host.next_id();
    host.send(&Request::Copy {
        id,
        path: "/@default/bucket".into(),
        names: vec!["source".into()],
        dst: "/@other/bucket/dest".into(),
        rename_to: None,
        move_items: true,
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let q = loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for overwrite question"
        );
        match host.wait(Duration::from_millis(100)) {
            Some(HostEvent::Response(Response::Ask {
                id: question_id, q, ..
            })) if question_id == id => break q,
            Some(HostEvent::Response(Response::Error { message, .. })) => panic!("{message}"),
            Some(HostEvent::Exited) => panic!("plugin exited"),
            _ => {}
        }
    };
    s3.put("dest/source", b"changed");
    host.send(&Request::Answer {
        id: host.next_id(),
        target: id,
        q,
        choice: "overwrite".into(),
        all: false,
    })
    .unwrap();
    assert_eq!(
        collect(&host, id, None).last().unwrap().error_code(),
        Some(code::EXISTS)
    );
    let data = s3.store.lock().unwrap();
    assert_eq!(data.get("source").unwrap(), b"source");
    assert_eq!(data.get("dest/source").unwrap(), b"changed");
}

#[test]
fn cross_profile_move_does_not_delete_a_shared_source_and_destination() {
    let s3 = FakeS3::new();
    s3.put("file", b"data");
    let host = s3.start();
    let responses = request(
        &host,
        |id| Request::Copy {
            id,
            path: "/@default/bucket".into(),
            names: vec!["file".into()],
            dst: "/@other/bucket".into(),
            rename_to: None,
            move_items: true,
        },
        None,
    );
    assert_eq!(
        responses.last().unwrap().error_code(),
        Some(code::INVALID_PATH)
    );
    assert_eq!(s3.store.lock().unwrap().get("file").unwrap(), b"data");
}

#[test]
fn views_remote_ranges_and_detects_changes() {
    let s3 = FakeS3::new();
    let bytes: Vec<u8> = (0..MAX_READ_BYTES as usize + 100)
        .map(|i| (i % 251) as u8)
        .collect();
    s3.put("file.bin", &bytes);
    s3.put("empty", b"");
    s3.put("ignore-range", b"abcdef");
    let host = Arc::new(s3.start());
    assert!(host.info.ops.iter().any(|op| op == op::READ));
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut file = PluginFile::open(
        host.clone(),
        "/@default/bucket/file.bin".into(),
        cancelled.clone(),
    )
    .unwrap();
    assert_eq!(file.len(), bytes.len() as u64);
    let mut buf = vec![0; bytes.len()];
    assert_eq!(file.read_at(0, &mut buf).unwrap(), bytes.len());
    assert_eq!(buf, bytes);
    let ranges: Vec<_> = s3
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(method, _, headers)| {
            (method == "GET")
                .then(|| headers.get("range").cloned())
                .flatten()
        })
        .collect();
    assert_eq!(
        ranges,
        [
            format!("bytes=0-{}", MAX_READ_BYTES - 1),
            format!("bytes={}-{}", MAX_READ_BYTES, bytes.len() - 1)
        ]
    );
    let empty = PluginFile::open(
        host.clone(),
        "/@default/bucket/empty".into(),
        cancelled.clone(),
    )
    .unwrap();
    assert_eq!(empty.len(), 0);
    assert!(PluginFile::open(
        host.clone(),
        "/@default/bucket/missing".into(),
        cancelled.clone()
    )
    .is_err());
    let mut ignored = PluginFile::open(
        host.clone(),
        "/@default/bucket/ignore-range".into(),
        cancelled.clone(),
    )
    .unwrap();
    assert!(ignored
        .read_at(0, &mut [0; 1])
        .unwrap_err()
        .to_string()
        .contains("range"));
    s3.put("file.bin", b"changed");
    let error = file.read_at(0, &mut [0; 1]).unwrap_err();
    assert!(error.to_string().contains("changed"), "{error}");
    cancelled.store(true, Ordering::Release);
    assert_eq!(
        file.read_at(0, &mut [0; 1]).unwrap_err().kind(),
        std::io::ErrorKind::Interrupted
    );
}

#[test]
fn remote_loader_reads_and_routes_other_requests() {
    let s3 = FakeS3::new();
    s3.put("notes.txt", b"hello from s3\n");
    let host = Arc::new(s3.start());
    let loader = Loader::new(Arc::new(|| {}));
    let view = loader.open_remote("/@default/bucket/notes.txt".into(), host.clone());
    let roots = request(&host, |id| Request::Roots { id }, None);
    success(&roots);
    let deadline = Instant::now() + Duration::from_secs(10);
    while view.is_opening() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(&*view.state(), FileState::Open { .. }));
    assert_eq!(
        loader
            .read(&view, 0, 100)
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap(),
        b"hello from s3\n"
    );
}

#[test]
fn abandoning_a_slow_remote_open_does_not_block_the_next_file() {
    let s3 = FakeS3::new();
    s3.put("slow.txt", b"slow");
    let host = Arc::new(s3.start());
    let loader = Loader::new(Arc::new(|| {}));
    let remote = loader.open_remote("/@default/bucket/slow.txt".into(), host);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !s3
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|(method, path, _)| method == "HEAD" && path == "/bucket/slow.txt")
    {
        assert!(Instant::now() < deadline, "remote read did not start");
        thread::sleep(Duration::from_millis(5));
    }
    let path = std::env::temp_dir().join(format!("xcmd-s3-cancel-{}.txt", std::process::id()));
    std::fs::write(&path, "local").unwrap();
    let local = loader.open(path.clone());
    let deadline = Instant::now() + Duration::from_secs(2);
    while local.is_opening() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        matches!(&*local.state(), FileState::Open { .. }),
        "local file was blocked by the remote request"
    );
    assert!(matches!(&*remote.state(), FileState::Failed(_)));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn rejects_invalid_read_requests() {
    let s3 = FakeS3::new();
    let host = s3.start();
    for (offset, length, revision) in [(0, MAX_READ_BYTES + 1, None), (1, 0, None), (0, 1, None)] {
        let responses = request(
            &host,
            |id| Request::Read {
                id,
                path: "/@default/bucket/file".into(),
                offset,
                length,
                revision,
            },
            None,
        );
        assert!(
            matches!(responses.last(), Some(Response::Error { .. })),
            "{responses:?}"
        );
    }
}

#[test]
fn browses_and_mutates_an_s3_compatible_store() {
    let s3 = FakeS3::new();
    s3.put("one.txt", b"one");
    s3.put("two.txt", b"two");
    s3.put("folder/nested.txt", b"nested");
    s3.put("dest/", b"");
    let host = s3.start();
    assert!(!host.info.local);
    let root = request(
        &host,
        |id| Request::List {
            id,
            path: "/@default".into(),
            base: None,
        },
        None,
    );
    success(&root);
    assert!(root.iter().any(|r| matches!(r, Response::Items { items, .. } if items.iter().any(|i| i.name == "bucket" && i.is_dir()))));
    let list = request(
        &host,
        |id| Request::List {
            id,
            path: "/@default/bucket".into(),
            base: None,
        },
        None,
    );
    success(&list);
    let entries: Vec<_> = list
        .iter()
        .flat_map(|r| match r {
            Response::Items { items, .. } => items.as_slice(),
            _ => &[],
        })
        .collect();
    assert_eq!(entries.len(), 4);
    assert!(entries
        .iter()
        .any(|entry| entry.name == "folder" && entry.is_dir()));
    assert!(entries
        .iter()
        .any(|entry| entry.name == "one.txt" && entry.value(0).as_i64() == Some(3)));

    success(&request(
        &host,
        |id| Request::Mkdir {
            id,
            path: "/@default/bucket".into(),
            name: "new/sub".into(),
        },
        None,
    ));
    success(&request(
        &host,
        |id| Request::Rename {
            id,
            path: "/@default/bucket".into(),
            name: "one.txt".into(),
            to: "renamed.txt".into(),
        },
        None,
    ));
    success(&request(
        &host,
        |id| Request::Copy {
            id,
            path: "/@default/bucket".into(),
            names: vec!["folder".into()],
            dst: "/@default/bucket/dest".into(),
            rename_to: None,
            move_items: false,
        },
        None,
    ));
    success(&request(
        &host,
        |id| Request::Copy {
            id,
            path: "/@default/bucket".into(),
            names: vec!["renamed.txt".into()],
            dst: "/@default/bucket/dest".into(),
            rename_to: None,
            move_items: true,
        },
        None,
    ));
    success(&request(
        &host,
        |id| Request::Delete {
            id,
            path: "/@default/bucket".into(),
            names: vec!["folder".into()],
            trash: false,
        },
        None,
    ));
    let store = s3.store.lock().unwrap();
    assert!(!store.contains_key("one.txt") && !store.contains_key("renamed.txt"));
    assert!(!store.contains_key("folder/nested.txt"));
    assert_eq!(store.get("dest/renamed.txt").unwrap(), b"one");
    assert_eq!(store.get("dest/folder/nested.txt").unwrap(), b"nested");
    assert!(store.contains_key("new/sub/"));
}

#[test]
fn refuses_ambiguous_names_and_respects_overwrite_answers() {
    let s3 = FakeS3::new();
    s3.put("source", b"source");
    s3.put("dest/", b"");
    s3.put("dest/source", b"existing");
    s3.put("collision", b"file");
    s3.put("collision/child", b"child");
    let host = s3.start();
    let listing = request(
        &host,
        |id| Request::List {
            id,
            path: "/@default/bucket".into(),
            base: None,
        },
        None,
    );
    assert!(matches!(listing.last(), Some(Response::Error { .. })));
    let rename = request(
        &host,
        |id| Request::Rename {
            id,
            path: "/@default/bucket".into(),
            name: "collision".into(),
            to: "other".into(),
        },
        None,
    );
    assert!(matches!(rename.last(), Some(Response::Error { .. })));
    let copy = |id| Request::Copy {
        id,
        path: "/@default/bucket".into(),
        names: vec!["source".into()],
        dst: "/@default/bucket/dest".into(),
        rename_to: None,
        move_items: false,
    };
    success(&request(&host, copy, Some("skip")));
    assert_eq!(
        s3.store.lock().unwrap().get("dest/source").unwrap(),
        b"existing"
    );
    success(&request(&host, copy, Some("overwrite")));
    assert_eq!(
        s3.store.lock().unwrap().get("dest/source").unwrap(),
        b"source"
    );
    let trash = request(
        &host,
        |id| Request::Delete {
            id,
            path: "/@default/bucket".into(),
            names: vec!["source".into()],
            trash: true,
        },
        None,
    );
    assert_eq!(trash.last().unwrap().error_code(), Some(code::UNSUPPORTED));
}

#[test]
fn copies_large_objects_with_conditional_multipart_and_bucket_region() {
    let s3 = FakeS3::new();
    s3.put("large", b"large");
    s3.put("exact-limit", b"exact");
    s3.put("dest/", b"");
    let host = s3.start();
    success(&request(
        &host,
        |id| Request::Copy {
            id,
            path: "/@default/bucket".into(),
            names: vec!["large".into(), "exact-limit".into()],
            dst: "/@default/bucket/dest".into(),
            rename_to: None,
            move_items: false,
        },
        None,
    ));
    let calls = s3.requests.lock().unwrap();
    let parts: Vec<_> = calls
        .iter()
        .filter(|(method, uri, _)| method == "PUT" && uri.contains("partNumber="))
        .collect();
    assert!(parts.len() > 1);
    assert!(calls.iter().any(|(method, uri, headers)| method == "POST"
        && uri.contains("uploadId=")
        && headers.get("if-none-match").map(String::as_str) == Some("*")));
    assert!(calls.iter().any(|(method, uri, headers)| method == "PUT"
        && uri.contains("exact-limit")
        && headers.get("if-none-match").map(String::as_str) == Some("*")
        && !uri.contains("uploadId=")));
    assert!(parts.iter().all(|(_, _, headers)| headers
        .get("authorization")
        .is_some_and(|authorization| authorization.contains("/us-west-2/s3/"))));
}

#[test]
fn cancellation_while_asking_does_not_change_objects() {
    let s3 = FakeS3::new();
    s3.put("source", b"source");
    s3.put("dest/", b"");
    s3.put("dest/source", b"existing");
    let host = s3.start();
    let id = host.next_id();
    host.send(&Request::Copy {
        id,
        path: "/@default/bucket".into(),
        names: vec!["source".into()],
        dst: "/@default/bucket/dest".into(),
        rename_to: None,
        move_items: true,
    })
    .unwrap();
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(
            Instant::now() < until,
            "timed out waiting for overwrite question"
        );
        match host.wait(Duration::from_millis(100)) {
            Some(HostEvent::Response(Response::Ask {
                id: question_id, ..
            })) if question_id == id => break,
            Some(HostEvent::Response(Response::Error { message, .. })) => panic!("{message}"),
            Some(HostEvent::Exited) => panic!("plugin exited"),
            _ => {}
        }
    }
    host.send(&Request::Cancel {
        id: host.next_id(),
        target: id,
    })
    .unwrap();
    assert_eq!(
        collect(&host, id, None).last().unwrap().error_code(),
        Some(code::CANCELLED)
    );
    let data = s3.store.lock().unwrap();
    assert_eq!(data.get("source").unwrap(), b"source");
    assert_eq!(data.get("dest/source").unwrap(), b"existing");
}

#[test]
fn refuses_to_overwrite_a_target_changed_while_waiting_for_an_answer() {
    let s3 = FakeS3::new();
    s3.put("source", b"source");
    s3.put("dest/", b"");
    s3.put("dest/source", b"existing");
    let host = s3.start();
    let id = host.next_id();
    host.send(&Request::Copy {
        id,
        path: "/@default/bucket".into(),
        names: vec!["source".into()],
        dst: "/@default/bucket/dest".into(),
        rename_to: None,
        move_items: true,
    })
    .unwrap();
    let until = Instant::now() + Duration::from_secs(30);
    let q = loop {
        assert!(
            Instant::now() < until,
            "timed out waiting for overwrite question"
        );
        match host.wait(Duration::from_millis(100)) {
            Some(HostEvent::Response(Response::Ask {
                id: question_id, q, src, dst, ..
            })) if question_id == id => {
                // Both are described, so that they can be compared.
                let there = s3.store.lock().unwrap()["dest/source"].len() as u64;
                assert_eq!((src.unwrap().size, dst.unwrap().size), (Some(6), Some(there)));
                break q;
            }
            Some(HostEvent::Response(Response::Error { message, .. })) => panic!("{message}"),
            Some(HostEvent::Exited) => panic!("plugin exited"),
            _ => {}
        }
    };
    s3.put("dest/source", b"changed");
    host.send(&Request::Answer {
        id: host.next_id(),
        target: id,
        q,
        choice: "overwrite".into(),
        all: false,
    })
    .unwrap();
    assert_eq!(
        collect(&host, id, None).last().unwrap().error_code(),
        Some(code::EXISTS)
    );
    let data = s3.store.lock().unwrap();
    assert_eq!(data.get("source").unwrap(), b"source");
    assert_eq!(data.get("dest/source").unwrap(), b"changed");
}

#[test]
fn moving_folder_markers_never_discards_their_contents() {
    let s3 = FakeS3::new();
    s3.put("folder/", b"source-marker");
    s3.put("dest/", b"");
    s3.put("dest/folder/", b"destination-marker");
    let host = s3.start();
    let move_folder = |id| Request::Copy {
        id,
        path: "/@default/bucket".into(),
        names: vec!["folder".into()],
        dst: "/@default/bucket/dest".into(),
        rename_to: None,
        move_items: true,
    };
    success(&request(&host, move_folder, Some("skip")));
    {
        let data = s3.store.lock().unwrap();
        assert_eq!(data.get("folder/").unwrap(), b"source-marker");
        assert_eq!(data.get("dest/folder/").unwrap(), b"destination-marker");
    }
    success(&request(&host, move_folder, Some("overwrite")));
    let data = s3.store.lock().unwrap();
    assert!(!data.contains_key("folder/"));
    assert_eq!(data.get("dest/folder/").unwrap(), b"source-marker");
}

#[test]
fn cancels_a_blocked_listing_without_waiting_for_the_server() {
    let s3 = FakeS3::new();
    s3.put("slow/item", b"item");
    let host = s3.start();
    let id = host.next_id();
    host.send(&Request::List {
        id,
        path: "/@default/bucket/slow".into(),
        base: None,
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(
            Instant::now() < deadline,
            "listing did not reach the endpoint"
        );
        if s3
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|(method, uri, _)| method == "GET" && uri.contains("prefix=slow%2F"))
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let start = Instant::now();
    host.send(&Request::Cancel {
        id: host.next_id(),
        target: id,
    })
    .unwrap();
    let responses = collect(&host, id, None);
    assert_eq!(
        responses.last().unwrap().error_code(),
        Some(code::CANCELLED)
    );
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn rejects_object_folder_conflicts_before_moving_a_tree() {
    let s3 = FakeS3::new();
    s3.put("folder/nested", b"one");
    s3.put("dest/", b"");
    s3.put("dest/folder/nested/child", b"other");
    let host = s3.start();
    let result = request(
        &host,
        |id| Request::Copy {
            id,
            path: "/@default/bucket".into(),
            names: vec!["folder".into()],
            dst: "/@default/bucket/dest".into(),
            rename_to: None,
            move_items: true,
        },
        None,
    );
    assert_eq!(result.last().unwrap().error_code(), Some(code::EXISTS));
    let data = s3.store.lock().unwrap();
    assert_eq!(data.get("folder/nested").unwrap(), b"one");
    assert_eq!(data.get("dest/folder/nested/child").unwrap(), b"other");
    assert!(!data.contains_key("dest/folder/nested"));
}

#[test]
fn reads_and_changes_object_properties() {
    use xcmd_protocol::{PropChange, PropValue};
    let s3 = FakeS3::new();
    s3.put("docs/a.txt", b"alpha");
    let host = s3.start();
    assert!(host.info.supports(op::PROPS) && host.info.supports(op::SET_PROPS));
    let path = "/@default/bucket/docs".to_owned();

    let read = request(&host, |id| Request::Props { id, path: path.clone(), names: vec!["a.txt".into(), "gone.txt".into()] }, None);
    success(&read);
    let items: Vec<_> = read.iter().filter_map(|r| if let Response::Props { items, .. } = r { Some(items.clone()) } else { None }).flatten().collect();
    assert!(items.iter().all(|i| i.name == "a.txt"), "a missing object has no properties");
    assert!(items.iter().any(|i| i.get("etag") == Some(&PropValue::Text(etag(b"alpha")))));
    assert!(items.iter().any(|i| i.get("storage_class") == Some(&PropValue::Text("STANDARD".into()))));
    assert!(items.iter().any(|i| matches!(i.get("tags"), Some(PropValue::Map(m)) if m.get("old").map(String::as_str) == Some("1"))));

    // A header: a copy onto itself, guarded on both ends; tags: in place.
    let set = vec![
        ("content_type".to_owned(), PropChange::Set(PropValue::Text("text/plain".into()))),
        ("tags".to_owned(), PropChange::Map { put: [("env".to_owned(), "prod".to_owned())].into(), remove: vec![] }),
    ];
    let changed = request(&host, |id| Request::SetProps { id, path: path.clone(), names: vec!["a.txt".into()], set, recurse: false }, None);
    success(&changed);
    assert!(changed.iter().any(|r| matches!(r, Response::Item { name, .. } if name == "a.txt")));
    let requests = s3.requests.lock().unwrap();
    let copy = requests
        .iter()
        .find(|(method, path, headers)| method == "PUT" && path.starts_with("/bucket/docs/a.txt") && headers.contains_key("x-amz-copy-source"))
        .expect("copied onto itself");
    assert_eq!(copy.2.get("x-amz-metadata-directive").map(String::as_str), Some("REPLACE"));
    assert_eq!(copy.2.get("content-type").map(String::as_str), Some("text/plain"));
    assert_eq!(copy.2.get("x-amz-copy-source-if-match"), Some(&etag(b"alpha")));
    assert!(requests.iter().any(|(method, path, _)| method == "PUT" && path.contains("tagging")));
    drop(requests);

    // Unknown properties are refused before anything is sent.
    let refused = request(
        &host,
        |id| Request::SetProps { id, path: path.clone(), names: vec!["a.txt".into()], set: vec![("etag".into(), PropChange::Set(PropValue::Text("x".into())))], recurse: false },
        None,
    );
    assert!(matches!(refused.last(), Some(Response::Error { code: Some(c), .. }) if c == code::INVALID_VALUE), "{refused:?}");
}

#[test]
fn changes_objects_over_five_gib_by_copying_them_onto_themselves_in_parts() {
    use xcmd_protocol::{PropChange, PropValue};
    let s3 = FakeS3::new();
    s3.put("large", b"large");
    let host = s3.start();
    let set = vec![("content_type".to_owned(), PropChange::Set(PropValue::Text("video/mp4".into())))];
    let changed = request(&host, |id| Request::SetProps { id, path: "/@default/bucket".into(), names: vec!["large".into()], set, recurse: false }, None);
    success(&changed);
    let calls = s3.requests.lock().unwrap();
    let create = calls
        .iter()
        .find(|(method, uri, _)| method == "POST" && uri.contains("uploads") && !uri.contains("uploadId="))
        .expect("a multipart upload of the object onto itself");
    assert!(create.1.starts_with("/bucket/large"));
    assert_eq!(create.2.get("content-type").map(String::as_str), Some("video/mp4"));
    let parts: Vec<_> = calls.iter().filter(|(method, uri, _)| method == "PUT" && uri.contains("partNumber=")).collect();
    assert!(parts.len() > 1, "copied in parts");
    assert!(parts.iter().all(|(_, _, headers)| headers.get("x-amz-copy-source-if-match") == Some(&etag(b"large"))));
    // Completed only if it is still the object that was read.
    assert!(calls.iter().any(|(method, uri, headers)| method == "POST"
        && uri.contains("uploadId=")
        && headers.get("if-match") == Some(&etag(b"large"))));
}
