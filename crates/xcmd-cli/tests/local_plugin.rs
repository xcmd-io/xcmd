use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use xcmd_core::host::{HostEvent, PluginHost};
use xcmd_protocol::{Request, Response};

#[test]
fn embedded_local_plugin_streams_a_directory() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("folder")).unwrap();
    std::fs::write(dir.path().join("notes.txt"), "hello").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-cli"));
    command.args(["--plugin", "local"]);
    let host = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    assert!(host.info.local);
    let id = host.next_id();
    host.send(&Request::List {
        id,
        path: dir.path().to_str().unwrap().into(),
        base: None,
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut names = Vec::new();
    let mut location = false;
    loop {
        let event = host
            .wait(deadline.saturating_duration_since(Instant::now()))
            .expect("local plugin did not finish listing");
        match event {
            HostEvent::Response(Response::Location {
                id: response_id, ..
            }) if response_id == id => location = true,
            HostEvent::Response(Response::Items {
                id: response_id,
                items,
            }) if response_id == id => {
                names.extend(items.into_iter().map(|item| item.name));
            }
            HostEvent::Response(Response::Done {
                id: response_id, ..
            }) if response_id == id => break,
            HostEvent::Response(Response::Error { message, .. }) => panic!("{message}"),
            HostEvent::Exited => panic!("local plugin exited"),
            _ => {}
        }
    }
    names.sort();
    assert!(location);
    assert_eq!(names, ["folder", "notes.txt"]);
}
