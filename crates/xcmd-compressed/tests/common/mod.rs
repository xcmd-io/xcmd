use std::io::{Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use tempfile::NamedTempFile;
use xcmd_core::host::PluginHost;
use xcmd_core::view::source::{ByteSource, PluginFile};
use xcmd_protocol::{ContainerChange, Request, Response};

use super::{command, decode, encode, ALTERNATE, EXTENSION, OTHER_EXTENSION, OTHER_PREFIX, PREFIX};

fn tar() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut archive = tar::Builder::new(&mut bytes);
        let mut header = tar::Header::new_ustar();
        header.set_size(3);
        header.set_mode(0o644);
        archive
            .append_data(&mut header, "folder/file.txt", &b"old"[..])
            .unwrap();
        archive.finish().unwrap();
    }
    bytes
}

#[test]
fn providers_advertise_their_own_extensions_and_signatures() {
    let host = PluginHost::spawn(command("content"), Arc::new(|| {})).unwrap();
    let rules = host.info.container.as_ref().unwrap();
    assert!(rules.matches_name(&format!("archive.{EXTENSION}")));
    assert!(rules.matches_name(&format!("archive.{ALTERNATE}")));
    assert!(rules.matches_content(PREFIX));
    assert!(!rules.matches_name(&format!("archive.{OTHER_EXTENSION}")));
    assert!(!rules.matches_content(OTHER_PREFIX));
}

pub(super) fn start(name: &str, bytes: &[u8]) -> Arc<PluginHost> {
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(bytes).unwrap();
    Arc::new(PluginHost::spawn_with_snapshot(command(name), file, Arc::new(|| {})).unwrap())
}

pub(super) fn read(host: &Arc<PluginHost>, path: &str) -> Vec<u8> {
    let mut file =
        PluginFile::open(host.clone(), path.into(), Arc::new(AtomicBool::new(false))).unwrap();
    let mut bytes = vec![0; file.len() as usize];
    let mut offset = 0;
    while offset < bytes.len() {
        offset += file.read_at(offset as u64, &mut bytes[offset..]).unwrap();
    }
    bytes
}

pub(super) fn replace(host: &Arc<PluginHost>, path: &str, old: &[u8], new: &[u8]) -> Vec<u8> {
    let id = host.next_id();
    let mut responses = host
        .request(&Request::ContainerBegin {
            id,
            options: Default::default(),
            changes: vec![ContainerChange::ReplaceFile {
                path: path.into(),
                input: 0,
                expected: 1,
            }],
            inputs: vec![new.len() as u64, old.len() as u64],
        })
        .unwrap();
    assert!(matches!(
        responses.recv_timeout(Duration::from_secs(30)).unwrap(),
        Response::WriteReady { offset: 0, .. }
    ));
    let bytes = [new, old].concat();
    host.send(&Request::WriteChunk {
        id,
        offset: 0,
        data: STANDARD.encode(bytes),
    })
    .unwrap();
    assert!(matches!(
        responses.recv_timeout(Duration::from_secs(30)).unwrap(),
        Response::WriteReady { .. }
    ));
    host.send(&Request::ContainerCommit { id }).unwrap();
    let size = match responses.recv_timeout(Duration::from_secs(30)).unwrap() {
        Response::WriteReady { offset, .. } => offset,
        other => panic!("rewrite failed: {other:?}"),
    };
    let mut replies = host
        .request(&Request::ContainerRead {
            id: host.next_id(),
            target: id,
            offset: 0,
            length: size,
        })
        .unwrap();
    let response = replies.recv_timeout(Duration::from_secs(30)).unwrap();
    let Response::Data { data, .. } = response else {
        panic!("unexpected response: {response:?}")
    };
    let result = STANDARD.decode(data).unwrap();
    assert!(matches!(
        replies.recv_timeout(Duration::from_secs(30)).unwrap(),
        Response::Done { .. }
    ));
    host.send(&Request::ContainerAbort { id }).unwrap();
    result
}

#[test]
fn plain_streams_and_tar_streams_can_be_read_and_rewritten() {
    let extension = EXTENSION;
    let single = start(&format!("note.txt.{extension}"), &encode(b"old"));
    assert_eq!(read(&single, "/note.txt"), b"old");
    let rewritten = replace(&single, "note.txt", b"old", b"new data");
    assert_eq!(decode(&rewritten), b"new data");

    let compressed = encode(&tar());
    let host = start(&format!("archive.tar.{extension}"), &compressed);
    assert_eq!(read(&host, "/folder/file.txt"), b"old");
    let replacement = replace(&host, "folder/file.txt", b"old", b"new");
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&decode(&replacement)).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    let archive = xcmd_plugin_tar::open(file).unwrap();
    let mut contents = Vec::new();
    archive
        .read_file("folder/file.txt", &mut contents, 3)
        .unwrap();
    assert_eq!(contents, b"new");
}

#[test]
fn compressed_tar_mounts_from_revision_pinned_plugin_ranges() {
    let extension = EXTENSION;
    let inner = encode(&tar());
    let outer = encode(&inner);
    let outer = start(&format!("inner.tar.{extension}.{extension}"), &outer);
    let cancel = Arc::new(AtomicBool::new(false));
    let file = PluginFile::open(outer, format!("/inner.tar.{extension}"), cancel.clone()).unwrap();
    let nested = Arc::new(
        PluginHost::spawn_with_ranges(
            command(&format!("inner.tar.{extension}")),
            file,
            cancel,
            Arc::new(|| {}),
        )
        .unwrap(),
    );
    assert_eq!(read(&nested, "/folder/file.txt"), b"old");
    assert!(!replace(&nested, "folder/file.txt", b"old", b"new").is_empty());
}

#[test]
fn rejects_corrupt_compressed_data_and_wrong_expected_contents() {
    let extension = EXTENSION;
    let mut broken = encode(b"old");
    broken.truncate(broken.len() - 3);
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(&broken).unwrap();
    assert!(PluginHost::spawn_with_snapshot(
        command(&format!("file.{extension}")),
        file,
        Arc::new(|| {})
    )
    .is_err());
    let host = start(&format!("file.{extension}"), &encode(b"old"));
    let id = host.next_id();
    let mut responses = host
        .request(&Request::ContainerBegin {
            id,
            options: Default::default(),
            changes: vec![ContainerChange::ReplaceFile {
                path: "file".into(),
                input: 0,
                expected: 1,
            }],
            inputs: vec![3, 3],
        })
        .unwrap();
    responses.recv_timeout(Duration::from_secs(30)).unwrap();
    host.send(&Request::WriteChunk {
        id,
        offset: 0,
        data: STANDARD.encode(b"newbad"),
    })
    .unwrap();
    responses.recv_timeout(Duration::from_secs(30)).unwrap();
    host.send(&Request::ContainerCommit { id }).unwrap();
    assert!(matches!(
        responses.recv_timeout(Duration::from_secs(30)).unwrap(),
        Response::Error { .. }
    ));
    assert_eq!(read(&host, "/file"), b"old");
}

/// Makes a new stream named `name` (Pack into archive): the provider on an
/// empty snapshot, sent `changes` and `inputs`. The bytes, or its error.
pub(super) fn create(
    name: &str,
    changes: Vec<ContainerChange>,
    inputs: &[&[u8]],
    level: Option<&str>,
) -> Result<Vec<u8>, Response> {
    let host = start(name, b"");
    let id = host.next_id();
    let mut replies = host
        .request(&Request::ContainerBegin {
            id,
            options: xcmd_protocol::ContainerOptions { level: level.map(str::to_owned), comment: None },
            changes,
            inputs: inputs.iter().map(|input| input.len() as u64).collect(),
        })
        .unwrap();
    let mut next = || replies.recv_timeout(Duration::from_secs(30)).unwrap();
    match next() {
        Response::WriteReady { offset: 0, .. } => {}
        other => return Err(other),
    }
    let data = inputs.concat();
    if !data.is_empty() {
        host.send(&Request::WriteChunk { id, offset: 0, data: STANDARD.encode(&data) }).unwrap();
        assert!(matches!(next(), Response::WriteReady { .. }));
    }
    host.send(&Request::ContainerCommit { id }).unwrap();
    let size = match next() {
        Response::WriteReady { offset, .. } => offset,
        other => return Err(other),
    };
    let mut read = host
        .request(&Request::ContainerRead { id: host.next_id(), target: id, offset: 0, length: size })
        .unwrap();
    let bytes = match read.recv_timeout(Duration::from_secs(30)).unwrap() {
        Response::Data { data, .. } => STANDARD.decode(data).unwrap(),
        other => panic!("unexpected response: {other:?}"),
    };
    host.send(&Request::ContainerAbort { id }).unwrap();
    Ok(bytes)
}

#[test]
fn announces_a_tar_stream_and_a_one_file_stream() {
    let host = PluginHost::spawn(command("content"), Arc::new(|| {})).unwrap();
    let create = host.info.container.as_ref().unwrap().create.as_ref().unwrap();
    assert_eq!(create.extensions, [format!("tar.{EXTENSION}"), EXTENSION.to_owned()]);
    assert_eq!(create.one_file, [EXTENSION]);
    assert_eq!(create.levels, ["fast", "normal", "best"]);
}

#[test]
fn creates_a_compressed_tar_from_an_empty_snapshot() {
    use std::io::Read;
    let meta = |mtime, mode| xcmd_protocol::EntryMeta { mtime: Some(mtime), mode: Some(mode), hidden: false };
    let text = "packed text\n".repeat(1000);
    let bytes = create(
        &format!("new.tar.{EXTENSION}"),
        vec![
            ContainerChange::Mkdir { path: "docs".into(), parents: false, meta: meta(1_600_000_000, 0o750) },
            ContainerChange::AddFile { path: "docs/a.txt".into(), input: 0, meta: meta(1_700_000_000, 0o600) },
        ],
        &[text.as_bytes()],
        Some("best"),
    )
    .unwrap();
    assert!(bytes.len() < text.len() / 4, "compressed: {}", bytes.len());
    let tar = decode(&bytes);
    let mut archive = tar::Archive::new(&tar[..]);
    let mut found = Vec::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let (path, mode, mtime) = (
            entry.path().unwrap().to_string_lossy().trim_end_matches('/').to_owned(),
            entry.header().mode().unwrap(),
            entry.header().mtime().unwrap(),
        );
        let mut data = String::new();
        entry.read_to_string(&mut data).unwrap();
        found.push((path, mode, mtime, data));
    }
    assert_eq!(
        found,
        [
            ("docs".to_owned(), 0o750, 1_600_000_000, String::new()),
            ("docs/a.txt".to_owned(), 0o600, 1_700_000_000, text),
        ]
    );
}

#[test]
fn creates_a_stream_of_one_file_at_each_level() {
    let text = "a line of text\n".repeat(5000);
    let sizes: Vec<usize> = ["fast", "normal", "best"]
        .into_iter()
        .map(|level| {
            let bytes = create(
                &format!("notes.txt.{EXTENSION}"),
                vec![ContainerChange::AddFile { path: "notes.txt".into(), input: 0, meta: Default::default() }],
                &[text.as_bytes()],
                Some(level),
            )
            .unwrap();
            assert_eq!(decode(&bytes), text.as_bytes());
            bytes.len()
        })
        .collect();
    assert!(sizes.iter().all(|size| *size < text.len() / 10), "{sizes:?}");
}

#[test]
fn a_one_file_stream_takes_exactly_one_file() {
    let name = format!("notes.{EXTENSION}");
    let file = |path: &str, input| ContainerChange::AddFile { path: path.into(), input, meta: Default::default() };
    let two = create(&name, vec![file("a", 0), file("b", 1)], &[b"a", b"b"], None).unwrap_err();
    assert_eq!(two.error_code(), Some(xcmd_protocol::code::UNSUPPORTED));
    let folder = vec![ContainerChange::Mkdir { path: "d".into(), parents: false, meta: Default::default() }];
    assert_eq!(create(&name, folder, &[], None).unwrap_err().error_code(), Some(xcmd_protocol::code::UNSUPPORTED));
    assert_eq!(create(&name, vec![], &[], None).unwrap_err().error_code(), Some(xcmd_protocol::code::UNSUPPORTED));
    let level = create(&name, vec![file("a", 0)], &[b"a"], Some("store")).unwrap_err();
    assert_eq!(level.error_code(), Some(xcmd_protocol::code::UNSUPPORTED));
}
