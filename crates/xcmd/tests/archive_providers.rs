//! The archive providers run by xcmd-core's host: from a snapshot, and
//! from ranges of a file inside another archive (`XCMD-RANGE-1`). The
//! providers are packages of their own, not part of xcmd; here the test
//! binary plays them (see [`provider_fixture`]).

use std::io::Write;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use xcmd_core::host::PluginHost;
use xcmd_core::view::source::{ByteSource, PluginFile};
use xcmd_protocol::{Request, Response};

/// The test binary, started as archive provider `name` (with the snapshot
/// the host appends after `--`, or none for ranges).
fn provider(name: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "provider_fixture", "--nocapture", "--"]);
    command.env("XCMD_PROVIDER_FIXTURE", name);
    command
}

/// Not a test of its own: [`provider`] runs it as a provider process.
#[test]
fn provider_fixture() {
    let Ok(name) = std::env::var("XCMD_PROVIDER_FIXTURE") else { return };
    let mut args = std::env::args_os().skip_while(|arg| arg != "--");
    args.next();
    let snapshot = args.next().map(std::path::PathBuf::from);
    let snapshot = snapshot.as_deref();
    let result = match name.as_str() {
        "zip" => xcmd_plugin_zip::run(snapshot),
        "tar" => xcmd_plugin_tar::run(snapshot),
        "gz" => xcmd_plugin_gz::run(snapshot),
        "xz" => xcmd_plugin_xz::run(snapshot),
        "bz2" => xcmd_plugin_bz2::run(snapshot),
        "zst" => xcmd_plugin_zst::run(snapshot),
        "iso" => xcmd_plugin_iso::run(snapshot),
        "7z" => xcmd_plugin_7z::run(snapshot),
        "rar" => xcmd_plugin_rar::run(snapshot),
        other => panic!("no provider {other:?}"),
    };
    result.unwrap();
    std::process::exit(0);
}

#[test]
fn provider_rar_provider_reads_snapshot() {
    let bytes = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../xcmd-plugin-rar/tests/fixtures/test_read_format_rar5_stored.rar"
    ));
    let mut snapshot = tempfile::NamedTempFile::new().unwrap();
    snapshot.write_all(bytes).unwrap();
    let command = provider("rar");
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
fn provider_7z_provider_reads_snapshot() {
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
    let command = provider("7z");
    let host =
        Arc::new(PluginHost::spawn_with_snapshot(command, snapshot, Arc::new(|| {})).unwrap());
    let mut file =
        PluginFile::open(host, "/hello.txt".into(), Arc::new(AtomicBool::new(false))).unwrap();
    let mut data = [0; 5];
    assert_eq!(file.read_at(0, &mut data).unwrap(), 5);
    assert_eq!(&data, b"hello");
}

#[test]
fn provider_zip_provider_lists_snapshot_contents() {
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
    let command = provider("zip");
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
fn provider_zip_provider_reads_nested_ranges() {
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
    let command = provider("zip");
    let parent =
        Arc::new(PluginHost::spawn_with_snapshot(command, outer, Arc::new(|| {})).unwrap());
    let cancelled = Arc::new(AtomicBool::new(false));
    let source = PluginFile::open(parent, "/inner.zip".into(), cancelled.clone()).unwrap();
    let command = provider("zip");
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
fn provider_tar_and_compression_providers_read_snapshots() {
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
    let mut bz2 = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
    bz2.write_all(&tar_bytes).unwrap();
    let compressed_bz2 = bz2.finish().unwrap();
    let compressed_zst = zstd::encode_all(&tar_bytes[..], 3).unwrap();
    for (id, name, bytes) in [
        ("tar", "test.tar", tar_bytes),
        ("gz", "test.tar.gz", compressed),
        ("xz", "test.tar.xz", compressed_xz),
        ("bz2", "test.tar.bz2", compressed_bz2),
        ("zst", "test.tar.zst", compressed_zst),
    ] {
        let mut snapshot = tempfile::NamedTempFile::new().unwrap();
        snapshot.write_all(&bytes).unwrap();
        let mut command = provider(id);
        command.env("XCMD_CONTAINER_NAME", name);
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
fn provider_xz_mounts_from_gzip_ranges() {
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
    let mut command = provider("gz");
    command.env("XCMD_CONTAINER_NAME", "inner.tar.xz.gz");
    let parent =
        Arc::new(PluginHost::spawn_with_snapshot(command, snapshot, Arc::new(|| {})).unwrap());
    let cancelled = Arc::new(AtomicBool::new(false));
    let source = PluginFile::open(parent, "/inner.tar.xz".into(), cancelled.clone()).unwrap();
    let mut command = provider("xz");
    command.env("XCMD_CONTAINER_NAME", "inner.tar.xz");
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
fn provider_iso_reads_a_udf_image_inside_a_7z() {
    let mut iso = Vec::new();
    std::io::Read::read_to_end(
        &mut flate2::read::GzDecoder::new(
            &include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../xcmd-plugin-iso/tests/fixtures/udf.iso.gz"))[..],
        ),
        &mut iso,
    )
    .unwrap();
    let mut archive = Vec::new();
    {
        let mut writer = sevenz_rust2::ArchiveWriter::new(std::io::Cursor::new(&mut archive)).unwrap();
        let mut entry = sevenz_rust2::ArchiveEntry::new_file("disc.iso");
        entry.size = iso.len() as u64;
        writer.push_archive_entry(entry, Some(&iso[..])).unwrap();
        writer.finish().unwrap();
    }
    let mut snapshot = tempfile::NamedTempFile::new().unwrap();
    snapshot.write_all(&archive).unwrap();
    let parent = Arc::new(PluginHost::spawn_with_snapshot(provider("7z"), snapshot, Arc::new(|| {})).unwrap());
    let cancelled = Arc::new(AtomicBool::new(false));
    let source = PluginFile::open(parent, "/disc.iso".into(), cancelled.clone()).unwrap();
    let mut command = provider("iso");
    command.env("XCMD_CONTAINER_NAME", "disc.iso");
    let child = Arc::new(PluginHost::spawn_with_ranges(command, source, cancelled, Arc::new(|| {})).unwrap());
    let mut file = PluginFile::open(child, "/sources/install.bin".into(), Arc::new(AtomicBool::new(false))).unwrap();
    let mut data = [0; 4];
    file.read_at(14, &mut data).unwrap();
    assert_eq!(data, [98, 105, 112, 119]);
}
