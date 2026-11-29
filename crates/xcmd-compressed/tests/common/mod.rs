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
