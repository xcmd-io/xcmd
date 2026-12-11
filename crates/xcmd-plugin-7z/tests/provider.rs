use std::io::{Read, Seek, SeekFrom, Write};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use sevenz_rust2::{
    ArchiveEntry, ArchiveReader, ArchiveWriter, EncoderConfiguration, EncoderMethod, Password,
    SourceReader,
};
use xcmd_core::host::PluginHost;
use xcmd_core::view::source::{ByteSource, PluginFile};
use xcmd_protocol::{ContainerChange, Request, Response};

fn entry(name: &str) -> ArchiveEntry {
    ArchiveEntry {
        name: name.into(),
        ..ArchiveEntry::default()
    }
}

fn archive(solid: bool) -> tempfile::NamedTempFile {
    let mut snapshot = tempfile::NamedTempFile::new().unwrap();
    {
        let mut writer = ArchiveWriter::new(&mut snapshot).unwrap();
        if solid {
            let mut first = entry("folder/first");
            let mut second = entry("folder/second");
            first.has_stream = true;
            second.has_stream = true;
            writer
                .push_archive_entries(
                    vec![first, second],
                    vec![
                        SourceReader::new(&b"first"[..]),
                        SourceReader::new(&b"second"[..]),
                    ],
                )
                .unwrap();
        } else {
            writer
                .push_archive_entry(entry("folder/first"), Some(&b"first"[..]))
                .unwrap();
            writer
                .push_archive_entry(entry("folder/second"), Some(&b"second"[..]))
                .unwrap();
        }
        writer.finish().unwrap();
    }
    snapshot
}

#[test]
fn standalone_provider_reads_solid_entries_and_rewrites() {
    let exe = env!("CARGO_BIN_EXE_xcmd-plugin-7z");
    let discovery = PluginHost::spawn(Command::new(exe), Arc::new(|| {})).unwrap();
    let rules = discovery.info.container.as_ref().unwrap();
    assert!(rules.matches_name("data.7Z"));
    assert!(rules.matches_content(&[0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c]));
    let snapshot = archive(true);
    let host = Arc::new(
        PluginHost::spawn_with_snapshot(Command::new(exe), snapshot, Arc::new(|| {})).unwrap(),
    );
    let mut file = PluginFile::open(
        host.clone(),
        "/folder/second".into(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let mut bytes = [0; 6];
    assert_eq!(file.read_at(0, &mut bytes).unwrap(), 6);
    assert_eq!(&bytes, b"second");

    let id = host.next_id();
    let mut replies = host
        .request(&Request::ContainerBegin {
            id,
            options: Default::default(),
            changes: vec![ContainerChange::Rename {
                from: "folder/second".into(),
                to: "folder/renamed".into(),
            }],
            inputs: vec![],
        })
        .unwrap();
    assert!(matches!(
        replies.recv_timeout(Duration::from_secs(30)).unwrap(),
        Response::WriteReady { offset: 0, .. }
    ));
    host.send(&Request::ContainerCommit { id }).unwrap();
    let size = match replies.recv_timeout(Duration::from_secs(30)).unwrap() {
        Response::WriteReady { offset, .. } => offset,
        other => panic!("rewrite failed: {other:?}"),
    };
    let mut output = host
        .request(&Request::ContainerRead {
            id: host.next_id(),
            target: id,
            offset: 0,
            length: size,
        })
        .unwrap();
    let Response::Data { data, .. } = output.recv_timeout(Duration::from_secs(30)).unwrap() else {
        panic!("missing replacement")
    };
    let mut replacement = tempfile::tempfile().unwrap();
    replacement
        .write_all(&STANDARD.decode(data).unwrap())
        .unwrap();
    let archive = xcmd_plugin_7z::open(replacement).unwrap();
    let mut contents = Vec::new();
    archive
        .read_file("folder/renamed", &mut contents, 6)
        .unwrap();
    assert_eq!(contents, b"second");
}

#[test]
fn nested_7z_mount_reads_through_range_source() {
    let exe = env!("CARGO_BIN_EXE_xcmd-plugin-7z");
    let mut inner = Vec::new();
    archive(true)
        .reopen()
        .unwrap()
        .read_to_end(&mut inner)
        .unwrap();
    let mut outer = tempfile::NamedTempFile::new().unwrap();
    {
        let mut writer = ArchiveWriter::new(&mut outer).unwrap();
        writer
            .push_archive_entry(entry("inner.7z"), Some(inner.as_slice()))
            .unwrap();
        writer.finish().unwrap();
    }
    let parent = Arc::new(
        PluginHost::spawn_with_snapshot(Command::new(exe), outer, Arc::new(|| {})).unwrap(),
    );
    let cancelled = Arc::new(AtomicBool::new(false));
    let source = PluginFile::open(parent, "/inner.7z".into(), cancelled.clone()).unwrap();
    let child = Arc::new(
        PluginHost::spawn_with_ranges(Command::new(exe), source, cancelled, Arc::new(|| {}))
            .unwrap(),
    );
    let mut file = PluginFile::open(
        child,
        "/folder/second".into(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let mut bytes = [0; 6];
    file.read_at(0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"second");
}

#[test]
fn cancelling_while_skipping_a_solid_member_interrupts_the_read() {
    struct Cancelled;
    impl Write for Cancelled {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            panic!("earlier member must not be written to the output")
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            ))
        }
    }

    let archive = xcmd_plugin_7z::open(archive(true).reopen().unwrap()).unwrap();
    let error = archive
        .read_file("folder/second", &mut Cancelled, 6)
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
}

#[test]
fn cancelling_during_compression_interrupts_the_rewrite() {
    struct CancelledOutput;
    impl Write for CancelledOutput {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            ))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Seek for CancelledOutput {
        fn seek(&mut self, _: SeekFrom) -> std::io::Result<u64> {
            Ok(0)
        }
    }
    let archive = xcmd_plugin_7z::open(archive(false).reopen().unwrap()).unwrap();
    let mut plan = archive.edit();
    plan.rename("folder/first", "folder/renamed").unwrap();
    let error = archive
        .rewrite(&plan, &mut CancelledOutput, &mut |_, _| unreachable!())
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
}

#[test]
fn unsafe_paths_and_duplicates_are_rejected() {
    for names in [
        vec!["../evil"],
        vec!["a", "a"],
        vec!["a", "a/b"],
        vec!["a\\b"],
    ] {
        let mut file = tempfile::tempfile().unwrap();
        let mut writer = ArchiveWriter::new(&mut file).unwrap();
        for name in names {
            writer
                .push_archive_entry(entry(name), Some(&b"x"[..]))
                .unwrap();
        }
        writer.finish().unwrap();
        assert!(xcmd_plugin_7z::open(file).is_err());
    }
}

#[test]
fn modified_archive_with_unverified_extra_data_cannot_be_rewritten() {
    let mut file = archive(false).reopen().unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    file.write_all(b"unknown extra data").unwrap();
    let archive = xcmd_plugin_7z::open(file).unwrap();
    let mut plan = archive.edit();
    plan.rename("folder/first", "folder/new").unwrap();
    let mut output = tempfile::tempfile().unwrap();
    let error = archive
        .rewrite(&plan, &mut output, &mut |_, _| unreachable!())
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
}

#[test]
fn rewrite_preserves_unchanged_files() {
    let snapshot = archive(false);
    let mut original = Vec::new();
    snapshot
        .reopen()
        .unwrap()
        .read_to_end(&mut original)
        .unwrap();
    let archive = xcmd_plugin_7z::open(snapshot.reopen().unwrap()).unwrap();
    let mut plan = archive.edit();
    plan.replace_file("folder/first", 0).unwrap();
    plan.add_file("folder/new", 1).unwrap();
    let mut output = tempfile::tempfile().unwrap();
    archive
        .rewrite(&plan, &mut output, &mut |id, sink| {
            sink.write_all(if id == 0 { b"changed" } else { b"new" })
        })
        .unwrap();
    let rewritten = xcmd_plugin_7z::open(output).unwrap();
    let mut result = Vec::new();
    rewritten.read_file("folder/first", &mut result, 7).unwrap();
    assert_eq!(result, b"changed");
    result.clear();
    rewritten
        .read_file("folder/second", &mut result, 6)
        .unwrap();
    assert_eq!(result, b"second");
    let mut after = Vec::new();
    snapshot.reopen().unwrap().read_to_end(&mut after).unwrap();
    assert_eq!(original, after);
}

#[test]
fn new_entries_keep_their_modification_times() {
    let snapshot = archive(false);
    let archive = xcmd_plugin_7z::open(snapshot.reopen().unwrap()).unwrap();
    let mut plan = archive.edit();
    let meta = |mtime| xcmd_protocol::EntryMeta { mtime: Some(mtime), ..Default::default() };
    plan.add_directory_with("dated", meta(1_500_000_000)).unwrap();
    plan.add_file_with("dated/new", 1, meta(1_600_000_000)).unwrap();
    plan.add_file("undated", 1).unwrap();
    let mut output = tempfile::tempfile().unwrap();
    archive
        .rewrite(&plan, &mut output, &mut |_, sink| sink.write_all(b"new"))
        .unwrap();
    output.seek(SeekFrom::Start(0)).unwrap();
    let reader = ArchiveReader::new(output, Password::empty()).unwrap();
    let modified = |name: &str| {
        let entry = reader.archive().files.iter().find(|e| e.name == name).unwrap();
        entry.has_last_modified_date.then(|| {
            let time: std::time::SystemTime = entry.last_modified_date.into();
            time.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
        })
    };
    assert_eq!(modified("dated"), Some(1_500_000_000));
    assert_eq!(modified("dated/new"), Some(1_600_000_000));
    assert_eq!(modified("undated"), None);
}

#[test]
fn corrupt_entry_is_rejected() {
    let mut file = tempfile::tempfile().unwrap();
    {
        let mut writer = ArchiveWriter::new(&mut file).unwrap();
        writer.set_content_methods(vec![EncoderConfiguration::new(EncoderMethod::COPY)]);
        writer
            .push_archive_entry(entry("file"), Some(&b"contents"[..]))
            .unwrap();
        writer.finish().unwrap();
    }
    file.seek(SeekFrom::Start(32)).unwrap();
    file.write_all(b"X").unwrap();
    let archive = xcmd_plugin_7z::open(file).unwrap();
    assert!(archive.read_file("file", &mut Vec::new(), 8).is_err());
}

#[test]
fn symbolic_links_are_not_read_or_rewritten() {
    let mut file = tempfile::tempfile().unwrap();
    {
        let mut writer = ArchiveWriter::new(&mut file).unwrap();
        let mut link = entry("link");
        link.has_windows_attributes = true;
        link.windows_attributes = 0x8000 | (0o120777 << 16);
        writer
            .push_archive_entry(link, Some(&b"target"[..]))
            .unwrap();
        writer.finish().unwrap();
    }
    let archive = xcmd_plugin_7z::open(file).unwrap();
    assert_eq!(
        archive
            .read_file("link", &mut Vec::new(), 6)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::Unsupported
    );
    let mut plan = archive.edit();
    plan.remove("link").unwrap();
    let error = archive
        .rewrite(
            &plan,
            &mut tempfile::tempfile().unwrap(),
            &mut |_, _| unreachable!(),
        )
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
}

#[test]
fn stale_replacement_does_not_change_archive() {
    let exe = env!("CARGO_BIN_EXE_xcmd-plugin-7z");
    let host = Arc::new(
        PluginHost::spawn_with_snapshot(Command::new(exe), archive(false), Arc::new(|| {}))
            .unwrap(),
    );
    let id = host.next_id();
    let mut responses = host
        .request(&Request::ContainerBegin {
            id,
            options: Default::default(),
            changes: vec![ContainerChange::ReplaceFile {
                path: "folder/first".into(),
                input: 0,
                expected: 1,
            }],
            inputs: vec![3, 5],
        })
        .unwrap();
    responses.recv_timeout(Duration::from_secs(30)).unwrap();
    host.send(&Request::WriteChunk {
        id,
        offset: 0,
        data: STANDARD.encode(b"newwrong"),
    })
    .unwrap();
    responses.recv_timeout(Duration::from_secs(30)).unwrap();
    host.send(&Request::ContainerCommit { id }).unwrap();
    assert!(matches!(
        responses.recv_timeout(Duration::from_secs(30)).unwrap(),
        Response::Error { .. }
    ));
    let mut file = PluginFile::open(
        host,
        "/folder/first".into(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let mut bytes = [0; 5];
    file.read_at(0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"first");
}

#[test]
fn metadata_and_repeated_edits_are_preserved() {
    let mut file = tempfile::tempfile().unwrap();
    {
        let mut writer = ArchiveWriter::new(&mut file).unwrap();
        let mut item = entry("file");
        item.has_windows_attributes = true;
        item.windows_attributes = 0x8000 | (0o100755 << 16);
        item.has_last_modified_date = true;
        item.last_modified_date = 123456789u64.into();
        writer.push_archive_entry(item, Some(&b"data"[..])).unwrap();
        writer.finish().unwrap();
    }
    let archive = xcmd_plugin_7z::open(file).unwrap();
    let mut plan = archive.edit();
    plan.rename("file", "renamed").unwrap();
    let mut first = tempfile::tempfile().unwrap();
    archive
        .rewrite(&plan, &mut first, &mut |_, _| unreachable!())
        .unwrap();

    let metadata = ArchiveReader::new(first.try_clone().unwrap(), Password::empty())
        .unwrap()
        .archive()
        .files[0]
        .clone();
    assert_eq!(metadata.name, "renamed");
    assert_eq!(metadata.windows_attributes, 0x8000 | (0o100755 << 16));
    assert!(metadata.has_last_modified_date);
    assert_eq!(u64::from(metadata.last_modified_date), 123456789);

    let archive = xcmd_plugin_7z::open(first).unwrap();
    let mut plan = archive.edit();
    plan.add_directory("empty").unwrap();
    let mut second = tempfile::tempfile().unwrap();
    archive
        .rewrite(&plan, &mut second, &mut |_, _| unreachable!())
        .unwrap();
    let archive = xcmd_plugin_7z::open(second).unwrap();
    let mut data = Vec::new();
    archive.read_file("renamed", &mut data, 4).unwrap();
    assert_eq!(data, b"data");
}

#[test]
fn provider_tells_and_changes_entry_times_permissions_and_hidden() {
    use xcmd_container::ContainerArchive as _;
    use xcmd_protocol::{op, ModeChange, ModeOp, PropValue};
    let exe = env!("CARGO_BIN_EXE_xcmd-plugin-7z");
    let host = Arc::new(PluginHost::spawn_with_snapshot(Command::new(exe), archive(false), Arc::new(|| {})).unwrap());
    assert!(host.info.supports(op::PROPS) && host.info.supports(op::CONTAINER_META));
    assert!(host.info.prop("mode").is_some_and(|d| d.recurse));

    let id = host.next_id();
    let mut replies = host.request(&Request::Props { id, path: "/folder".into(), names: vec!["first".into(), "gone".into()] }).unwrap();
    match replies.recv_timeout(Duration::from_secs(30)).unwrap() {
        Response::Props { items, .. } => {
            assert_eq!(items.len(), 1, "no values for a missing entry");
            assert_eq!(items[0].name, "first");
        }
        other => panic!("{other:?}"),
    }

    let id = host.next_id();
    let mut replies = host
        .request(&Request::ContainerBegin {
            id,
            options: Default::default(),
            changes: vec![ContainerChange::SetMeta {
                path: "folder".into(),
                mtime: Some(1_700_000_000),
                mode: Some(ModeChange::same(ModeOp::Set(0o640))),
                hidden: Some(true),
                recurse: true,
            }],
            inputs: vec![],
        })
        .unwrap();
    assert!(matches!(replies.recv_timeout(Duration::from_secs(30)).unwrap(), Response::WriteReady { offset: 0, .. }));
    host.send(&Request::ContainerCommit { id }).unwrap();
    let size = match replies.recv_timeout(Duration::from_secs(30)).unwrap() {
        Response::WriteReady { offset, .. } => offset,
        other => panic!("rewrite failed: {other:?}"),
    };
    let mut output = host.request(&Request::ContainerRead { id: host.next_id(), target: id, offset: 0, length: size }).unwrap();
    let Response::Data { data, .. } = output.recv_timeout(Duration::from_secs(30)).unwrap() else { panic!("missing replacement") };
    let mut replacement = tempfile::tempfile().unwrap();
    replacement.write_all(&STANDARD.decode(data).unwrap()).unwrap();
    let archive = xcmd_plugin_7z::open(replacement).unwrap();
    for name in ["folder/first", "folder/second"] {
        let e = archive.entry(name).unwrap();
        assert_eq!((e.mtime, e.mode, e.hidden), (Some(1_700_000_000), Some(0o640), Some(true)), "{name}");
    }
    let mut contents = Vec::new();
    archive.read_file("folder/first", &mut contents, 5).unwrap();
    assert_eq!(contents, b"first");
    let _ = PropValue::Null;
}
