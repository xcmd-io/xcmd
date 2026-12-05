//! Making a new TAR (Pack into archive): the provider started on an empty
//! snapshot, sent the items as one `container_begin`.

use std::io::Read;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use tempfile::NamedTempFile;
use xcmd_core::host::PluginHost;
use xcmd_protocol::{code, ContainerChange, ContainerOptions, EntryMeta, Request, Response};

fn provider() -> Arc<PluginHost> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-tar"));
    command.env("XCMD_CONTAINER_NAME", "new.tar");
    Arc::new(PluginHost::spawn_with_snapshot(command, NamedTempFile::new().unwrap(), Arc::new(|| {})).unwrap())
}

/// The bytes made from `changes` and `inputs`, or the provider's error.
fn create(host: &Arc<PluginHost>, changes: Vec<ContainerChange>, inputs: &[&[u8]], options: ContainerOptions) -> Result<Vec<u8>, Response> {
    let id = host.next_id();
    let mut replies = host.request(&Request::ContainerBegin {
        id,
        options,
        changes,
        inputs: inputs.iter().map(|input| input.len() as u64).collect(),
    }).unwrap();
    let mut next = || replies.recv_timeout(Duration::from_secs(10)).unwrap();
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
    let mut read = host.request(&Request::ContainerRead { id: host.next_id(), target: id, offset: 0, length: size }).unwrap();
    let bytes = match read.recv_timeout(Duration::from_secs(10)).unwrap() {
        Response::Data { data, .. } => STANDARD.decode(data).unwrap(),
        other => panic!("unexpected response: {other:?}"),
    };
    host.send(&Request::ContainerAbort { id }).unwrap();
    Ok(bytes)
}

#[test]
fn announces_creation_without_levels() {
    let host = provider();
    let create = host.info.container.as_ref().and_then(|rules| rules.create.as_ref()).unwrap();
    assert_eq!(create.extensions, ["tar"]);
    assert!(create.levels.is_empty() && create.one_file.is_empty());
}

#[test]
fn creates_a_tar_from_an_empty_snapshot_with_times_and_modes() {
    let host = provider();
    let bytes = create(
        &host,
        vec![
            ContainerChange::Mkdir { path: "docs".into(), parents: false, meta: EntryMeta { mtime: Some(1_600_000_000), mode: Some(0o750), hidden: false } },
            ContainerChange::AddFile { path: "docs/a.txt".into(), input: 0, meta: EntryMeta { mtime: Some(1_700_000_000), mode: Some(0o600), hidden: false } },
            ContainerChange::AddFile { path: "b.txt".into(), input: 1, meta: EntryMeta::default() },
        ],
        &[b"alpha", b"beta"],
        ContainerOptions::default(),
    ).unwrap();
    let mut archive = tar::Archive::new(&bytes[..]);
    let mut seen = Vec::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().to_string_lossy().into_owned();
        let header = entry.header().clone();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        seen.push((path, header.mode().unwrap(), header.mtime().unwrap(), data));
    }
    let find = |name: &str| seen.iter().find(|(path, ..)| path.trim_end_matches('/') == name).unwrap_or_else(|| panic!("{name} in {seen:?}"));
    assert_eq!(find("docs").1, 0o750);
    assert_eq!(find("docs").2, 1_600_000_000);
    assert_eq!((find("docs/a.txt").1, find("docs/a.txt").2, &find("docs/a.txt").3[..]), (0o600, 1_700_000_000, &b"alpha"[..]));
    // Without metadata: the usual permissions and the time it was made.
    let b = find("b.txt");
    assert_eq!((b.1, &b.3[..]), (0o644, &b"beta"[..]));
    assert!(b.2 > 1_700_000_000);
}

#[test]
fn refuses_compression_levels() {
    let host = provider();
    let error = create(
        &host,
        vec![],
        &[],
        ContainerOptions { level: Some(xcmd_protocol::level::NORMAL.into()), comment: None },
    ).unwrap_err();
    assert_eq!(error.error_code(), Some(code::UNSUPPORTED));
}
