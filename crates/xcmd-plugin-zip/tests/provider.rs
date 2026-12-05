use std::io::{Read, Seek, SeekFrom, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use rawzip::{CompressionMethod, ZipArchiveWriter};
use tempfile::NamedTempFile;
use xcmd_core::host::PluginHost;
use xcmd_core::mount;
use xcmd_core::view::source::{ByteSource, PluginFile};
use xcmd_protocol::{code, op, ContainerChange, Kind, Request, Response};

fn snapshot() -> NamedTempFile {
    let mut file = NamedTempFile::new().unwrap();
    {
        let mut archive = ZipArchiveWriter::new(&mut file);
        for (name, data) in [
            ("folder/one.txt", b"one".as_slice()),
            ("two.txt", b"two".as_slice()),
        ] {
            let (mut output, config) = archive
                .new_file(name)
                .compression_method(CompressionMethod::STORE)
                .start()
                .unwrap();
            let mut output_data = config.wrap(&mut output);
            output_data.write_all(data).unwrap();
            let (_, descriptor) = output_data.finish().unwrap();
            output.finish(descriptor).unwrap();
        }
        archive.finish().unwrap();
    }
    file.flush().unwrap();
    file
}

fn provider(file: &NamedTempFile) -> Arc<PluginHost> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-zip"));
    command.arg(file.path());
    Arc::new(PluginHost::spawn(command, Arc::new(|| {})).unwrap())
}

fn responses(host: &Arc<PluginHost>, request: Request) -> Vec<Response> {
    let mut replies = host.request(&request).unwrap();
    let mut responses = Vec::new();
    loop {
        let response = replies.recv_timeout(Duration::from_secs(10)).unwrap();
        let finished = matches!(response, Response::Done { .. } | Response::Error { .. });
        responses.push(response);
        if finished {
            return responses;
        }
    }
}

#[test]
fn describes_container_rules_without_opening_an_archive() {
    let command = Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-zip"));
    let host = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    let rules = host.info.container.as_ref().unwrap();
    assert!(rules.matches_name("archive.ZIP"));
    assert!(rules.matches_name("library.jar"));
    assert!(!rules.matches_name("archive.txt"));
    assert!(rules.matches_content(b"PK\x03\x04more"));
    assert!(rules.matches_content(b"PK\x05\x06"));
    assert!(!rules.matches_content(b"PK\x07\x08"));
    assert!(!rules.matches_content(b"PK\x03"));
    assert!(!rules.matches_content(b"not a zip"));
}

#[test]
fn rejects_invalid_range_configuration_without_a_mode_argument() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-zip"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "XCMD-RANGE-1 invalid").unwrap();
    writeln!(stdin, "{}", Request::Hello { id: 7, protocol: xcmd_protocol::PROTOCOL_VERSION }.to_line()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let response = Response::from_line(std::str::from_utf8(&output.stdout).unwrap().trim()).unwrap();
    assert!(matches!(response, Response::Error { id: 7, .. }));
    assert_eq!(response.error_code(), Some(code::INVALID_PATH));
}

#[test]
fn lists_folders_and_reads_with_the_existing_plugin_source() {
    let snapshot = snapshot();
    let host = provider(&snapshot);
    assert!(host.info.supports(op::READ));
    assert!(!host.info.supports(op::DELETE));
    let id = host.next_id();
    let root = responses(
        &host,
        Request::List {
            id,
            path: "/".into(),
            base: None,
        },
    );
    assert!(matches!(&root[0], Response::Location { path, parent: None, .. } if path == "/"));
    let items = root
        .iter()
        .find_map(|r| match r {
            Response::Items { items, .. } => Some(items),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        items
            .iter()
            .map(|item| (item.name.as_str(), item.kind))
            .collect::<Vec<_>>(),
        [("folder", Kind::Dir), ("two.txt", Kind::File)]
    );
    let id = host.next_id();
    let folder = responses(
        &host,
        Request::List {
            id,
            path: "folder/.".into(),
            base: Some("/".into()),
        },
    );
    assert!(
        matches!(&folder[0], Response::Location { path, parent: Some(parent), .. } if path == "/folder" && parent == "/")
    );
    assert!(folder
        .iter()
        .any(|r| matches!(r, Response::Items { items, .. } if items[0].name == "one.txt")));

    let mut file = PluginFile::open(
        host.clone(),
        "/folder/one.txt".into(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let mut bytes = [0; 2];
    assert_eq!(file.read_at(1, &mut bytes).unwrap(), 2);
    assert_eq!(&bytes, b"ne");
    assert_eq!(file.read_at(0, &mut bytes).unwrap(), 2);
    assert_eq!(&bytes, b"on");
}

#[test]
fn incomplete_invalid_and_cancelled_rewrites_do_not_modify_the_snapshot() {
    let snapshot = snapshot();
    let original = std::fs::read(snapshot.path()).unwrap();
    let host = provider(&snapshot);
    assert!(host.info.supports(op::CONTAINER_REWRITE));
    for mode in ["incomplete", "invalid", "cancel"] {
        let id = host.next_id();
        let mut replies = host.request(&Request::ContainerBegin {
            id,
            options: Default::default(),
            changes: vec![ContainerChange::AddFile { path: "new".into(), input: 0, meta: Default::default() }],
            inputs: vec![3],
        }).unwrap();
        assert!(matches!(replies.recv_timeout(Duration::from_secs(10)).unwrap(), Response::WriteReady { offset: 0, .. }));
        match mode {
            "incomplete" => host.send(&Request::ContainerCommit { id }).unwrap(),
            "invalid" => host.send(&Request::WriteChunk { id, offset: 1, data: "YWJj".into() }).unwrap(),
            "cancel" => host.send(&Request::Cancel { id: host.next_id(), target: id }).unwrap(),
            _ => unreachable!(),
        }
        let response = replies.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(response, Response::Error { .. }), "{response:?}");
        if mode == "cancel" { assert_eq!(response.error_code(), Some(code::CANCELLED)); }
        let read = responses(&host, Request::ContainerRead { id: host.next_id(), target: id, offset: 0, length: 1 });
        assert_eq!(read.last().unwrap().error_code(), Some(code::NOT_FOUND));
        assert_eq!(std::fs::read(snapshot.path()).unwrap(), original);
    }
}

#[test]
fn cancelling_a_committed_rewrite_discards_its_output() {
    let snapshot = snapshot();
    let original = std::fs::read(snapshot.path()).unwrap();
    let host = provider(&snapshot);
    let id = host.next_id();
    let mut replies = host.request(&Request::ContainerBegin {
        id,
        options: Default::default(),
        changes: vec![ContainerChange::Mkdir { path: "new".into(), parents: false, meta: Default::default() }],
        inputs: vec![],
    }).unwrap();
    assert!(matches!(replies.recv_timeout(Duration::from_secs(10)).unwrap(), Response::WriteReady { offset: 0, .. }));
    host.send(&Request::ContainerCommit { id }).unwrap();
    host.send(&Request::Cancel { id: host.next_id(), target: id }).unwrap();
    loop {
        match replies.recv_timeout(Duration::from_secs(10)).unwrap() {
            Response::WriteReady { .. } => {}
            response @ Response::Error { .. } => {
                assert_eq!(response.error_code(), Some(code::CANCELLED));
                break;
            }
            response => panic!("unexpected response: {response:?}"),
        }
    }
    let read = responses(&host, Request::ContainerRead { id: host.next_id(), target: id, offset: 0, length: 1 });
    assert_eq!(read.last().unwrap().error_code(), Some(code::NOT_FOUND));
    assert_eq!(std::fs::read(snapshot.path()).unwrap(), original);
}

#[test]
fn creates_a_new_archive_from_an_empty_snapshot() {
    let empty = NamedTempFile::new().unwrap();
    let host = provider(&empty);
    assert_eq!(
        host.info.version.as_deref(),
        Some(option_env!("XCMD_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")))
    );
    let create = host.info.container.as_ref().and_then(|rules| rules.create.as_ref()).unwrap();
    assert_eq!(create.extension_of("new.zip"), Some("zip"));
    assert!(create.levels.iter().any(|level| level == xcmd_protocol::level::BEST));
    // An empty snapshot is an empty archive.
    let listed = responses(&host, Request::List { id: host.next_id(), path: "/".into(), base: None });
    assert!(listed.iter().all(|r| !matches!(r, Response::Items { items, .. } if !items.is_empty())), "{listed:?}");

    // A level it didn't announce: refused before anything is staged.
    let id = host.next_id();
    let refused = responses(&host, Request::ContainerBegin {
        id,
        options: xcmd_protocol::ContainerOptions { level: Some("ultra".into()), comment: None },
        changes: vec![],
        inputs: vec![],
    });
    assert_eq!(refused.last().unwrap().error_code(), Some(code::UNSUPPORTED));

    let text = "a line of text to compress\n".repeat(400);
    let meta = xcmd_protocol::EntryMeta { mtime: Some(1_700_000_000), mode: Some(0o640), hidden: false };
    let id = host.next_id();
    let mut replies = host.request(&Request::ContainerBegin {
        id,
        options: xcmd_protocol::ContainerOptions { level: Some(xcmd_protocol::level::BEST.into()), comment: None },
        changes: vec![
            ContainerChange::Mkdir { path: "docs".into(), parents: false, meta: meta.clone() },
            ContainerChange::AddFile { path: "docs/a.txt".into(), input: 0, meta },
        ],
        inputs: vec![text.len() as u64],
    }).unwrap();
    assert!(matches!(replies.recv_timeout(Duration::from_secs(10)).unwrap(), Response::WriteReady { offset: 0, .. }));
    host.send(&Request::WriteChunk { id, offset: 0, data: STANDARD.encode(&text) }).unwrap();
    assert!(matches!(replies.recv_timeout(Duration::from_secs(10)).unwrap(), Response::WriteReady { .. }));
    host.send(&Request::ContainerCommit { id }).unwrap();
    let size = match replies.recv_timeout(Duration::from_secs(10)).unwrap() {
        Response::WriteReady { offset, .. } => offset,
        other => panic!("unexpected response: {other:?}"),
    };
    assert!(size < text.len() as u64 / 4, "compressed: {size}");
    let read = responses(&host, Request::ContainerRead { id: host.next_id(), target: id, offset: 0, length: size });
    let data = match &read[0] {
        Response::Data { data, .. } => STANDARD.decode(data).unwrap(),
        other => panic!("unexpected response: {other:?}"),
    };
    host.send(&Request::ContainerAbort { id }).unwrap();
    let archive = xcmd_plugin_zip::open(std::io::Cursor::new(data)).unwrap();
    let mut actual = Vec::new();
    archive.read_file("docs/a.txt", &mut actual, u64::MAX).unwrap();
    assert_eq!(actual, text.as_bytes());
    assert!(archive.entries().any(|entry| entry.path == "docs" && entry.directory));
}

#[test]
fn ordered_changes_compare_the_current_planned_entry() {
    let snapshot = snapshot();
    let host = provider(&snapshot);
    let id = host.next_id();
    let mut replies = host.request(&Request::ContainerBegin {
        id,
        options: Default::default(),
        changes: vec![
            ContainerChange::Rename { from: "two.txt".into(), to: "renamed".into() },
            ContainerChange::ReplaceFile { path: "renamed".into(), input: 1, expected: 0 },
            ContainerChange::ReplaceFile { path: "renamed".into(), input: 2, expected: 1 },
            ContainerChange::Copy { from: "renamed".into(), to: "copy".into() },
            ContainerChange::ReplaceFile { path: "copy".into(), input: 0, expected: 2 },
        ],
        inputs: vec![3, 3, 4],
    }).unwrap();
    assert!(matches!(replies.recv_timeout(Duration::from_secs(10)).unwrap(), Response::WriteReady { offset: 0, .. }));
    host.send(&Request::WriteChunk { id, offset: 0, data: STANDARD.encode(b"twonewlast") }).unwrap();
    assert!(matches!(replies.recv_timeout(Duration::from_secs(10)).unwrap(), Response::WriteReady { offset: 10, .. }));
    host.send(&Request::ContainerCommit { id }).unwrap();
    let size = match replies.recv_timeout(Duration::from_secs(10)).unwrap() {
        Response::WriteReady { offset, .. } => offset,
        other => panic!("unexpected response: {other:?}"),
    };
    let read = responses(&host, Request::ContainerRead { id: host.next_id(), target: id, offset: 0, length: size });
    let data = match &read[0] {
        Response::Data { data, .. } => STANDARD.decode(data).unwrap(),
        other => panic!("unexpected response: {other:?}"),
    };
    host.send(&Request::ContainerAbort { id }).unwrap();
    assert!(matches!(replies.recv_timeout(Duration::from_secs(10)).unwrap(), Response::Done { .. }));
    let archive = xcmd_plugin_zip::open(std::io::Cursor::new(data)).unwrap();
    for (name, expected) in [("renamed", b"last".as_slice()), ("copy", b"two".as_slice())] {
        let mut actual = Vec::new();
        archive.read_file(name, &mut actual, 100).unwrap();
        assert_eq!(actual, expected);
    }
}

#[test]
fn corrupt_entries_are_not_returned_to_the_client() {
    let mut snapshot = snapshot();
    let bytes = std::fs::read(snapshot.path()).unwrap();
    let name_len = u16::from_le_bytes(bytes[26..28].try_into().unwrap()) as u64;
    let extra_len = u16::from_le_bytes(bytes[28..30].try_into().unwrap()) as u64;
    let data_offset = 30 + name_len + extra_len;
    snapshot.seek(SeekFrom::Start(data_offset)).unwrap();
    snapshot.write_all(b"X").unwrap();
    snapshot.flush().unwrap();
    let host = provider(&snapshot);
    let mut file = PluginFile::open(
        host,
        "/folder/one.txt".into(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert!(file.read_at(0, &mut [0; 3]).is_err());
}

#[test]
fn mismatched_entry_size_is_rejected() {
    let mut snapshot = snapshot();
    let bytes = std::fs::read(snapshot.path()).unwrap();
    let central = bytes
        .windows(4)
        .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
        .unwrap();
    snapshot
        .seek(SeekFrom::Start((central + 24) as u64))
        .unwrap();
    snapshot
        .write_all(&(256u32 * 1024 * 1024 + 1).to_le_bytes())
        .unwrap();
    snapshot.flush().unwrap();
    let host = provider(&snapshot);
    let mut file = PluginFile::open(
        host,
        "/folder/one.txt".into(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert!(file.read_at(0, &mut [0; 1]).is_err());
}

#[test]
fn reads_and_mounts_an_entry_larger_than_256_mib() {
    let mut inner = NamedTempFile::new().unwrap();
    {
        let mut writer = ZipArchiveWriter::new(&mut inner);
        let (mut output, config) = writer.new_file("large.bin").start().unwrap();
        let mut data = config.wrap(&mut output);
        let block = vec![37; 1024 * 1024];
        for _ in 0..256 {
            data.write_all(&block).unwrap();
        }
        data.write_all(b"last").unwrap();
        let (_, descriptor) = data.finish().unwrap();
        output.finish(descriptor).unwrap();
        writer.finish().unwrap();
    }
    let size = inner.as_file().metadata().unwrap().len();
    assert!(size > 256 * 1024 * 1024);
    inner.seek(SeekFrom::Start(0)).unwrap();
    let mut outer = NamedTempFile::new().unwrap();
    {
        let mut writer = ZipArchiveWriter::new(&mut outer);
        let (mut output, config) = writer
            .new_file("inner.zip")
            .compression_method(CompressionMethod::DEFLATE)
            .start()
            .unwrap();
        let encoder = flate2::write::DeflateEncoder::new(&mut output, flate2::Compression::fast());
        let mut data = config.wrap(encoder);
        std::io::copy(&mut inner, &mut data).unwrap();
        let (encoder, descriptor) = data.finish().unwrap();
        encoder.finish().unwrap();
        output.finish(descriptor).unwrap();
        writer.finish().unwrap();
    }
    outer.flush().unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut source =
        PluginFile::open(provider(&outer), "/inner.zip".into(), cancelled.clone()).unwrap();
    let mut header = [0; 4];
    source.read_at(0, &mut header).unwrap();
    assert_eq!(&header, b"PK\x03\x04");

    let destination = tempfile::tempdir().unwrap();
    let extracted = destination.path().join("inner.zip");
    xcmd_core::transfer::create_local(&extracted, &mut source, None, &cancelled).unwrap();
    assert_eq!(std::fs::metadata(&extracted).unwrap().len(), size);
    inner.seek(SeekFrom::Start(0)).unwrap();
    let mut extracted = std::fs::File::open(extracted).unwrap();
    let mut expected = vec![0; 1024 * 1024];
    let mut actual = vec![0; expected.len()];
    loop {
        let count = inner.read(&mut expected).unwrap();
        if count == 0 {
            break;
        }
        extracted.read_exact(&mut actual[..count]).unwrap();
        assert_eq!(&actual[..count], &expected[..count]);
    }

    let source =
        PluginFile::open(provider(&outer), "/inner.zip".into(), cancelled.clone()).unwrap();
    let command = Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-zip"));
    let host = Arc::new(
        PluginHost::spawn_with_ranges(command, source, cancelled, Arc::new(|| {})).unwrap(),
    );
    let mut file =
        PluginFile::open(host, "/large.bin".into(), Arc::new(AtomicBool::new(false))).unwrap();
    let mut tail = [0; 4];
    file.read_at(256 * 1024 * 1024, &mut tail).unwrap();
    assert_eq!(&tail, b"last");
}

#[test]
fn nested_archive_can_be_mounted_from_a_plugin_read() {
    let mut inner_bytes = Vec::new();
    {
        let mut writer = ZipArchiveWriter::new(&mut inner_bytes);
        let (mut output, config) = writer
            .new_file("nested.txt")
            .compression_method(CompressionMethod::STORE)
            .start()
            .unwrap();
        let mut data = config.wrap(&mut output);
        data.write_all(b"nested content").unwrap();
        let (_, descriptor) = data.finish().unwrap();
        output.finish(descriptor).unwrap();
        writer.finish().unwrap();
    }
    let mut outer = NamedTempFile::new().unwrap();
    {
        let mut writer = ZipArchiveWriter::new(&mut outer);
        let (mut output, config) = writer
            .new_file("inner.zip")
            .compression_method(CompressionMethod::DEFLATE)
            .start()
            .unwrap();
        let encoder =
            flate2::write::DeflateEncoder::new(&mut output, flate2::Compression::default());
        let mut data = config.wrap(encoder);
        data.write_all(&inner_bytes).unwrap();
        let (encoder, descriptor) = data.finish().unwrap();
        encoder.finish().unwrap();
        output.finish(descriptor).unwrap();
        writer.finish().unwrap();
    }
    outer.flush().unwrap();
    let outer_host = provider(&outer);
    let mut source = PluginFile::open(
        outer_host,
        "/inner.zip".into(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let staged = mount::snapshot(&mut source, &AtomicBool::new(false)).unwrap();
    let staged_path = staged.path().to_owned();
    let command = Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-zip"));
    let inner_host =
        Arc::new(PluginHost::spawn_with_snapshot(command, staged, Arc::new(|| {})).unwrap());
    let mut file = PluginFile::open(
        inner_host.clone(),
        "/nested.txt".into(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let mut content = [0; 14];
    assert_eq!(file.read_at(0, &mut content).unwrap(), content.len());
    assert_eq!(&content, b"nested content");
    drop(inner_host);
    assert!(staged_path.exists());
    drop(file);
    assert!(!staged_path.exists());
}

#[test]
fn standalone_provider_mounts_a_nested_zip_through_ranges() {
    let inner = std::fs::read(snapshot().path()).unwrap();
    let mut outer = NamedTempFile::new().unwrap();
    {
        let mut writer = ZipArchiveWriter::new(&mut outer);
        let (mut output, config) = writer.new_file("inner.zip").start().unwrap();
        let mut data = config.wrap(&mut output);
        data.write_all(&inner).unwrap();
        let (_, descriptor) = data.finish().unwrap();
        output.finish(descriptor).unwrap();
        writer.finish().unwrap();
    }
    outer.flush().unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let source =
        PluginFile::open(provider(&outer), "/inner.zip".into(), cancelled.clone()).unwrap();
    let command = Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-zip"));
    let host = Arc::new(
        PluginHost::spawn_with_ranges(command, source, cancelled, Arc::new(|| {})).unwrap(),
    );
    let mut file =
        PluginFile::open(host, "/two.txt".into(), Arc::new(AtomicBool::new(false))).unwrap();
    let mut bytes = [0; 3];
    file.read_at(0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"two");
}

#[test]
fn local_mount_reads_in_place_until_the_file_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = &dir.path().join("archive.zip");
    std::fs::copy(snapshot().path(), path).unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let host = Arc::new(
        PluginHost::spawn_with_local(
            Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-zip")),
            path,
            mount::LocalVersion::of(path).unwrap(),
            &cancelled,
            Arc::new(|| {}),
        )
        .unwrap(),
    );
    let mut file = PluginFile::open(host.clone(), "/two.txt".into(), cancelled.clone()).unwrap();
    let mut bytes = [0; 3];
    file.read_at(0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"two");
    let mut copy = Vec::new();
    host.snapshot(cancelled.clone()).unwrap().read_to_end(&mut copy).unwrap();
    assert_eq!(copy, std::fs::read(path).unwrap());

    std::fs::OpenOptions::new().append(true).open(path).unwrap().write_all(b"x").unwrap();
    assert!(PluginFile::open(host.clone(), "/folder/one.txt".into(), cancelled.clone())
        .and_then(|mut file| file.read_at(0, &mut bytes))
        .is_err());
    assert!(host.snapshot(cancelled).is_err());
}

#[test]
fn failed_provider_start_discards_the_snapshot() {
    let staged = mount::snapshot(
        &mut xcmd_core::view::source::MemSource(b"not a zip".to_vec()),
        &AtomicBool::new(false),
    )
    .unwrap();
    let path = staged.path().to_owned();
    let command = Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-zip"));
    assert!(PluginHost::spawn_with_snapshot(command, staged, Arc::new(|| {})).is_err());
    assert!(!path.exists());
}

#[test]
fn rejects_invalid_paths_revisions_and_ranges() {
    let snapshot = snapshot();
    let host = provider(&snapshot);
    let id = host.next_id();
    let bad_path = responses(
        &host,
        Request::List {
            id,
            path: "../../outside".into(),
            base: Some("/".into()),
        },
    );
    assert!(
        matches!(&bad_path[0], Response::Error { code: Some(code), .. } if code == code::INVALID_PATH)
    );

    let id = host.next_id();
    let metadata = responses(
        &host,
        Request::Read {
            id,
            path: "/two.txt".into(),
            offset: 0,
            length: 0,
            revision: None,
        },
    );
    let revision = match &metadata[0] {
        Response::Data { revision, .. } => revision.clone(),
        _ => panic!("missing metadata"),
    };
    for (offset, length, revision) in [(0, 1, "wrong".to_owned()), (2, 2, revision)] {
        let id = host.next_id();
        let result = responses(
            &host,
            Request::Read {
                id,
                path: "/two.txt".into(),
                offset,
                length,
                revision: Some(revision),
            },
        );
        assert!(matches!(&result[0], Response::Error { .. }));
    }
}
