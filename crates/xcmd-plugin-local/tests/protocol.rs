//! End-to-end test: start the real plugin process and talk to it through
//! the same host the GUI uses.

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use xcmd_core::host::{HostEvent, PluginHost};
use xcmd_core::protocol::{ask as code_ask, code, op as code_op, Request, Response, Value};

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

/// Sends a request and returns its responses, ending with `done` or `error`.
fn ask(host: &PluginHost, make: impl FnOnce(u64) -> Request) -> Vec<Response> {
    let id = host.next_id();
    host.send(&make(id)).unwrap();
    collect(host, id)
}

/// The `name` of the final `done`, or the error code.
fn outcome(resps: &[Response]) -> Result<String, String> {
    match resps.last() {
        Some(Response::Done { name: Some(n), .. }) => Ok(n.clone()),
        Some(Response::Error { code, message, .. }) => Err(code.clone().unwrap_or_else(|| message.clone())),
        other => panic!("unexpected end {other:?}"),
    }
}

fn scratch(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("xcmd-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn creates_folders() {
    let dir = scratch("mkdir");
    let path = dir.to_string_lossy().into_owned();
    let host = start();
    assert!(host.info.supports(code_op::MKDIR) && host.info.supports(code_op::RENAME));
    assert_eq!(host.info.names.max_len, Some(255));

    // One level: the new item comes back, then `done` names it.
    let resps = ask(&host, |id| Request::Mkdir { id, path: path.clone(), name: "new".into() });
    assert_eq!(outcome(&resps), Ok("new".into()));
    assert!(matches!(&resps[0], Response::Items { items, .. } if items[0].name == "new" && items[0].is_dir()));
    assert!(dir.join("new").is_dir());

    // Nested, with `/` and doubled or trailing separators: the first level is selected.
    let resps = ask(&host, |id| Request::Mkdir { id, path: path.clone(), name: "a//b/c/".into() });
    assert_eq!(outcome(&resps), Ok("a".into()));
    assert!(dir.join("a").join("b").join("c").is_dir());
    // Partly existing is fine…
    let resps = ask(&host, |id| Request::Mkdir { id, path: path.clone(), name: "a/b/d".into() });
    assert_eq!(outcome(&resps), Ok("a".into()));
    // …completely existing is not.
    let resps = ask(&host, |id| Request::Mkdir { id, path: path.clone(), name: "new".into() });
    assert_eq!(outcome(&resps), Err(code::EXISTS.into()));

    // A file where a folder level should be.
    std::fs::write(dir.join("file"), b"x").unwrap();
    let resps = ask(&host, |id| Request::Mkdir { id, path: path.clone(), name: "file/sub".into() });
    assert_eq!(outcome(&resps), Err(code::EXISTS.into()));

    // Names the plugin's rules reject never reach the disk.
    for bad in ["", "/", "..", "x/../y", "tab\there"] {
        let resps = ask(&host, |id| Request::Mkdir { id, path: path.clone(), name: bad.into() });
        assert_eq!(outcome(&resps), Err(code::INVALID_NAME.into()), "{bad:?}");
    }
    // In a folder that is gone.
    let gone = dir.join("gone").to_string_lossy().into_owned();
    let resps = ask(&host, |id| Request::Mkdir { id, path: gone.clone(), name: "x".into() });
    assert_eq!(outcome(&resps), Err(code::NOT_FOUND.into()));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn renames_without_replacing() {
    let dir = scratch("rename");
    let path = dir.to_string_lossy().into_owned();
    std::fs::write(dir.join("a.txt"), b"aaa").unwrap();
    std::fs::write(dir.join("b.txt"), b"bbb").unwrap();
    std::fs::create_dir(dir.join("folder")).unwrap();
    let host = start();
    let rename = |name: &str, to: &str| {
        let (name, to) = (name.to_owned(), to.to_owned());
        ask(&host, |id| Request::Rename { id, path: path.clone(), name, to })
    };

    let resps = rename("a.txt", "c.txt");
    assert_eq!(outcome(&resps), Ok("c.txt".into()));
    assert!(matches!(&resps[0], Response::Items { items, .. } if items[0].name == "c.txt" && items[0].value(0) == &Value::Int(3)));
    assert!(!dir.join("a.txt").exists() && dir.join("c.txt").is_file());

    // Never over an existing item.
    assert_eq!(outcome(&rename("c.txt", "b.txt")), Err(code::EXISTS.into()));
    assert_eq!(std::fs::read(dir.join("b.txt")).unwrap(), b"bbb");
    assert_eq!(outcome(&rename("c.txt", "folder")), Err(code::EXISTS.into()));

    // Folders too.
    assert_eq!(outcome(&rename("folder", "renamed")), Ok("renamed".into()));
    assert!(dir.join("renamed").is_dir());

    // Only the letter case: works whether or not the file system cares.
    assert_eq!(outcome(&rename("c.txt", "C.TXT")), Ok("C.TXT".into()));
    let names: Vec<String> =
        std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert!(names.contains(&"C.TXT".to_owned()) && !names.contains(&"c.txt".to_owned()), "{names:?}");

    // Same name: nothing to do, still answered.
    assert_eq!(outcome(&rename("b.txt", "b.txt")), Ok("b.txt".into()));
    assert_eq!(outcome(&rename("missing", "x")), Err(code::NOT_FOUND.into()));
    assert_eq!(outcome(&rename("b.txt", "x/y")), Err(code::INVALID_NAME.into()));
    assert_eq!(outcome(&rename("b.txt", "")), Err(code::INVALID_NAME.into()));

    let _ = std::fs::remove_dir_all(&dir);
}

/// Like `ask`, but answers questions on the way: `answer` gets each `ask`
/// and returns (choice, for all), or None to cancel the request.
fn run_answering(
    host: &PluginHost,
    make: impl FnOnce(u64) -> Request,
    mut answer: impl FnMut(&Response) -> Option<(&'static str, bool)>,
) -> Vec<Response> {
    let id = host.next_id();
    host.send(&make(id)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut out = Vec::new();
    while Instant::now() < deadline {
        match host.wait(Duration::from_millis(200)) {
            Some(HostEvent::Response(r)) if r.id() == id => {
                let end = matches!(r, Response::Done { .. } | Response::Error { .. });
                if let Response::Ask { q, .. } = &r {
                    match answer(&r) {
                        Some((choice, all)) => {
                            host.send(&Request::Answer { id: host.next_id(), target: id, q: *q, choice: choice.into(), all })
                                .unwrap()
                        }
                        None => host.cancel(id),
                    }
                }
                out.push(r);
                if end {
                    return out;
                }
            }
            Some(HostEvent::Exited) => panic!("plugin exited"),
            _ => {}
        }
    }
    panic!("timed out");
}

fn items_done(resps: &[Response]) -> Vec<String> {
    resps.iter().filter_map(|r| if let Response::Item { name, .. } = r { Some(name.clone()) } else { None }).collect()
}

fn last_progress(resps: &[Response]) -> (u64, Option<u64>, u64) {
    resps
        .iter()
        .rev()
        .find_map(|r| if let Response::Progress { done, total, skipped, .. } = r { Some((*done, *total, *skipped)) } else { None })
        .expect("progress was reported")
}

#[test]
fn deletes_trees_without_following_links() {
    let dir = scratch("delete");
    let outside = scratch("delete-outside");
    std::fs::write(outside.join("keep.txt"), b"precious").unwrap();
    std::fs::create_dir_all(dir.join("tree/a/b")).unwrap();
    std::fs::write(dir.join("tree/a/b/f1"), b"12345").unwrap();
    std::fs::write(dir.join("tree/a/f2"), b"123").unwrap();
    std::fs::write(dir.join("single.txt"), b"x").unwrap();
    std::fs::write(dir.join("stays.txt"), b"x").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, dir.join("tree/link-to-outside")).unwrap();

    let host = start();
    let path = dir.to_string_lossy().into_owned();
    let names = vec!["tree".to_owned(), "single.txt".to_owned(), "missing".to_owned()];
    let resps = run_answering(&host, |id| Request::Delete { id, path: path.clone(), names, trash: false }, |a| {
        panic!("unexpected question {a:?}")
    });
    assert!(matches!(resps.last(), Some(Response::Done { .. })), "{:?}", resps.last());
    assert_eq!(items_done(&resps), ["tree", "single.txt", "missing"]);
    let (done, total, skipped) = last_progress(&resps);
    // tree, a, b, f1, f2, link, single.txt = 7 (the missing one counts nothing).
    assert_eq!((done, total, skipped), (7, Some(7), 0));
    assert!(!dir.join("tree").exists() && !dir.join("single.txt").exists());
    assert!(dir.join("stays.txt").exists());
    assert_eq!(std::fs::read(outside.join("keep.txt")).unwrap(), b"precious", "links are never followed");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
}

#[cfg(unix)]
#[test]
fn asks_about_read_only_files() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("readonly");
    std::fs::create_dir_all(dir.join("d")).unwrap();
    for f in ["d/ro1", "d/ro2"] {
        std::fs::write(dir.join(f), b"x").unwrap();
        std::fs::set_permissions(dir.join(f), std::fs::Permissions::from_mode(0o444)).unwrap();
    }
    std::fs::write(dir.join("d/rw"), b"x").unwrap();
    let host = start();
    let path = dir.to_string_lossy().into_owned();

    // Skip, once each: both read-only files stay, so the folder stays.
    let mut asked = Vec::new();
    let resps = run_answering(&host, |id| Request::Delete { id, path: path.clone(), names: vec!["d".into()], trash: false }, |a| {
        let Response::Ask { kind, name, choices, all, .. } = a else { unreachable!() };
        assert_eq!(kind, code_ask::READONLY);
        assert!(*all && choices.iter().any(|c| c.key == "delete") && choices.iter().any(|c| c.key == "skip"));
        asked.push(name.clone());
        Some(("skip", false))
    });
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(matches!(resps.last(), Some(Response::Done { .. })));
    assert!(items_done(&resps).is_empty(), "the folder was not deleted");
    assert_eq!(last_progress(&resps).2, 3, "two files and their folder skipped");
    assert!(dir.join("d/ro1").exists() && dir.join("d/ro2").exists() && !dir.join("d/rw").exists());

    // "Delete" for all: asked once, everything goes.
    let mut questions = 0;
    let resps = run_answering(&host, |id| Request::Delete { id, path: path.clone(), names: vec!["d".into()], trash: false }, |_| {
        questions += 1;
        Some(("delete", true))
    });
    assert_eq!(questions, 1);
    assert_eq!(items_done(&resps), ["d"]);
    assert!(!dir.join("d").exists());

    // Cancelling while a question is open ends the request as cancelled.
    std::fs::write(dir.join("ro3"), b"x").unwrap();
    std::fs::set_permissions(dir.join("ro3"), std::fs::Permissions::from_mode(0o444)).unwrap();
    let resps = run_answering(&host, |id| Request::Delete { id, path: path.clone(), names: vec!["ro3".into()], trash: false }, |_| None);
    assert_eq!(resps.last().unwrap().error_code(), Some(code::CANCELLED));
    assert!(dir.join("ro3").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn moves_to_the_freedesktop_trash() {
    let dir = scratch("trash");
    let data = scratch("trash-data"); // XDG_DATA_HOME, on the same volume
    std::fs::write(dir.join("a.txt"), b"one").unwrap();
    std::fs::create_dir_all(dir.join("folder/inner")).unwrap();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_xcmd-plugin-local"));
    cmd.env("XDG_DATA_HOME", &data);
    let host = PluginHost::spawn(cmd, Arc::new(|| {})).unwrap();
    let path = dir.to_string_lossy().into_owned();
    let trash = |names: Vec<String>| {
        run_answering(&host, |id| Request::Delete { id, path: path.clone(), names, trash: true }, |a| panic!("{a:?}"))
    };

    let resps = trash(vec!["a.txt".into(), "folder".into()]);
    assert_eq!(items_done(&resps), ["a.txt", "folder"]);
    assert_eq!(last_progress(&resps), (2, Some(2), 0));
    assert!(!dir.join("a.txt").exists() && !dir.join("folder").exists());
    let t = data.join("Trash");
    assert_eq!(std::fs::read(t.join("files/a.txt")).unwrap(), b"one");
    assert!(t.join("files/folder/inner").is_dir());
    let info = std::fs::read_to_string(t.join("info/a.txt.trashinfo")).unwrap();
    assert!(info.starts_with("[Trash Info]\nPath=/"), "{info}");
    assert!(info.contains(&format!("Path={}", dir.join("a.txt").display())), "{info}");
    assert!(info.contains("DeletionDate="));

    // The same name again gets a number, both stay restorable.
    std::fs::write(dir.join("a.txt"), b"two").unwrap();
    trash(vec!["a.txt".into()]);
    assert_eq!(std::fs::read(t.join("files/a.2.txt")).unwrap(), b"two");
    assert!(t.join("info/a.2.txt.trashinfo").is_file());

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&data);
}
