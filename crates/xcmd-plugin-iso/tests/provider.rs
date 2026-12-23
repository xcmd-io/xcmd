use std::io::{Cursor, Read, Write};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use xcmd_container::ContainerArchive;
use xcmd_core::host::PluginHost;
use xcmd_core::view::source::{ByteSource, PluginFile};
use xcmd_protocol::{Request, Response};

/// A fixture image, decompressed (see `fixtures/make.py`).
fn image(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join(format!("{name}.iso.gz"));
    let mut bytes = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(path).unwrap()).read_to_end(&mut bytes).unwrap();
    bytes
}

fn open(name: &str) -> xcmd_plugin_iso::Archive {
    xcmd_plugin_iso::open(Cursor::new(image(name))).unwrap()
}

fn read(archive: &xcmd_plugin_iso::Archive, path: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    archive.read_file(path, &mut bytes, u64::MAX).unwrap();
    bytes
}

/// A folder's names, `/` after folders.
fn names(archive: &xcmd_plugin_iso::Archive, folder: &str) -> Vec<String> {
    let prefix = if folder.is_empty() { String::new() } else { format!("{folder}/") };
    archive
        .entries_from(&prefix)
        .take_while(|e| e.path.starts_with(&prefix))
        .filter_map(|e| {
            let name = &e.path[prefix.len()..];
            (!name.is_empty() && !name.contains('/')).then(|| format!("{name}{}", if e.directory { "/" } else { "" }))
        })
        .collect()
}

fn big() -> Vec<u8> {
    (0..300_000u32).map(|i| ((i * 7) % 251) as u8).collect()
}

#[test]
fn rock_ridge_names_modes_times_and_links() {
    let archive = open("rr-joliet");
    assert_eq!(archive.format, "Rock Ridge");
    assert_eq!(names(&archive, ""), ["big.bin", "docs/", "link", "readme.txt"]);
    assert_eq!(names(&archive, "docs"), ["A guide with a long name.md", "deep/"]);
    assert_eq!(read(&archive, "readme.txt"), b"hello\n");
    assert_eq!(read(&archive, "docs/A guide with a long name.md"), b"# Guide\n");
    assert_eq!(read(&archive, "docs/deep/file.txt"), b"deep");
    assert_eq!(read(&archive, "big.bin"), big());
    let readme = archive.entry("readme.txt").unwrap();
    assert!(readme.readable);
    assert_eq!(readme.size, 6);
    assert!(readme.mode.is_some());
    assert!(readme.mtime.is_some_and(|t| t > 1_600_000_000), "{:?}", readme.mtime);
    let link = archive.entry("link").unwrap();
    assert!(link.link && !link.readable);
    assert!(archive.read_file("link", &mut Vec::new(), u64::MAX).is_err());
}

#[test]
fn the_read_limit_and_missing_files() {
    let archive = open("rr-joliet");
    assert!(archive.read_file("big.bin", &mut Vec::new(), 1000).is_err());
    assert_eq!(archive.read_file("nothing", &mut Vec::new(), u64::MAX).unwrap_err().kind(), std::io::ErrorKind::NotFound);
    assert!(archive.read_file("docs", &mut Vec::new(), u64::MAX).is_err());
}

#[test]
fn plain_iso_9660_names_lose_their_versions() {
    let archive = open("plain");
    assert_eq!(archive.format, "ISO 9660");
    assert_eq!(names(&archive, ""), ["FILE.TXT", "SUB/"]);
    assert_eq!(names(&archive, "SUB"), ["NOEXT"]);
    assert_eq!(read(&archive, "FILE.TXT"), b"plain");
    let file = archive.entry("FILE.TXT").unwrap();
    assert_eq!((file.mode, file.hidden), (None, Some(false)));
}

#[test]
fn udf_wins_over_the_iso_9660_stub() {
    let archive = open("udf");
    assert_eq!(archive.format, "UDF");
    assert_eq!(names(&archive, ""), ["Read Me.txt", "sources/"]);
    assert_eq!(names(&archive, "sources"), ["install.bin"]);
    assert_eq!(read(&archive, "Read Me.txt"), b"udf readme");
    assert_eq!(read(&archive, "sources/install.bin"), big());
    let file = archive.entry("sources/install.bin").unwrap();
    assert!(file.mtime.is_some_and(|t| t > 1_600_000_000));
    assert!(file.mode.is_some());
}

#[test]
fn joliet_is_read_without_rock_ridge() {
    // The same image with Rock Ridge's `SP` hidden: Joliet names then.
    let mut bytes = image("rr-joliet");
    let at = bytes.windows(7).position(|w| w[..2] == *b"SP" && w[2] == 7 && w[4] == 0xbe && w[5] == 0xef).unwrap();
    bytes[at] = b'X';
    let archive = xcmd_plugin_iso::open(Cursor::new(bytes)).unwrap();
    assert_eq!(archive.format, "Joliet");
    assert_eq!(names(&archive, "docs"), ["A guide with a long name.md", "deep/"]);
    assert_eq!(read(&archive, "docs/deep/file.txt"), b"deep");
}

#[test]
fn not_a_disc_image() {
    assert!(xcmd_plugin_iso::open(Cursor::new(vec![0u8; 100_000])).is_err());
    assert!(xcmd_plugin_iso::open(Cursor::new(Vec::new())).is_err());
    // An image cut short.
    let mut bytes = image("udf");
    bytes.truncate(40_000);
    assert!(xcmd_plugin_iso::open(Cursor::new(bytes)).is_err());
}

#[test]
fn the_provider_lists_reads_and_refuses_edits() {
    let exe = env!("CARGO_BIN_EXE_xcmd-plugin-iso");
    let discovery = PluginHost::spawn(Command::new(exe), Arc::new(|| {})).unwrap();
    let rules = discovery.info.container.as_ref().unwrap();
    assert!(rules.matches_name("ubuntu.ISO"));
    assert!(!discovery.info.ops.iter().any(|op| op == xcmd_protocol::op::CONTAINER_REWRITE));
    let mut snapshot = tempfile::NamedTempFile::new().unwrap();
    snapshot.write_all(&image("udf")).unwrap();
    let host = Arc::new(PluginHost::spawn_with_snapshot(Command::new(exe), snapshot, Arc::new(|| {})).unwrap());
    let mut file = PluginFile::open(host.clone(), "/Read Me.txt".into(), Arc::new(AtomicBool::new(false))).unwrap();
    let mut bytes = [0; 10];
    assert_eq!(file.read_at(0, &mut bytes).unwrap(), 10);
    assert_eq!(&bytes, b"udf readme");
    let id = host.next_id();
    let mut replies = host.request(&Request::ContainerBegin { id, options: Default::default(), changes: vec![], inputs: vec![] }).unwrap();
    assert!(matches!(replies.recv_timeout(Duration::from_secs(30)).unwrap(), Response::Error { .. }));
}
