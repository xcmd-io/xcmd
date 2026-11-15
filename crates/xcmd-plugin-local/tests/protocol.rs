//! End-to-end test: start the real plugin process and talk to it through
//! the same host the GUI uses.

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use xcmd_core::host::{HostEvent, PluginHost};
use xcmd_core::protocol::{code, Request, Response, Value};

fn start() -> PluginHost {
    let cmd = Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-local"));
    PluginHost::spawn(cmd, Arc::new(|| {})).expect("plugin starts")
}

fn collect(host: &PluginHost, id: u64) -> Vec<Response> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut out = Vec::new();
    while Instant::now() < deadline {
        match host.wait(Duration::from_millis(200)) {
            Some(HostEvent::Response(r)) if r.id() == id => {
                let end = matches!(r, Response::Done { .. } | Response::Error { .. });
                out.push(r);
                if end {
                    return out;
                }
            }
            Some(HostEvent::Exited) => panic!("plugin exited"),
            _ => {}
        }
    }
    panic!("timed out waiting for request {id}");
}

#[test]
fn lists_a_directory_in_batches() {
    let dir = std::env::temp_dir().join(format!("xcmd-it-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    for i in 0..300 {
        std::fs::write(dir.join(format!("f{i:03}.txt")), b"hello").unwrap();
    }

    let host = start();
    assert_eq!(host.info.name, "Local files");
    let keys: Vec<&str> = host.info.columns.iter().map(|c| c.key.as_str()).collect();
    assert_eq!(keys, ["name", "ext", "version", "size", "modified"]);
    assert_eq!(host.info.value_slots(), vec![None, None, None, Some(0), Some(1)]);

    let id = host.next_id();
    // A messy spelling of the same folder: the plugin normalizes it.
    let messy = format!("{}{sep}.{sep}sub{sep}..{sep}{sep}", dir.to_string_lossy(), sep = std::path::MAIN_SEPARATOR);
    host.send(&Request::List { id, path: messy, base: None }).unwrap();
    let resps = collect(&host, id);
    match &resps[0] {
        Response::Location { path, parent, .. } => {
            assert_eq!(path.as_str(), dir.to_str().unwrap(), "location comes first, normalized");
            assert_eq!(parent.as_deref(), dir.parent().and_then(|p| p.to_str()));
        }
        other => panic!("expected location first, got {other:?}"),
    }

    let batches = resps.iter().filter(|r| matches!(r, Response::Items { .. })).count();
    assert!(batches >= 2, "first batch should be sent early, got {batches} batch(es)");
    let items: Vec<_> = resps
        .iter()
        .flat_map(|r| match r {
            Response::Items { items, .. } => items.clone(),
            _ => vec![],
        })
        .collect();
    assert_eq!(items.len(), 301);
    assert!(items.iter().any(|e| e.name == "sub" && e.is_dir()));
    // Inline values by position: [size, modified]; folders have no size.
    assert!(items.iter().filter(|e| !e.is_dir()).all(|e| e.value(0) == &Value::Int(5) && e.value(1).as_i64().is_some()));
    assert!(items.iter().filter(|e| e.is_dir()).all(|e| e.value(0).is_null()));
    match resps.last().unwrap() {
        Response::Done { path, parent, .. } => {
            assert_eq!(path.as_deref(), dir.to_str());
            assert_eq!(parent.as_deref(), dir.parent().and_then(|p| p.to_str()));
        }
        other => panic!("expected done, got {other:?}"),
    }

    // Details: a text file is not a PE image -> empty version, but answered.
    let id = host.next_id();
    host.send(&Request::Details {
        id,
        path: dir.to_string_lossy().into_owned(),
        names: vec!["f000.txt".into()],
        columns: vec!["version".into()],
    })
    .unwrap();
    let resps = collect(&host, id);
    assert!(matches!(&resps[0], Response::Details { items, .. } if items[0].values[0].1.is_null()));

    // Errors are reported, not fatal.
    let id = host.next_id();
    host.send(&Request::List { id, path: dir.join("missing").to_string_lossy().into_owned(), base: None }).unwrap();
    let last = collect(&host, id).pop().unwrap();
    assert_eq!(last.error_code(), Some(code::NOT_FOUND));

    // Relative to a base.
    let id = host.next_id();
    host.send(&Request::List { id, path: "sub".into(), base: Some(dir.to_string_lossy().into_owned()) }).unwrap();
    let resps = collect(&host, id);
    assert!(matches!(&resps[0], Response::Location { path, .. } if path.as_str() == dir.join("sub").to_str().unwrap()));
    assert!(matches!(resps.last(), Some(Response::Done { .. })));

    // Relative without a base: invalid path, reported as such.
    let id = host.next_id();
    host.send(&Request::List { id, path: "nowhere".into(), base: None }).unwrap();
    assert_eq!(collect(&host, id).pop().unwrap().error_code(), Some(code::INVALID_PATH));

    // Unknown operations get an error answer.
    let id = host.next_id();
    host.send(&Request::Unknown { id, op: "frobnicate".into() }).unwrap();
    let last = collect(&host, id).pop().unwrap();
    assert_eq!(last.error_code(), Some(code::UNSUPPORTED));

    let _ = std::fs::remove_dir_all(&dir);
}
