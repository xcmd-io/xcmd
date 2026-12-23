//! The session against a fake adb server: its host requests, `sync:` (v1
//! and v2) and a shell that knows the commands the plugin runs.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use xcmd_plugin_kit::server::{Backend, Expect, Session, CHANGED};
use xcmd_plugin_kit::Job;
use xcmd_protocol::code;

use crate::backend::Backend_;
use crate::session::Device;

/// Path → (mode, bytes, mtime); `/` is implied.
type Files = Arc<Mutex<BTreeMap<String, (u32, Vec<u8>, i64)>>>;

const DIR: u32 = 0o040755;
const FILE: u32 = 0o100644;
const LINK: u32 = 0o120777;

async fn request(s: &mut TcpStream) -> Option<String> {
    let mut length = [0; 4];
    s.read_exact(&mut length).await.ok()?;
    let mut text = vec![0; usize::from_str_radix(std::str::from_utf8(&length).ok()?, 16).ok()?];
    s.read_exact(&mut text).await.ok()?;
    String::from_utf8(text).ok()
}

async fn okay_text(s: &mut TcpStream, text: &str) {
    s.write_all(format!("OKAY{:04x}{text}", text.len()).as_bytes()).await.unwrap();
}

/// `path` with links in it followed (`/sdcard/x` → `/storage/emulated/0/x`),
/// the last one too unless `last` is false (lstat).
fn canonical(files: &BTreeMap<String, (u32, Vec<u8>, i64)>, path: &str, last: bool) -> String {
    let mut out = String::new();
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    for (i, part) in parts.iter().enumerate() {
        out = format!("{out}/{part}");
        if let Some((LINK, target, _)) = files.get(&out) {
            if last || i + 1 < parts.len() {
                out = String::from_utf8(target.clone()).unwrap();
            }
        }
    }
    if out.is_empty() { "/".into() } else { out }
}

fn resolve(files: &BTreeMap<String, (u32, Vec<u8>, i64)>, path: &str) -> String {
    canonical(files, path, true)
}

fn words(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut chars = command.chars().peekable();
    let mut any = false;
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                quoted = !quoted;
                any = true;
            }
            '\\' if !quoted => {
                if let Some(n) = chars.next() {
                    word.push(n);
                }
            }
            ' ' if !quoted => {
                if any || !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                any = false;
            }
            c => word.push(c),
        }
    }
    if any || !word.is_empty() {
        out.push(word);
    }
    out
}

fn shell(files: &Files, command: &str) -> (i32, String) {
    let mut files = files.lock().unwrap();
    let w = words(command);
    let w: Vec<String> = w.iter().map(|a| if a.starts_with('/') { canonical(&files, a, false) } else { a.clone() }).collect();
    let w: Vec<&str> = w.iter().map(String::as_str).filter(|a| *a != "--" && *a != "TZ=UTC").collect();
    let exists = |files: &BTreeMap<_, _>, p: &str| p == "/" || files.contains_key(p);
    let under = |p: &str, k: &str| k == p || k.starts_with(&format!("{p}/"));
    match w.as_slice() {
        ["[", "-d", p, "]"] => (if files.get(&resolve(&files, p)).is_some_and(|f| f.0 == DIR) { 0 } else { 1 }, String::new()),
        ["mkdir", p] if exists(&files, p) => (1, format!("mkdir: '{p}': File exists")),
        ["mkdir", p] => {
            files.insert(p.to_string(), (DIR, Vec::new(), 1_600_000_000));
            (0, String::new())
        }
        ["mv", "-f", a, b] | ["mv", a, b] => {
            let moved: Vec<String> = files.keys().filter(|k| under(a, k)).cloned().collect();
            if moved.is_empty() {
                return (1, format!("mv: '{a}': No such file or directory"));
            }
            for k in moved {
                let v = files.remove(&k).unwrap();
                files.insert(format!("{b}{}", &k[a.len()..]), v);
            }
            (0, String::new())
        }
        ["rm", "-f", p] => {
            files.remove(*p);
            (0, String::new())
        }
        ["rm", "-rf", p] => {
            files.retain(|k, _| !under(p, k));
            (0, String::new())
        }
        ["rmdir", p] if files.keys().any(|k| k.starts_with(&format!("{p}/"))) => (1, format!("rmdir: '{p}': Directory not empty")),
        ["rmdir", p] => (if files.remove(*p).is_some() { 0 } else { 1 }, String::new()),
        ["cp", "-rp", a, b] => {
            let copied: Vec<(String, _)> = files.iter().filter(|(k, _)| under(a, k)).map(|(k, v)| (format!("{b}{}", &k[a.len()..]), v.clone())).collect();
            files.extend(copied);
            (0, String::new())
        }
        ["touch", "-c", "-m", "-t", t, p] => {
            let (date, seconds) = t.split_once('.').unwrap();
            let unix = crate::session::tests_support::parse_touch(date, seconds);
            if let Some(f) = files.get_mut(*p) {
                f.2 = unix;
            }
            (0, String::new())
        }
        other => (127, format!("sh: {other:?}: not found")),
    }
}

async fn sync(s: &mut TcpStream, files: &Files) {
    loop {
        let mut head = [0; 8];
        if s.read_exact(&mut head).await.is_err() {
            return;
        }
        let length = u32::from_le_bytes(head[4..8].try_into().unwrap()) as usize;
        let mut arg = vec![0; length];
        s.read_exact(&mut arg).await.unwrap();
        let arg = String::from_utf8(arg).unwrap();
        let mut out = Vec::new();
        let stat_v2 = |id: &[u8], item: Option<&(u32, Vec<u8>, i64)>| {
            let mut b = id.to_vec();
            b.extend(u32::from(item.is_none()).to_le_bytes());
            b.extend([0u8; 16]);
            let (mode, size, mtime) = item.map_or((0, 0, 0), |i| (i.0, i.1.len() as u64, i.2));
            b.extend(mode.to_le_bytes());
            b.extend([0u8; 12]);
            b.extend(size.to_le_bytes());
            b.extend(0i64.to_le_bytes());
            b.extend(mtime.to_le_bytes());
            b.extend(0i64.to_le_bytes());
            b
        };
        let files_now = files.lock().unwrap().clone();
        let root = (DIR, Vec::new(), 0);
        let get = |p: &str| if p == "/" { Some(&root) } else { files_now.get(p) };
        match &head[..4] {
            b"STAT" | b"LST2" | b"STA2" => {
                let path = canonical(&files_now, &arg, &head[..4] == b"STA2");
                let item = get(&path);
                if &head[..4] == b"STAT" {
                    let (mode, size, mtime) = item.map_or((0, 0, 0), |i| (i.0, i.1.len() as u32, i.2 as u32));
                    out.extend(b"STAT");
                    out.extend(mode.to_le_bytes());
                    out.extend(size.to_le_bytes());
                    out.extend(mtime.to_le_bytes());
                } else {
                    out = stat_v2(&head[..4], item);
                }
            }
            b"LIST" | b"LIS2" => {
                let dir = resolve(&files_now, &arg);
                let prefix = format!("{}/", dir.trim_end_matches('/'));
                for (path, item) in files_now.iter() {
                    let Some(name) = path.strip_prefix(&prefix).filter(|n| !n.contains('/') && !n.is_empty()) else { continue };
                    if &head[..4] == b"LIST" {
                        out.extend(b"DENT");
                        out.extend(item.0.to_le_bytes());
                        out.extend((item.1.len() as u32).to_le_bytes());
                        out.extend((item.2 as u32).to_le_bytes());
                    } else {
                        out.extend(stat_v2(b"DNT2", Some(item)));
                    }
                    out.extend((name.len() as u32).to_le_bytes());
                    out.extend(name.as_bytes());
                }
                if &head[..4] == b"LIST" {
                    out.extend(b"DONE");
                    out.extend([0u8; 16]);
                } else {
                    out.extend(stat_v2(b"DONE", Some(&root)));
                    out.extend(0u32.to_le_bytes());
                }
            }
            b"RECV" => match get(&resolve(&files_now, &arg)) {
                Some((FILE, bytes, _)) => {
                    for chunk in bytes.chunks(1000) {
                        out.extend(b"DATA");
                        out.extend((chunk.len() as u32).to_le_bytes());
                        out.extend(chunk);
                    }
                    out.extend(b"DONE\0\0\0\0");
                }
                _ => {
                    let message = b"No such file or directory";
                    out.extend(b"FAIL");
                    out.extend((message.len() as u32).to_le_bytes());
                    out.extend(message);
                }
            },
            b"SEND" => {
                let (path, mode) = arg.rsplit_once(',').unwrap();
                let path = canonical(&files.lock().unwrap(), path, true);
                let mut bytes = Vec::new();
                loop {
                    let mut h = [0; 8];
                    s.read_exact(&mut h).await.unwrap();
                    let n = u32::from_le_bytes(h[4..8].try_into().unwrap());
                    if &h[..4] == b"DONE" {
                        files.lock().unwrap().insert(path.clone(), (mode.parse().unwrap(), bytes, i64::from(n)));
                        break;
                    }
                    let mut data = vec![0; n as usize];
                    s.read_exact(&mut data).await.unwrap();
                    bytes.extend(data);
                }
                out.extend(b"OKAY\0\0\0\0");
            }
            _ => return,
        }
        s.write_all(&out).await.unwrap();
    }
}

async fn serve(mut s: TcpStream, files: Files, v2: bool) {
    let Some(first) = request(&mut s).await else { return };
    match first.as_str() {
        "host:devices-l" => okay_text(&mut s, "PHONE1 device usb:1-1 product:x model:Pixel_7 transport_id:1\nPHONE2 unauthorized transport_id:2\n").await,
        "host-serial:PHONE1:features" => okay_text(&mut s, if v2 { "shell_v2,cmd,stat_v2,ls_v2,fixed_push_mkdir" } else { "shell_v2,cmd" }).await,
        "host:transport:PHONE1" => {
            s.write_all(b"OKAY").await.unwrap();
            let Some(service) = request(&mut s).await else { return };
            s.write_all(b"OKAY").await.unwrap();
            if service == "sync:" {
                sync(&mut s, &files).await;
            } else if let Some(command) = service.strip_prefix("shell:") {
                let (command, _) = command.split_once(" 2>&1; echo").unwrap();
                let (status, output) = shell(&files, command);
                s.write_all(format!("{output}\n\u{1}xcmd-exit:{status}\n").as_bytes()).await.unwrap();
            }
        }
        _ => s.write_all(b"FAIL0005nope!").await.unwrap(),
    }
}

async fn start(v2: bool) -> (Files, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let mut tree = BTreeMap::new();
    tree.insert("/storage".to_owned(), (DIR, Vec::new(), 1_600_000_000));
    tree.insert("/storage/emulated".to_owned(), (DIR, Vec::new(), 1_600_000_000));
    tree.insert("/storage/emulated/0".to_owned(), (DIR, Vec::new(), 1_600_000_000));
    tree.insert("/sdcard".to_owned(), (LINK, b"/storage/emulated/0".to_vec(), 1_600_000_000));
    tree.insert("/storage/emulated/0/DCIM".to_owned(), (DIR, Vec::new(), 1_650_000_000));
    let photo: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    tree.insert("/storage/emulated/0/DCIM/photo.jpg".to_owned(), (FILE, photo, 1_700_000_000));
    let files: Files = Arc::new(Mutex::new(tree));
    let serving = files.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(serve(s, serving.clone(), v2));
        }
    });
    (files, address)
}

fn staged(bytes: &[u8]) -> std::fs::File {
    let mut file = tempfile::tempfile().unwrap();
    std::io::Write::write_all(&mut file, bytes).unwrap();
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0)).unwrap();
    file
}

async fn files_on_a_device(v2: bool) {
    let (files, address) = start(v2).await;
    let device = Device::new(address, "PHONE1".into(), v2);
    let job = Job::detached(1).0;
    // The home folder is a link to a folder: entered through it.
    assert_eq!(device.home().await.unwrap(), "/sdcard");
    let root = device.list("/", &job).await.unwrap();
    let sdcard = root.iter().find(|e| e.name == "sdcard").unwrap();
    assert!(sdcard.directory && sdcard.link, "{sdcard:?} v2 {v2}");
    let dcim = device.list("/sdcard/DCIM", &job).await.unwrap();
    assert_eq!((dcim[0].name.as_str(), dcim[0].size, dcim[0].mtime), ("photo.jpg", Some(5000), Some(1_700_000_000)));
    assert_eq!(device.list("/nowhere", &job).await.unwrap_err().code, code::NOT_FOUND);
    // Reads: one RECV, continued and skipped forward; a changed file refused.
    let path = "/sdcard/DCIM/photo.jpg";
    let (meta, _) = device.read(path, 0, 0, None).await.unwrap();
    let expect = |a: usize, b: usize| (a..b).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    assert_eq!(device.read(path, 0, 1500, Some(&meta.revision)).await.unwrap().1, expect(0, 1500));
    assert_eq!(device.read(path, 1500, 1500, Some(&meta.revision)).await.unwrap().1, expect(1500, 3000));
    assert_eq!(device.read(path, 4000, 2000, Some(&meta.revision)).await.unwrap().1, expect(4000, 5000));
    assert_eq!(device.read(path, 10, 5, Some(&meta.revision)).await.unwrap().1, expect(10, 15));
    assert_eq!(device.read(path, 0, 1, Some("1:2")).await.unwrap_err().code, CHANGED);
    // Writes: to a hidden name, moved into place, with the time given.
    device.write("/sdcard/notes.txt", staged(b"hello"), 5, &Expect::Absent, Some(1_234_567_890), &job).await.unwrap();
    let written = files.lock().unwrap()["/storage/emulated/0/notes.txt"].clone();
    assert_eq!((written.1.as_slice(), written.2), (&b"hello"[..], 1_234_567_890));
    assert!(!files.lock().unwrap().keys().any(|k| k.contains("xcmd-part")));
    assert_eq!(device.write("/sdcard/notes.txt", staged(b"x"), 1, &Expect::Absent, None, &job).await.unwrap_err().code, code::EXISTS);
    let (meta, _) = device.read("/sdcard/notes.txt", 0, 0, None).await.unwrap();
    device.write("/sdcard/notes.txt", staged(b"again"), 5, &Expect::Revision(meta.revision.clone()), None, &job).await.unwrap();
    assert_eq!(device.write("/sdcard/notes.txt", staged(b"z"), 1, &Expect::Revision(meta.revision), None, &job).await.unwrap_err().code, CHANGED);
    // Folders, copies, moves, times, removal (through the shell).
    device.mkdir("/storage/emulated/0/Backup").await.unwrap();
    assert_eq!(device.mkdir("/storage/emulated/0/Backup").await.unwrap_err().code, code::EXISTS);
    assert!(device.copy("/storage/emulated/0/DCIM", "/storage/emulated/0/Backup/DCIM").await.unwrap());
    assert!(files.lock().unwrap().contains_key("/storage/emulated/0/Backup/DCIM/photo.jpg"));
    device.rename("/storage/emulated/0/notes.txt", "/storage/emulated/0/Backup/notes.txt").await.unwrap();
    assert!(device.set_mtime("/storage/emulated/0/Backup/notes.txt", 1_111_111_111).await.unwrap());
    assert_eq!(files.lock().unwrap()["/storage/emulated/0/Backup/notes.txt"].2, 1_111_111_111);
    assert_eq!(device.remove_dir("/storage/emulated/0/Backup").await.unwrap_err().code, code::INVALID_PATH);
    assert!(device.remove_tree("/storage/emulated/0/Backup").await.unwrap());
    assert!(!files.lock().unwrap().keys().any(|k| k.contains("Backup")));
}

#[tokio::test]
async fn files_on_a_device_with_sync_v1() {
    files_on_a_device(false).await;
}

#[tokio::test]
async fn files_on_a_device_with_sync_v2() {
    files_on_a_device(true).await;
}

#[tokio::test]
async fn devices_are_found_and_unauthorized_ones_explained() {
    let (_, address) = start(true).await;
    std::env::set_var("ADB_SERVER_SOCKET", format!("tcp:{address}"));
    let found = Backend_.discover().await.unwrap().unwrap();
    assert_eq!(found.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["PHONE1", "PHONE2"]);
    assert_eq!(found[0].1.model, "Pixel 7");
    assert!(Backend_.connect(&found[0].1, None).await.is_ok());
    let Err(xcmd_plugin_kit::server::ConnectError::Failed(why)) = Backend_.connect(&found[1].1, None).await else { panic!("connected to an unauthorized device") };
    assert!(why.message.contains("Allow USB debugging"));
}
