use std::io::{Read, Seek, SeekFrom, Write};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use tempfile::NamedTempFile;
use xcmd_core::host::PluginHost;
use xcmd_core::view::source::{ByteSource, PluginFile};
use xcmd_protocol::{ContainerChange, Request, Response};

#[test]
fn standalone_provider_mounts_and_rewrites_a_tar_snapshot() {
    let executable = env!("CARGO_BIN_EXE_xcmd-plugin-tar");
    let discovery = PluginHost::spawn(Command::new(executable), Arc::new(|| {})).unwrap();
    assert!(discovery
        .info
        .container
        .as_ref()
        .unwrap()
        .matches_name("archive.TAR"));
    let mut snapshot = NamedTempFile::new().unwrap();
    {
        let mut builder = tar::Builder::new(&mut snapshot);
        let mut header = tar::Header::new_ustar();
        header.set_size(3);
        header.set_mode(0o644);
        builder
            .append_data(&mut header, "folder/file", &b"old"[..])
            .unwrap();
        let mut link = tar::Header::new_ustar();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        link.set_link_name("folder/file").unwrap();
        builder
            .append_data(&mut link, "link", std::io::empty())
            .unwrap();
        builder.finish().unwrap();
    }
    let mut original = Vec::new();
    snapshot.seek(SeekFrom::Start(0)).unwrap();
    snapshot.read_to_end(&mut original).unwrap();
    assert!(discovery
        .info
        .container
        .as_ref()
        .unwrap()
        .matches_content(&original));
    assert!(!discovery
        .info
        .container
        .as_ref()
        .unwrap()
        .matches_content(&original[..262]));
    let host = Arc::new(
        PluginHost::spawn_with_snapshot(Command::new(executable), snapshot, Arc::new(|| {}))
            .unwrap(),
    );
    let mut file = PluginFile::open(
        host.clone(),
        "/folder/file".into(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let mut bytes = [0; 3];
    assert_eq!(file.read_at(0, &mut bytes).unwrap(), 3);
    assert_eq!(&bytes, b"old");
    let error = PluginFile::open(
        host.clone(),
        "/link".into(),
        Arc::new(AtomicBool::new(false)),
    );
    assert!(matches!(error, Err(error) if error.to_string().contains("entry type")));
    let id = host.next_id();
    let mut replies = host
        .request(&Request::ContainerBegin {
            id,
            options: Default::default(),
            changes: vec![ContainerChange::Rename {
                from: "folder/file".into(),
                to: "folder/new".into(),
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
    let response = output.recv_timeout(Duration::from_secs(30)).unwrap();
    let Response::Data { data, .. } = response else {
        panic!("unexpected response: {response:?}")
    };
    let mut replacement = tempfile::tempfile().unwrap();
    replacement
        .write_all(&STANDARD.decode(data).unwrap())
        .unwrap();
    let archive = xcmd_plugin_tar::open(replacement).unwrap();
    let mut renamed = Vec::new();
    archive.read_file("folder/new", &mut renamed, 3).unwrap();
    assert_eq!(renamed, b"old");
    let mut mounted = host.snapshot(Arc::new(AtomicBool::new(false))).unwrap();
    let mut after = Vec::new();
    mounted.read_to_end(&mut after).unwrap();
    assert_eq!(after, original);
}
