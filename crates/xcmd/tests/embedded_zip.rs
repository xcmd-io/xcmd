use std::io::Write;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use xcmd_core::host::PluginHost;
use xcmd_core::view::source::{ByteSource, PluginFile};
use xcmd_protocol::{Request, Response};

#[test]
fn embedded_rar_provider_reads_snapshot() {
    let bytes = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../xcmd-plugin-rar/tests/fixtures/test_read_format_rar5_stored.rar"
    ));
    let mut snapshot = tempfile::NamedTempFile::new().unwrap();
    snapshot.write_all(bytes).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd"));
    command.args(["--plugin", "rar"]);
    let host =
        Arc::new(PluginHost::spawn_with_snapshot(command, snapshot, Arc::new(|| {})).unwrap());
    let mut file = PluginFile::open(
        host,
        "/helloworld.txt".into(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let mut data = [0; 29];
    assert_eq!(file.read_at(0, &mut data).unwrap(), 29);
    assert_eq!(&data, b"hello libarchive test suite!\n");
}

#[test]
fn embedded_7z_provider_reads_snapshot() {
    let mut snapshot = tempfile::NamedTempFile::new().unwrap();
    {
        let mut writer = sevenz_rust2::ArchiveWriter::new(&mut snapshot).unwrap();
        let entry = sevenz_rust2::ArchiveEntry {
            name: "hello.txt".into(),
            ..Default::default()
        };
        writer
            .push_archive_entry(entry, Some(&b"hello"[..]))
            .unwrap();
        writer.finish().unwrap();
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd"));
    command.args(["--plugin", "7z"]);
    let host =
        Arc::new(PluginHost::spawn_with_snapshot(command, snapshot, Arc::new(|| {})).unwrap());
    let mut file =
        PluginFile::open(host, "/hello.txt".into(), Arc::new(AtomicBool::new(false))).unwrap();
    let mut data = [0; 5];
    assert_eq!(file.read_at(0, &mut data).unwrap(), 5);
    assert_eq!(&data, b"hello");
}

#[test]
fn embedded_zip_provider_lists_snapshot_contents() {
    let mut snapshot = tempfile::NamedTempFile::new().unwrap();
    {
        let mut archive = rawzip::ZipArchiveWriter::new(&mut snapshot);
        let (mut output, config) = archive.new_file("hello.txt").start().unwrap();
        let mut data = config.wrap(&mut output);
        data.write_all(b"hello").unwrap();
        let (_, descriptor) = data.finish().unwrap();
        output.finish(descriptor).unwrap();
        archive.finish().unwrap();
    }

    snapshot.flush().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd"));
    command.args(["--plugin", "zip"]);
    let host =
        Arc::new(PluginHost::spawn_with_snapshot(command, snapshot, Arc::new(|| {})).unwrap());
    let id = host.next_id();
    let mut replies = host
        .request(&Request::List {
            id,
            path: "/".into(),
            base: None,
        })
        .unwrap();
    let mut found = false;
    loop {
        match replies.recv_timeout(Duration::from_secs(10)).unwrap() {
            Response::Items { items, .. } => {
                found |= items.iter().any(|entry| entry.name == "hello.txt")
            }
            Response::Done { .. } => break,
            Response::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
    assert!(found);
}

#[test]
fn embedded_zip_provider_reads_nested_ranges() {
    let mut inner = Vec::new();
    {
        let mut archive = rawzip::ZipArchiveWriter::new(&mut inner);
        let (mut output, config) = archive.new_file("hello.txt").start().unwrap();
        let mut data = config.wrap(&mut output);
        data.write_all(b"hello").unwrap();
        let (_, descriptor) = data.finish().unwrap();
        output.finish(descriptor).unwrap();
        archive.finish().unwrap();
    }

    let mut outer = tempfile::NamedTempFile::new().unwrap();
    {
        let mut archive = rawzip::ZipArchiveWriter::new(&mut outer);
        let (mut output, config) = archive.new_file("inner.zip").start().unwrap();
        let mut data = config.wrap(&mut output);
        data.write_all(&inner).unwrap();
        let (_, descriptor) = data.finish().unwrap();
        output.finish(descriptor).unwrap();
        archive.finish().unwrap();
    }
    outer.flush().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd"));
    command.args(["--plugin", "zip"]);
    let parent =
        Arc::new(PluginHost::spawn_with_snapshot(command, outer, Arc::new(|| {})).unwrap());
    let cancelled = Arc::new(AtomicBool::new(false));
    let source = PluginFile::open(parent, "/inner.zip".into(), cancelled.clone()).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd"));
    command.args(["--plugin", "zip"]);
    let child = Arc::new(
        PluginHost::spawn_with_ranges(command, source, cancelled, Arc::new(|| {})).unwrap(),
    );
    let mut file =
        PluginFile::open(child, "/hello.txt".into(), Arc::new(AtomicBool::new(false))).unwrap();
    let mut data = [0; 5];
    file.read_at(0, &mut data).unwrap();
    assert_eq!(&data, b"hello");
}

#[test]
fn embedded_tar_and_compression_providers_work_without_standalone_binaries() {
    let mut tar_bytes = Vec::new();
    {
        let mut archive = tar::Builder::new(&mut tar_bytes);
        let mut header = tar::Header::new_ustar();
        header.set_size(5);
        header.set_mode(0o644);
        archive
            .append_data(&mut header, "hello.txt", &b"hello"[..])
            .unwrap();
        archive.finish().unwrap();
    }

    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(&tar_bytes).unwrap();
    let compressed = gzip.finish().unwrap();
    let mut xz =
        lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(3)).unwrap();
    xz.write_all(&tar_bytes).unwrap();
    let compressed_xz = xz.finish().unwrap();
    for (provider, name, bytes) in [
        ("tar", "test.tar", tar_bytes),
        ("gz", "test.tar.gz", compressed),
        ("xz", "test.tar.xz", compressed_xz),
    ] {
        let mut snapshot = tempfile::NamedTempFile::new().unwrap();
        snapshot.write_all(&bytes).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd"));
        command
            .args(["--plugin", provider])
            .env("XCMD_CONTAINER_NAME", name);
        let host =
            Arc::new(PluginHost::spawn_with_snapshot(command, snapshot, Arc::new(|| {})).unwrap());
        let mut file =
            PluginFile::open(host, "/hello.txt".into(), Arc::new(AtomicBool::new(false))).unwrap();
        let mut data = [0; 5];
        file.read_at(0, &mut data).unwrap();
        assert_eq!(&data, b"hello");
    }
}

#[test]
fn embedded_xz_mounts_from_gzip_ranges() {
    let mut tar_bytes = Vec::new();
    {
        let mut archive = tar::Builder::new(&mut tar_bytes);
        let mut header = tar::Header::new_ustar();
        header.set_size(5);
        header.set_mode(0o644);
        archive
            .append_data(&mut header, "hello.txt", &b"hello"[..])
            .unwrap();
        archive.finish().unwrap();
    }
    let mut xz =
        lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(3)).unwrap();
    xz.write_all(&tar_bytes).unwrap();
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(&xz.finish().unwrap()).unwrap();
    let mut snapshot = tempfile::NamedTempFile::new().unwrap();
    snapshot.write_all(&gzip.finish().unwrap()).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd"));
    command
        .args(["--plugin", "gz"])
        .env("XCMD_CONTAINER_NAME", "inner.tar.xz.gz");
    let parent =
        Arc::new(PluginHost::spawn_with_snapshot(command, snapshot, Arc::new(|| {})).unwrap());
    let cancelled = Arc::new(AtomicBool::new(false));
    let source = PluginFile::open(parent, "/inner.tar.xz".into(), cancelled.clone()).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd"));
    command
        .args(["--plugin", "xz"])
        .env("XCMD_CONTAINER_NAME", "inner.tar.xz");
    let child = Arc::new(
        PluginHost::spawn_with_ranges(command, source, cancelled, Arc::new(|| {})).unwrap(),
    );
    let mut file =
        PluginFile::open(child, "/hello.txt".into(), Arc::new(AtomicBool::new(false))).unwrap();
    let mut data = [0; 5];
    file.read_at(0, &mut data).unwrap();
    assert_eq!(&data, b"hello");
}
