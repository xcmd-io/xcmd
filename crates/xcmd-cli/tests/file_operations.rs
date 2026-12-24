#[allow(dead_code)]
#[path = "../src/app.rs"]
mod app;
#[allow(dead_code)]
#[path = "../src/ui.rs"]
mod ui;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
use xcmd_core::host::PluginHost;
use xcmd_protocol::{code, op, Choice, Entry, Kind, Request, Response, Value};

fn key(app: &mut app::App, code: KeyCode, modifiers: KeyModifiers) {
    assert!(!app.key(KeyEvent::new(code, modifiers)));
}

#[track_caller]
fn wait_for(app: &mut app::App, ready: impl Fn(&app::App) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready(app) && Instant::now() < deadline {
        app.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        ready(app),
        "Timed out: {}, operation={:?}, forms={:?}",
        app.message,
        app.operation_status(),
        app.forms.iter().map(|form| &form.title).collect::<Vec<_>>()
    );
}

#[track_caller]
fn idle(app: &mut app::App) {
    wait_for(app, |app| {
        app.operation_status().is_none() && app.panels.iter().all(|panel| panel.request.is_none())
    });
}

fn local_host(home: &Path) -> PluginHost {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-cli"));
    command.args(["--plugin", "local"]);
    let mut host = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    host.info.home = home.to_str().unwrap().into();
    host
}

fn panel_path(app: &mut app::App, side: usize, plugin: usize, path: &str) {
    let mut tab = app.panels[side].tabs[0].clone();
    tab.plugin = plugin;
    tab.path = path.into();
    let index = app.panels[side].tabs.len();
    app.panels[side].tabs.push(tab);
    app.activate_tab(side, index);
    wait_for(app, |app| app.panels[side].request.is_none());
}

fn select(app: &mut app::App, side: usize, name: &str) {
    app.active = side;
    app.panels[side].cursor = app.panels[side].listing.position_of(name).unwrap()
        + usize::from(app.panels[side].listing.parent.is_some());
}

fn replace_field(app: &mut app::App, index: usize, value: &str) {
    app.forms.front_mut().unwrap().focus = index;
    key(app, KeyCode::Char('a'), KeyModifiers::CONTROL);
    for c in value.chars() {
        key(app, KeyCode::Char(c), KeyModifiers::NONE);
    }
}

#[test]
fn native_operations_confirm_modify_refresh_and_handle_overwrites() {
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("source");
    let dst = root.path().join("destination");
    std::fs::create_dir(&src).unwrap();
    std::fs::create_dir(&dst).unwrap();
    std::fs::write(src.join("a.txt"), b"original").unwrap();
    std::fs::create_dir(src.join("folder")).unwrap();
    std::fs::write(src.join("folder").join("nested.txt"), b"nested").unwrap();
    let mut app = app::App::with_hosts(vec![local_host(&src)], String::new()).unwrap();
    idle(&mut app);
    panel_path(&mut app, 1, 0, dst.to_str().unwrap());

    key(&mut app, KeyCode::F(7), KeyModifiers::NONE);
    replace_field(&mut app, 0, "created");
    assert!(!src.join("created").exists());
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    idle(&mut app);
    assert!(src.join("created").is_dir());
    assert!(app.panels[0].listing.position_of("created").is_some());

    select(&mut app, 0, "a.txt");
    key(&mut app, KeyCode::F(2), KeyModifiers::NONE);
    replace_field(&mut app, 0, "renamed.txt");
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    idle(&mut app);
    assert!(!src.join("a.txt").exists());
    assert_eq!(std::fs::read(src.join("renamed.txt")).unwrap(), b"original");

    select(&mut app, 0, "renamed.txt");
    key(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
    select(&mut app, 0, "folder");
    key(&mut app, KeyCode::Insert, KeyModifiers::NONE);
    assert_eq!(app.panels[0].marked.len(), 2);
    let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    let screen: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(screen.contains("* renamed"));
    assert!(screen.contains("2 selected"));
    let row = app.panels[0].listing.position_of("renamed.txt").unwrap()
        + usize::from(app.panels[0].listing.parent.is_some());
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Right),
        column: 3,
        row: row as u16 + 3,
        modifiers: KeyModifiers::NONE,
    };
    ui::handle_mouse(&mut app, click, ratatui::layout::Rect::new(0, 0, 120, 24));
    assert!(!app.panels[0].marked.contains("renamed.txt"));
    ui::handle_mouse(&mut app, click, ratatui::layout::Rect::new(0, 0, 120, 24));
    assert!(app.panels[0].marked.contains("renamed.txt"));
    key(&mut app, KeyCode::F(5), KeyModifiers::NONE);
    key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(!dst.join("renamed.txt").exists());
    key(&mut app, KeyCode::F(5), KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    idle(&mut app);
    assert_eq!(std::fs::read(dst.join("renamed.txt")).unwrap(), b"original");
    assert_eq!(
        std::fs::read(dst.join("folder").join("nested.txt")).unwrap(),
        b"nested"
    );
    assert!(src.join("folder").exists());
    assert!(app.panels[1].listing.position_of("folder").is_some());

    std::fs::write(dst.join("renamed.txt"), b"keep this").unwrap();
    select(&mut app, 0, "renamed.txt");
    key(&mut app, KeyCode::F(5), KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for(&mut app, |app| !app.forms.is_empty());
    let skip = app
        .forms
        .front()
        .unwrap()
        .choices
        .iter()
        .position(|choice| choice.key == "skip")
        .unwrap();
    let form = app.forms.front_mut().unwrap();
    assert_eq!(form.choices[form.focus].key, "overwrite");
    form.focus = skip;
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    idle(&mut app);
    assert_eq!(
        std::fs::read(dst.join("renamed.txt")).unwrap(),
        b"keep this"
    );

    select(&mut app, 0, "created");
    key(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    idle(&mut app);
    assert!(!src.join("created").exists());
    assert!(dst.join("created").is_dir());

    select(&mut app, 1, "created");
    key(&mut app, KeyCode::Delete, KeyModifiers::SHIFT);
    key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(dst.join("created").exists());
    key(&mut app, KeyCode::Delete, KeyModifiers::SHIFT);
    app.forms.front_mut().unwrap().focus = 0;
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    idle(&mut app);
    assert!(!dst.join("created").exists());
    assert!(app.panels[1].listing.position_of("created").is_none());
}

struct Staged {
    path: PathBuf,
    data: Vec<u8>,
    revision: Option<String>,
    mtime: Option<i64>,
}

/// Modification time of a local item, in Unix seconds.
fn mtime(path: &Path) -> Option<i64> {
    xcmd_core::transfer::unix_seconds(std::fs::metadata(path).unwrap().modified().unwrap())
}

fn remote_path(root: &Path, path: &str) -> PathBuf {
    let path = Path::new(path.trim_start_matches('/'));
    assert!(path
        .components()
        .all(|part| matches!(part, Component::Normal(_))));
    root.join(path)
}

#[test]
fn remote_fixture() {
    let Some(root) = std::env::var_os("XCMD_CLI_REMOTE_DIR") else {
        return;
    };
    let root = PathBuf::from(root);
    let mut staged = HashMap::<u64, Staged>::new();
    let mut waiting = HashMap::<u64, Request>::new();
    let mut native_copy = None;
    let mut authenticated = std::env::var_os("XCMD_CLI_REMOTE_FORM").is_none();
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout).unwrap();
    stdout.flush().unwrap();
    for line in std::io::stdin().lock().lines() {
        let request = Request::from_line(&line.unwrap()).unwrap();
        let id = request.id();
        let responses = (|| -> Result<Vec<Response>, String> {
            let request = match request {
                Request::FormAnswer { target, choice, .. } => {
                    assert_eq!(choice, "continue");
                    authenticated = true;
                    waiting.remove(&target).unwrap()
                }
                request @ Request::Read { .. } if !authenticated => {
                    waiting.insert(id, request);
                    return Ok(vec![Response::Form {
                        id,
                        q: 1,
                        title: "Remote authentication".into(),
                        message: "Continue transfer?".into(),
                        fields: Vec::new(),
                        choices: vec![Choice::new("continue", "Continue")],
                    }]);
                }
                request => request,
            };
            let id = request.id();
            let done = || Response::Done {
                id,
                path: None,
                parent: None,
                name: None,
            };
            match request {
                Request::Hello { .. } => {
                    let mut info = xcmd_plugin_local::info();
                    info.home = "/".into();
                    info.sep = "/".into();
                    info.local = false;
                    info.name = "Remote fixture".into();
                    info.ops = [op::READ, op::WRITE, op::MKDIR, op::REMOVE_IF_REVISION, op::MTIME]
                        .map(String::from)
                        .to_vec();
                    if std::env::var_os("XCMD_CLI_REMOTE_NATIVE").is_some() {
                        info.ops.push(op::COPY.into());
                    }
                    Ok(vec![Response::Hello {
                        id,
                        info: Box::new(info),
                    }])
                }
                Request::List { path, .. } => {
                    let entries = std::fs::read_dir(remote_path(&root, &path))
                        .map_err(|e| e.to_string())?
                        .map(|entry| {
                            let entry = entry.unwrap();
                            let metadata = entry.metadata().unwrap();
                            Entry {
                                name: entry.file_name().to_str().unwrap().into(),
                                kind: if metadata.is_dir() {
                                    Kind::Dir
                                } else {
                                    Kind::File
                                },
                                hidden: false,
                                link: false,
                                values: vec![
                                    Value::Int(metadata.len() as i64),
                                    metadata
                                        .modified()
                                        .ok()
                                        .and_then(xcmd_core::transfer::unix_seconds)
                                        .map_or(Value::Null, Value::Int),
                                ],
                            }
                        })
                        .collect();
                    // Like the SFTP plugin: location and terminal context
                    // come before the items.
                    Ok(vec![
                        Response::Location {
                            id,
                            path: path.clone(),
                            parent: (path != "/").then_some("/".into()),
                            layout: None,
                        },
                        Response::ShellContext {
                            id,
                            path: path.clone(),
                            key: Some("remote-fixture".into()),
                        },
                        Response::Items { id, items: entries },
                        Response::Done {
                            id,
                            path: Some(path.clone()),
                            parent: (path != "/").then_some("/".into()),
                            name: None,
                        },
                    ])
                }
                Request::Read {
                    path,
                    offset,
                    length,
                    revision,
                    ..
                } => {
                    if length > 0 && std::env::var_os("XCMD_CLI_REMOTE_DELAY").is_some() {
                        std::thread::sleep(Duration::from_millis(120));
                    }
                    let data =
                        std::fs::read(remote_path(&root, &path)).map_err(|e| e.to_string())?;
                    let current = STANDARD.encode(&data);
                    if revision.is_some_and(|revision| revision != current) {
                        return Err("Revision changed".into());
                    }
                    let start = (offset as usize).min(data.len());
                    let end = start.saturating_add(length as usize).min(data.len());
                    Ok(vec![
                        Response::Data {
                            id,
                            size: data.len() as u64,
                            revision: current,
                            data: STANDARD.encode(&data[start..end]),
                        },
                        done(),
                    ])
                }
                Request::WriteBegin { path, mtime, revision, .. } => {
                    let path = remote_path(&root, &path);
                    if path.exists() && revision.is_none() {
                        return Ok(vec![Response::error(
                            id,
                            code::EXISTS,
                            "Destination already exists",
                        )]);
                    }
                    std::fs::write(root.join("begin.log"), b"begin").unwrap();
                    staged.insert(
                        id,
                        Staged {
                            path,
                            data: Vec::new(),
                            revision,
                            mtime,
                        },
                    );
                    if std::env::var_os("XCMD_CLI_REMOTE_DELAY").is_some() {
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    Ok(vec![Response::WriteReady { id, offset: 0 }])
                }
                Request::WriteChunk { offset, data, .. } => {
                    let stage = staged.get_mut(&id).unwrap();
                    assert_eq!(offset as usize, stage.data.len());
                    stage.data.extend(STANDARD.decode(data).unwrap());
                    Ok(vec![Response::WriteReady {
                        id,
                        offset: stage.data.len() as u64,
                    }])
                }
                Request::WriteCommit { progress, .. } => {
                    let stage = staged.remove(&id).unwrap();
                    // Uploads in two halves, telling after the first.
                    let half = progress.then_some(Response::Progress {
                        id,
                        done: 0,
                        total: None,
                        bytes: stage.data.len() as u64 / 2,
                        total_bytes: Some(stage.data.len() as u64),
                        current: None,
                        skipped: 0,
                        waiting: None,
                    });
                    if let Some(revision) = &stage.revision {
                        let there = std::fs::read(&stage.path).map_err(|e| e.to_string())?;
                        if STANDARD.encode(there) != *revision {
                            return Err("Revision changed".into());
                        }
                        std::fs::remove_file(&stage.path).map_err(|e| e.to_string())?;
                    }
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(stage.path)
                        .map_err(|e| e.to_string())?;
                    file.write_all(&stage.data).map_err(|e| e.to_string())?;
                    if let Some(time) = stage.mtime.and_then(xcmd_core::transfer::from_unix_seconds) {
                        file.set_modified(time).map_err(|e| e.to_string())?;
                    }
                    Ok(half.into_iter().chain([done()]).collect())
                }
                Request::WriteAbort { .. } => {
                    staged.remove(&id);
                    Ok(vec![done()])
                }
                Request::Mkdir { path, name, .. } => {
                    std::fs::create_dir(remote_path(&root, &format!("{path}/{name}")))
                        .map_err(|e| e.to_string())?;
                    Ok(vec![done()])
                }
                Request::RemoveIfRevision { path, revision, .. } => {
                    let path = remote_path(&root, &path);
                    if STANDARD.encode(std::fs::read(&path).map_err(|e| e.to_string())?) != revision
                    {
                        return Err("Revision changed".into());
                    }
                    std::fs::remove_file(path).map_err(|e| e.to_string())?;
                    Ok(vec![done()])
                }
                Request::RemoveEmptyDir { path, .. } => {
                    std::fs::remove_dir(remote_path(&root, &path)).map_err(|e| e.to_string())?;
                    Ok(vec![done()])
                }
                Request::SetMtime { path, mtime, .. } => {
                    xcmd_core::transfer::set_local_mtime(&remote_path(&root, &path), mtime)
                        .map_err(|e| e.to_string())?;
                    Ok(vec![done()])
                }
                Request::Copy { .. } => {
                    native_copy = Some(id);
                    Ok(vec![Response::Progress {
                        id,
                        done: 1,
                        total: Some(100),
                        bytes: 1024,
                        total_bytes: None,
                        current: Some("file.txt".into()),
                        skipped: 0,
                        waiting: None,
                    }])
                }
                Request::Cancel { target, .. } if native_copy == Some(target) => {
                    native_copy = None;
                    Ok(vec![Response::error(
                        target,
                        code::CANCELLED,
                        "Copy cancelled",
                    )])
                }
                Request::Cancel { .. } => Ok(Vec::new()),
                _ => Err("Unsupported fixture operation".into()),
            }
        })()
        .unwrap_or_else(|message| {
            vec![Response::Error {
                id,
                code: None,
                message,
            }]
        });
        for response in responses {
            writeln!(stdout, "{}", response.to_line()).unwrap();
        }
        stdout.flush().unwrap();
    }
}

fn remote_command(root: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "remote_fixture", "--nocapture"]);
    command.env("XCMD_CLI_REMOTE_DIR", root);
    command
}

fn remote_host(root: &Path, form: bool, delay: bool) -> PluginHost {
    let mut command = remote_command(root);
    if form {
        command.env("XCMD_CLI_REMOTE_FORM", "1");
    }
    if delay {
        command.env("XCMD_CLI_REMOTE_DELAY", "1");
    }
    PluginHost::spawn(command, Arc::new(|| {})).unwrap()
}

#[test]
fn cross_plugin_folders_copy_and_move_with_worker_forms_and_questions() {
    let local = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    let second_remote = tempfile::tempdir().unwrap();
    std::fs::create_dir(local.path().join("folder")).unwrap();
    std::fs::write(
        local.path().join("folder").join("notes.txt"),
        b"cross-plugin",
    )
    .unwrap();
    // Every hop keeps the dates: the file's, and the folder's (set after
    // the file is written into it).
    const FILE_TIME: i64 = 1_600_000_000;
    const FOLDER_TIME: i64 = 1_500_000_000;
    xcmd_core::transfer::set_local_mtime(&local.path().join("folder").join("notes.txt"), FILE_TIME).unwrap();
    xcmd_core::transfer::set_local_mtime(&local.path().join("folder"), FOLDER_TIME).unwrap();
    let dates = |folder: &Path| (mtime(folder), mtime(&folder.join("notes.txt")));
    let expected = (Some(FOLDER_TIME), Some(FILE_TIME));
    let mut app = app::App::with_hosts(
        vec![
            local_host(local.path()),
            remote_host(remote.path(), true, false),
            remote_host(second_remote.path(), false, false),
        ],
        String::new(),
    )
    .unwrap();
    idle(&mut app);
    panel_path(&mut app, 1, 1, "/");
    select(&mut app, 0, "folder");
    key(&mut app, KeyCode::F(5), KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    idle(&mut app);
    assert!(app.message.contains("completed"), "{}", app.message);
    assert_eq!(
        std::fs::read(remote.path().join("folder").join("notes.txt")).unwrap(),
        b"cross-plugin"
    );
    assert_eq!(dates(&remote.path().join("folder")), expected, "local to plugin");

    // Again: the folder is merged, the file in it asked about.
    std::fs::write(remote.path().join("folder").join("notes.txt"), b"theirs").unwrap();
    std::fs::write(remote.path().join("folder").join("other.txt"), b"other").unwrap();
    select(&mut app, 0, "folder");
    key(&mut app, KeyCode::F(5), KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for(&mut app, |app| app.forms.front().is_some_and(|form| form.title == "notes.txt"));
    let form = app.forms.front_mut().unwrap();
    assert_eq!(form.choices[form.focus].key, "overwrite", "Enter overwrites");
    form.focus = form.choices.iter().position(|c| c.key == "skip").unwrap();
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    idle(&mut app);
    assert_eq!(std::fs::read(remote.path().join("folder").join("notes.txt")).unwrap(), b"theirs");
    std::fs::write(remote.path().join("folder").join("notes.txt"), b"cross-plugin").unwrap();
    xcmd_core::transfer::set_local_mtime(&remote.path().join("folder").join("notes.txt"), FILE_TIME).unwrap();
    std::fs::remove_file(remote.path().join("folder").join("other.txt")).unwrap();
    xcmd_core::transfer::set_local_mtime(&remote.path().join("folder"), FOLDER_TIME).unwrap();

    // A move asks too; what is skipped stays.
    select(&mut app, 0, "folder");
    key(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for(&mut app, |app| app.forms.front().is_some_and(|form| form.title == "notes.txt"));
    let form = app.forms.front_mut().unwrap();
    form.focus = form.choices.iter().position(|c| c.key == "skip").unwrap();
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    idle(&mut app);
    assert!(local.path().join("folder").join("notes.txt").is_file());

    panel_path(&mut app, 0, 0, local.path().to_str().unwrap());
    select(&mut app, 1, "folder");
    key(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    replace_field(&mut app, 1, "returned");
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for(&mut app, |app| !app.forms.is_empty());
    assert_eq!(app.forms.front().unwrap().title, "Remote authentication");
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    idle(&mut app);
    assert!(app.message.contains("completed"), "{}", app.message);
    assert!(!remote.path().join("folder").exists());
    assert_eq!(
        std::fs::read(local.path().join("returned").join("notes.txt")).unwrap(),
        b"cross-plugin"
    );
    assert_eq!(dates(&local.path().join("returned")), expected, "plugin to local");

    select(&mut app, 0, "folder");
    key(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    idle(&mut app);
    assert!(!local.path().join("folder").exists());
    assert!(remote.path().join("folder").exists());

    panel_path(&mut app, 0, 2, "/");
    select(&mut app, 1, "folder");
    key(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    idle(&mut app);
    assert!(app.message.contains("completed"), "{}", app.message);
    assert!(!remote.path().join("folder").exists());
    assert_eq!(
        std::fs::read(second_remote.path().join("folder").join("notes.txt")).unwrap(),
        b"cross-plugin"
    );
    assert_eq!(dates(&second_remote.path().join("folder")), expected, "plugin to plugin");
}

#[test]
fn cancelling_cross_plugin_transfer_aborts_staging_and_preserves_source() {
    let local = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    std::fs::write(local.path().join("file.txt"), b"cancel me").unwrap();
    let mut app = app::App::with_hosts(
        vec![
            local_host(local.path()),
            remote_host(remote.path(), false, true),
        ],
        String::new(),
    )
    .unwrap();
    idle(&mut app);
    panel_path(&mut app, 1, 1, "/");
    select(&mut app, 0, "file.txt");
    key(&mut app, KeyCode::F(6), KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    // Totals come before the first file is written.
    wait_for(&mut app, |app| {
        remote.path().join("begin.log").exists()
            && app.operation_status().is_some_and(|status| status.contains("0/1"))
    });
    let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    let screen: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(screen.contains("Move: 0/1 items"), "{screen}");
    assert!(!app.key(KeyEvent::new(KeyCode::F(10), KeyModifiers::NONE)));
    key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    idle(&mut app);
    assert!(
        app.message.to_lowercase().contains("cancel"),
        "{}",
        app.message
    );
    assert_eq!(
        std::fs::read(local.path().join("file.txt")).unwrap(),
        b"cancel me"
    );
    assert!(!remote.path().join("file.txt").exists());
}

#[test]
fn native_progress_and_cancellation_use_plugin_responses() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("file.txt"), b"untouched").unwrap();
    let mut command = remote_command(root.path());
    command.env("XCMD_CLI_REMOTE_NATIVE", "1");
    let host = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    let mut app = app::App::with_hosts(vec![host], String::new()).unwrap();
    idle(&mut app);
    select(&mut app, 0, "file.txt");
    key(&mut app, KeyCode::F(5), KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for(&mut app, |app| {
        app.operation_status()
            .is_some_and(|status| status.contains("1/100"))
    });
    let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    let screen: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(screen.contains("1/100 items"));
    key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    idle(&mut app);
    assert!(app.message.contains("Copy cancelled"), "{}", app.message);
    assert_eq!(
        std::fs::read(root.path().join("file.txt")).unwrap(),
        b"untouched"
    );
}

/// Copies or moves `names` of `dir` to `dst` between plugins, answering the questions
/// in order; what was sent.
fn copy_answering(
    (source, dir): (&Arc<PluginHost>, &str),
    (destination, dst): (&Arc<PluginHost>, &str),
    names: &[(&str, bool)],
    answers: &[(&str, bool)],
    moving: bool,
) -> Vec<Response> {
    let (tx, rx) = std::sync::mpsc::channel();
    for (i, (choice, all)) in answers.iter().enumerate() {
        tx.send((i as u64 + 1, choice.to_string(), *all)).unwrap();
    }
    // No more answers: the copy ends at the next question, as if stopped.
    drop(tx);
    let sent = std::cell::RefCell::new(Vec::new());
    let folders: Vec<String> = names.iter().filter(|(_, folder)| *folder).map(|(name, _)| name.to_string()).collect();
    let names: Vec<String> = names.iter().map(|(name, _)| name.to_string()).collect();
    xcmd_core::cross_transfer::copy(
        xcmd_core::cross_transfer::Copy {
            id: source.next_id(),
            source: source.clone(),
            destination: destination.clone(),
            dir,
            dst,
            names: &names,
            folders: &folders,
            rename_to: None,
            moving,
            answers: &rx,
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        },
        |response| sent.borrow_mut().push(response),
    );
    sent.into_inner()
}

#[test]
fn copies_between_plugins_merge_folders_and_ask_about_files() {
    let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let local = Arc::new(local_host(here.path()));
    let remote = Arc::new(remote_host(there.path(), false, false));
    // Both ways: the same outcome, whichever side is the plugin's.
    let sides = [
        ((&local, here.path(), here.path().to_str().unwrap()), (&remote, there.path(), "/")),
        ((&remote, there.path(), "/"), (&local, here.path(), here.path().to_str().unwrap())),
    ];
    for (from, to) in sides {
        let put = |root: &Path, name: &str, text: &str, time: i64| {
            let path = remote_path(root, name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            xcmd_core::transfer::set_local_mtime(&path, time).unwrap();
        };
        let (old, new) = (1_400_000_000, 1_600_000_000);
        let reset = || {
            for root in [from.1, to.1] {
                for entry in std::fs::read_dir(root).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) }.unwrap();
                }
            }
            put(from.1, "docs/a.txt", "new a", new);
            put(from.1, "docs/b.txt", "old b", old);
            put(from.1, "docs/sub/c.txt", "c", new);
            put(from.1, "top.txt", "top", new);
            put(to.1, "docs/a.txt", "there a", old);
            put(to.1, "docs/b.txt", "there b", new);
            put(to.1, "docs/mine.txt", "mine", old);
            xcmd_core::transfer::set_local_mtime(&to.1.join("docs"), old).unwrap();
        };
        let read = |name: &str| std::fs::read_to_string(remote_path(to.1, name)).unwrap_or_default();
        let run = |answers: &[(&str, bool)]| {
            let sent = copy_answering((from.0, from.2), (to.0, to.2), &[("docs", true), ("top.txt", false)], answers, false);
            let asked: Vec<String> = sent.iter().filter_map(|r| if let Response::Ask { name, .. } = r { Some(name.clone()) } else { None }).collect();
            let items: Vec<String> = sent.iter().filter_map(|r| if let Response::Item { name, .. } = r { Some(name.clone()) } else { None }).collect();
            // Bytes and items only go up, to the totals.
            let mut last = (0, 0);
            for response in &sent {
                if let Response::Progress { done, total, bytes, total_bytes, .. } = response {
                    assert!((*done, *bytes) >= last && *done <= total.unwrap() && *bytes <= total_bytes.unwrap(), "{response:?}");
                    last = (*done, *bytes);
                }
            }
            (sent, asked, items)
        };

        reset();
        let (sent, asked, items) = run(&[("overwrite", true)]);
        assert!(matches!(sent.last(), Some(Response::Done { .. })), "{:?}", sent.last());
        assert_eq!(asked.len(), 1, "once for the rest");
        assert_eq!(items, ["docs", "top.txt"]);
        assert_eq!([read("docs/a.txt"), read("docs/b.txt"), read("docs/sub/c.txt"), read("docs/mine.txt"), read("top.txt")], ["new a", "old b", "c", "mine", "top"]);
        let last = sent.iter().rev().find_map(|r| if let Response::Progress { done, total, bytes, total_bytes, .. } = r { Some((*done, *total, *bytes, *total_bytes)) } else { None });
        assert_eq!(last, Some((6, Some(6), 14, Some(14))), "two folders and four files");
        assert_eq!(mtime(&remote_path(to.1, "docs/a.txt")), Some(new), "the date comes along");

        reset();
        let (_, asked, items) = run(&[("overwrite_older", true)]);
        assert_eq!(asked.len(), 1);
        assert_eq!([read("docs/a.txt"), read("docs/b.txt")], ["new a", "there b"]);
        assert_eq!(items, ["top.txt"], "docs isn't complete");

        reset();
        let (_, asked, _) = run(&[("skip", false), ("skip", false)]);
        assert_eq!(asked.len(), 2);
        assert_eq!([read("docs/a.txt"), read("docs/b.txt"), read("docs/sub/c.txt")], ["there a", "there b", "c"]);

        // Stopped at the first question: what is there stays.
        reset();
        let (sent, asked, _) = run(&[]);
        assert_eq!(asked.len(), 1);
        assert_eq!(sent.last().unwrap().error_code(), Some(code::CANCELLED));
        assert_eq!([read("docs/a.txt"), read("docs/b.txt")], ["there a", "there b"]);

        // A file and a folder never replace each other; a folder left out
        // is left out with all it holds.
        reset();
        std::fs::remove_dir_all(to.1.join("docs")).unwrap();
        std::fs::write(to.1.join("docs"), "a file").unwrap();
        std::fs::create_dir(to.1.join("top.txt")).unwrap();
        let (sent, asked, items) = run(&[("skip", false), ("skip", false)]);
        assert!(matches!(sent.last(), Some(Response::Done { .. })), "{:?}", sent.last());
        assert_eq!(asked, ["docs", "top.txt"]);
        assert!(items.is_empty());
        assert_eq!(read("docs"), "a file");
        assert!(to.1.join("top.txt").is_dir());
    }
}

/// A big file's bar moves while it is written: read from a plugin, or
/// uploaded by it.
#[test]
fn copies_between_plugins_tell_how_far_a_file_is() {
    let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let local = Arc::new(local_host(here.path()));
    let remote = Arc::new(remote_host(there.path(), false, true));
    const SIZE: u64 = 3 << 20;
    std::fs::write(here.path().join("big.iso"), vec![7u8; SIZE as usize]).unwrap();
    let here_path = here.path().to_str().unwrap();
    let told = |sent: &[Response]| -> Vec<(u64, String)> {
        sent.iter().filter_map(|r| if let Response::Progress { bytes, current, .. } = r { Some((*bytes, current.clone().unwrap())) } else { None }).collect()
    };
    let up = told(&copy_answering((&local, here_path), (&remote, "/"), &[("big.iso", false)], &[], false));
    assert!(up.is_sorted_by_key(|(bytes, _)| *bytes), "{up:?}");
    assert!(up.iter().any(|(bytes, current)| *bytes == 0 && current.starts_with("Preparing big.iso: ") && current.ends_with(" of 3.0 MB")), "{up:?}");
    assert_eq!(up.last(), Some(&(SIZE, "big.iso".to_owned())));

    std::fs::remove_file(here.path().join("big.iso")).unwrap();
    let down = told(&copy_answering((&remote, "/"), (&local, here_path), &[("big.iso", false)], &[], false));
    assert!(down.is_sorted_by_key(|(bytes, _)| *bytes), "{down:?}");
    assert!(down.iter().any(|(bytes, _)| (1..SIZE).contains(bytes)), "{down:?}");
    assert_eq!(std::fs::metadata(here.path().join("big.iso")).unwrap().len(), SIZE);
}

#[test]
fn moves_several_items_between_plugins() {
    let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let local = Arc::new(local_host(here.path()));
    let remote = Arc::new(remote_host(there.path(), false, false));
    std::fs::create_dir_all(here.path().join("docs").join("sub")).unwrap();
    std::fs::write(here.path().join("docs").join("sub").join("a.txt"), "a").unwrap();
    std::fs::write(here.path().join("top.txt"), "top").unwrap();
    let here_path = here.path().to_str().unwrap();
    let items = [("docs", true), ("top.txt", false)];
    let sides = [((&local, here_path), (&remote, "/"), &here, &there), ((&remote, "/"), (&local, here_path), &there, &here)];
    for (from, to, source, destination) in sides {
        let sent = copy_answering(from, to, &items, &[], true);
        assert!(matches!(sent.last(), Some(Response::Done { .. })), "{:?}", sent.last());
        assert_eq!(std::fs::read(destination.path().join("docs").join("sub").join("a.txt")).unwrap(), b"a");
        assert_eq!(std::fs::read(destination.path().join("top.txt")).unwrap(), b"top");
        assert!(!source.path().join("docs").exists() && !source.path().join("top.txt").exists());
    }
}

/// Whatever is skipped, its original is never removed, and neither is
/// anything else in the item it is in.
#[test]
fn moves_leave_items_with_something_skipped_whole() {
    let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let local = Arc::new(local_host(here.path()));
    let remote = Arc::new(remote_host(there.path(), false, false));
    let here_path = here.path().to_str().unwrap();
    let sides = [((&local, here_path), (&remote, "/"), &here, &there), ((&remote, "/"), (&local, here_path), &there, &here)];
    let files = |root: &Path| {
        let mut found = Vec::new();
        let mut folders = vec![root.to_owned()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else if path.file_name().unwrap() != "begin.log" {
                    let name = path.strip_prefix(root).unwrap().components().map(|c| c.as_os_str().to_str().unwrap()).collect::<Vec<_>>().join("/");
                    found.push(format!("{name}={}", std::fs::read_to_string(&path).unwrap()));
                }
            }
        }
        found.sort();
        found
    };
    for (from, to, source, destination) in sides {
        for root in [source.path(), destination.path()] {
            for entry in std::fs::read_dir(root).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) }.unwrap();
            }
        }
        for (root, name, text) in [
            (source, "docs/sub/a.txt", "a"), (source, "docs/b.txt", "b"), (source, "more/c.txt", "c"), (source, "top.txt", "top"),
            (destination, "docs/sub/a.txt", "there"), (destination, "more/c.txt", "there"),
        ] {
            let path = remote_path(root.path(), name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        // docs/sub/a.txt is skipped, more/c.txt overwritten.
        let sent = copy_answering(from, to, &[("docs", true), ("more", true), ("top.txt", false)], &[("skip", false), ("overwrite", false)], true);
        assert!(matches!(sent.last(), Some(Response::Done { .. })), "{:?}", sent.last());
        let moved: Vec<&str> = sent.iter().filter_map(|r| if let Response::Item { name, .. } = r { Some(name.as_str()) } else { None }).collect();
        assert_eq!(moved, ["more", "top.txt"]);
        assert_eq!(files(source.path()), ["docs/b.txt=b", "docs/sub/a.txt=a"], "docs stays whole");
        assert_eq!(files(destination.path()), ["docs/b.txt=b", "docs/sub/a.txt=there", "more/c.txt=c", "top.txt=top"]);

        // Everything skipped, or stopped at the question: all stays.
        for answers in [&[("skip", true)][..], &[]] {
            let before = (files(source.path()), files(destination.path()));
            let sent = copy_answering(from, to, &[("docs", true)], answers, true);
            assert!(!sent.iter().any(|r| matches!(r, Response::Item { .. })));
            assert_eq!(files(source.path()), before.0);
            assert_eq!(files(destination.path()).iter().find(|f| f.contains("a.txt")).unwrap(), "docs/sub/a.txt=there");
        }
    }
}

#[test]
fn remote_moves_without_conditional_removal_fail_before_copying() {
    let remote = tempfile::tempdir().unwrap();
    let local = tempfile::tempdir().unwrap();
    std::fs::write(remote.path().join("file.txt"), b"preserve").unwrap();
    let mut host = remote_host(remote.path(), false, false);
    host.info
        .ops
        .retain(|op| op != xcmd_protocol::op::REMOVE_IF_REVISION);
    let source = Arc::new(host);
    let destination = Arc::new(local_host(local.path()));
    let result = std::cell::RefCell::new(None);
    xcmd_core::cross_transfer::copy(
        xcmd_core::cross_transfer::Copy {
            id: source.next_id(),
            source,
            destination,
            dir: "/",
            dst: local.path().to_str().unwrap(),
            names: &["file.txt".into()],
            folders: &[],
            rename_to: None,
            moving: true,
            answers: &std::sync::mpsc::channel().1,
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        },
        |response| *result.borrow_mut() = Some(response),
    );
    let Some(Response::Error { message, .. }) = result.into_inner() else {
        panic!("Unsupported move must fail before copying");
    };
    assert!(message.contains("safely remove"));
    assert_eq!(
        std::fs::read(remote.path().join("file.txt")).unwrap(),
        b"preserve"
    );
    assert!(!local.path().join("file.txt").exists());
}

#[cfg(unix)]
#[test]
fn properties_form_changes_permissions_and_asks_before_changing_inside_folders() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    std::fs::write(dir.join("a.txt"), b"a").unwrap();
    std::fs::set_permissions(dir.join("a.txt"), std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::create_dir(dir.join("f")).unwrap();
    std::fs::set_permissions(dir.join("f"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(dir.join("f").join("x.sh"), b"x").unwrap();
    std::fs::set_permissions(dir.join("f").join("x.sh"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
    let mut app = app::App::with_hosts(vec![local_host(dir)], String::new()).unwrap();
    idle(&mut app);

    // One file: its permissions in a field, applied at once.
    select(&mut app, 0, "a.txt");
    key(&mut app, KeyCode::Enter, KeyModifiers::ALT);
    wait_for(&mut app, |app| app.forms.front().is_some_and(|f| f.title == "Properties"));
    let form = app.forms.front().unwrap();
    assert!(form.message.contains("rw-r--r-- (644)"), "{}", form.message);
    let field = form.fields.iter().position(|f| f.key == "mode").unwrap();
    replace_field(&mut app, field, "600");
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    idle(&mut app);
    assert_eq!(mode(&dir.join("a.txt")), 0o600);

    // A folder and what is inside: asked once more first.
    select(&mut app, 0, "f");
    key(&mut app, KeyCode::Enter, KeyModifiers::ALT);
    wait_for(&mut app, |app| app.forms.front().is_some_and(|f| f.title == "Properties"));
    let form = app.forms.front().unwrap();
    let field = form.fields.iter().position(|f| f.key == "mode").unwrap();
    let inside = form.fields.iter().position(|f| f.key == "#inside").unwrap();
    replace_field(&mut app, field, "g+w");
    replace_field(&mut app, inside, "yes");
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait_for(&mut app, |app| app.forms.front().is_some_and(|f| f.title == "Change properties"));
    assert!(app.forms.front().unwrap().message.contains("can't be undone"));
    assert_eq!(mode(&dir.join("f").join("x.sh")), 0o700, "nothing changed before the answer");
    app.forms.front_mut().unwrap().focus = 0;
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    idle(&mut app);
    assert_eq!(mode(&dir.join("f").join("x.sh")), 0o720);
    assert_eq!(mode(&dir.join("f")), 0o775);
    assert!(app.message.contains("Properties completed"), "{}", app.message);
}
