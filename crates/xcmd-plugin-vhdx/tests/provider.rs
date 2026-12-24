use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use xcmd_core::host::PluginHost;
use xcmd_core::view::source::{ByteSource, PluginFile};
use xcmd_protocol::{Request, Response};

fn image(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(format!("{name}.vhdx.gz"));
    let mut bytes = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(path).unwrap())
        .read_to_end(&mut bytes)
        .unwrap();
    bytes
}

fn provider() -> Command {
    Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-vhdx"))
}

#[test]
fn zip_fixture() {
    if std::env::var_os("XCMD_VHDX_TEST_ZIP").is_none() {
        return;
    }
    let mut args = std::env::args_os().skip_while(|arg| arg != "--");
    args.next();
    let snapshot = args.next().map(std::path::PathBuf::from);
    xcmd_plugin_zip::run(snapshot.as_deref()).unwrap();
    std::process::exit(0);
}

fn zip_provider() -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "zip_fixture", "--nocapture", "--"]);
    command.env("XCMD_VHDX_TEST_ZIP", "1");
    command
}

#[test]
fn protocol_lists_reads_and_refuses_writes() {
    for name in ["ext4", "fat", "fat32", "ntfs"] {
        let mut snapshot = tempfile::NamedTempFile::new().unwrap();
        snapshot.write_all(&image(name)).unwrap();
        snapshot.flush().unwrap();
        let host = Arc::new(
            PluginHost::spawn_with_snapshot(provider(), snapshot, Arc::new(|| {})).unwrap(),
        );
        assert!(host
            .info
            .container
            .as_ref()
            .unwrap()
            .matches_name("disk.vhdx"));
        assert!(!host
            .info
            .ops
            .iter()
            .any(|op| op == xcmd_protocol::op::CONTAINER_REWRITE));
        let id = host.next_id();
        let mut replies = host
            .request(&Request::List {
                id,
                path: "/".into(),
                base: None,
            })
            .unwrap();
        let mut filename = None;
        loop {
            match replies.recv_timeout(Duration::from_secs(30)).unwrap() {
                Response::Items { items, .. } => {
                    filename = items
                        .into_iter()
                        .find(|entry| entry.name.eq_ignore_ascii_case("hello.txt"))
                        .map(|entry| entry.name)
                        .or(filename);
                }
                Response::Done { .. } => break,
                Response::Error { message, .. } => panic!("{name}: {message}"),
                _ => {}
            }
        }
        let mut file = PluginFile::open(
            host.clone(),
            format!("/{}", filename.unwrap()),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        let mut data = [0; 9];
        assert_eq!(file.read_at(6, &mut data).unwrap(), 9);
        assert_eq!(&data, b"from vhdx");
        let id = host.next_id();
        let mut replies = host
            .request(&Request::ContainerBegin {
                id,
                options: Default::default(),
                changes: vec![],
                inputs: vec![],
            })
            .unwrap();
        assert!(matches!(
            replies.recv_timeout(Duration::from_secs(30)).unwrap(),
            Response::Error { .. }
        ));
    }
}

#[test]
fn reads_a_vhdx_through_the_nested_range_bridge() {
    let mut snapshot = tempfile::NamedTempFile::new().unwrap();
    {
        let mut archive = rawzip::ZipArchiveWriter::new(&mut snapshot);
        let (mut output, config) = archive.new_file("disk.vhdx").start().unwrap();
        let mut data = config.wrap(&mut output);
        data.write_all(&image("fat")).unwrap();
        let (_, descriptor) = data.finish().unwrap();
        output.finish(descriptor).unwrap();
        archive.finish().unwrap();
    }
    snapshot.flush().unwrap();
    let parent = Arc::new(
        PluginHost::spawn_with_snapshot(zip_provider(), snapshot, Arc::new(|| {})).unwrap(),
    );
    let cancelled = Arc::new(AtomicBool::new(false));
    let source = PluginFile::open(parent, "/disk.vhdx".into(), cancelled.clone()).unwrap();
    let child = Arc::new(
        PluginHost::spawn_with_ranges(provider(), source, cancelled, Arc::new(|| {})).unwrap(),
    );
    let mut file =
        PluginFile::open(child, "/hello.txt".into(), Arc::new(AtomicBool::new(false))).unwrap();
    let mut data = [0; 15];
    assert_eq!(file.read_at(0, &mut data).unwrap(), 15);
    assert_eq!(&data, b"hello from vhdx");
}
