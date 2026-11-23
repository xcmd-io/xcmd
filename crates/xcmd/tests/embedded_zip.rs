use std::io::Write;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use xcmd_core::host::PluginHost;
use xcmd_core::view::source::{ByteSource, PluginFile};
use xcmd_protocol::{Request, Response};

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
