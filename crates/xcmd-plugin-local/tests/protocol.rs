//! End-to-end test: start the real plugin process and talk to it through
//! the same host the GUI uses.

use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use xcmd_core::host::{HostEvent, PluginHost};
use xcmd_core::protocol::{ask as code_ask, code, op as code_op, Request, Response, SubSizes, Value};
use xcmd_core::view::source::MemSource;

#[test]
fn conditional_streamed_replacement_preserves_changed_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive");
    let path_text = path.to_str().unwrap();
    let original = vec![3; 1024 * 1024 + 17];
    let replacement = vec![4; 1024 * 1024 + 25];
    std::fs::write(&path, &original).unwrap();
    let host = Arc::new(start());
    assert!(host.info.supports(code_op::WRITE_COMPARE));
    let cancel = AtomicBool::new(false);
    xcmd_core::transfer::write_compared(&host, path_text, &mut MemSource(original.clone()), &mut MemSource(replacement.clone()), &cancel).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), replacement);
    let error = xcmd_core::transfer::write_compared(&host, path_text, &mut MemSource(original), &mut MemSource(b"other".to_vec()), &cancel).unwrap_err();
    assert!(error.error.to_string().contains("changed"), "{error:?}");
    assert_eq!(std::fs::read(&path).unwrap(), replacement);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn conditional_write_abort_and_empty_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive");
    std::fs::write(&path, b"").unwrap();
    let host = Arc::new(start());
    let cancel = AtomicBool::new(false);
    xcmd_core::transfer::write_compared(
        &host, path.to_str().unwrap(), &mut MemSource(Vec::new()), &mut MemSource(Vec::new()), &cancel,
    ).unwrap();
    let id = host.next_id();
    let mut replies = host.request(&Request::WriteCompareBegin {
        id, path: path.to_str().unwrap().into(), expected_size: 0, size: 3,
    }).unwrap();
    assert!(matches!(replies.recv_timeout(Duration::from_secs(10)).unwrap(), Response::WriteReady { offset: 0, .. }));
    host.send(&Request::WriteChunk { id, offset: 0, data: "YWJj".into() }).unwrap();
    assert!(matches!(replies.recv_timeout(Duration::from_secs(10)).unwrap(), Response::WriteReady { offset: 3, .. }));
    host.send(&Request::WriteAbort { id }).unwrap();
    assert!(matches!(replies.recv_timeout(Duration::from_secs(10)).unwrap(), Response::Done { .. }));
    assert_eq!(std::fs::read(&path).unwrap(), b"");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn disconnect_discards_uncommitted_local_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive");
    std::fs::write(&path, b"old").unwrap();
    let host = Arc::new(start());
    let id = host.next_id();
    let mut replies = host.request(&Request::WriteCompareBegin {
        id, path: path.to_str().unwrap().into(), expected_size: 3, size: 3,
    }).unwrap();
    assert!(matches!(replies.recv_timeout(Duration::from_secs(10)).unwrap(), Response::WriteReady { offset: 0, .. }));
    host.send(&Request::WriteChunk { id, offset: 0, data: "b2xkbmV3".into() }).unwrap();
    assert!(matches!(replies.recv_timeout(Duration::from_secs(10)).unwrap(), Response::WriteReady { offset: 6, .. }));
    drop(replies);
    drop(host);
    assert_eq!(std::fs::read(&path).unwrap(), b"old");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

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
fn concurrent_plugin_hosts_use_distinct_request_ids() {
    let first = start();
    let second = start();
    let a = first.next_id();
    let b = second.next_id();
    assert_ne!(a, b);
    first.send(&Request::Roots { id: a }).unwrap();
    second.send(&Request::Roots { id: b }).unwrap();
    assert!(matches!(collect(&first, a).last(), Some(Response::Done { .. })));
    assert!(matches!(collect(&second, b).last(), Some(Response::Done { .. })));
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
    assert!(host.info.local, "its paths are local, so xcmd can open its files");
    let keys: Vec<&str> = host.info.columns.iter().map(|c| c.key.as_str()).collect();
    assert_eq!(keys, ["name", "ext", "version", "size", "modified", "attrs"]);
    assert_eq!(host.info.value_slots(), vec![None, None, None, Some(0), Some(1), Some(2)]);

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
    // Inline values by position: [size, modified, attrs]; folders have no size.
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
fn creates_links() {
    let dir = scratch("link");
    let path = dir.to_string_lossy().into_owned();
    std::fs::write(dir.join("a.txt"), b"abc").unwrap();
    std::fs::create_dir(dir.join("folder")).unwrap();
    let file = dir.join("a.txt").to_string_lossy().into_owned();
    let host = start();
    assert!(host.info.supports(code_op::SYMLINK) && host.info.supports(code_op::HARDLINK));
    let link = |name: &str, target: &str, hard: bool| {
        let (name, target) = (name.to_owned(), target.to_owned());
        ask(&host, |id| Request::Link { id, path: path.clone(), name, target, hard })
    };

    // A hard link: the new item comes back, then `done` names it.
    let resps = link("b.txt", &file, true);
    assert_eq!(outcome(&resps), Ok("b.txt".into()));
    assert!(matches!(&resps[0], Response::Items { items, .. } if items[0].name == "b.txt" && !items[0].link));
    assert_eq!(std::fs::read(dir.join("b.txt")).unwrap(), b"abc");
    // Never over an existing item; never to a folder; the name is checked.
    assert_eq!(outcome(&link("b.txt", &file, true)), Err(code::EXISTS.into()));
    assert_eq!(outcome(&link("c", "folder", true)), Err(code::INVALID_PATH.into()));
    assert_eq!(outcome(&link("c", "missing", true)), Err(code::NOT_FOUND.into()));
    assert_eq!(outcome(&link("", &file, true)), Err(code::INVALID_NAME.into()));
    let gone = dir.join("gone").to_string_lossy().into_owned();
    let resps = ask(&host, |id| Request::Link { id, path: gone, name: "x".into(), target: file.clone(), hard: true });
    assert_eq!(outcome(&resps), Err(code::NOT_FOUND.into()));

    // A symbolic link to a folder, listed as a link to a folder. (Windows
    // allows them only in Developer Mode or to administrators.)
    let resps = link("sym", "folder", false);
    if cfg!(windows) && outcome(&resps) == Err(code::NOT_PERMITTED.into()) {
        return;
    }
    assert_eq!(outcome(&resps), Ok("sym".into()));
    assert!(matches!(&resps[0], Response::Items { items, .. } if items[0].link && items[0].is_dir()));
    assert_eq!(std::fs::read_link(dir.join("sym")).unwrap(), std::path::Path::new("folder"));
    assert_eq!(outcome(&link("sym", &file, false)), Err(code::EXISTS.into()));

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

#[test]
fn renames_many_in_planned_order() {
    let dir = scratch("renames");
    let path = dir.to_string_lossy().into_owned();
    for (name, body) in [("a.txt", "A"), ("b.txt", "B"), ("c.txt", "C"), ("keep.txt", "K")] {
        std::fs::write(dir.join(name), body).unwrap();
    }
    let host = start();
    assert!(host.info.supports(code_op::RENAMES));
    // a and b swap, c moves on: the plan goes through a temporary name.
    let rules = host.info.names.clone();
    let renames: Vec<(String, String)> =
        [("a.txt", "b.txt"), ("b.txt", "a.txt"), ("c.txt", "d.txt")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
    let steps = xcmd_core::rename::plan(&renames, &["keep.txt".into()], &rules).unwrap();
    assert_eq!(steps.len(), 4);
    let steps: Vec<(String, String)> = steps.into_iter().map(|s| (s.from, s.to)).collect();
    let resps = run_answering(&host, |id| Request::Renames { id, path: path.clone(), steps: steps.clone() }, no_questions);
    assert!(matches!(resps.last(), Some(Response::Done { .. })), "{resps:?}");
    assert_eq!(items_to(&resps).len(), 4);
    assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"B");
    assert_eq!(std::fs::read(dir.join("b.txt")).unwrap(), b"A");
    assert_eq!(std::fs::read(dir.join("d.txt")).unwrap(), b"C");
    assert_eq!(last_progress(&resps), (4, Some(4), 0));

    // A step that can't be done is a question; skipping it skips, without
    // asking, the steps that needed it (here: the one waiting for its name).
    let steps = vec![
        ("a.txt".to_owned(), "keep.txt".to_owned()), // taken: asks
        ("b.txt".to_owned(), "a.txt".to_owned()),    // needs a.txt to leave: skipped with it
        ("d.txt".to_owned(), "e.txt".to_owned()),
    ];
    let mut asked = 0;
    let resps = run_answering(&host, |id| Request::Renames { id, path: path.clone(), steps }, |r| {
        asked += 1;
        assert!(matches!(r, Response::Ask { kind, message, .. } if kind == code_ask::ERROR && message.contains("already exists")), "{r:?}");
        Some(("skip", false))
    });
    assert_eq!(asked, 1);
    assert_eq!(items_to(&resps), vec![("d.txt".to_owned(), Some("e.txt".to_owned()))]);
    assert_eq!(last_progress(&resps), (3, Some(3), 2));
    assert_eq!(std::fs::read(dir.join("keep.txt")).unwrap(), b"K");
    assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"B");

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
    // tree, a, b, f1, f2, link, single.txt = 7 (the missing one counts
    // nothing); without the link, made on Unix only, 6.
    let count = if cfg!(unix) { 7 } else { 6 };
    assert_eq!((done, total, skipped), (count, Some(count), 0));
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

fn copy_req(path: &std::path::Path, names: &[&str], dst: &str, move_items: bool) -> impl FnOnce(u64) -> Request {
    let (path, dst) = (path.to_string_lossy().into_owned(), dst.to_owned());
    let names = names.iter().map(|n| n.to_string()).collect();
    move |id| Request::Copy { id, path, names, dst, rename_to: None, move_items }
}

fn no_questions(a: &Response) -> Option<(&'static str, bool)> {
    panic!("unexpected question {a:?}")
}

fn items_to(resps: &[Response]) -> Vec<(String, Option<String>)> {
    resps.iter().filter_map(|r| if let Response::Item { name, to, .. } = r { Some((name.clone(), to.clone())) } else { None }).collect()
}

fn mtime(p: &std::path::Path) -> std::time::SystemTime {
    std::fs::metadata(p).unwrap().modified().unwrap()
}

#[test]
fn copies_trees_and_files() {
    let dir = scratch("copy");
    std::fs::create_dir_all(dir.join("src/tree/a")).unwrap();
    std::fs::create_dir_all(dir.join("dst")).unwrap();
    std::fs::write(dir.join("src/tree/a/f1"), b"12345").unwrap();
    let big: Vec<u8> = (0..9 * 1024 * 1024 + 17).map(|i| (i % 251) as u8).collect();
    std::fs::write(dir.join("src/big.bin"), &big).unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
    for f in ["src/tree/a/f1", "src/big.bin"] {
        std::fs::File::options().write(true).open(dir.join(f)).unwrap().set_modified(old).unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink("a/f1", dir.join("src/tree/link")).unwrap();

    let host = start();
    let src = dir.join("src");
    // The destination may be relative to the source folder.
    let resps = run_answering(&host, copy_req(&src, &["tree", "big.bin"], "../dst", false), no_questions);
    assert!(matches!(resps.last(), Some(Response::Done { .. })), "{:?}", resps.last());
    assert_eq!(items_to(&resps), [("tree".into(), None), ("big.bin".into(), None)]);
    let Some(Response::Done { path: Some(to), .. }) = resps.last() else { panic!() };
    assert_eq!(std::path::Path::new(to), dir.join("dst"), "done tells where to, normalized");
    assert_eq!(std::fs::read(dir.join("dst/tree/a/f1")).unwrap(), b"12345");
    assert_eq!(std::fs::read(dir.join("dst/big.bin")).unwrap(), big);
    assert_eq!(mtime(&dir.join("dst/tree/a/f1")), old, "times are kept");
    assert_eq!(mtime(&dir.join("dst/big.bin")), old, "times are kept (chunked)");
    #[cfg(unix)]
    assert_eq!(std::fs::read_link(dir.join("dst/tree/link")).unwrap(), std::path::Path::new("a/f1"), "links stay links");
    let total = if cfg!(unix) { 5 } else { 4 };
    assert_eq!(last_progress(&resps), (total, Some(total), 0));
    let bytes = resps.iter().rev().find_map(|r| if let Response::Progress { bytes, .. } = r { Some(*bytes) } else { None });
    assert_eq!(bytes, Some(big.len() as u64 + 5 + if cfg!(unix) { 4 } else { 0 }));
    assert!(std::fs::read_dir(dir.join("dst")).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".xcmd-part")));
    assert!(dir.join("src/big.bin").exists(), "copying keeps the source");

    // Into the same folder: keep both, without asking.
    let resps = run_answering(&host, copy_req(&src, &["big.bin", "tree"], ".", false), no_questions);
    assert_eq!(items_to(&resps), [("big.bin".into(), Some("big (2).bin".into())), ("tree".into(), Some("tree (2)".into()))]);
    assert!(dir.join("src/big (2).bin").exists() && dir.join("src/tree (2)/a/f1").exists());

    // Never into itself; the destination must exist.
    let resps = ask(&host, copy_req(&src, &["tree"], "tree/a", false));
    assert_eq!(outcome(&resps), Err(code::INVALID_PATH.into()));
    let resps = ask(&host, copy_req(&src, &["tree"], "nowhere", true));
    assert_eq!(outcome(&resps), Err(code::NOT_FOUND.into()));

    // A new name for a single item.
    let path = src.to_string_lossy().into_owned();
    let dst = dir.join("dst").to_string_lossy().into_owned();
    let resps = ask(&host, |id| Request::Copy {
        id,
        path,
        names: vec!["big.bin".into()],
        dst,
        rename_to: Some("renamed.bin".into()),
        move_items: false,
    });
    assert_eq!(items_to(&resps), [("big.bin".into(), Some("renamed.bin".into()))]);
    assert_eq!(std::fs::metadata(dir.join("dst/renamed.bin")).unwrap().len(), big.len() as u64);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn asks_about_name_clashes() {
    let dir = scratch("clash");
    for d in ["src/sub", "dst/sub"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let new = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    let put = |f: &str, text: &str, t| {
        std::fs::write(dir.join(f), text).unwrap();
        std::fs::File::options().write(true).open(dir.join(f)).unwrap().set_modified(t).unwrap();
    };
    put("src/sub/newer", "src", new);
    put("dst/sub/newer", "dst", old);
    put("src/sub/older", "src", old);
    put("dst/sub/older", "dst", new);
    put("src/sub/only", "src", old);
    let host = start();
    let src = dir.join("src");
    let dst = dir.join("dst").to_string_lossy().into_owned();

    // Folders merge; "overwrite if older" for all: asked once.
    let mut asked = Vec::new();
    let resps = run_answering(&host, copy_req(&src, &["sub"], &dst, false), |a| {
        let Response::Ask { kind, src, dst, choices, .. } = a else { unreachable!() };
        assert_eq!(kind, code_ask::EXISTS);
        assert_eq!(choices.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(), ["overwrite", "overwrite_older", "skip"]);
        let (s, d) = (src.as_ref().unwrap(), dst.as_ref().unwrap());
        assert!(!s.is_dir && s.size == Some(3) && d.size == Some(3) && s.modified.is_some());
        asked.push(a.clone());
        Some(("overwrite_older", true))
    });
    assert_eq!(asked.len(), 1);
    assert!(matches!(resps.last(), Some(Response::Done { .. })));
    let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap();
    assert_eq!((read("dst/sub/newer"), read("dst/sub/older"), read("dst/sub/only")), ("src".into(), "dst".into(), "src".into()));
    assert!(items_to(&resps).is_empty(), "one file was skipped, so the folder is not reported as done");
    assert_eq!(last_progress(&resps).2, 1);

    // A folder in the way of a file can't be replaced: keep both, or skip.
    std::fs::create_dir(dir.join("dst/sub/only (as folder)")).unwrap();
    put("src/sub/only (as folder)", "src", new);
    let mut answers = vec![("skip", false), ("keep_both", false)];
    let resps = run_answering(&host, copy_req(&dir.join("src/sub"), &["only (as folder)", "older"], &format!("{dst}/sub"), false), |a| {
        let Response::Ask { name, choices, .. } = a else { unreachable!() };
        if name == "only (as folder)" {
            assert_eq!(choices.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(), ["keep_both", "skip"]);
        }
        answers.pop()
    });
    assert_eq!(items_to(&resps), [("only (as folder)".into(), Some("only (as folder) (2)".into()))]);
    assert_eq!(read("dst/sub/only (as folder) (2)"), "src");

    // Cancelling at a question leaves everything as it was.
    let resps = run_answering(&host, copy_req(&dir.join("src/sub"), &["older"], &format!("{dst}/sub"), true), |_| None);
    assert_eq!(resps.last().unwrap().error_code(), Some(code::CANCELLED));
    assert!(dir.join("src/sub/older").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn moves_items() {
    let dir = scratch("move");
    std::fs::create_dir_all(dir.join("src/tree/a")).unwrap();
    std::fs::create_dir_all(dir.join("dst/tree")).unwrap();
    std::fs::write(dir.join("src/tree/a/f1"), b"1").unwrap();
    std::fs::write(dir.join("src/tree/f2"), b"22").unwrap();
    std::fs::write(dir.join("src/file"), b"333").unwrap();
    std::fs::write(dir.join("dst/tree/f3"), b"x").unwrap();
    let host = start();
    let src = dir.join("src");

    // A file is renamed; a folder onto an existing one merges, then goes.
    let resps = run_answering(&host, copy_req(&src, &["file", "tree"], "../dst", true), no_questions);
    assert!(matches!(resps.last(), Some(Response::Done { .. })), "{:?}", resps.last());
    assert_eq!(items_to(&resps), [("file".into(), None), ("tree".into(), None)]);
    assert!(!src.join("file").exists() && !src.join("tree").exists());
    for f in ["dst/file", "dst/tree/a/f1", "dst/tree/f2", "dst/tree/f3"] {
        assert!(dir.join(f).exists(), "{f}");
    }

    // Onto itself: nothing happens.
    let resps = run_answering(&host, copy_req(&dir.join("dst"), &["file"], ".", true), no_questions);
    assert!(matches!(resps.last(), Some(Response::Done { .. })));
    assert!(items_to(&resps).is_empty() && dir.join("dst/file").exists());

    // Across file systems (when the machine has two): copied, then deleted.
    #[cfg(unix)]
    if let Some(other) = Some(std::path::Path::new("/dev/shm")).filter(|p| p.is_dir()) {
        use std::os::unix::fs::MetadataExt;
        if std::fs::metadata(other).unwrap().dev() != std::fs::metadata(&dir).unwrap().dev() {
            let target = other.join(format!("xcmd-it-move-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&target);
            std::fs::create_dir(&target).unwrap();
            let resps = run_answering(&host, copy_req(&dir.join("dst"), &["tree"], &target.to_string_lossy(), true), no_questions);
            assert_eq!(items_to(&resps), [("tree".into(), None)]);
            assert!(!dir.join("dst/tree").exists());
            assert_eq!(std::fs::read(target.join("tree/f2")).unwrap(), b"22");
            assert_eq!(last_progress(&resps), (5, Some(5), 0));
            let _ = std::fs::remove_dir_all(&target);
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cancel_during_copy_or_after_completion() {
    let dir = scratch("stop");
    std::fs::create_dir_all(dir.join("dst")).unwrap();
    let contents = vec![7u8; 16 << 20];
    std::fs::write(dir.join("huge"), &contents).unwrap();
    let host = start();
    let id = host.next_id();
    host.send(&copy_req(&dir, &["huge"], "dst", false)(id)).unwrap();
    // Stop as soon as some bytes went across.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut cancelled = false;
    let last = loop {
        assert!(Instant::now() < deadline, "timed out");
        if let Some(HostEvent::Response(r)) = host.wait(Duration::from_millis(100)) {
            if r.id() != id {
                continue;
            }
            if let Response::Progress { bytes: b, .. } = &r {
                if *b > 0 && !cancelled {
                    host.cancel(id);
                    cancelled = true;
                }
            }
            if matches!(r, Response::Done { .. } | Response::Error { .. }) {
                break r;
            }
        }
    };
    let left: Vec<_> = std::fs::read_dir(dir.join("dst")).unwrap().map(|e| e.unwrap().file_name()).collect();
    match last {
        Response::Error { ref code, .. } if code.as_deref() == Some(code::CANCELLED) => {
            assert!(cancelled, "the request must have been cancelled");
            assert!(left.is_empty(), "nothing half-written stays: {left:?}");
        }
        Response::Done { .. } => {
            assert_eq!(left, [std::ffi::OsString::from("huge")]);
            assert_eq!(std::fs::read(dir.join("dst/huge")).unwrap(), contents);
        }
        other => panic!("unexpected copy outcome: {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The sizes copied: below and above 8 MB, which were once copied in
/// different ways (the big ones lost everything but bytes and times).
#[cfg(any(windows, target_os = "macos"))]
const SMALL_AND_BIG: [(&str, u64); 2] = [("small.bin", 5), ("big.bin", (9 << 20) + 17)];

#[cfg(windows)]
mod windows {
    use super::*;
    use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};

    const READONLY: u32 = 0x1;
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetFileAttributesW(name: *const u16, attributes: u32) -> i32;
    }

    fn set_attributes(path: &std::path::Path, attributes: u32) {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), attributes) }, 0, "{}", std::io::Error::last_os_error());
    }

    fn attributes(path: &std::path::Path) -> u32 {
        std::fs::metadata(path).unwrap().file_attributes() & (READONLY | HIDDEN | SYSTEM)
    }

    #[test]
    fn copies_keep_attributes() {
        let dir = scratch("attributes");
        std::fs::create_dir_all(dir.join("src").join("folder").join("inside")).unwrap();
        std::fs::create_dir_all(dir.join("dst")).unwrap();
        for (name, size) in SMALL_AND_BIG {
            std::fs::File::create(dir.join("src").join(name)).unwrap().set_len(size).unwrap();
            set_attributes(&dir.join("src").join(name), HIDDEN | SYSTEM | READONLY);
        }
        set_attributes(&dir.join("src").join("folder"), HIDDEN);
        let host = start();
        let resps = run_answering(&host, copy_req(&dir.join("src"), &["small.bin", "big.bin", "folder"], "..\\dst", false), no_questions);
        assert!(matches!(resps.last(), Some(Response::Done { .. })), "{:?}", resps.last());
        let found = ["small.bin", "big.bin", "folder"].map(|name| (name, attributes(&dir.join("dst").join(name))));
        assert_eq!(found, [("small.bin", HIDDEN | SYSTEM | READONLY), ("big.bin", HIDDEN | SYSTEM | READONLY), ("folder", HIDDEN)]);
        assert_eq!(attributes(&dir.join("dst").join("folder").join("inside")), 0);
        for (name, _) in SMALL_AND_BIG {
            for side in ["src", "dst"] {
                set_attributes(&dir.join(side).join(name), 0x80);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Alternate data streams, such as the mark of a downloaded file.
    #[test]
    fn copies_keep_streams() {
        let dir = scratch("streams");
        std::fs::create_dir_all(dir.join("dst")).unwrap();
        let stream = |folder: &str, name: &str| dir.join(folder).join(format!("{name}:Zone.Identifier"));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        for (name, size) in SMALL_AND_BIG {
            std::fs::File::create(dir.join("src").join(name)).unwrap().set_len(size).unwrap();
            std::fs::write(stream("src", name), b"[ZoneTransfer]\r\nZoneId=3\r\n").expect("this test needs NTFS");
        }
        let host = start();
        let resps = run_answering(&host, copy_req(&dir.join("src"), &["small.bin", "big.bin"], "..\\dst", false), no_questions);
        assert!(matches!(resps.last(), Some(Response::Done { .. })), "{:?}", resps.last());
        for (name, size) in SMALL_AND_BIG {
            assert_eq!(std::fs::metadata(dir.join("dst").join(name)).unwrap().len(), size);
            let mark = std::fs::read_to_string(stream("dst", name)).unwrap_or_default();
            assert!(mark.contains("ZoneId=3"), "{name} lost its mark");
        }
        // (The streams' bytes aren't counted.)
        let bytes = resps.iter().rev().find_map(|r| if let Response::Progress { bytes, .. } = r { Some(*bytes) } else { None });
        assert_eq!(bytes, Some(SMALL_AND_BIG.iter().map(|(_, size)| size).sum()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Extended attributes, such as Finder's tags.
#[cfg(target_os = "macos")]
#[test]
fn copies_keep_extended_attributes() {
    let xattr = |args: &[&std::ffi::OsStr]| Command::new("xattr").args(args).output().unwrap();
    let dir = scratch("xattr");
    std::fs::create_dir_all(dir.join("src/folder")).unwrap();
    std::fs::create_dir_all(dir.join("dst")).unwrap();
    for (name, size) in SMALL_AND_BIG {
        std::fs::File::create(dir.join("src").join(name)).unwrap().set_len(size).unwrap();
    }
    for name in ["small.bin", "big.bin", "folder"] {
        let done = xattr(&["-w".as_ref(), "org.xcmd.test".as_ref(), "kept".as_ref(), dir.join("src").join(name).as_os_str()]);
        assert!(done.status.success(), "{done:?}");
    }
    let host = start();
    let resps = run_answering(&host, copy_req(&dir.join("src"), &["small.bin", "big.bin", "folder"], "../dst", false), no_questions);
    assert!(matches!(resps.last(), Some(Response::Done { .. })), "{:?}", resps.last());
    for name in ["small.bin", "big.bin", "folder"] {
        let found = xattr(&["-p".as_ref(), "org.xcmd.test".as_ref(), dir.join("dst").join(name).as_os_str()]);
        assert_eq!(String::from_utf8_lossy(&found.stdout).trim(), "kept", "{name}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A copied folder keeps its time (and mode); one that was there keeps
/// its own.
#[test]
fn copied_folders_keep_their_times() {
    let dir = scratch("folder-times");
    for folder in ["src/new/sub", "src/there", "dst/there"] {
        std::fs::create_dir_all(dir.join(folder)).unwrap();
    }
    for file in ["src/new/sub/a.txt", "src/there/b.txt"] {
        std::fs::write(dir.join(file), "x").unwrap();
    }
    const OLD: i64 = 1_500_000_000;
    let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(OLD as u64);
    for folder in ["src/new/sub", "src/new", "src/there"] {
        xcmd_core::transfer::set_local_mtime(&dir.join(folder), OLD).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.join("src/new/sub"), std::fs::Permissions::from_mode(0o500)).unwrap();
    }
    let host = start();
    let resps = run_answering(&host, copy_req(&dir.join("src"), &["new", "there"], "../dst", false), no_questions);
    assert!(matches!(resps.last(), Some(Response::Done { .. })), "{:?}", resps.last());
    assert_eq!([mtime(&dir.join("dst/new")), mtime(&dir.join("dst/new/sub"))], [old, old]);
    assert_ne!(mtime(&dir.join("dst/there")), old);
    assert!(dir.join("dst/new/sub/a.txt").exists() && dir.join("dst/there/b.txt").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for side in ["src", "dst"] {
            let sub = dir.join(side).join("new/sub");
            assert_eq!(std::fs::metadata(&sub).unwrap().permissions().mode() & 0o777, 0o500);
            std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn stops_inside_a_big_file() {
    use std::io::Read;
    use std::sync::mpsc;

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("huge");
    let dst = dir.path().join("dst");
    std::fs::create_dir(&dst).unwrap();
    std::fs::File::create(&source).unwrap().set_len(16 << 20).unwrap();

    let pipe = dst.join(".huge.xcmd-part");
    let status = Command::new("mkfifo").arg(&pipe).status().unwrap();
    assert!(status.success(), "mkfifo failed: {status}");
    let (ready_tx, ready_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut fifo = std::fs::File::open(pipe).unwrap();
        let mut chunk = vec![0; 1 << 20];
        fifo.read_exact(&mut chunk).unwrap();
        ready_tx.send(()).unwrap();
        release_rx.recv_timeout(Duration::from_secs(20)).unwrap();
        while fifo.read(&mut chunk).unwrap() != 0 {}
    });

    let host = start();
    let id = host.next_id();
    host.send(&copy_req(dir.path(), &["huge"], "dst", false)(id)).unwrap();
    ready_rx.recv_timeout(Duration::from_secs(20)).expect("copy did not start");
    host.send(&Request::Cancel { id: host.next_id(), target: id }).unwrap();
    let barrier = host.next_id();
    host.send(&Request::Roots { id: barrier }).unwrap();
    assert!(matches!(collect(&host, barrier).last(), Some(Response::Done { .. })));
    release_tx.send(()).unwrap();
    let last = collect(&host, id).pop().unwrap();
    reader.join().unwrap();
    assert_eq!(last.error_code(), Some(code::CANCELLED), "{last:?}");
    assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 0, "partial copy must be removed");
}

/// Operations on the same drive run one after another, in order; a waiting
/// one says so, and can be cancelled while it waits.
#[test]
fn queues_operations_per_drive() {
    let dir = scratch("queue");
    for d in ["a", "b", "c"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    std::fs::write(dir.join("a/first"), b"1").unwrap();
    std::fs::write(dir.join("b/first"), b"old").unwrap(); // a clash: the first waits for an answer
    std::fs::write(dir.join("a/small"), b"s").unwrap();
    let host = start();
    let dst = |d: &str| dir.join(d).to_string_lossy().into_owned();
    let (first, second, third) = (host.next_id(), host.next_id(), host.next_id());
    host.send(&copy_req(&dir.join("a"), &["first"], &dst("b"), false)(first)).unwrap();
    let mut asked = None;
    let mut ended = Vec::new();
    let mut waited = std::collections::HashSet::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut sent_others = false;
    while ended.len() < 3 {
        assert!(Instant::now() < deadline, "timed out: {ended:?} {waited:?}");
        let Some(HostEvent::Response(r)) = host.wait(Duration::from_millis(50)) else { continue };
        match &r {
            Response::Ask { id, q, .. } if *id == first => {
                // The first holds the drive while it asks: now the others.
                asked = Some(*q);
                if !sent_others {
                    sent_others = true;
                    host.send(&copy_req(&dir.join("a"), &["small"], &dst("c"), false)(second)).unwrap();
                    host.send(&copy_req(&dir.join("a"), &["small"], &dst("b"), false)(third)).unwrap();
                }
            }
            Response::Progress { id, waiting: Some(on), .. } => {
                assert!(!on.is_empty());
                if waited.insert(*id) && *id == third {
                    host.cancel(third); // stopped while it waits: it never runs
                }
            }
            Response::Done { id, .. } => ended.push((*id, true)),
            Response::Error { id, code, .. } => {
                assert_eq!(code.as_deref(), Some(code::CANCELLED));
                ended.push((*id, false));
            }
            _ => {}
        }
        // Once the third is gone, answer the first: then the second runs.
        if ended.contains(&(third, false)) && waited.contains(&second) {
            if let Some(q) = asked.take() {
                host.send(&Request::Answer { id: host.next_id(), target: first, q, choice: "skip".into(), all: false }).unwrap();
            }
        }
    }
    assert!(waited.contains(&second) && waited.contains(&third), "both waited for the first: {waited:?}");
    assert!(!waited.contains(&first));
    assert_eq!(ended, [(third, false), (first, true), (second, true)]);
    assert!(dir.join("c/small").exists() && !dir.join("b/small").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The drive menu's places: the plugin's own heading, then the list (on
/// Windows a quick one first, then one with volume labels), then `done`.
#[test]
fn lists_places_to_start_from() {
    let host = start();
    assert!(host.info.supports(code_op::ROOTS));
    let id = host.next_id();
    host.send(&Request::Roots { id }).unwrap();
    let resps = collect(&host, id);
    assert!(matches!(resps.last(), Some(Response::Done { .. })), "{resps:?}");
    let lists: Vec<_> = resps.iter().filter_map(|r| if let Response::Roots { group, items, .. } = r { Some((group, items)) } else { None }).collect();
    assert!(!lists.is_empty() && lists.len() <= 2, "{resps:?}");
    let (group, items) = lists.last().unwrap();
    assert_eq!(group.as_str(), if cfg!(windows) { "Drives" } else { "Places" });
    assert!(!items.is_empty());
    for r in items.iter() {
        assert!(std::path::Path::new(&r.path).is_absolute(), "{r:?}");
        assert!(!r.name.is_empty() && r.kind.is_some(), "{r:?}");
    }
    if cfg!(unix) {
        assert_eq!((items[0].path.as_str(), items[0].kind.as_deref()), ("/", Some("root")));
    } else {
        assert!(items.iter().all(|r| r.path.len() == 3 && r.path.ends_with(":\\") && r.name == r.path), "{items:?}");
    }
}

/// Folder sizes: everything inside added up, links counted but not followed.
#[test]
fn adds_up_folder_sizes() {
    let dir = scratch("size");
    let outside = scratch("size-outside");
    std::fs::write(outside.join("big"), vec![0u8; 100_000]).unwrap();
    std::fs::create_dir_all(dir.join("tree/a/b")).unwrap();
    std::fs::write(dir.join("tree/f1"), b"12345").unwrap();
    std::fs::write(dir.join("tree/a/f2"), b"123").unwrap();
    std::fs::write(dir.join("tree/a/b/f3"), b"1").unwrap();
    std::fs::create_dir(dir.join("empty")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, dir.join("tree/link")).unwrap();

    let host = start();
    assert!(host.info.supports(code_op::SIZE));
    let id = host.next_id();
    let names = vec!["tree".to_owned(), "empty".to_owned(), "missing".to_owned()];
    host.send(&Request::Size { id, path: dir.to_string_lossy().into_owned(), names, subfolders: None }).unwrap();
    let resps = collect(&host, id);
    assert!(matches!(resps.last(), Some(Response::Done { .. })), "{resps:?}");
    let complete: Vec<(String, u64, u64, u64)> = resps
        .iter()
        .filter_map(|r| match r {
            Response::Size { name, bytes, files, folders, complete: true, .. } => Some((name.clone(), *bytes, *files, *folders)),
            _ => None,
        })
        .collect();
    let link = if cfg!(unix) { 1 } else { 0 };
    assert_eq!(
        complete,
        [("tree".to_owned(), 9, 3 + link, 2), ("empty".to_owned(), 0, 0, 0), ("missing".to_owned(), 0, 0, 0)],
        "the link is an item, not the 100 000 bytes it points to"
    );

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
}

/// Asked for them, the totals of subfolders: deepest first, each once
/// whole; down to `max_depth`, deeper only if big enough; at most
/// `max_reported`.
#[test]
fn reports_subfolder_sizes() {
    let dir = scratch("subsize");
    std::fs::create_dir_all(dir.join("top/a/b/c")).unwrap();
    std::fs::create_dir_all(dir.join("top/z")).unwrap();
    std::fs::write(dir.join("top/a/1"), b"1").unwrap();
    std::fs::write(dir.join("top/a/b/2"), b"22").unwrap();
    std::fs::write(dir.join("top/a/b/c/big"), vec![0u8; 3000]).unwrap();
    std::fs::write(dir.join("top/z/3"), b"333").unwrap();

    let host = start();
    assert!(host.info.supports(code_op::SIZE_SUBFOLDERS));
    let sizes = |sub: SubSizes| {
        let id = host.next_id();
        let path = dir.to_string_lossy().into_owned();
        host.send(&Request::Size { id, path, names: vec!["top".to_owned()], subfolders: Some(sub) }).unwrap();
        let resps = collect(&host, id);
        let subs: Vec<(String, u64, u64, u64)> = resps
            .iter()
            .filter_map(|r| match r {
                Response::SubSize { path, bytes, files, folders, .. } => {
                    let rel = std::path::Path::new(path).strip_prefix(dir.join("top")).unwrap();
                    Some((rel.to_string_lossy().replace('\\', "/"), *bytes, *files, *folders))
                }
                _ => None,
            })
            .collect();
        let whole = resps.iter().find_map(|r| match r {
            Response::Size { bytes, complete: true, partial, .. } => Some((*bytes, *partial)),
            _ => None,
        });
        (subs, whole)
    };
    // Down to 2 levels; c (3 levels) only if at least 1000 bytes.
    let (mut subs, whole) = sizes(SubSizes { max_depth: 2, min_bytes: 1000, max_reported: 100 });
    // (Deepest first within each branch; the order of branches is the file system's.)
    let a = subs.iter().position(|s| s.0 == "a").unwrap();
    assert!(subs[..a].iter().any(|s| s.0 == "a/b/c") && subs[..a].iter().any(|s| s.0 == "a/b"));
    subs.sort();
    assert_eq!(
        subs,
        [("a".to_owned(), 3003, 3, 2), ("a/b".to_owned(), 3002, 2, 1), ("a/b/c".to_owned(), 3000, 1, 0), ("z".to_owned(), 3, 1, 0)],
        "the asked folder itself is answered with size"
    );
    assert_eq!(whole, Some((3006, false)));
    let (mut subs, _) = sizes(SubSizes { max_depth: 1, min_bytes: u64::MAX, max_reported: 100 });
    subs.sort();
    assert_eq!(subs.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(), ["a", "z"]);
    let (subs, _) = sizes(SubSizes { max_depth: 9, min_bytes: 0, max_reported: 2 });
    assert_eq!(subs.len(), 2, "capped");

    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------ properties --

// Only the Unix tests read properties back.
#[cfg(unix)]
fn props_of(host: &PluginHost, dir: &std::path::Path, names: &[&str]) -> Vec<xcmd_core::protocol::PropItem> {
    let path = dir.to_str().unwrap().to_owned();
    let names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
    let resps = ask(host, |id| Request::Props { id, path, names });
    assert!(matches!(resps.last(), Some(Response::Done { .. })), "{resps:?}");
    // Later answers for an item complete earlier ones.
    let mut out: Vec<xcmd_core::protocol::PropItem> = Vec::new();
    for r in resps {
        if let Response::Props { items, .. } = r {
            for item in items {
                match out.iter_mut().find(|o| o.name == item.name) {
                    Some(o) => {
                        for (k, v) in item.values {
                            o.values.retain(|(ok, _)| *ok != k);
                            o.values.push((k, v));
                        }
                    }
                    None => out.push(item),
                }
            }
        }
    }
    out
}

#[test]
fn declares_properties() {
    let host = start();
    for o in [code_op::PROPS, code_op::SET_PROPS] {
        assert!(host.info.supports(o), "{o}");
    }
    let keys: Vec<&str> = host.info.props.iter().map(|p| p.key.as_str()).collect();
    for k in ["modified", "accessed", "created"] {
        assert!(keys.contains(&k), "{k} in {keys:?}");
    }
    assert!(host.info.prop("modified").unwrap().editable());
}

#[cfg(unix)]
#[test]
fn reads_and_changes_unix_properties() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use xcmd_core::protocol::{ModeChange, ModeOp, PropChange, PropValue};

    let dir = scratch("props");
    std::fs::write(dir.join("a.txt"), b"a").unwrap();
    std::fs::set_permissions(dir.join("a.txt"), std::fs::Permissions::from_mode(0o666)).unwrap();
    std::os::unix::fs::symlink("a.txt", dir.join("link")).unwrap();
    let host = start();
    let path = dir.to_str().unwrap().to_owned();

    let items = props_of(&host, &dir, &["a.txt", "link", "gone"]);
    assert_eq!(items.len(), 2, "a vanished item has no properties");
    let a = &items[0];
    assert_eq!(a.get("mode"), Some(&PropValue::Int(0o666)));
    let uid = std::fs::metadata(dir.join("a.txt")).unwrap().uid();
    assert!(matches!(a.get("owner"), Some(PropValue::Principal { id, .. }) if *id == uid.to_string()));
    assert!(a.get("modified").and_then(PropValue::as_f64).is_some());
    let link = &items[1];
    assert_eq!(link.get("target"), Some(&PropValue::Text("a.txt".into())));
    assert_eq!(link.get("mode"), None, "a link has no mode of its own");

    let link_mtime = std::fs::symlink_metadata(dir.join("link")).unwrap().mtime();
    // Relative mode change, a date, and Accessed := each item's own Modified.
    let set = vec![
        ("mode".to_owned(), PropChange::Mode(ModeChange::same(ModeOp::Change { add: 0o100, remove: 0o022 }))),
        ("modified".to_owned(), PropChange::Set(PropValue::Float(1_600_000_000.5))),
        ("accessed".to_owned(), PropChange::From("modified".into())),
    ];
    let resps = run_answering(
        &host,
        |id| Request::SetProps { id, path: path.clone(), names: vec!["a.txt".into(), "link".into()], set, recurse: false },
        no_questions,
    );
    assert!(matches!(resps.last(), Some(Response::Done { .. })), "{resps:?}");
    assert_eq!(items_done(&resps), vec!["a.txt", "link"]);
    // The new values come with the answer.
    assert!(resps.iter().any(|r| matches!(r, Response::Props { items, .. }
        if items[0].name == "a.txt" && items[0].get("mode") == Some(&PropValue::Int(0o744)))));
    let m = std::fs::metadata(dir.join("a.txt")).unwrap();
    assert_eq!(m.mode() & 0o7777, 0o744);
    // The Attributes column (hidden at first) shows the permissions.
    assert!(host.info.columns.iter().any(|c| c.key == "attrs" && !c.visible));
    let listed = ask(&host, |id| Request::List { id, path: path.clone(), base: None });
    let a_txt = listed.iter().find_map(|r| match r {
        Response::Items { items, .. } => items.iter().find(|e| e.name == "a.txt").cloned(),
        _ => None,
    });
    assert_eq!(a_txt.unwrap().values.get(2), Some(&xcmd_core::protocol::Value::Text("rwxr--r--".into())));
    assert_eq!((m.mtime(), m.mtime_nsec()), (1_600_000_000, 500_000_000));
    // From is the item's *own* Modified, as it was before the change; the
    // link's own times change, not its target's.
    let link_meta = std::fs::symlink_metadata(dir.join("link")).unwrap();
    assert!(link_meta.file_type().is_symlink());
    assert_eq!(link_meta.atime(), link_mtime);
    assert_eq!(link_meta.mtime(), 1_600_000_000);

    // Unknown properties and wrong values are refused before anything starts.
    let resps = ask(&host, |id| Request::SetProps {
        id,
        path: path.clone(),
        names: vec!["a.txt".into()],
        set: vec![("nope".into(), PropChange::Set(PropValue::Bool(true)))],
        recurse: false,
    });
    assert!(matches!(resps.last(), Some(Response::Error { code: Some(c), .. }) if c == code::INVALID_VALUE), "{resps:?}");
    let resps = ask(&host, |id| Request::SetProps {
        id,
        path: path.clone(),
        names: vec!["a.txt".into()],
        set: vec![("group".into(), PropChange::Set(PropValue::Text("no-such-group-xcmd".into())))],
        recurse: false,
    });
    assert!(matches!(resps.last(), Some(Response::Error { code: Some(c), .. }) if c == code::INVALID_VALUE), "{resps:?}");

    // A group given by name is resolved (to our own group: always allowed).
    let gid = m.gid();
    let resps = ask(&host, |id| Request::Principals { id, path: path.clone(), kind: "group".into(), prefix: String::new() });
    let groups = match &resps[0] {
        Response::Principals { items, .. } => items.clone(),
        other => panic!("{other:?}"),
    };
    if let Some(own) = groups.iter().find(|g| g.id == gid.to_string()) {
        let name = own.name.clone().unwrap();
        let resps = run_answering(
            &host,
            |id| Request::SetProps {
                id,
                path: path.clone(),
                names: vec!["a.txt".into()],
                set: vec![("group".into(), PropChange::Set(PropValue::Text(name)))],
                recurse: false,
            },
            no_questions,
        );
        assert!(matches!(resps.last(), Some(Response::Done { .. })), "{resps:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn changes_modes_recursively_without_following_links() {
    use std::os::unix::fs::PermissionsExt;
    use xcmd_core::protocol::{ModeChange, ModeOp, PropChange};

    let dir = scratch("props-r");
    let outside = scratch("props-r-outside");
    std::fs::create_dir_all(dir.join("t/sub")).unwrap();
    std::fs::write(dir.join("t/plain.txt"), b"").unwrap();
    std::fs::write(dir.join("t/sub/tool.sh"), b"").unwrap();
    std::fs::write(outside.join("o.txt"), b"").unwrap();
    std::fs::set_permissions(dir.join("t/plain.txt"), std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(dir.join("t/sub/tool.sh"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(outside.join("o.txt"), std::fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&outside, dir.join("t/out")).unwrap();
    let host = start();

    // 644 for files and 755 for folders, with execute only where it was (chmod X).
    let change = ModeChange { files: ModeOp::Set(0o755), dirs: ModeOp::Set(0o755), x_only: true };
    let path = dir.to_str().unwrap().to_owned();
    let resps = run_answering(
        &host,
        |id| Request::SetProps {
            id,
            path,
            names: vec!["t".into()],
            set: vec![("mode".into(), PropChange::Mode(change))],
            recurse: true,
        },
        no_questions,
    );
    assert!(matches!(resps.last(), Some(Response::Done { .. })), "{resps:?}");
    let mode = |p: &std::path::Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode(&dir.join("t")), 0o755);
    assert_eq!(mode(&dir.join("t/sub")), 0o755);
    assert_eq!(mode(&dir.join("t/plain.txt")), 0o644);
    assert_eq!(mode(&dir.join("t/sub/tool.sh")), 0o755);
    assert_eq!(mode(&outside.join("o.txt")), 0o600, "links are not followed");
    // t, plain.txt, sub, tool.sh, and the link itself.
    assert_eq!(last_progress(&resps).0, 5);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
}
