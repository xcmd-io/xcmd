use std::io::{self, Seek, SeekFrom, Write};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use rars::{ArchiveVersion, Builder};
use sha2::{Digest, Sha256};
use xcmd_core::host::PluginHost;
use xcmd_core::view::source::{ByteSource, PluginFile};
use xcmd_protocol::{ContainerChange, Request, Response};

fn file(bytes: &[u8]) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(bytes).unwrap();
    file
}

fn fixture(name: &str) -> tempfile::NamedTempFile {
    let bytes = match name {
        "rar4" => &include_bytes!("fixtures/test_read_format_rar.rar")[..],
        "stored" => &include_bytes!("fixtures/test_read_format_rar5_stored.rar")[..],
        "solid" => &include_bytes!("fixtures/test_read_format_rar5_multiple_files_solid.rar")[..],
        "extra" => &include_bytes!("fixtures/test_read_format_rar5_unsupported_exfld.rar")[..],
        "link" => &include_bytes!("fixtures/test_read_format_rar5_symlink.rar")[..],
        "compressed" => &include_bytes!("fixtures/test_read_format_rar5_compressed.rar")[..],
        _ => panic!("unknown fixture"),
    };
    file(bytes)
}

fn generated() -> tempfile::NamedTempFile {
    let mut builder = Builder::new(ArchiveVersion::Rar50)
        .store(true)
        .comment(Some(b"archive comment".to_vec()));
    builder
        .add_bytes(
            b"folder/first".to_vec(),
            b"first".to_vec(),
            None,
            Some(0o100640),
        )
        .unwrap();
    builder
        .add_bytes(b"folder/second".to_vec(), b"second".to_vec(), None, None)
        .unwrap();
    builder
        .set_file_comment(b"folder/first", Some(b"member comment".to_vec()))
        .unwrap();
    builder
        .set_times(
            b"folder/first",
            rars::FileTimes {
                modified: rars::Timestamp::new(1_600_000_000, 123_456_700),
                created: Some(rars::Timestamp::from_unix_seconds(1_500_000_000)),
                accessed: None,
            },
        )
        .unwrap();
    file(&builder.to_bytes().unwrap())
}

fn read(archive: &xcmd_plugin_rar::Archive, name: &str, size: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    assert_eq!(archive.read_file(name, &mut bytes, size).unwrap(), size);
    bytes
}

#[test]
fn independently_generated_rar4_rar5_and_solid_archives() {
    let archive = xcmd_plugin_rar::open(fixture("rar4").reopen().unwrap()).unwrap();
    assert_eq!(read(&archive, "test.txt", 20), b"test text document\r\n");
    let archive = xcmd_plugin_rar::open(fixture("stored").reopen().unwrap()).unwrap();
    assert_eq!(
        read(&archive, "helloworld.txt", 29),
        b"hello libarchive test suite!\n"
    );
    let archive = xcmd_plugin_rar::open(fixture("solid").reopen().unwrap()).unwrap();
    let bytes = read(&archive, "test4.bin", 4096);
    assert_eq!(
        format!("{:x}", Sha256::digest(bytes)),
        "2627f40180217252956edb9a426e8d3e344adaf89019d3bccbe04f6c3416dcdd"
    );
    let archive = xcmd_plugin_rar::open(fixture("compressed").reopen().unwrap()).unwrap();
    assert_eq!(read(&archive, "test.bin", 1200).len(), 1200);
}

#[test]
fn legacy_rar13_signature_and_reads() {
    let mut builder = Builder::new(ArchiveVersion::Rar14).store(true);
    builder
        .add_bytes(b"file".to_vec(), b"legacy".to_vec(), None, None)
        .unwrap();
    let bytes = builder.to_bytes().unwrap();
    assert!(xcmd_plugin_rar::plugin_info()
        .container
        .unwrap()
        .matches_content(&bytes));
    let archive = xcmd_plugin_rar::open(file(&bytes).reopen().unwrap()).unwrap();
    assert_eq!(read(&archive, "file", 6), b"legacy");
}

#[test]
fn rewrite_can_be_read_by_an_external_tool() {
    let Some(tar) = std::env::var_os("XCMD_TEST_RAR_TAR") else {
        return;
    };
    let archive = xcmd_plugin_rar::open(generated().reopen().unwrap()).unwrap();
    let mut plan = archive.edit();
    plan.rename("folder/first", "folder/renamed").unwrap();
    let mut output = tempfile::NamedTempFile::new().unwrap();
    archive
        .rewrite(&plan, &mut output, &mut |_, _| unreachable!())
        .unwrap();
    output.flush().unwrap();
    let extracted = Command::new(tar)
        .arg("-xOf")
        .arg(output.path())
        .arg("folder/renamed")
        .output()
        .unwrap();
    assert!(
        extracted.status.success(),
        "{}",
        String::from_utf8_lossy(&extracted.stderr)
    );
    assert_eq!(extracted.stdout, b"first");
}

#[test]
fn new_entries_keep_their_modification_times() {
    let snapshot = generated();
    let archive = xcmd_plugin_rar::open(snapshot.reopen().unwrap()).unwrap();
    let mut plan = archive.edit();
    let meta = |mtime| xcmd_protocol::EntryMeta { mtime: Some(mtime), ..Default::default() };
    plan.add_directory_with("dated", meta(1_500_000_000)).unwrap();
    plan.add_file_with("dated/new", 1, meta(1_600_000_000)).unwrap();
    let mut result = tempfile::tempfile().unwrap();
    archive
        .rewrite(&plan, &mut result, &mut |_, sink| sink.write_all(b"new"))
        .unwrap();
    let parsed = rars::ArchiveReader::read_reader(result).unwrap();
    let modified = |name: &[u8]| {
        let member = parsed.members().find(|m| m.meta.name == name).unwrap();
        member.times().unwrap().modified
    };
    assert_eq!(modified(b"dated"), Some(rars::Timestamp::from_unix_seconds(1_500_000_000)));
    assert_eq!(modified(b"dated/new"), Some(rars::Timestamp::from_unix_seconds(1_600_000_000)));
}

#[test]
fn safe_rewrite_preserves_metadata_and_contents() {
    let snapshot = generated();
    let original = std::fs::read(snapshot.path()).unwrap();
    let archive = xcmd_plugin_rar::open(snapshot.reopen().unwrap()).unwrap();
    let mut plan = archive.edit();
    plan.copy("folder/first", "folder/copied").unwrap();
    plan.rename("folder/second", "folder/renamed").unwrap();
    plan.replace_file("folder/first", 0).unwrap();
    plan.add_file("folder/new", 1).unwrap();
    plan.add_directory("empty").unwrap();
    let mut result = tempfile::tempfile().unwrap();
    archive
        .rewrite(&plan, &mut result, &mut |id, sink| {
            sink.write_all(if id == 0 { b"changed" } else { b"new" })
        })
        .unwrap();
    let rewritten = xcmd_plugin_rar::open(result.try_clone().unwrap()).unwrap();
    assert_eq!(read(&rewritten, "folder/first", 7), b"changed");
    assert_eq!(read(&rewritten, "folder/copied", 5), b"first");
    assert_eq!(read(&rewritten, "folder/renamed", 6), b"second");
    assert_eq!(read(&rewritten, "folder/new", 3), b"new");
    assert_eq!(std::fs::read(snapshot.path()).unwrap(), original);
    let parsed = rars::ArchiveReader::read_reader(result).unwrap();
    let first = parsed
        .members()
        .find(|m| m.meta.name == b"folder/first")
        .unwrap();
    let copy = parsed
        .members()
        .find(|m| m.meta.name == b"folder/copied")
        .unwrap();
    assert_eq!(first.meta.file_attr, 0o100640);
    assert_eq!(copy.meta.file_attr, first.meta.file_attr);
    assert_eq!(first.times().unwrap(), copy.times().unwrap());
    assert_eq!(
        parsed.comment(None).unwrap(),
        Some(b"archive comment".to_vec())
    );
    let comments = parsed.member_comments(None).unwrap();
    let names: Vec<_> = parsed.members().map(|member| member.meta.name).collect();
    for name in [b"folder/first".as_slice(), b"folder/copied"] {
        let index = names
            .iter()
            .position(|candidate| candidate == name)
            .unwrap();
        assert_eq!(comments[index], Some(b"member comment".to_vec()));
    }
}

#[test]
fn independently_generated_rar5_with_unverified_metadata_is_read_only() {
    let archive = xcmd_plugin_rar::open(fixture("compressed").reopen().unwrap()).unwrap();
    let mut plan = archive.edit();
    plan.rename("test.bin", "renamed.bin").unwrap();
    let mut output = tempfile::tempfile().unwrap();
    assert_eq!(
        archive
            .rewrite(&plan, &mut output, &mut |_, _| unreachable!())
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(read(&archive, "test.bin", 1200).len(), 1200);
}

#[test]
fn markerless_archives_can_be_rewritten_repeatedly() {
    let mut bytes = std::fs::read(generated().path()).unwrap();
    let parsed = rars::ArchiveReader::read(&bytes).unwrap();
    let rars::Archive::Rar50Plus(raw) = parsed else {
        unreachable!()
    };
    let marker = raw
        .blocks
        .iter()
        .find_map(|block| match block {
            rars::rar50::Block::Service(service) if service.name == b"RARS" => Some(&service.block),
            _ => None,
        })
        .unwrap();
    bytes.drain(marker.offset..marker.data_range.end);
    let archive = xcmd_plugin_rar::open(file(&bytes).reopen().unwrap()).unwrap();
    let mut plan = archive.edit();
    plan.rename("folder/first", "folder/renamed").unwrap();
    let mut first = tempfile::tempfile().unwrap();
    archive
        .rewrite(&plan, &mut first, &mut |_, _| unreachable!())
        .unwrap();
    let rewritten = xcmd_plugin_rar::open(first).unwrap();
    assert_eq!(read(&rewritten, "folder/renamed", 5), b"first");
    let mut plan = rewritten.edit();
    plan.rename("folder/renamed", "folder/final").unwrap();
    let mut second = tempfile::tempfile().unwrap();
    rewritten
        .rewrite(&plan, &mut second, &mut |_, _| unreachable!())
        .unwrap();
    let final_archive = xcmd_plugin_rar::open(second).unwrap();
    assert_eq!(read(&final_archive, "folder/final", 5), b"first");
}

#[test]
fn deleting_the_last_member_produces_a_valid_empty_archive() {
    let mut builder = Builder::new(ArchiveVersion::Rar50).store(true);
    builder
        .add_bytes(b"only".to_vec(), b"x".to_vec(), None, None)
        .unwrap();
    let archive =
        xcmd_plugin_rar::open(file(&builder.to_bytes().unwrap()).reopen().unwrap()).unwrap();
    let mut plan = archive.edit();
    plan.remove("only").unwrap();
    let mut output = tempfile::tempfile().unwrap();
    archive
        .rewrite(&plan, &mut output, &mut |_, _| unreachable!())
        .unwrap();
    let rewritten = xcmd_plugin_rar::open(output).unwrap();
    assert!(rewritten.read_file("only", &mut Vec::new(), 1).is_err());
}

#[test]
fn unsupported_metadata_links_and_corruption_are_refused() {
    for (name, entry) in [("extra", "file.txt"), ("link", "file.txt")] {
        let archive = xcmd_plugin_rar::open(fixture(name).reopen().unwrap()).unwrap();
        let mut plan = archive.edit();
        plan.rename(entry, "renamed").unwrap();
        let error = archive
            .rewrite(
                &plan,
                &mut tempfile::tempfile().unwrap(),
                &mut |_, _| unreachable!(),
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }
    let mut bytes = std::fs::read(fixture("stored").path()).unwrap();
    let position = bytes
        .windows(16)
        .position(|part| part == b"hello libarchive")
        .unwrap();
    bytes[position] ^= 1;
    let archive = xcmd_plugin_rar::open(file(&bytes).reopen().unwrap()).unwrap();
    assert!(archive
        .read_file("helloworld.txt", &mut Vec::new(), 29)
        .is_err());
    let mut plan = archive.edit();
    plan.remove("helloworld.txt").unwrap();
    assert!(archive
        .rewrite(
            &plan,
            &mut tempfile::tempfile().unwrap(),
            &mut |_, _| unreachable!()
        )
        .is_err());
}

#[test]
fn duplicates_and_file_directory_collisions_are_rejected() {
    for names in [vec!["same", "same"], vec!["a", "a/b"], vec!["a/b", "a"]] {
        let mut builder = Builder::new(ArchiveVersion::Rar50)
            .store(true)
            .allow_duplicate_names(true);
        for name in names {
            builder
                .add_bytes(name.as_bytes().to_vec(), b"x".to_vec(), None, None)
                .unwrap();
        }
        assert!(
            xcmd_plugin_rar::open(file(&builder.to_bytes().unwrap()).reopen().unwrap()).is_err()
        );
    }
}

#[test]
fn unsafe_member_paths_are_rejected() {
    let mut builder = Builder::new(ArchiveVersion::Rar50).store(true);
    builder
        .add_bytes(b"xx/file".to_vec(), b"x".to_vec(), None, None)
        .unwrap();
    let mut bytes = builder.to_bytes().unwrap();
    let parsed = rars::ArchiveReader::read(&bytes).unwrap();
    let rars::Archive::Rar50Plus(raw) = parsed else {
        unreachable!()
    };
    let header = raw
        .blocks
        .iter()
        .find_map(|block| match block {
            rars::rar50::Block::File(file) => Some(&file.block),
            _ => None,
        })
        .unwrap();
    let offset = header.offset;
    let end = header.data_range.start;
    let name = bytes[offset..end]
        .windows(7)
        .position(|part| part == b"xx/file")
        .unwrap()
        + offset;
    bytes[name..name + 7].copy_from_slice(b"../file");
    let crc = crc32fast::hash(&bytes[offset + 4..end]);
    bytes[offset..offset + 4].copy_from_slice(&crc.to_le_bytes());
    let error = match xcmd_plugin_rar::open(file(&bytes).reopen().unwrap()) {
        Ok(_) => panic!("unsafe path was accepted"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("unsafe path"), "{error}");
}

#[test]
fn locked_archives_cannot_be_edited() {
    let mut builder = Builder::new(ArchiveVersion::Rar50)
        .store(true)
        .archive_metadata(None, true, false)
        .unwrap();
    builder
        .add_bytes(b"file".to_vec(), b"x".to_vec(), None, None)
        .unwrap();
    let archive =
        xcmd_plugin_rar::open(file(&builder.to_bytes().unwrap()).reopen().unwrap()).unwrap();
    let mut plan = archive.edit();
    plan.remove("file").unwrap();
    assert_eq!(
        archive
            .rewrite(
                &plan,
                &mut tempfile::tempfile().unwrap(),
                &mut |_, _| unreachable!()
            )
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
}

#[test]
fn trailing_bytes_and_legacy_edits_are_refused() {
    let mut bytes = std::fs::read(fixture("stored").path()).unwrap();
    bytes.extend_from_slice(b"unknown trailer");
    let archive = xcmd_plugin_rar::open(file(&bytes).reopen().unwrap()).unwrap();
    let mut plan = archive.edit();
    plan.rename("helloworld.txt", "renamed").unwrap();
    assert_eq!(
        archive
            .rewrite(
                &plan,
                &mut tempfile::tempfile().unwrap(),
                &mut |_, _| unreachable!()
            )
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    let archive = xcmd_plugin_rar::open(fixture("rar4").reopen().unwrap()).unwrap();
    let mut plan = archive.edit();
    plan.rename("test.txt", "renamed").unwrap();
    assert_eq!(
        archive
            .rewrite(
                &plan,
                &mut tempfile::tempfile().unwrap(),
                &mut |_, _| unreachable!()
            )
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
}

#[test]
fn cancellation_is_reported() {
    struct Cancelled;
    impl Write for Cancelled {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
        }
    }
    impl Seek for Cancelled {
        fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
            Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
        }
    }
    let archive = xcmd_plugin_rar::open(fixture("solid").reopen().unwrap()).unwrap();
    assert_eq!(
        archive
            .read_file("test4.bin", &mut Cancelled, 4096)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Interrupted
    );
    let archive = xcmd_plugin_rar::open(generated().reopen().unwrap()).unwrap();
    let mut plan = archive.edit();
    plan.remove("folder/first").unwrap();
    assert_eq!(
        archive
            .rewrite(&plan, &mut Cancelled, &mut |_, _| unreachable!())
            .unwrap_err()
            .kind(),
        io::ErrorKind::Interrupted
    );
}

#[test]
fn standalone_provider_mounts_nested_rar_and_rewrites() {
    let exe = env!("CARGO_BIN_EXE_xcmd-plugin-rar");
    let discovery = PluginHost::spawn(Command::new(exe), Arc::new(|| {})).unwrap();
    let rules = discovery.info.container.as_ref().unwrap();
    assert!(rules.matches_name("data.RAR"));
    assert!(rules.matches_content(b"RE~^"));
    assert!(rules.matches_content(b"Rar!\x1a\x07\x00"));
    assert!(rules.matches_content(b"Rar!\x1a\x07\x01\x00"));

    let inner = std::fs::read(fixture("stored").path()).unwrap();
    let mut builder = Builder::new(ArchiveVersion::Rar50).store(true);
    builder
        .add_bytes(b"inner.rar".to_vec(), inner, None, None)
        .unwrap();
    let parent = Arc::new(
        PluginHost::spawn_with_snapshot(
            Command::new(exe),
            file(&builder.to_bytes().unwrap()),
            Arc::new(|| {}),
        )
        .unwrap(),
    );
    let cancelled = Arc::new(AtomicBool::new(false));
    let source = PluginFile::open(parent, "/inner.rar".into(), cancelled.clone()).unwrap();
    let child = Arc::new(
        PluginHost::spawn_with_ranges(Command::new(exe), source, cancelled, Arc::new(|| {}))
            .unwrap(),
    );
    let mut member = PluginFile::open(
        child,
        "/helloworld.txt".into(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let mut bytes = [0; 29];
    assert_eq!(member.read_at(0, &mut bytes).unwrap(), 29);
    assert_eq!(&bytes, b"hello libarchive test suite!\n");

    let host = Arc::new(
        PluginHost::spawn_with_snapshot(Command::new(exe), generated(), Arc::new(|| {})).unwrap(),
    );
    let id = host.next_id();
    let mut replies = host
        .request(&Request::ContainerBegin {
            id,
            options: Default::default(),
            changes: vec![ContainerChange::Rename {
                from: "folder/first".into(),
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
    let mut replies = host
        .request(&Request::ContainerRead {
            id: host.next_id(),
            target: id,
            offset: 0,
            length: size,
        })
        .unwrap();
    let Response::Data { data, .. } = replies.recv_timeout(Duration::from_secs(30)).unwrap() else {
        panic!("missing replacement")
    };
    let archive =
        xcmd_plugin_rar::open(file(&STANDARD.decode(data).unwrap()).reopen().unwrap()).unwrap();
    assert_eq!(read(&archive, "folder/renamed", 5), b"first");
}

#[test]
fn stale_replacement_does_not_change_archive() {
    let exe = env!("CARGO_BIN_EXE_xcmd-plugin-rar");
    let host = Arc::new(
        PluginHost::spawn_with_snapshot(Command::new(exe), generated(), Arc::new(|| {})).unwrap(),
    );
    let id = host.next_id();
    let mut replies = host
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
    assert!(matches!(
        replies.recv_timeout(Duration::from_secs(30)).unwrap(),
        Response::WriteReady { offset: 0, .. }
    ));
    host.send(&Request::WriteChunk {
        id,
        offset: 0,
        data: STANDARD.encode(b"newwrong"),
    })
    .unwrap();
    replies.recv_timeout(Duration::from_secs(30)).unwrap();
    host.send(&Request::ContainerCommit { id }).unwrap();
    assert!(matches!(
        replies.recv_timeout(Duration::from_secs(30)).unwrap(),
        Response::Error { .. }
    ));
    let mut member = PluginFile::open(
        host,
        "/folder/first".into(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let mut bytes = [0; 5];
    assert_eq!(member.read_at(0, &mut bytes).unwrap(), 5);
    assert_eq!(&bytes, b"first");
}
