#[allow(dead_code)]
#[path = "../src/app.rs"]
mod app;
#[allow(dead_code)]
#[path = "../src/ui.rs"]
mod ui;

use std::io::{BufRead, Write};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{backend::TestBackend, layout::Rect, Terminal};
use xcmd_core::host::PluginHost;
use xcmd_protocol::{Choice, Entry, FormField, Kind, Request, Response, Root};

fn wait_for(app: &mut app::App, ready: impl Fn(&app::App) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready(app) && Instant::now() < deadline {
        app.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(ready(app), "plugin request did not complete");
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn terminal_renders_and_navigates_local_folders_and_places() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("example-folder")).unwrap();
    std::fs::write(dir.path().join("notes.txt"), "hello").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-cli"));
    command.args(["--plugin", "local"]);
    let mut host = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    host.info.home = dir.path().to_str().unwrap().into();
    let mut app = app::App::with_hosts(vec![host], String::new()).unwrap();
    wait_for(&mut app, |app| {
        app.panels.iter().all(|panel| panel.request.is_none())
    });

    let mut terminal = Terminal::new(TestBackend::new(160, 24)).unwrap();
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    let screen = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(screen.contains("example-folder"), "{screen}");
    assert!(screen.contains("Name"), "{screen}");
    assert!(screen.contains("Ext"), "{screen}");
    assert!(screen.contains("Size"), "{screen}");
    assert!(screen.contains("Modified"), "{screen}");
    assert!(screen.contains("5 B"), "{screen}");
    assert!(screen.contains("txt"), "{screen}");
    let folder = app.panels[0].listing.position_of("example-folder").unwrap()
        + usize::from(app.panels[0].listing.parent.is_some());
    app.panels[0].cursor = folder;
    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(
        app.panels[0].listing.path,
        dir.path().join("example-folder").to_str().unwrap()
    );
    app.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(app.panels[0].listing.path, dir.path().to_str().unwrap());

    app.key(KeyEvent::new(KeyCode::F(9), KeyModifiers::NONE));
    wait_for(&mut app, |app| {
        app.places
            .as_ref()
            .is_some_and(|places| !places.entries().is_empty())
    });
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    let screen = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(screen.contains("Places"), "{screen}");
    app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.places.is_none());
    assert!(app.key(KeyEvent::new(KeyCode::F(10), KeyModifiers::NONE)));
}

#[test]
fn navigation_matches_desktop_paging_history_and_parent_selection() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..25 {
        std::fs::create_dir(dir.path().join(format!("folder-{i:02}"))).unwrap();
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-cli"));
    command.args(["--plugin", "local"]);
    let mut host = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    host.info.home = dir.path().to_str().unwrap().into();
    let mut app = app::App::with_hosts(vec![host], String::new()).unwrap();
    wait_for(&mut app, |app| {
        app.panels.iter().all(|p| p.request.is_none())
    });
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    app.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
    assert_eq!(app.panels[0].cursor, 6);
    app.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    let offset = app.panels[0].offset;
    assert!(offset > 0);
    app.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    assert_eq!(app.panels[0].offset, offset);
    app.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
    let selected = app.panels[0]
        .listing
        .get(app.panels[0].cursor - 1)
        .unwrap()
        .entry
        .name
        .clone();
    app.key(KeyEvent::new(
        KeyCode::PageDown,
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    assert!(app.panels[0].request.is_none());
    app.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::CONTROL));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(
        app.panels[0].listing.path,
        dir.path().join(&selected).to_str().unwrap()
    );
    app.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::CONTROL));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(
        app.panels[0].cursor,
        app.panels[0].listing.position_of(&selected).unwrap() + 1
    );
    app.key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(
        app.panels[0].cursor,
        app.panels[0].listing.position_of(&selected).unwrap() + 1
    );
    app.key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(
        app.panels[0].listing.path,
        dir.path().join(&selected).to_str().unwrap()
    );
    app.key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(app.panels[0].listing.path, dir.path().to_str().unwrap());
    assert_eq!(
        app.panels[0].cursor,
        app.panels[0].listing.position_of(&selected).unwrap() + 1
    );
    app.key(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL));
    app.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    wait_for(&mut app, |app| {
        app.panels.iter().all(|p| p.request.is_none())
    });
    assert_eq!(
        app.panels[0].listing.path,
        dir.path().join(&selected).to_str().unwrap()
    );
    assert_eq!(app.panels[1].listing.path, dir.path().to_str().unwrap());
    app.key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(app.panels[0].listing.path, dir.path().to_str().unwrap());
    assert_eq!(
        app.panels[0].cursor,
        app.panels[0].listing.position_of(&selected).unwrap() + 1
    );
}

#[test]
fn tabs_and_command_palette_work_from_keyboard() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("child")).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-cli"));
    command.args(["--plugin", "local"]);
    let mut host = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    host.info.home = dir.path().to_str().unwrap().into();
    let mut app = app::App::with_hosts(vec![host], String::new()).unwrap();
    wait_for(&mut app, |app| {
        app.panels.iter().all(|p| p.request.is_none())
    });

    let child = app.panels[0].listing.position_of("child").unwrap()
        + usize::from(app.panels[0].listing.parent.is_some());
    app.panels[0].cursor = child;
    app.key(KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(app.panels[0].tabs.len(), 2);
    assert_eq!(
        app.panels[0].listing.path,
        dir.path().join("child").to_str().unwrap()
    );
    app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(app.panels[0].listing.path, dir.path().to_str().unwrap());
    app.key(KeyEvent::new(
        KeyCode::Tab,
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(
        app.panels[0].listing.path,
        dir.path().join("child").to_str().unwrap()
    );
    app.key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::CONTROL));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(app.panels[0].active_tab, 0);
    app.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(app.panels[0].tabs.len(), 1);
    app.key(KeyEvent::new(
        KeyCode::Char('T'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(app.panels[0].tabs.len(), 2);
    assert_eq!(app.panels[0].listing.path, dir.path().to_str().unwrap());
    app.key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::CONTROL));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(app.panels[0].listing.path, dir.path().to_str().unwrap());
    app.key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::CONTROL));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(
        app.panels[0].listing.path,
        dir.path().join("child").to_str().unwrap()
    );

    app.key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
    app.key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::SHIFT));
    for c in "ew tab".chars() {
        app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    let matches = app.palette.as_ref().unwrap().matches();
    assert_eq!(app::PALETTE_COMMANDS[matches[0]].title, "New tab");
    let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    let screen = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(screen.contains("Command palette"), "{screen}");
    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.panels[0].tabs.len(), 3);
    app.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    app.key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
    assert!(app.palette.is_some());
    app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.palette.is_none());
    app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    app.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
    wait_for(&mut app, |app| app.panels[1].request.is_none());
    assert_eq!(app.panels[0].tabs.len(), 2);
    assert_eq!(app.panels[1].tabs.len(), 2);
}

#[test]
fn mouse_selects_and_opens_entries_and_reorders_tabs() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("child")).unwrap();
    std::fs::write(dir.path().join("notes.txt"), "hello").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-cli"));
    command.args(["--plugin", "local"]);
    let mut host = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    host.info.home = dir.path().to_str().unwrap().into();
    let mut app = app::App::with_hosts(vec![host], String::new()).unwrap();
    wait_for(&mut app, |app| {
        app.panels.iter().all(|panel| panel.request.is_none())
    });
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();

    let parent_rows = usize::from(app.panels[0].listing.parent.is_some());
    let file_row = app.panels[0].listing.position_of("notes.txt").unwrap() + parent_rows;
    ui::handle_mouse(
        &mut app,
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            3,
            3 + file_row as u16,
        ),
        Rect::new(0, 0, 80, 16),
    );
    assert_eq!(app.panels[0].cursor, file_row);

    let child_row = app.panels[0].listing.position_of("child").unwrap() + parent_rows;
    let child_y = 3 + child_row as u16;
    for _ in 0..2 {
        ui::handle_mouse(
            &mut app,
            mouse(MouseEventKind::Down(MouseButton::Left), 3, child_y),
            Rect::new(0, 0, 80, 16),
        );
    }
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(
        app.panels[0].listing.path,
        dir.path().join("child").to_str().unwrap()
    );

    app.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    let child_row = app.panels[0].listing.position_of("child").unwrap()
        + usize::from(app.panels[0].listing.parent.is_some());
    ui::handle_mouse(
        &mut app,
        mouse(
            MouseEventKind::Down(MouseButton::Middle),
            3,
            3 + child_row as u16,
        ),
        Rect::new(0, 0, 80, 16),
    );
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(app.panels[0].tabs.len(), 2);
    assert_eq!(
        app.panels[0].listing.path,
        dir.path().join("child").to_str().unwrap()
    );

    let tab_area = Rect::new(0, 0, 40, 1);
    let root_tab = ui::tab_start(&app, 0, 0, tab_area).unwrap();
    let child_tab = ui::tab_start(&app, 0, 1, tab_area).unwrap();
    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), root_tab, 0),
        Rect::new(0, 0, 80, 16),
    );
    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), root_tab, 0),
        Rect::new(0, 0, 80, 16),
    );
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(app.panels[0].listing.path, dir.path().to_str().unwrap());
    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), child_tab, 0),
        Rect::new(0, 0, 80, 16),
    );
    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), root_tab, 0),
        Rect::new(0, 0, 80, 16),
    );
    assert_eq!(app.panels[0].active_tab, 0);
    assert_eq!(
        app.panels[0].tabs[0].path,
        dir.path().join("child").to_str().unwrap()
    );
    let remaining_root = ui::tab_start(&app, 0, 1, tab_area).unwrap();
    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Middle), remaining_root, 0),
        Rect::new(0, 0, 80, 16),
    );
    assert_eq!(app.panels[0].tabs.len(), 1);
    assert_eq!(
        app.panels[0].listing.path,
        dir.path().join("child").to_str().unwrap()
    );
}

#[test]
fn mouse_wheel_scrolls_list_without_moving_selection() {
    let dir = tempfile::tempdir().unwrap();
    for index in 0..30 {
        std::fs::create_dir(dir.path().join(format!("folder-{index:02}"))).unwrap();
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-cli"));
    command.args(["--plugin", "local"]);
    let mut host = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    host.info.home = dir.path().to_str().unwrap().into();
    let mut app = app::App::with_hosts(vec![host], String::new()).unwrap();
    wait_for(&mut app, |app| {
        app.panels.iter().all(|panel| panel.request.is_none())
    });
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    let selected = app.panels[0].cursor;

    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::ScrollDown, 5, 4),
        Rect::new(0, 0, 80, 12),
    );
    assert_eq!(app.panels[0].cursor, selected);
    assert_eq!(app.panels[0].offset, 3);
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    assert_eq!(app.panels[0].offset, 3);

    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::ScrollUp, 5, 4),
        Rect::new(0, 0, 80, 12),
    );
    assert_eq!(app.panels[0].cursor, selected);
    assert_eq!(app.panels[0].offset, 0);
}

#[test]
fn mouse_wheel_and_arrows_scroll_overflowing_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-cli"));
    command.args(["--plugin", "local"]);
    let mut host = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    host.info.home = dir.path().to_str().unwrap().into();
    let mut app = app::App::with_hosts(vec![host], String::new()).unwrap();
    wait_for(&mut app, |app| {
        app.panels.iter().all(|panel| panel.request.is_none())
    });
    for _ in 0..6 {
        app.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        wait_for(&mut app, |app| app.panels[0].request.is_none());
    }
    app.mouse_tabs_scroll(0, -7);
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    let cells = &terminal.backend().buffer().content;
    assert_eq!(cells[0].symbol(), "<");
    assert_eq!(cells[39].symbol(), ">");

    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::ScrollDown, 10, 0),
        Rect::new(0, 0, 80, 12),
    );
    assert_eq!(app.panels[0].tab_offset, 1);
    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::ScrollUp, 10, 0),
        Rect::new(0, 0, 80, 12),
    );
    assert_eq!(app.panels[0].tab_offset, 0);

    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), 39, 0),
        Rect::new(0, 0, 80, 12),
    );
    assert_eq!(app.panels[0].tab_offset, 1);
    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), 0, 0),
        Rect::new(0, 0, 80, 12),
    );
    assert_eq!(app.panels[0].tab_offset, 0);

    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), 10, 0),
        Rect::new(0, 0, 80, 12),
    );
    assert_eq!(app.tab_drag_preview(), Some((0, 0, 10, 0)));
    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), 39, 0),
        Rect::new(0, 0, 80, 12),
    );
    assert_eq!(app.panels[0].tab_offset, 1);
    assert_eq!(app.tab_drag_preview(), Some((0, 0, 39, 0)));
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    let screen = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(screen.contains("[ "), "{screen}");
    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), 10, 0),
        Rect::new(0, 0, 80, 12),
    );
    assert!(app.tab_drag_preview().is_none());

    for (index, tab) in app.panels[0].tabs.iter_mut().enumerate() {
        tab.path = format!("tab-{index}");
    }
    app.panels[0].tab_offset = 0;
    app.panels[0].active_tab = 0;
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    let before = terminal.backend().buffer().clone();
    app.begin_tab_drag(0, 0, 3, 0);
    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), 16, 5),
        Rect::new(0, 0, 80, 12),
    );
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(&buffer.content[80..], &before.content[80..]);
    // The pointer is outside the tab row, but its preview stays in that row.
    assert_eq!(buffer.content[12].symbol(), "[");
    assert_eq!(buffer.content[22].symbol(), " ");
    assert_eq!(buffer.content[22].bg, ratatui::style::Color::DarkGray);
    let first_tab = buffer.content[1..8]
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert_eq!(first_tab, " tab-1 ");
    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), 19, 0),
        Rect::new(0, 0, 80, 12),
    );
    assert_eq!(app.panels[0].active_tab, 2);
    assert_eq!(app.panels[0].tabs[2].path, "tab-0");
    assert_eq!(app.panels[0].tab_offset, 0);

    app.begin_tab_drag(0, 0, 3, 0);
    ui::handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), 38, 0),
        Rect::new(0, 0, 80, 12),
    );
    assert_eq!(app.panels[0].active_tab, 4);
    assert_eq!(app.panels[0].tab_offset, 1);
}

#[test]
fn tab_operations_only_scroll_as_needed_to_reveal_active_tab() {
    let dir = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xcmd-cli"));
    command.args(["--plugin", "local"]);
    let mut host = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    host.info.home = dir.path().to_str().unwrap().into();
    let mut app = app::App::with_hosts(vec![host], String::new()).unwrap();
    wait_for(&mut app, |app| {
        app.panels.iter().all(|panel| panel.request.is_none())
    });
    let label_width = ratatui::text::Line::raw(dir.path().file_name().unwrap().to_str().unwrap())
        .width() as u16
        + 2;
    let panel_width = 3 * label_width + 4;
    let mut terminal = Terminal::new(TestBackend::new(panel_width * 2, 12)).unwrap();
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    let cases = [
        (KeyCode::Char('t'), KeyModifiers::CONTROL, 1, 0),
        (KeyCode::Char('t'), KeyModifiers::CONTROL, 2, 0),
        (KeyCode::Char('t'), KeyModifiers::CONTROL, 3, 1),
        (KeyCode::Char('1'), KeyModifiers::CONTROL, 0, 0),
        (KeyCode::Char('3'), KeyModifiers::CONTROL, 2, 0),
        (KeyCode::Char('w'), KeyModifiers::CONTROL, 2, 0),
        (
            KeyCode::Char('T'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            3,
            1,
        ),
        (
            KeyCode::PageUp,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            2,
            1,
        ),
        (KeyCode::Char('2'), KeyModifiers::CONTROL, 1, 1),
        (KeyCode::Char('t'), KeyModifiers::CONTROL, 2, 1),
        (KeyCode::Char('9'), KeyModifiers::CONTROL, 4, 2),
    ];
    for (code, modifiers, active, offset) in cases {
        app.key(KeyEvent::new(code, modifiers));
        wait_for(&mut app, |app| app.panels[0].request.is_none());
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        assert_eq!(app.panels[0].active_tab, active, "{code:?} {modifiers:?}");
        assert_eq!(app.panels[0].tab_offset, offset, "{code:?} {modifiers:?}");
    }
    app.mouse_tabs_scroll(0, -2);
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    assert_eq!(app.panels[0].tab_offset, 0);
}

#[test]
fn plugin_fixture() {
    if std::env::var_os("XCMD_CLI_TEST_PLUGIN").is_none() {
        return;
    }
    let mut info = xcmd_plugin_local::info();
    info.name = "SFTP".into();
    info.home = String::new();
    info.sep = "/".into();
    info.local = false;
    info.root_name = Some("SFTP".into());
    info.ops = vec![xcmd_protocol::op::ROOTS.into()];
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout).unwrap();
    stdout.flush().unwrap();
    for line in std::io::stdin().lock().lines() {
        let request = Request::from_line(&line.unwrap()).unwrap();
        let id = request.id();
        let responses = match request {
            Request::Hello { .. } => vec![Response::Hello {
                id,
                info: Box::new(info.clone()),
            }],
            Request::Roots { .. } => vec![
                Response::Roots {
                    id,
                    group: "SFTP".into(),
                    path: Some(String::new()),
                    items: vec![
                        Root::new("/alpha", "Alpha", "network"),
                        Root::new("/azure", "Azure", "network"),
                        Root::new("/beta", "Beta", "network"),
                    ],
                    actions: Vec::new(),
                },
                Response::Done {
                    id,
                    path: None,
                    parent: None,
                    name: None,
                },
            ],
            Request::List { path, .. } if path.is_empty() => vec![
                Response::Location {
                    id,
                    path: String::new(),
                    parent: None,
                    layout: None,
                },
                Response::Items {
                    id,
                    items: vec![Entry {
                        name: "server".into(),
                        kind: Kind::Dir,
                        hidden: false,
                        link: false,
                        values: vec![],
                    }],
                },
                Response::Done {
                    id,
                    path: Some(String::new()),
                    parent: None,
                    name: None,
                },
            ],
            Request::List { .. } => vec![Response::Form {
                id,
                q: 1,
                title: "Connect".into(),
                message: "Sign in\nSSH host key: SHA256:fixture".into(),
                sections: Vec::new(),
                fields: vec![
                    FormField {
                        key: "username".into(),
                        label: "Username".into(),
                        value: String::new(),
                        secret: false,
                        required: true,
                        ..Default::default()
                    },
                    FormField {
                        key: "password".into(),
                        label: "Password".into(),
                        value: String::new(),
                        secret: true,
                        required: true,
                        ..Default::default()
                    },
                ],
                choices: vec![Choice::new("connect", "Connect")],
            }],
            Request::FormAnswer {
                target,
                choice,
                values,
                ..
            } => {
                if choice != "connect"
                    || values.get("username").map(String::as_str) != Some("alice")
                    || values.get("password").map(String::as_str) != Some("secret")
                {
                    vec![Response::error(target, "invalid", "Incorrect form answer")]
                } else {
                    vec![
                        Response::Location {
                            id: target,
                            path: "/server".into(),
                            parent: Some(String::new()),
                            layout: None,
                        },
                        Response::Done {
                            id: target,
                            path: Some("/server".into()),
                            parent: Some(String::new()),
                            name: None,
                        },
                    ]
                }
            }
            Request::Cancel { .. } => vec![],
            _ => vec![Response::error(
                id,
                "unsupported",
                "Unsupported fixture request",
            )],
        };
        for response in responses {
            writeln!(stdout, "{}", response.to_line()).unwrap();
        }
        stdout.flush().unwrap();
    }
}

#[test]
fn places_menu_matches_desktop_keyboard_navigation() {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "plugin_fixture", "--nocapture"]);
    command.env("XCMD_CLI_TEST_PLUGIN", "1");
    let host = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    let mut app = app::App::with_hosts(vec![host], String::new()).unwrap();
    wait_for(&mut app, |app| {
        app.panels.iter().all(|p| p.request.is_none())
    });
    assert!(!app.key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)));
    app.key(KeyEvent::new(KeyCode::F(9), KeyModifiers::NONE));
    wait_for(&mut app, |app| {
        app.places.as_ref().is_some_and(|p| p.entries().len() == 4)
    });
    app.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.places.as_ref().unwrap().cursor, 3);
    app.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
    assert_eq!(app.places.as_ref().unwrap().cursor, 0);
    app.key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT));
    assert_eq!(app.places.as_ref().unwrap().cursor, 1);
    app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    assert_eq!(app.places.as_ref().unwrap().cursor, 2);
    app.key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
    assert!(app.places.is_none());
    wait_for(&mut app, |app| !app.forms.is_empty());
}

#[test]
fn plugin_forms_hide_secrets_and_complete_browsing() {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "plugin_fixture", "--nocapture"]);
    command.env("XCMD_CLI_TEST_PLUGIN", "1");
    let host = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    let mut app = app::App::with_hosts(vec![host], String::new()).unwrap();
    wait_for(&mut app, |app| {
        app.panels.iter().all(|panel| panel.request.is_none())
    });
    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    wait_for(&mut app, |app| !app.forms.is_empty());
    for c in "alice".chars() {
        app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    for c in "secret".chars() {
        app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    let screen = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(!screen.contains("secret"));
    assert!(screen.contains("••••••"));
    assert!(screen.contains("SSH host key: SHA256:fixture"));
    app.forms.front_mut().unwrap().message = (0..15)
        .map(|i| format!("Line {i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut small_terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
    small_terminal
        .draw(|frame| ui::draw(frame, &mut app))
        .unwrap();
    for _ in 0..5 {
        app.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
    }
    small_terminal
        .draw(|frame| ui::draw(frame, &mut app))
        .unwrap();
    let screen = small_terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(screen.contains("Line 00"), "{screen}");
    app.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
    small_terminal
        .draw(|frame| ui::draw(frame, &mut app))
        .unwrap();
    let screen = small_terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(screen.contains("Line 05"), "{screen}");
    app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    wait_for(&mut app, |app| app.panels[0].request.is_none());
    assert_eq!(app.panels[0].listing.path, "/server");
    assert_eq!(app.panels[0].listing.parent.as_deref(), Some(""));
}
