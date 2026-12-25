use super::*;
use super::keys::*;
use super::ops::transfer_check;
use crate::theme::ThemeId;

#[test]
fn archives_are_searchable_by_their_plugins_rules_ignoring_case() {
    assert!(is_searchable_archive("archive.ZIP"));
    assert!(is_searchable_archive("backup.Tar"));
    assert!(!is_searchable_archive(".zip"));
    assert!(!is_searchable_archive("notes.txt"));
}

#[test]
fn plugin_shells_follow_opaque_location_keys_and_keep_separate_sessions() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("shell-fixture")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.settings.show_terminal = true;
    app.settings.interactive_terminal = true;
    fn wait(app: &mut XcmdApp, ctx: &egui::Context, key: &str, path: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.process_events();
            app.update_terminal(ctx);
            let selected = (S3, key.to_owned());
            if app.plugin_terminal_key().as_ref() == Some(&selected)
                && app.plugin_terminals.get(&selected).is_some_and(|t| t.cwd.as_deref() == Some(path) && t.pending.is_none())
            { break; }
            assert!(Instant::now() < deadline, "Plugin terminal did not reach {path}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    app.navigate_plugin(0, 0, S3, "/first/start".into(), None, None);
    wait(&mut app, &ctx, "opaque:first", "/first/start");
    let key = |key| egui::Event::Key {
        key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE,
    };
    app.active_terminal().unwrap().input(&[key(Key::Enter), key(Key::ArrowDown), key(Key::F10)]).unwrap();
    app.navigate(0, "/first/after-program".into(), None);
    wait(&mut app, &ctx, "opaque:first", "/first/after-program");
    app.active_terminal().unwrap().input(&[egui::Event::Text("unfinished".into())]).unwrap();
    app.navigate(0, "/first/next".into(), None);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.panel(0).list_req.is_some() && Instant::now() < deadline {
        app.process_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    app.update_terminal(&ctx);
    assert_eq!(app.plugin_terminals[&(S3, "opaque:first".into())].pending.as_deref(), Some("/first/next"));
    app.active_terminal().unwrap().input(&[egui::Event::Key {
        key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE,
    }]).unwrap();
    wait(&mut app, &ctx, "opaque:first", "/first/next");
    assert_eq!(app.plugin_terminals.len(), 1);
    app.navigate(0, "/second/start".into(), None);
    wait(&mut app, &ctx, "opaque:second", "/second/start");
    assert_eq!(app.plugin_terminals.len(), 2);
    assert_eq!(app.plugin_terminals[&(S3, "opaque:first".into())].cwd.as_deref(), Some("/first/next"));
    app.navigate(0, "/first/next".into(), None);
    wait(&mut app, &ctx, "opaque:first", "/first/next");
    app.run(&ctx, CommandId::RestartTerminal);
    assert!(!app.plugin_terminals.contains_key(&(S3, "opaque:first".into())));
    assert!(app.plugin_terminals.contains_key(&(S3, "opaque:second".into())));
    wait(&mut app, &ctx, "opaque:first", "/first/next");
    app.terminal_focus = true;
    app.navigate(0, "/".into(), None);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.panel(0).list_req.is_some() && Instant::now() < deadline {
        app.process_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    app.update_terminal(&ctx);
    assert!(!app.terminal_enabled() && !app.terminal_focus);
    assert_eq!(app.plugin_terminals.len(), 2);
    let output = ctx.run_ui(egui::RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))), ..Default::default()
    }, |ui| { app.show_terminal(ui, Some(1), 1, &Theme::dark(), None); });
    let unavailable = output.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == "Terminal unavailable for this location"));
    output.drop_without_applying_deltas();
    assert!(unavailable);
    app.navigate(0, "/crash".into(), None);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.hosts[S3].is_some() && Instant::now() < deadline {
        app.process_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.hosts[S3].is_none());
    assert!(app.plugin_terminals.is_empty(), "Shells must not outlive their plugin instance");
}

#[test]
fn buffered_remote_commands_start_on_demand_and_sync_before_each_command() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("shell-fixture")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let key = (S3, "opaque:first".to_owned());
    let wait = |app: &mut XcmdApp, ready: &dyn Fn(&XcmdApp) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            app.process_events();
            app.update_terminal(&ctx);
            if ready(app) { return; }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("Timed out waiting for remote buffered command");
    };
    app.navigate_plugin(0, 0, S3, "/first/start".into(), None, None);
    wait(&mut app, &|app| app.plugin_terminal_key().as_ref() == Some(&key));
    assert!(app.plugin_terminals.is_empty());
    app.terminal_command = "echo first".into();
    app.submit_terminal_command(&ctx);
    wait(&mut app, &|app| app.plugin_terminals.get(&key)
        .is_some_and(|t| !t.buffered_command_active() && t.cwd.as_deref() == Some("/first/start")));
    app.navigate(0, "/first/next".into(), None);
    wait(&mut app, &|app| app.panel(0).listing.path == "/first/next" && app.plugin_terminal_key().as_ref() == Some(&key));
    assert_eq!(app.plugin_terminals[&key].cwd.as_deref(), Some("/first/start"), "navigation alone must not change the shell directory");
    app.terminal_command = "echo second".into();
    app.submit_terminal_command(&ctx);
    wait(&mut app, &|app| app.plugin_terminals.get(&key)
        .is_some_and(|t| !t.buffered_command_active() && t.cwd.as_deref() == Some("/first/next")));
}

#[test]
fn cancelling_a_backpressured_shell_does_not_block_other_requests() {
    let host = Arc::new(fixture_host("shell-fixture"));
    let terminal = crate::terminal::LocalTerminal::spawn_plugin(host.clone(), "/flood", egui::Context::default()).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let (finished, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let request = Request::Read { id: host.next_id(), path: "/file".into(), offset: 0, length: 6, revision: None };
        let mut replies = host.request(&request).unwrap();
        drop(terminal);
        assert!(matches!(replies.recv_timeout(Duration::from_secs(3)).unwrap(), Response::Data { .. }));
        assert!(matches!(replies.recv_timeout(Duration::from_secs(3)).unwrap(), Response::Done { .. }));
        finished.send(()).unwrap();
    });
    result.recv_timeout(Duration::from_secs(5)).expect("A full shell stream must not block cancellation or unrelated requests");
}

#[test]
fn terminal_shortcut_and_remote_location() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("remote")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let toggle = || egui::Event::Key {
        key: Key::O, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::CTRL,
    };
    ctx.run_ui(egui::RawInput { events: vec![toggle()], ..Default::default() }, |_| app.handle_keys(&ctx))
        .drop_without_applying_deltas();
    assert!(app.terminal_expanded);
    assert!(app.terminal_focus);
    app.panel_mut(app.active).plugin = S3;
    app.update_terminal(&ctx);
    assert!(!app.terminal_focus);
    assert!(app.terminal.is_none());
    ctx.run_ui(egui::RawInput { events: vec![toggle()], ..Default::default() }, |_| app.handle_keys(&ctx))
        .drop_without_applying_deltas();
    assert!(!app.terminal_expanded);
}

#[test]
fn plugin_empty_root_keeps_its_identity_and_allows_connection_management() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("root-fixture")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.select_plugin_place(0, S3, String::new(), false);
    finish_requests(&mut app);
    let panel = app.panel(0);
    assert_eq!(panel.listing.path, "");
    assert_eq!(panel.tab_label(), "SFTP");
    assert_eq!(panel.display_path(), "SFTP");
    assert_eq!(app.location_icon(S3, ""), crate::drives::PlaceIcon::Top(crate::tabs::RootIcon::Terminal));
    assert_eq!(panel.child_path("server"), "/server");

    app.start_new_folder(&ctx);
    assert!(app.prompts.iter().any(|p| matches!(p.what, PromptFor::NewFolder { .. })));
    app.start_rename(&ctx);
    assert!(app.prompts.iter().any(|p| matches!(p.what, PromptFor::Rename { .. })));
    app.start_delete(&ctx, true);
    assert_eq!(app.ops.len(), 1);
    app.open_at_cursor(0);
    finish_requests(&mut app);
    assert_eq!(app.panel(0).listing.path, "/server");
    app.go_up(0);
    finish_requests(&mut app);
    assert_eq!(app.panel(0).listing.path, "");
    assert_eq!(app.panel(0).tab_label(), "SFTP");
}

#[test]
fn clicking_active_panel_takes_keyboard_back_from_terminal() {
    for side in 0..2 {
        let ctx = egui::Context::default();
        let hosts = [Some(fixture_host("local")), None, None];
        let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
        finish_requests(&mut app);
        app.active = side;
        app.terminal_start_error = Some("Shell disabled for focus routing test".into());
        app.terminal_focus = true;
        let mut frame = eframe::Frame::_new_kittest();
        let mut time = 0.0;
        let mut draw = |app: &mut XcmdApp, events| {
            time += 0.1;
            ctx.run_ui(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
                time: Some(time), events, ..Default::default()
            }, |ui| eframe::App::ui(app, ui, &mut frame)).drop_without_applying_deltas();
        };
        let key = |key| vec![
            egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE },
            egui::Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers: Modifiers::NONE },
        ];
        draw(&mut app, vec![]);
        assert!(app.terminal_enabled());
        let rect = app.panel(side).last_rect;
        for (area, pos) in [
            ("empty list space", pos2(rect.center().x, rect.bottom() - 45.0)),
            ("header", pos2(rect.right() - 45.0, rect.top() + 19.0)),
            ("footer", pos2(rect.center().x, rect.bottom() - 13.0)),
        ] {
            app.terminal_focus = true;
            app.panel_mut(side).cursor = 0;
            draw(&mut app, key(Key::ArrowDown));
            assert!(app.terminal_focus);
            assert_eq!(app.panel(side).cursor, 0, "terminal-focused keys must not move the list");
            draw(&mut app, vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos, button: egui::PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE,
                },
            ]);
            assert!(!app.terminal_focus, "clicking {area} in active panel {side} must take keyboard focus");
            assert_eq!(app.active, side);
            draw(&mut app, vec![egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE,
            }]);
            draw(&mut app, key(Key::ArrowDown));
            assert_eq!(app.panel(side).cursor, 1, "Down must move the list after clicking {area}");
            draw(&mut app, key(Key::ArrowUp));
            assert_eq!(app.panel(side).cursor, 0, "Up must move the list after clicking {area}");
        }
    }
}

#[test]
fn bulk_tab_close_actions_preserve_the_clicked_tab() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);

    app.new_tab_at(0, "/one".into(), None, true, true);
    app.new_tab_at(0, "/two".into(), None, true, true);
    app.new_tab_at(0, "/three".into(), None, true, true);
    assert_eq!(app.sides[0].tabs.len(), 4);

    let keep = app.sides[0].tabs[1].uid;
    app.close_tabs_to_the_right(0, 1);
    assert_eq!(app.sides[0].tabs.len(), 2);
    assert_eq!(app.sides[0].current, 1);
    assert_eq!(app.sides[0].tabs[1].uid, keep);

    app.close_other_tabs(0, 1);
    assert_eq!(app.sides[0].tabs.len(), 1);
    assert_eq!(app.sides[0].current, 0);
    assert_eq!(app.sides[0].tabs[0].uid, keep);
}

#[test]
fn file_and_list_context_menus_target_the_clicked_panel_and_items() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    app.active = 0;
    let mut frame = eframe::Frame::_new_kittest();
    let mut time = 0.0;
    let mut run = |app: &mut XcmdApp, events: Vec<egui::Event>| {
        time += 0.1;
        let output = ctx.run_ui(egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
            time: Some(time), events, ..Default::default()
        }, |ui| eframe::App::ui(app, ui, &mut frame));
        let labels: Vec<String> = output.shapes.iter().filter_map(|s| match &s.shape {
            egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
            _ => None,
        }).collect();
        output.drop_without_applying_deltas();
        labels
    };
    let key = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
    let click = |pos, pressed| egui::Event::PointerButton {
        pos, button: egui::PointerButton::Secondary, pressed, modifiers: Modifiers::NONE,
    };
    run(&mut app, vec![]);
    let uid = app.panel(1).uid;
    let row = |name| ctx.read_response(egui::Id::unique(("xcmd-row", 1usize, uid, name))).unwrap().rect.center();
    let folder = row("local-item");
    let file = row("notes.txt");
    app.panel_mut(1).selected.extend(["local-item".to_owned(), "notes.txt".to_owned()]);

    run(&mut app, vec![egui::Event::PointerMoved(folder)]);
    run(&mut app, vec![click(folder, true)]);
    run(&mut app, vec![click(folder, false)]);
    let labels = run(&mut app, vec![]);
    assert_eq!(app.active, 1);
    assert_eq!(app.panel(1).cursor_name().as_deref(), Some("local-item"));
    assert_eq!(app.panel(1).targets().len(), 2);
    assert!(labels.iter().any(|s| s == "Open in new tab"));
    assert!(!labels.iter().any(|s| s == "New folder…"));
    for _ in 0..3 {
        run(&mut app, vec![key(Key::ArrowDown)]);
    }
    run(&mut app, vec![key(Key::Enter)]);
    assert_eq!(app.ops.len(), 1);
    assert_eq!(app.ops[0].uid, uid);
    assert_eq!(app.ops[0].names, vec!["local-item", "notes.txt"]);
    app.ops.clear();
    run(&mut app, vec![]);

    app.panel_mut(1).selected.remove("notes.txt");
    run(&mut app, vec![egui::Event::PointerMoved(file)]);
    run(&mut app, vec![click(file, true)]);
    run(&mut app, vec![click(file, false)]);
    let labels = run(&mut app, vec![]);
    assert_eq!(app.panel(1).targets(), vec![("notes.txt".to_owned(), false)]);
    assert!(labels.iter().any(|s| s == "View"));
    assert!(!labels.iter().any(|s| s == "Open in new tab"));
    run(&mut app, vec![key(Key::Escape)]);
    run(&mut app, vec![]);

    app.active = 0;
    let rect = app.panel(1).last_rect;
    let empty = pos2(rect.center().x, rect.bottom() - 45.0);
    run(&mut app, vec![egui::Event::PointerMoved(empty)]);
    run(&mut app, vec![click(empty, true)]);
    run(&mut app, vec![click(empty, false)]);
    let labels = run(&mut app, vec![]);
    assert_eq!(app.active, 1);
    assert!(labels.iter().any(|s| s == "New folder…"));
    assert!(!labels.iter().any(|s| s == "Properties…"));
    run(&mut app, vec![key(Key::ArrowDown)]);
    run(&mut app, vec![key(Key::Enter)]);
    assert!(app.prompts.iter().any(|p| matches!(p.what, PromptFor::NewFolder { uid: id, .. } if id == uid)));
}

#[test]
fn arrows_in_a_separators_menu_pick_a_folder_not_a_file_in_the_list() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    app.active = 0;
    app.navigate(0, "/top/sub".into(), None);
    finish_requests(&mut app);
    assert_eq!(app.panel(0).listing.path, "/top/sub");
    let mut frame = eframe::Frame::_new_kittest();
    let clock = std::cell::Cell::new(0.0);
    let mut run = |app: &mut XcmdApp, events: Vec<egui::Event>| {
        clock.set(clock.get() + 0.05);
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
            time: Some(clock.get()),
            events,
            ..Default::default()
        };
        ctx.run_ui(input, |ui| eframe::App::ui(app, ui, &mut frame)).drop_without_applying_deltas();
    };
    run(&mut app, vec![]);
    // The `/` between `top` and `sub`.
    let width = |s: &str| ctx.fonts_mut(|f| f.layout_no_wrap(s.into(), egui::FontId::proportional(15.0), egui::Color32::WHITE).size().x);
    let rect = app.panel(0).last_rect;
    let pos = pos2(rect.left() + 34.0 + width("/top") + width("/") / 2.0, rect.top() + 19.0);
    let button = |pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
    run(&mut app, vec![egui::Event::PointerMoved(pos)]);
    run(&mut app, vec![button(true)]);
    run(&mut app, vec![button(false)]);
    finish_requests(&mut app);
    run(&mut app, vec![]);
    let names = app.panel(0).folder_menu.as_ref().and_then(|m| m.names.clone()).expect("the menu's folders");
    assert!(!names.is_empty());
    assert!(app.panel(0).path_menu_open);
    let cursor = app.panel(0).cursor;
    let key = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
    run(&mut app, vec![key(egui::Key::ArrowDown)]);
    assert_eq!(app.panel(0).cursor, cursor, "the list's cursor stays");
    assert_eq!(app.panel(0).folder_menu.as_ref().and_then(|m| m.picked), Some(0));
    // The keyboard's focus is on the folder picked (its one highlight):
    // the menu's first row.
    let menu = ctx.memory(|m| m.area_rect(egui::Id::unique(("xcmd-crumb-sep", app.panel(0).uid, 1usize)).with("popup"))).expect("the menu");
    let focused = ctx.memory(|m| m.focused()).and_then(|id| ctx.read_response(id)).expect("a focus").rect;
    assert!(menu.contains_rect(focused), "{focused:?} in {menu:?}");
    assert!(focused.top() - menu.top() < 12.0, "the first row: {focused:?} in {menu:?}");
    run(&mut app, vec![key(egui::Key::Enter)]);
    finish_requests(&mut app);
    run(&mut app, vec![]);
    assert_eq!(app.panel(0).listing.path, format!("/top/{}", names[0]));
    assert!(!app.panel(0).path_menu_open, "closed");
    // Back to the list: arrows move its cursor again.
    run(&mut app, vec![key(egui::Key::ArrowDown)]);
    assert_ne!(app.panel(0).cursor, 0);
}

#[test]
fn arrows_with_a_columns_menu_open_dont_move_the_lists_cursor() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    app.active = 0;
    let mut frame = eframe::Frame::_new_kittest();
    let clock = std::cell::Cell::new(0.0);
    let mut run = |app: &mut XcmdApp, events: Vec<egui::Event>| {
        clock.set(clock.get() + 0.05);
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
            time: Some(clock.get()),
            events,
            ..Default::default()
        };
        ctx.run_ui(input, |ui| eframe::App::ui(app, ui, &mut frame)).drop_without_applying_deltas();
    };
    run(&mut app, vec![]);
    let rect = app.panel(0).last_rect;
    // A right-click on the column headers.
    let pos = pos2(rect.left() + 300.0, rect.top() + 38.0 + 12.0);
    let button = |pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Secondary, pressed, modifiers: Modifiers::NONE };
    run(&mut app, vec![egui::Event::PointerMoved(pos)]);
    run(&mut app, vec![button(true)]);
    run(&mut app, vec![button(false)]);
    run(&mut app, vec![]);
    assert!(egui::Popup::is_any_open(&ctx), "the columns' menu");
    let cursor = app.panel(0).cursor;
    let key = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
    // ↓ goes into the menu, to its first item; ↓ again to the next one.
    let focused = || ctx.memory(|m| m.focused()).and_then(|id| ctx.read_response(id)).expect("an item with the focus");
    run(&mut app, vec![key(egui::Key::ArrowDown)]);
    let first = focused();
    assert_eq!(first.layer_id.order, egui::Order::Foreground, "in the menu");
    run(&mut app, vec![key(egui::Key::ArrowDown)]);
    run(&mut app, vec![]);
    let second = focused();
    assert_eq!(second.layer_id, first.layer_id);
    assert!(second.rect.top() > first.rect.top(), "{:?} below {:?}", second.rect, first.rect);
    assert_eq!(app.panel(0).cursor, cursor);
    // It shows picked: the selection's color behind it.
    let selection = ctx.global_style().visuals.selection.bg_fill;
    clock.set(clock.get() + 0.05);
    let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))), time: Some(clock.get()), ..Default::default() };
    let mut output = ctx.run_ui(input, |ui| eframe::App::ui(&mut app, ui, &mut frame));
    output.textures_delta.clear();
    let shown = output.shapes.iter().any(|c| match &c.shape {
        egui::Shape::Rect(r) => r.fill == selection && r.rect.contains_rect(second.rect.shrink(1.0)),
        _ => false,
    });
    assert!(shown, "the item with the focus highlighted");
}

#[test]
fn clicking_beyond_an_inactive_panels_crumbs_edits_its_path_in_place() {
    for side in 0..2 {
        let ctx = egui::Context::default();
        let hosts = [Some(fixture_host("local")), Some(fixture_host("remote")), None];
        let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
        finish_requests(&mut app);
        app.active = 1 - side;
        app.panel_mut(0).listing.path = "/left-address-test".into();
        app.panel_mut(1).listing.path = "/right-address-test".into();
        let mut frame = eframe::Frame::_new_kittest();
        let input = |time, events| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
            time: Some(time),
            events,
            ..Default::default()
        };
        ctx.run_ui(input(0.0, vec![]), |ui| eframe::App::ui(&mut app, ui, &mut frame))
            .drop_without_applying_deltas();
        let rect = app.panel(side).last_rect;
        let pos = pos2(rect.left() + 250.0, rect.top() + 19.0);
        let button = |pressed| egui::Event::PointerButton {
            pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE,
        };
        for (step, events) in [
            vec![egui::Event::PointerMoved(pos)],
            vec![button(true)],
            vec![button(false)],
            vec![],
            vec![],
        ].into_iter().enumerate() {
            ctx.run_ui(input(1.0 + step as f64 * 0.05, events), |ui| eframe::App::ui(&mut app, ui, &mut frame))
                .drop_without_applying_deltas();
        }
        let path = if side == 0 { "/left-address-test" } else { "/right-address-test" };
        assert_eq!(app.active, side);
        assert!(!app.palette.is_open());
        assert_eq!(app.panel(side).path_edit.as_ref().map(|e| e.text.as_str()), Some(path));
        assert!(app.panel(1 - side).path_edit.is_none());
        // Typing goes to the field (all of it selected), not to the
        // panel's quick search.
        ctx.run_ui(input(1.3, vec![egui::Event::Text("/el".into())]), |ui| eframe::App::ui(&mut app, ui, &mut frame))
            .drop_without_applying_deltas();
        assert_eq!(app.panel(side).path_edit.as_ref().map(|e| e.text.as_str()), Some("/el"));
        assert!(app.panel(side).search.is_none());
    }
}

/// The path being edited (egui's field) and the search box (our own): a
/// right-click opens the text's menu, which leaves the field as it is and
/// acts on it.
#[test]
fn a_right_click_in_the_path_or_the_search_box_opens_the_texts_menu() {
    for search in [false, true] {
        let ctx = egui::Context::default();
        let hosts = [Some(fixture_host("local")), None, None];
        let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
        finish_requests(&mut app);
        app.active = 0;
        let mut frame = eframe::Frame::_new_kittest();
        let mut time = 0.0;
        let mut run = |app: &mut XcmdApp, events: Vec<egui::Event>| {
            time += 0.1;
            let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))), time: Some(time), events, ..Default::default() };
            let output = ctx.run_ui(input, |ui| eframe::App::ui(app, ui, &mut frame));
            let copied = output.platform_output.commands.iter().find_map(|c| match c {
                egui::OutputCommand::CopyText(t) => Some(t.clone()),
                _ => None,
            });
            output.drop_without_applying_deltas();
            copied
        };
        run(&mut app, vec![]);
        if search {
            app.panel_mut(0).open_filter();
        } else {
            app.run(&ctx, CommandId::GoTo);
        }
        run(&mut app, vec![]);
        run(&mut app, vec![egui::Event::Text("/el".into())]);
        run(&mut app, vec![]);
        let text = |app: &XcmdApp| {
            let panel = app.panel(0);
            if search { panel.search.as_ref().map(|s| s.edit.text().to_owned()) } else { panel.path_edit.as_ref().map(|e| e.text.clone()) }
        };
        let typed = text(&app).expect("the field");
        let id = if search { egui::Id::unique(("xcmd-quick-search-field", 0_usize, app.panel(0).uid)) } else { egui::Id::unique(("xcmd-path-edit", app.panel(0).uid)) };
        let rect = ctx.read_response(id).expect("the field shown").rect;
        let pos = pos2(rect.left() + rect.width() / 2.0, rect.center().y);
        let button = |pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Secondary, pressed, modifiers: Modifiers::NONE };
        let key = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
        for events in [vec![egui::Event::PointerMoved(pos)], vec![button(true)], vec![button(false)], vec![]] {
            run(&mut app, events);
        }
        assert!(crate::edit_menu::is_open(&ctx), "search: {search}");
        assert_eq!(text(&app).as_ref(), Some(&typed));
        // Esc closes the menu, not the field.
        run(&mut app, vec![key(egui::Key::Escape)]);
        assert!(!crate::edit_menu::is_open(&ctx));
        assert_eq!(text(&app).as_ref(), Some(&typed));
        // Select all, then Copy (the second item).
        for item in [egui::Key::ArrowUp, egui::Key::ArrowDown] {
            for events in [vec![egui::Event::PointerMoved(pos)], vec![button(true)], vec![button(false)], vec![], vec![key(item)]] {
                run(&mut app, events);
            }
            if item == egui::Key::ArrowDown {
                run(&mut app, vec![key(item)]);
                assert_eq!(run(&mut app, vec![key(egui::Key::Enter)]).as_ref(), Some(&typed), "search: {search}");
            } else {
                run(&mut app, vec![key(egui::Key::Enter)]);
            }
        }
        assert_eq!(text(&app).as_ref(), Some(&typed));
        // Pasted text, as eframe sends it, goes into the field.
        for events in [vec![button(true)], vec![button(false)], vec![], vec![key(egui::Key::ArrowDown)], vec![key(egui::Key::ArrowDown)], vec![key(egui::Key::ArrowDown)],
            vec![key(egui::Key::Enter)], vec![egui::Event::Paste("/new".into())], vec![]] {
            run(&mut app, events);
        }
        assert_eq!(text(&app).as_deref(), Some("/new"), "search: {search}");
    }
}

#[test]
fn ctrl_l_edits_the_active_panels_path() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    app.active = 1;
    app.run(&ctx, CommandId::GoTo);
    assert!(app.panel(0).path_edit.is_none());
    assert_eq!(app.panel(1).path_edit.as_ref().map(|e| e.text.clone()), Some(app.panel(1).listing.path.clone()));
    assert!(!app.palette.is_open());
}

#[test]
fn expanded_terminal_keeps_both_tab_strips_interactive() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("remote")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.panel_mut(0).plugin = S3;
    app.panel_mut(1).plugin = S3;
    app.terminal_expanded = true;
    let mut frame = eframe::Frame::_new_kittest();
    let input = |events| egui::RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
        events,
        ..Default::default()
    };
    let mut output = ctx.run_ui(input(vec![]), |ui| eframe::App::ui(&mut app, ui, &mut frame));
    let tree = output.platform_output.accesskit_update.take().expect("accessibility tree");
    let strips: Vec<_> = tree.nodes.iter().filter(|(_, node)| node.role() == egui::accesskit::Role::TabList).collect();
    assert_eq!(strips.len(), 2, "both panel tab strips must remain visible");
    let right = strips.iter().find(|(_, node)| node.label() == Some("Right panel tabs")).unwrap().1.bounds().unwrap();
    let tab = |right: bool| tree.nodes.iter()
        .filter(|(_, node)| node.role() == egui::accesskit::Role::Tab)
        .filter_map(|(_, node)| node.bounds())
        .find(|bounds| (bounds.x0 > 400.0) == right)
        .expect("visible tab");
    let left_tab = tab(false);
    let right_tab = tab(true);
    let panel_color = app.theme.panel;
    let connected = |output: &egui::FullOutput, tab: egui::accesskit::Rect| {
        let top = tab.y1 as f32;
        let frame = output.shapes.iter().any(|shape| matches!(&shape.shape, egui::Shape::Rect(rect)
            if rect.rect.width() > 700.0 && (rect.rect.top() - top).abs() < 0.1 && rect.fill == panel_color));
        let opening = output.shapes.iter().any(|shape| match &shape.shape {
            egui::Shape::Path(path) if path.points.len() > 10 => {
                let first = path.points.first().unwrap();
                let last = path.points.last().unwrap();
                (first.x - (tab.x1 as f32 - 0.5)).abs() < 1.0
                    && (last.x - (tab.x0 as f32 + 0.5)).abs() < 1.0
                    && (first.y - (top + 0.5)).abs() < 0.1
                    && (last.y - (top + 0.5)).abs() < 0.1
            }
            _ => false,
        });
        assert!(frame && opening, "terminal frame must join the active tab without a gap");
    };
    connected(&output, left_tab);
    let pos = pos2(right.x0 as f32 + 30.0, ((right.y0 + right.y1) / 2.0) as f32);
    let terminal = output.shapes.iter().find_map(|s| match &s.shape {
        egui::Shape::Text(t) if t.galley.text() == "Terminal unavailable for this location" => Some(t.pos),
        _ => None,
    }).expect("the terminal must remain visible");
    assert!(terminal.y >= right.y1 as f32, "the terminal must be below the tabs");
    output.drop_without_applying_deltas();
    let button = |pressed| egui::Event::PointerButton {
        pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE,
    };
    ctx.run_ui(input(vec![egui::Event::PointerMoved(pos), button(true)]), |ui| eframe::App::ui(&mut app, ui, &mut frame))
        .drop_without_applying_deltas();
    let output = ctx.run_ui(input(vec![button(false)]), |ui| eframe::App::ui(&mut app, ui, &mut frame));
    assert_eq!(app.active, 1, "clicking the right tab must activate its panel");
    assert!(app.terminal_expanded);
    output.drop_without_applying_deltas();
    let output = ctx.run_ui(input(vec![]), |ui| eframe::App::ui(&mut app, ui, &mut frame));
    connected(&output, right_tab);
    output.drop_without_applying_deltas();
    let edge = pos2(400.0, left_tab.y1 as f32 + 1.0);
    let edge_button = |pos, pressed| egui::Event::PointerButton {
        pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE,
    };
    ctx.run_ui(input(vec![egui::Event::PointerMoved(edge), edge_button(edge, true)]), |ui| eframe::App::ui(&mut app, ui, &mut frame))
        .drop_without_applying_deltas();
    let below = edge + vec2(0.0, 250.0);
    ctx.run_ui(input(vec![egui::Event::PointerMoved(below)]), |ui| eframe::App::ui(&mut app, ui, &mut frame))
        .drop_without_applying_deltas();
    ctx.run_ui(input(vec![edge_button(below, false)]), |ui| eframe::App::ui(&mut app, ui, &mut frame))
        .drop_without_applying_deltas();
    assert!(!app.terminal_expanded, "the expanded terminal's top edge resizes it");
    assert!(app.settings.show_terminal, "made smaller, it stays as the line below the panels");
    assert!(app.settings.terminal_lines > 1);
}

#[test]
fn contrast_setting_shows_the_more_contrast_variant() {
    const CHILD: &str = "XCMD_TEST_CONTRAST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let config = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "app::key_tests::contrast_setting_shows_the_more_contrast_variant", "--nocapture"])
            .env(CHILD, "1")
            .env("APPDATA", config.path())
            .env("XDG_CONFIG_HOME", config.path())
            .env("HOME", config.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    let ctx = egui::Context::default();
    let settings = Settings { theme: ThemeMode::Dark, ..Settings::default() };
    settings.save();
    let mut app = XcmdApp::with_hosts(&ctx, settings, Restorer::new(None, false), [None, None, None], [None, None, None]);
    assert!(!app.theme.more_contrast);
    assert_eq!(app.theme, ThemeId::Midnight.palette());

    // On: the chosen themes' variants, saved.
    app.set_more_contrast(&ctx, true);
    assert_eq!(app.theme, ThemeId::Midnight.palette().with_more_contrast());
    assert_eq!(app.shown.1, ThemeId::Daylight.palette().with_more_contrast());
    assert!(Settings::load().more_contrast);

    // Off, but the system asks for it: on anyway, also when that
    // changes.
    app.set_more_contrast(&ctx, false);
    assert!(!app.theme.more_contrast);
    crate::system::set_more_contrast_for_test(true);
    app.apply_theme(&ctx);
    assert!(app.theme.more_contrast);
    crate::system::set_more_contrast_for_test(false);
    app.apply_theme(&ctx);
    assert!(!app.theme.more_contrast);

    // A Windows contrast theme comes first.
    crate::system::set_for_test(false, Some(crate::system::stock::DESERT));
    app.set_more_contrast(&ctx, true);
    assert_eq!(app.theme, Theme::high_contrast(&crate::system::stock::DESERT));
    crate::system::set_for_test(false, None);
    app.apply_theme(&ctx);
    assert!(app.theme.more_contrast && app.theme.high_contrast.is_none());
}

#[test]
fn theme_tiles_apply_and_save_at_once() {
    const CHILD: &str = "XCMD_TEST_THEME_PREVIEW_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let config = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "app::key_tests::theme_tiles_apply_and_save_at_once", "--nocapture"])
            .env(CHILD, "1")
            .env("APPDATA", config.path())
            .env("XDG_CONFIG_HOME", config.path())
            .env("HOME", config.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    fn frame(app: &mut XcmdApp, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
        let theme = app.theme.clone();
        ctx.run_ui(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 800.0))),
            system_theme: ctx.system_theme(),
            events,
            ..Default::default()
        }, |_| app.show_settings(ctx, &theme))
    }
    fn point(app: &mut XcmdApp, ctx: &egui::Context, label: &str) -> egui::Pos2 {
        frame(app, ctx, vec![]).drop_without_applying_deltas();
        let mut last_target = None;
        for _ in 0..20 {
            let output = frame(app, ctx, vec![]);
            let body_clip = output.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == "Theme" => Some(s.clip_rect),
                _ => None,
            });
            let target = output.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == label => {
                    // The galley's own rect: right-aligned text (the
                    // steppers' numbers) starts left of its origin.
                    Some((t.pos + t.galley.rect.center().to_vec2(), s.clip_rect))
                }
                _ => None,
            });
            output.drop_without_applying_deltas();
            if let Some((pos, clip)) = target {
                last_target = Some((pos, clip));
                if clip.contains(pos) { return pos; }
                let scroll_clip = if clip.is_positive() { clip } else { body_clip.unwrap_or(clip) };
                let wheel = egui::pos2(scroll_clip.center().x, scroll_clip.bottom() - 32.0);
                frame(app, ctx, vec![
                    egui::Event::PointerMoved(wheel),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, if pos.y < clip.top() { 160.0 } else { -160.0 }),
                        phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Unknown,
                        modifiers: Modifiers::NONE,
                    },
                ]).drop_without_applying_deltas();
            } else if let Some(clip) = body_clip {
                let wheel = egui::pos2(clip.center().x, clip.bottom() - 32.0);
                frame(app, ctx, vec![
                    egui::Event::PointerMoved(wheel),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0.0, -160.0),
                        phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Unknown,
                        modifiers: Modifiers::NONE,
                    },
                ]).drop_without_applying_deltas();
            } else {
                panic!("Settings control not rendered: {label}");
            }
        }
        panic!("Settings control not reachable: {label}: {last_target:?}");
    }
    fn hover(app: &mut XcmdApp, ctx: &egui::Context, label: &str) {
        let pos = point(app, ctx, label);
        frame(app, ctx, vec![egui::Event::PointerMoved(pos)]).drop_without_applying_deltas();
    }
    fn click(app: &mut XcmdApp, ctx: &egui::Context, label: &str) {
        let pos = point(app, ctx, label);
        frame(app, ctx, vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE,
            },
        ]).drop_without_applying_deltas();
        frame(app, ctx, vec![
            egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE,
            },
        ]).drop_without_applying_deltas();
    }
    fn key(app: &mut XcmdApp, ctx: &egui::Context, key: Key) {
        frame(app, ctx, vec![
            egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE },
            egui::Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers: Modifiers::NONE },
        ]).drop_without_applying_deltas();
    }
    let ctx = egui::Context::default();
    let settings = Settings { theme: ThemeMode::Dark, ..Settings::default() };
    settings.save();
    let mut app = XcmdApp::with_hosts(
        &ctx, settings.clone(), Restorer::new(None, false),
        [None, None, None], [None, None, None],
    );
    app.open_settings(&ctx, Some(Section::Appearance));
    hover(&mut app, &ctx, "Sand");
    assert!(app.theme.dark);
    assert!(app.theme_preview.is_none(), "hover must not change the theme");

    // A tile makes its theme the one of its kind, saved at once; the
    // mode stays.
    click(&mut app, &ctx, "Sand");
    assert!(app.theme.dark);
    assert_eq!(app.theme.bg, ThemeId::Midnight.palette().bg);
    assert!(app.theme_preview.is_none(), "a click applies, not previews");
    let saved = Settings::load();
    assert_eq!(saved.light_theme, ThemeId::Sand);
    assert_eq!(saved.theme, ThemeMode::Dark);

    // The keyboard, right after a click: Left and Right move along the
    // row (not away from it), Enter chooses; the mode stays.
    key(&mut app, &ctx, Key::ArrowLeft);
    key(&mut app, &ctx, Key::Enter);
    assert_eq!(Settings::load().light_theme, ThemeId::Daylight, "Left moved to Daylight");
    key(&mut app, &ctx, Key::ArrowRight);
    key(&mut app, &ctx, Key::ArrowRight);
    key(&mut app, &ctx, Key::Enter);
    assert_eq!(Settings::load().light_theme, ThemeId::Mint, "Right twice moved to Mint");
    assert_eq!(Settings::load().theme, ThemeMode::Dark);
    click(&mut app, &ctx, "Sand");
    assert_eq!(Settings::load().light_theme, ThemeId::Sand);

    // The mode cards switch.
    click(&mut app, &ctx, "Light");
    assert!(!app.theme.dark);
    assert_eq!(app.theme.bg, ThemeId::Sand.palette().bg);
    assert_eq!(Settings::load().theme, ThemeMode::Light);
    click(&mut app, &ctx, "Forest");
    assert_eq!(app.theme.bg, ThemeId::Sand.palette().bg, "a dark theme in Light mode is saved, not shown");
    click(&mut app, &ctx, "Mint");
    assert_eq!(app.theme.bg, ThemeId::Mint.palette().bg);
    let saved = Settings::load();
    assert_eq!(saved.dark_theme, ThemeId::Forest);
    assert_eq!(saved.light_theme, ThemeId::Mint);
    assert_eq!(saved.theme, ThemeMode::Light);
    click(&mut app, &ctx, "Dark");
    assert_eq!(app.theme.bg, ThemeId::Forest.palette().bg);
    app.run(&ctx, CommandId::ToggleTheme);
    assert_eq!(app.theme.bg, ThemeId::Mint.palette().bg);
    click(&mut app, &ctx, "System");
    assert_eq!(Settings::load().theme, ThemeMode::System);
    // A click moves the keyboard's place in its group too (the focus
    // ring is drawn there): after Dark, then System, Down goes on from
    // System, not from Dark.
    key(&mut app, &ctx, Key::ArrowDown);
    key(&mut app, &ctx, Key::Enter);
    assert_eq!(Settings::load().theme, ThemeMode::Light, "Down went on from System, clicked last");
    click(&mut app, &ctx, "System");
    assert_eq!(Settings::load().theme, ThemeMode::System);


    // In System mode too: saved for its kind, shown when the system is
    // of that kind.
    for (system, id) in [
        (egui::Theme::Light, ThemeId::NortonCommander),
        (egui::Theme::Dark, ThemeId::Sand),
        (egui::Theme::Dark, ThemeId::Forest),
        (egui::Theme::Light, ThemeId::Mint),
    ] {
        ctx.run_ui(egui::RawInput { system_theme: Some(system), ..Default::default() }, |_| {})
            .drop_without_applying_deltas();
        app.run(&ctx, CommandId::SetTheme(ThemeMode::System));
        click(&mut app, &ctx, id.label());
        let saved = Settings::load();
        assert_eq!(app.settings.theme, ThemeMode::System);
        assert_eq!(saved.theme, ThemeMode::System);
        assert_eq!(if id.is_dark() { saved.dark_theme } else { saved.light_theme }, id);
        if (system == egui::Theme::Dark) == id.is_dark() {
            assert_eq!(app.theme.bg, id.palette().bg);
        }
    }

    // The themes folder: made with its README; its files are themes,
    // chosen like the others, followed when they change.
    app.run(&ctx, CommandId::SetTheme(ThemeMode::Dark));
    let dir = crate::themes_dir::ensure().unwrap();
    assert!(dir.join("README.txt").is_file());
    let path = dir.join("ocean.toml");
    std::fs::write(&path, "name = 'Ocean'\ndark = true\n[colors]\nbg = '#071119'\n").unwrap();
    app.refresh_themes(&ctx, true);
    // Past the built-in dark themes: maybe scrolled out of view.
    let ocean = app.custom_themes.iter().find(|c| c.name == "Ocean").expect("listed").clone();
    app.select_theme(&ctx, ocean);
    assert_eq!(app.theme.bg, egui::Color32::from_rgb(7, 17, 25));
    assert_eq!(Settings::load().dark_theme_file.as_deref(), Some(std::path::Path::new("ocean.toml")), "kept by file name");
    let reloaded = XcmdApp::with_hosts(
        &ctx, Settings::load(), Restorer::new(None, false),
        [None, None, None], [None, None, None],
    );
    assert_eq!(reloaded.theme.bg, egui::Color32::from_rgb(7, 17, 25));
    drop(reloaded);
    std::fs::write(&path, "# edited\nname = 'Ocean'\ndark = true\n[colors]\nbg = '#081a26'\n").unwrap();
    app.refresh_themes(&ctx, true);
    assert_eq!(app.theme.bg, egui::Color32::from_rgb(8, 26, 38), "a chosen theme follows its file");
    std::fs::write(&path, "name = 'Broken'\n").unwrap();
    app.refresh_themes(&ctx, true);
    assert!(app.themes_dir.errors.iter().any(|(_, e)| e.starts_with("ocean.toml: ") && e.contains("dark = true or false")));
    assert!(Settings::load().dark_theme_file.is_none(), "a broken chosen theme isn't kept");
    assert_eq!(app.theme.bg, ThemeId::Forest.palette().bg);
    std::fs::remove_file(&path).unwrap();
    app.refresh_themes(&ctx, true);
    assert!(app.themes_dir.errors.is_empty());

    // New theme: in the editor, but nothing made until it is saved;
    // closed unsaved, nothing is left.
    app.copy_theme(&ctx, ThemeChoice::builtin(ThemeId::Graphite));
    let copy = dir.join("Graphite copy.toml");
    assert_eq!(app.theme_editor.as_ref().map(|e| e.e.path.clone()), Some(copy.clone()));
    assert!(!copy.exists(), "not made before saving");
    app.theme_editor = None;
    assert!(!copy.exists());
    // Saved: its file is made, and it is chosen.
    app.copy_theme(&ctx, ThemeChoice::builtin(ThemeId::Graphite));
    let saved = app.theme_editor.as_mut().and_then(|e| e.e.save()).expect("saved");
    app.editor_action(&ctx, saved);
    assert!(copy.is_file());
    assert_eq!(Settings::load().dark_theme_file.as_deref(), Some(std::path::Path::new("Graphite copy.toml")));
    assert!(app.custom_themes.iter().any(|c| c.name == "Graphite copy"));

    // Delete asks (to the trash, where there is one); deleted, its
    // editor closes and the built-in theme takes over. (For good here,
    // to keep the test out of the trash.)
    app.ask_delete_theme(&ctx, copy.clone());
    let trash = xcmd_plugin_local::trash::available(&copy);
    assert!(app.theme_deletion.as_ref().is_some_and(|d| d.path == copy && d.trash == trash), "asked");
    app.theme_deletion = None;
    app.delete_theme(&ctx, &copy, true);
    assert!(!copy.exists());
    assert!(app.theme_editor.is_none());
    assert!(Settings::load().dark_theme_file.is_none());
    assert!(!app.custom_themes.iter().any(|c| c.name == "Graphite copy"));

    // Closing keeps what was chosen.
    click(&mut app, &ctx, "Graphite");
    key(&mut app, &ctx, Key::Escape);
    assert!(app.settings_win.is_none());
    assert_eq!(app.theme.bg, ThemeId::Graphite.palette().bg);
    assert_eq!(Settings::load().dark_theme, ThemeId::Graphite);

    app.open_settings(&ctx, Some(Section::Text));
    let body_font = ctx.global_style().text_styles[&egui::TextStyle::Body].clone();
    let family = app.fonts.families.first().expect("installed system font").clone();
    click(&mut app, &ctx, "System default");
    click(&mut app, &ctx, &family);
    assert_eq!(Settings::load().file_font_family, family, "family selections save immediately");
    click(&mut app, &ctx, "13.5");
    frame(&mut app, &ctx, vec![
        egui::Event::Key { key: Key::A, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::COMMAND },
        egui::Event::Key { key: Key::A, physical_key: None, pressed: false, repeat: false, modifiers: Modifiers::COMMAND },
        egui::Event::Text("24".into()),
        egui::Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE },
        egui::Event::Key { key: Key::Enter, physical_key: None, pressed: false, repeat: false, modifiers: Modifiers::NONE },
    ]).drop_without_applying_deltas();
    assert_eq!(Settings::load().file_font_size, 24.0, "size changes save without a Save button");
    let font = app.file_font.clone();
    app.select_theme(&ctx, ThemeChoice::builtin(ThemeId::Midnight));
    assert_eq!(ctx.global_style().text_styles[&crate::fonts::file_list_style()], font);
    assert_eq!(ctx.global_style().text_styles[&egui::TextStyle::Body], body_font);
    key(&mut app, &ctx, Key::Escape);
    assert_eq!(app.settings.file_font_size, 24.0, "a theme change keeps the file-list font");
    let saved = Settings::load();
    let reloaded = XcmdApp::with_hosts(
        &ctx, saved.clone(), Restorer::new(None, false), [None, None, None], [None, None, None],
    );
    assert_eq!(reloaded.file_font, font);
    drop(reloaded);
    app.set_file_font(&ctx, "Missing Font For Test".into(), 24.0);
    assert!(app.font_error.is_some());
    assert_eq!(app.file_font, font);
    assert_eq!(Settings::load(), saved, "failed font changes must preserve saved preferences");
    let missing = Settings { file_font_family: "Missing Font For Test".into(), ..saved };
    let fallback = XcmdApp::with_hosts(
        &ctx, missing, Restorer::new(None, false), [None, None, None], [None, None, None],
    );
    assert!(fallback.font_error.is_some());
    assert!(fallback.toast.as_ref().unwrap().0.contains("Cannot load font"));
    assert_eq!(fallback.file_font, egui::FontId::proportional(crate::fonts::DEFAULT_FILE_SIZE));
}

#[test]
fn update_palette_commands() {
    const CHILD: &str = "XCMD_TEST_UPDATE_PALETTE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let config = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "app::key_tests::update_palette_commands", "--nocapture"])
            .env(CHILD, "1")
            .env("APPDATA", config.path())
            .env("XDG_CONFIG_HOME", config.path())
            .env("HOME", config.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    let ctx = egui::Context::default();
    let mut app = XcmdApp::with_hosts(
        &ctx, Settings::default(), Restorer::new(None, false),
        [None, None, None], [None, None, None],
    );
    app.run(&ctx, CommandId::DownloadUpdate);
    assert!(app.settings_win.is_none(), "its progress shows in the status bar");
    assert!(app.toast.as_ref().unwrap().0.contains("No update available"));
    assert!(!app.updater.busy);
    app.updater.busy = true;
    app.run(&ctx, CommandId::DownloadUpdate);
    assert!(app.toast.as_ref().unwrap().0.contains("already in progress"));
    app.updater.busy = false;
    app.run(&ctx, CommandId::InstallUpdate);
    assert!(app.toast.as_ref().unwrap().0.contains("No update has been downloaded"));
    assert!(app.update_badge().is_none(), "disabled here: no update button");
    for enabled in [true, false] {
        app.run(&ctx, CommandId::ToggleAutoRestartUpdates);
        assert_eq!(app.settings.auto_restart_updates, enabled);
        assert_eq!(Settings::load().auto_restart_updates, enabled);
        assert!(app.toast.as_ref().unwrap().0.ends_with(if enabled { "enabled" } else { "disabled" }));
    }
}

#[test]
fn terminal_visibility_shortcut() {
    const CHILD: &str = "XCMD_TEST_TERMINAL_VISIBILITY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let config = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "app::key_tests::terminal_visibility_shortcut", "--nocapture"])
            .env(CHILD, "1")
            .env("APPDATA", config.path())
            .env("XDG_CONFIG_HOME", config.path())
            .env("HOME", config.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }

    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("remote")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let press = |app: &mut XcmdApp, modifiers: Modifiers| {
        let event = |pressed| egui::Event::Key {
            key: Key::Backtick, physical_key: None, pressed, repeat: false, modifiers,
        };
        ctx.run_ui(egui::RawInput { events: vec![event(true), event(false)], ..Default::default() }, |_| {
            app.handle_keys(&ctx);
        }).drop_without_applying_deltas();
    };
    app.terminal_focus = true;
    press(&mut app, Modifiers::CTRL);
    assert!(!app.settings.show_terminal && !app.terminal_focus);
    press(&mut app, Modifiers::CTRL);
    assert!(app.settings.show_terminal);
    assert_eq!(app.terminal_focus, app.terminal_enabled(), "shown, it takes the keyboard");
    press(&mut app, Modifiers::NONE);
    assert!(app.settings.show_terminal);
    // On a Slovak or Czech layout the same key is ";".
    for shown in [false, true] {
        app.terminal_focus = true;
        let event = |pressed| egui::Event::Key {
            key: Key::Semicolon, physical_key: Some(Key::Backtick), pressed, repeat: false, modifiers: Modifiers::CTRL,
        };
        ctx.run_ui(egui::RawInput { events: vec![event(true), event(false)], ..Default::default() }, |_| app.handle_keys(&ctx))
            .drop_without_applying_deltas();
        assert_eq!(app.settings.show_terminal, shown);
    }
    if app.terminal_enabled() {
        // Esc gives the keyboard back to the list; Ctrl+` takes it
        // into the terminal again, still shown.
        ctx.run_ui(egui::RawInput {
            events: vec![egui::Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }],
            ..Default::default()
        }, |_| app.handle_keys(&ctx)).drop_without_applying_deltas();
        assert!(app.settings.show_terminal && !app.terminal_focus);
        press(&mut app, Modifiers::CTRL);
        assert!(app.settings.show_terminal && app.terminal_focus);
    }
    let held = |pressed| egui::Event::Key {
        key: Key::Backtick, physical_key: None, pressed, repeat: false, modifiers: Modifiers::CTRL,
    };
    for pressed in [true, true, false] {
        ctx.run_ui(egui::RawInput { events: vec![held(pressed)], ..Default::default() }, |_| app.handle_keys(&ctx))
            .drop_without_applying_deltas();
        assert!(!app.settings.show_terminal);
    }
    press(&mut app, Modifiers::CTRL);
    assert!(app.settings.show_terminal);
    app.terminal_expanded = true;
    app.terminal_focus = true;
    press(&mut app, Modifiers::CTRL);
    assert!(!app.terminal_expanded && !app.terminal_focus && !app.settings.show_terminal);
    app.terminal_expanded = true;
    press(&mut app, Modifiers::CTRL);
    assert!(!app.terminal_expanded && !app.settings.show_terminal);
    assert!(!Settings::load().show_terminal);
}

#[test]
fn terminal_item_shortcuts_insert_at_selection_and_open_hidden_line() {
    const CHILD: &str = "XCMD_TEST_TERMINAL_ITEM_SHORTCUT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let config = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "app::key_tests::terminal_item_shortcuts_insert_at_selection_and_open_hidden_line"])
            .env(CHILD, "1").env("APPDATA", config.path())
            .env("XDG_CONFIG_HOME", config.path()).env("HOME", config.path())
            .output().unwrap();
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    let ctx = egui::Context::default();
    let mut app = XcmdApp::with_hosts(
        &ctx, Settings::default(), Restorer::new(None, false),
        [Some(fixture_host("local")), None, None], [None, None, None],
    );
    finish_requests(&mut app);
    let panel = app.panel_mut(0);
    panel.sep = "\\".into();
    panel.listing.path = "C:\\work".into();
    panel.listing.apply_items(vec![Entry {
        name: "nested\\file name.rs".into(), kind: xcmd_protocol::Kind::File,
        hidden: false, link: false, values: vec![],
    }]);
    panel.listing.refresh_view();
    assert!(panel.select_name("nested\\file name.rs"));
    app.settings.show_terminal = false;
    app.settings.interactive_terminal = false;
    app.terminal_command = "abcXYZ".into();
    let frame = |app: &mut XcmdApp, events| {
        ctx.run_ui(egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(600.0, 120.0))),
            events, ..Default::default()
        }, |ui| {
            app.handle_keys(&ctx);
            if app.settings.show_terminal {
                app.show_terminal_command_line(ui, &Theme::dark());
            }
        }).drop_without_applying_deltas();
    };
    let key = |key, modifiers| egui::Event::Key {
        key, physical_key: None, pressed: true, repeat: false, modifiers,
    };
    frame(&mut app, vec![key(Key::Enter, Modifiers::CTRL)]);
    assert!(app.settings.show_terminal && app.terminal_focus);
    assert_eq!(app.terminal_command, "abcXYZfile name.rs");
    assert!(app.terminal.is_none(), "insertion must not start a buffered shell");

    frame(&mut app, vec![key(Key::Home, Modifiers::NONE),
        key(Key::ArrowRight, Modifiers::SHIFT), key(Key::ArrowRight, Modifiers::SHIFT)]);
    frame(&mut app, vec![key(Key::Enter, Modifiers { ctrl: true, command: true, shift: true, ..Modifiers::NONE })]);
    assert_eq!(app.terminal_command, "C:\\work\\nested\\file name.rscXYZfile name.rs");

    app.panel_mut(0).cursor = 0;
    let before = app.terminal_command.clone();
    frame(&mut app, vec![key(Key::Enter, Modifiers::CTRL)]);
    assert_eq!(app.terminal_command, before);
    assert!(app.toast.as_ref().unwrap().0.contains("Select a file or folder"));
    app.panel_mut(0).cursor = usize::MAX;
    frame(&mut app, vec![key(Key::Enter, Modifiers::CTRL)]);
    assert_eq!(app.terminal_command, before);

    let ctx = egui::Context::default();
    let mut app = XcmdApp::with_hosts(
        &ctx, Settings::default(), Restorer::new(None, false),
        [Some(fixture_host("local")), Some(fixture_host("shell-fixture")), None], [None, None, None],
    );
    app.settings.show_terminal = false;
    app.settings.interactive_terminal = true;
    app.navigate_plugin(0, 0, S3, "/first/start".into(), None, None);
    finish_requests(&mut app);
    let panel = app.panel_mut(0);
    panel.listing.apply_items(vec![Entry {
        name: "nested/file name.rs".into(), kind: xcmd_protocol::Kind::File,
        hidden: false, link: false, values: vec![],
    }]);
    panel.listing.refresh_view();
    assert!(panel.select_name("nested/file name.rs"));
    let frame = |app: &mut XcmdApp, events| {
        let output = ctx.run_ui(egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(900.0, 120.0))),
            events, ..Default::default()
        }, |ui| {
            app.handle_keys(&ctx);
            app.update_terminal(&ctx);
            app.show_terminal(ui, Some(1), 1, &Theme::dark(), None);
        });
        let text = output.shapes.iter().filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) => Some(text.galley.text()),
            _ => None,
        }).collect::<String>();
        output.drop_without_applying_deltas();
        text
    };
    frame(&mut app, vec![key(Key::Enter, Modifiers { ctrl: true, command: true, shift: true, ..Modifiers::NONE })]);
    assert!(app.settings.show_terminal && app.terminal_focus);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let text = frame(&mut app, vec![]);
        if text.contains("/first/start/nested/file name.rs") { break; }
        assert!(Instant::now() < deadline, "interactive terminal did not receive the full path; visible text: {text:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    frame(&mut app, vec![key(Key::Enter, Modifiers::CTRL)]);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let text = frame(&mut app, vec![]);
        if text.contains("/first/start/nested/file name.rsfile name.rs") { break; }
        assert!(Instant::now() < deadline, "interactive terminal did not receive the filename; visible text: {text:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(windows)]
#[test]
fn buffered_terminal_edits_before_starting_the_shell() {
    let ctx = egui::Context::default();
    let mut app = XcmdApp::with_hosts(
        &ctx, Settings::default(), Restorer::new(None, false),
        [Some(fixture_host("local")), None, None], [None, None, None],
    );
    let dir = tempfile::tempdir().unwrap();
    app.panel_mut(0).listing.path = dir.path().to_str().unwrap().to_owned();
    let frame = |app: &mut XcmdApp, events| {
        ctx.run_ui(egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(600.0, 120.0))),
            events, ..Default::default()
        }, |ui| {
            app.handle_keys(&ctx);
            app.show_terminal(ui, Some(1), 1, &Theme::dark(), None);
        }).drop_without_applying_deltas();
    };
    frame(&mut app, vec![]);
    app.update_terminal(&ctx);
    assert!(app.terminal.is_none(), "showing the input must not start a shell");
    frame(&mut app, vec![egui::Event::Text("echo buffered".into())]);
    assert_eq!(app.terminal_command, "echo buffered");
    assert!(app.terminal_focus, "typing in the list focuses the command input");
    assert!(app.terminal.is_none(), "typing must not start a shell");
    frame(&mut app, vec![egui::Event::Key {
        key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE,
    }]);
    assert!(app.terminal.is_some(), "Enter starts the shell");
    assert!(app.terminal_command.is_empty());
    assert!(!app.terminal_expanded);
}

#[test]
fn buffered_terminal_path_respects_rounded_border_and_alignment() {
    let ctx = egui::Context::default();
    let mut app = XcmdApp::with_hosts(
        &ctx, Settings::default(), Restorer::new(None, false),
        [Some(fixture_host("local")), None, None], [None, None, None],
    );
    let path = "/example/folder";
    app.panel_mut(0).listing.path = path.into();
    let theme = Theme::light();
    let output = ctx.run_ui(egui::RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(600.0, 120.0))),
        ..Default::default()
    }, |ui| { app.show_terminal_command_line(ui, &theme); });
    let background = output.shapes.iter().find_map(|clipped| match &clipped.shape {
        egui::Shape::Rect(shape) if shape.fill == theme.bg && shape.corner_radius.nw > 0 => Some(shape.clone()),
        _ => None,
    });
    let border = output.shapes.iter().find_map(|clipped| match &clipped.shape {
        egui::Shape::Rect(shape) if shape.stroke.color == theme.border && shape.corner_radius.nw > 0 => Some(shape.clone()),
        _ => None,
    });
    let text = output.shapes.iter().find_map(|clipped| match &clipped.shape {
        egui::Shape::Text(text) if text.galley.text() == path => Some((text.pos.y, text.galley.size().y)),
        _ => None,
    });
    output.drop_without_applying_deltas();
    let background = background.expect("path background");
    let border = border.expect("terminal border");
    let (text_y, text_height) = text.expect("path text");
    assert_eq!(background.corner_radius.nw, border.corner_radius.nw - 1);
    assert_eq!(background.corner_radius.sw, border.corner_radius.sw - 1);
    assert_eq!(background.corner_radius.ne, 0);
    assert!(background.rect.left() > border.rect.left() && background.rect.top() > border.rect.top());
    assert!(background.rect.bottom() < border.rect.bottom());
    // Centered like the terminal's own line: the font centers its capitals.
    assert!((text_y + text_height / 2.0 - border.rect.center().y).abs() <= 0.5);
}

#[cfg(windows)]
#[test]
fn buffered_cd_navigates_only_the_originating_unchanged_panel() {
    let ctx = egui::Context::default();
    let mut app = XcmdApp::with_hosts(
        &ctx, Settings::default(), Restorer::new(None, false),
        [Some(fixture_host("local")), None, None], [None, None, None],
    );
    finish_requests(&mut app);
    let base = tempfile::tempdir().unwrap();
    let child = base.path().join("child");
    std::fs::create_dir(&child).unwrap();
    let base_path = base.path().to_str().unwrap().to_owned();
    app.panel_mut(0).listing.path = base_path.clone();
    app.terminal_command = "Set-Location -LiteralPath 'child'".into();
    app.submit_terminal_command(&ctx);
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        app.update_terminal(&ctx);
        app.process_events();
        if crate::terminal::same_path(&app.panel(0).listing.path, child.to_str().unwrap()) { break; }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(crate::terminal::same_path(&app.panel(0).listing.path, child.to_str().unwrap()),
        "expected {}, got {}", child.display(), app.panel(0).listing.path);

    let tab = app.panel(0).uid;
    app.panel_mut(0).listing.path = base_path.clone();
    app.buffered_command_completed(LOCAL, (tab, child.to_str().unwrap().into(), child.join("other").to_string_lossy().into_owned()));
    assert_eq!(app.panel(0).listing.path, base_path, "a later panel navigation must not be overwritten");
}

#[cfg(windows)]
#[test]
fn terminal_capture_buttons_and_keyboard_escape() {
    let ctx = egui::Context::default();
    let mut app = XcmdApp::with_hosts(
        &ctx, Settings::default(), Restorer::new(None, false),
        [Some(fixture_host("local")), None, None], [None, None, None],
    );
    let dir = tempfile::tempdir().unwrap();
    app.panel_mut(0).listing.path = dir.path().to_str().unwrap().to_owned();
    app.settings.show_terminal = true;
    app.settings.interactive_terminal = true;
    app.terminal = Some(crate::terminal::LocalTerminal::spawn_shell(
        dir.path().to_str().unwrap(), ctx.clone(), "powershell.exe".into(),
    ).unwrap());
    let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(600.0, 120.0));
    let draw = |app: &mut XcmdApp, events| {
        ctx.run_ui(egui::RawInput { screen_rect: Some(rect), events, ..Default::default() }, |ui| {
            if let Some(action) = app.show_terminal(ui, Some(1), 1, &Theme::dark(), None) {
                app.terminal_action(&ctx, action);
            }
        })
    };
    draw(&mut app, vec![]).drop_without_applying_deltas();
    for (x, keyboard) in [(107.0, false), (77.0, true)] {
        let pos = pos2(rect.right() - x, 12.0);
        let button = |pressed| egui::Event::PointerButton {
            pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE,
        };
        draw(&mut app, vec![egui::Event::PointerMoved(pos), button(true)]).drop_without_applying_deltas();
        let output = draw(&mut app, vec![button(false)]);
        output.drop_without_applying_deltas();
        assert!(app.terminal.as_ref().unwrap().capture.mouse);
        assert_eq!(app.terminal.as_ref().unwrap().capture.keyboard, keyboard);
    }
    let output = draw(&mut app, vec![]);
    let selected = output.shapes.iter().filter(|shape| matches!(&shape.shape,
        egui::Shape::Rect(r) if r.fill == Theme::dark().selection)).count();
    assert_eq!(selected, 2, "both capture buttons must be highlighted");
    output.drop_without_applying_deltas();
    app.terminal_focus = false;
    let key = |key, pressed, modifiers| egui::Event::Key {
        key, physical_key: None, pressed, repeat: false, modifiers,
    };
    let frame = |app: &mut XcmdApp, time, mut events: Vec<egui::Event>| {
        events.insert(0, egui::Event::ModifiersChanged(Modifiers::CTRL));
        ctx.run_ui(egui::RawInput {
            time: Some(time), events, ..Default::default()
        }, |_| {
            app.handle_keys(&ctx);
            assert!(ctx.input(|input| !input.events.iter().any(crate::terminal::keyboard_event)), "captured keys must not reach app widgets");
        }).drop_without_applying_deltas();
    };
    frame(&mut app, 1.0, vec![
        key(Key::O, true, Modifiers::CTRL),
        key(Key::F3, true, Modifiers::NONE),
        key(Key::Escape, true, Modifiers::NONE),
        egui::Event::Text("x".into()),
    ]);
    assert!(app.terminal_focus);
    assert!(!app.terminal_expanded);
    assert!(app.viewers.is_empty());
    frame(&mut app, 2.0, vec![key(Key::Backtick, true, Modifiers::CTRL)]);
    frame(&mut app, 2.1, vec![key(Key::Backtick, false, Modifiers::CTRL)]);
    assert!(app.settings.show_terminal && app.terminal.as_ref().unwrap().capture.keyboard);
    frame(&mut app, 3.0, vec![key(Key::Backtick, true, Modifiers::CTRL)]);
    frame(&mut app, 3.61, vec![]);
    assert!(!app.terminal.as_ref().unwrap().capture.keyboard);
    assert!(!app.terminal_focus && app.settings.show_terminal);
    frame(&mut app, 3.7, vec![key(Key::Backtick, false, Modifiers::CTRL)]);
    frame(&mut app, 4.0, vec![key(Key::Backtick, true, Modifiers::CTRL)]);
    frame(&mut app, 4.61, vec![]);
    assert!(app.terminal.as_ref().unwrap().capture.keyboard);
    assert!(app.terminal_focus && app.settings.show_terminal);
    draw(&mut app, vec![]).drop_without_applying_deltas();
    for x in [77.0, 107.0] {
        let pos = pos2(rect.right() - x, 12.0);
        let button = |pressed| egui::Event::PointerButton {
            pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE,
        };
        draw(&mut app, vec![egui::Event::PointerMoved(pos), button(true)]).drop_without_applying_deltas();
        draw(&mut app, vec![button(false)]).drop_without_applying_deltas();
    }
    assert!(!app.terminal.as_ref().unwrap().capture.keyboard);
    assert!(!app.terminal.as_ref().unwrap().capture.mouse);
}

#[cfg(windows)]
#[test]
fn remote_panel_preserves_the_local_terminal() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("remote")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let dir = tempfile::tempdir().unwrap();
    app.panel_mut(0).listing.path = dir.path().to_str().unwrap().to_owned();
    app.terminal = Some(crate::terminal::LocalTerminal::spawn_shell(
        dir.path().to_str().unwrap(), ctx.clone(), "powershell.exe".into(),
    ).unwrap());
    app.update_terminal(&ctx);
    assert!(app.terminal.is_some(), "{:?}", app.terminal_start_error);
    let shell = app.terminal.as_ref().map(std::ptr::from_ref);
    app.panel_mut(0).plugin = S3;
    app.terminal_focus = true;
    app.update_terminal(&ctx);
    assert!(!app.terminal_focus);
    assert_eq!(shell, app.terminal.as_ref().map(std::ptr::from_ref));
    app.panel_mut(0).plugin = LOCAL;
    app.update_terminal(&ctx);
    assert_eq!(shell, app.terminal.as_ref().map(std::ptr::from_ref));
}

#[test]
fn plugin_fixture() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use std::io::{BufRead, Write};
    let Ok(name) = std::env::var("XCMD_TEST_PLUGIN") else { return };
    if name == "local-files" {
        println!();
        xcmd_plugin_local::run();
        return;
    }
    if name == "zip-fixture" || name == "gz-fixture" || name == "tar-fixture" {
        if let Some(log) = std::env::var_os("XCMD_TEST_CONTAINER_LOG") {
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(log).unwrap();
            writeln!(file, "started").unwrap();
        }
        println!();
        let mut args = std::env::args_os().skip_while(|arg| arg != "--");
        args.next();
        let snapshot = args.next();
        assert!(args.next().is_none());
        let snapshot = snapshot.as_deref().map(std::path::Path::new);
        if name == "zip-fixture" {
            xcmd_plugin_zip::run(snapshot).unwrap();
        } else if name == "tar-fixture" {
            xcmd_plugin_tar::run(snapshot).unwrap();
        } else {
            xcmd_plugin_gz::run(snapshot).unwrap();
        }
        return;
    }
    let mut info = xcmd_plugin_local::info();
    info.name = name.clone();
    info.home = "/".into();
    info.sep = "/".into();
    info.local = name == "local";
    if !info.local {
        info.root_name = None;
        info.root_icon = None;
    }
    if name == "root-fixture" {
        info.home = String::new();
        info.root_name = Some("SFTP".into());
        info.root_icon = Some(xcmd_protocol::root_icon::TERMINAL.into());
    }
    info.names = NameRules::basic("/");
    info.columns = vec![xcmd_protocol::ColumnDef::new("name", "Name", xcmd_protocol::ColumnType::Name)];
    // Not the drives' (on Windows): the fixtures' top level shows these.
    info.root_columns = Vec::new();
    if name == "columns" {
        info.columns.extend([
            xcmd_protocol::ColumnDef::new("ext", "Ext", xcmd_protocol::ColumnType::Ext),
            xcmd_protocol::ColumnDef {
                lazy: true,
                visible: false,
                ..xcmd_protocol::ColumnDef::new("version", "Version", xcmd_protocol::ColumnType::Version)
            },
        ]);
        info.layouts = vec![xcmd_protocol::Layout {
            key: "tables".into(),
            label: "Tables".into(),
            rows: false,
            icon: None,
            folder_icon: None,
            ordered: false,
            columns: vec![
                xcmd_protocol::ColumnDef::new("name", "Name", xcmd_protocol::ColumnType::Name),
                xcmd_protocol::ColumnDef::new("rows", "Rows", xcmd_protocol::ColumnType::Number),
            ],
        }];
    }
    // A database's tables, which can be viewed as rows.
    if name == "rows" {
        info.layouts = vec![xcmd_protocol::Layout {
            key: "tables".into(),
            label: "Tables".into(),
            columns: vec![xcmd_protocol::ColumnDef::new("name", "Name", xcmd_protocol::ColumnType::Name)],
            rows: true,
            icon: Some(xcmd_protocol::item_icon::TABLE.into()),
            folder_icon: None,
            ordered: false,
        }, xcmd_protocol::Layout {
            key: "database".into(),
            label: "Database".into(),
            columns: vec![xcmd_protocol::ColumnDef::new("name", "Name", xcmd_protocol::ColumnType::Name)],
            rows: false,
            icon: None,
            folder_icon: Some(xcmd_protocol::item_icon::DATABASE.into()),
            ordered: true,
        }];
    }
    info.ops = vec![op::ROOTS.into(), op::MKDIR.into(), op::COPY.into(), op::MOVE.into()];
    if name == "rows" { info.ops.push(op::ROWS.into()); }
    if name == "root-fixture" { info.ops.extend([op::RENAME.into(), op::DELETE.into()]); }
    if name == "shell-fixture" { info.ops.push(op::SHELL.into()); }
    if !info.local {
        info.ops.push(op::READ.into());
    }
    if matches!(name.as_str(), "conditional-remote" | "conditional-stale") {
        info.ops.push(op::REMOVE_IF_REVISION.into());
    }
    if matches!(name.as_str(), "write-remote" | "write-tree" | "write-change" | "archive-store" | "no-times") {
        info.ops.push(op::WRITE.into());
    }
    if name == "no-times" {
        info.columns = vec![
            xcmd_protocol::ColumnDef::new("name", "Name", xcmd_protocol::ColumnType::Name),
            xcmd_protocol::ColumnDef::new("size", "Size", xcmd_protocol::ColumnType::Size),
            xcmd_protocol::ColumnDef::new("modified", "Modified", xcmd_protocol::ColumnType::DateTime),
        ];
    }
    let mut writes: HashMap<u64, (String, u64, String)> = HashMap::new();
    let mut shell_paths: HashMap<u64, String> = HashMap::new();
    let mut archive_write: Option<(u64, u64, Option<String>, Vec<u8>)> = None;
    let archive_revision = |bytes: &[u8]| {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        format!("{:x}", hasher.finish())
    };
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout).unwrap();
    stdout.flush().unwrap();
    for line in std::io::stdin().lock().lines() {
        let request = Request::from_line(&line.unwrap()).unwrap();
        let id = request.id();
        let done = || Response::Done { id, path: None, parent: None, name: None };
        let item = |name: String| Entry {
            name, kind: xcmd_protocol::Kind::Dir, hidden: false, link: false, values: vec![],
        };
        let responses = match request {
            Request::ShellOpen { path, .. } if name == "shell-fixture" => {
                shell_paths.insert(id, path.clone());
                let count = if path == "/flood" { 100 } else { 1 };
                let mut responses: Vec<_> = (0..count).map(|_| Response::ShellData { id, data: STANDARD.encode("remote shell\r\n$ ") }).collect();
                responses.push(Response::ShellCwd { id, path });
                responses
            }
            Request::ShellCd { path, .. } if name == "shell-fixture" => {
                assert!(shell_paths.contains_key(&id));
                shell_paths.insert(id, path.clone());
                vec![Response::ShellCwd { id, path }]
            }
            Request::ShellInput { data, .. } if name == "shell-fixture" => {
                let submitted = STANDARD.decode(&data).unwrap().contains(&b'\r');
                let mut responses = vec![Response::ShellData { id, data }];
                if submitted { responses.push(Response::ShellCwd { id, path: shell_paths[&id].clone() }); }
                responses
            }
            Request::ShellResize { .. } if name == "shell-fixture" => vec![],
            Request::Cancel { target, .. } if name == "shell-fixture" && shell_paths.remove(&target).is_some() =>
                vec![Response::Done { id: target, path: None, parent: None, name: None }],
            Request::Hello { .. } => vec![Response::Hello { id, info: Box::new(info.clone()) }],
            Request::Roots { .. } => vec![
                Response::Roots {
                    id, group: name.clone(), path: Some("/".into()),
                    items: vec![xcmd_protocol::Root::new("/", &name, xcmd_protocol::root::NETWORK)],
                    actions: vec![],
                },
                done(),
            ],
            Request::List { path, .. } if path == "/crash" => return,
            Request::List { path, .. } if name == "forms-sequence" && path == "/auth" => vec![Response::Form {
                id, q: 7, title: "Trust".into(), message: "Verify host key".into(),
                sections: Vec::new(), fields: vec![], choices: vec![xcmd_protocol::Choice::new("trust", "Trust")],
            }],
            Request::List { path, .. } if name.starts_with("conditional-") => vec![
                Response::Location { id, path: path.clone(), parent: None, layout: None },
                Response::Items { id, items: if path == "/" {
                    vec![item("folder".into())]
                } else if path == "/folder" {
                    vec![
                        item("empty".into()),
                        Entry { name: "notes.txt".into(), kind: xcmd_protocol::Kind::File, hidden: false, link: false, values: vec![] },
                    ]
                } else {
                    vec![]
                } },
                done(),
            ],
            // Files copied there long after they were changed.
            Request::List { path, .. } if name == "no-times" => vec![
                Response::Location { id, path, parent: None, layout: None },
                Response::Items { id, items: ["copied.txt", "other.txt"].map(|n| Entry {
                    name: n.into(), kind: xcmd_protocol::Kind::File, hidden: false, link: false,
                    values: vec![xcmd_protocol::Value::Int(5), xcmd_protocol::Value::Int(32_503_680_000)],
                }).to_vec() },
                done(),
            ],
            Request::List { path, .. } if name == "shell-fixture" => vec![
                Response::Location { id, path: path.clone(), parent: None, layout: None },
                Response::ShellContext { id, key: path.split('/').find(|s| !s.is_empty()).map(|s| format!("opaque:{s}")), path },
                done(),
            ],
            Request::List { path, .. } if name == "root-fixture" => vec![
                Response::Location { id, parent: (!path.is_empty()).then(String::new), path: path.clone(), layout: None },
                Response::Items { id, items: if path.is_empty() { vec![item("server".into())] } else { vec![] } },
                Response::Done { id, parent: (!path.is_empty()).then(String::new), path: Some(path), name: None },
            ],
            // A database: its kinds of objects, in the plugin's order.
            Request::List { path, .. } if name == "rows" && path == "/db" => vec![
                Response::Location { id, path, parent: Some(String::new()), layout: Some("database".into()) },
                Response::Items { id, items: ["Tables", "Views", "Synonyms", "Procedures"].map(|n| item(n.into())).to_vec() },
                done(),
            ],
            // A table of 450 rows: Id (the key), Name (cut from row 7).
            Request::List { path, .. } if name == "rows" && path == "/db/Tables" => vec![
                Response::Location { id, path, parent: Some("/db".into()), layout: Some("tables".into()) },
                Response::Items { id, items: vec![item("dbo.T".into())] },
                done(),
            ],
            Request::RowsOpen { sort, .. } if name == "rows" => {
                let column = |name: &str, kind: &str, key: bool| xcmd_protocol::GridColumn {
                    name: name.into(), kind: kind.into(), sql: kind.into(), null: !key, key, sortable: name != "Blob",
                };
                // Sorted by Id descending, the rows come the other way round.
                let note = sort.first().map(|k| format!("{} {}", k.column, if k.desc { "desc" } else { "asc" }));
                vec![
                    Response::Schema { id, columns: vec![column("Id", "number", true), column("Name", "text", false), column("Blob", "binary", false)], rows_estimate: Some(400), cells: true, note },
                    Response::RowsStatus { id, read: 450, complete: true, sorting: false, reopened: false },
                ]
            }
            Request::RowsFetch { offset, limit, .. } if name == "rows" => {
                let rows = (offset..(offset + limit).min(450))
                    .map(|i| vec![
                        xcmd_protocol::RowValue::Int(i as i64),
                        if i == 7 { xcmd_protocol::RowValue::Cut { text: "long".into(), len: 9000 } } else { xcmd_protocol::RowValue::Text(format!("n{i}")) },
                        xcmd_protocol::RowValue::Null,
                    ])
                    .collect();
                vec![Response::Rows { id, offset, rows }, done()]
            }
            Request::Cell { row, .. } if name == "rows" => vec![
                Response::CellValue { id, text: format!("the whole value of row {row}"), binary: false, cut: false },
                done(),
            ],
            // A folder naming a layout: its items carry the layout's values.
            Request::List { path, .. } if name == "columns" && path.ends_with("/Tables") => vec![
                Response::Location { id, path, parent: Some("/db".into()), layout: Some("tables".into()) },
                Response::Items { id, items: vec![Entry {
                    name: "dbo.Customers".into(), kind: xcmd_protocol::Kind::Dir, hidden: false, link: false,
                    values: vec![xcmd_protocol::Value::Int(1250)],
                }] },
                done(),
            ],
            Request::List { path, .. } => vec![
                Response::Location { id, path, parent: None, layout: None },
                Response::Items { id, items: vec![
                    item(format!("{name}-item")),
                    Entry { name: "notes.txt".into(), kind: xcmd_protocol::Kind::File, hidden: false, link: false, values: vec![] },
                ] },
                done(),
            ],
            Request::Read { offset, length, revision, .. } if name == "archive-store" => {
                let bytes = std::fs::read(std::env::var_os("XCMD_TEST_ARCHIVE").unwrap()).unwrap();
                let current = archive_revision(&bytes);
                if let Some(path) = std::env::var_os("XCMD_TEST_ARCHIVE_READ_LOG") {
                    let mut log = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
                    writeln!(log, "{offset} {length}").unwrap();
                }
                if length > 0 && std::env::var_os("XCMD_TEST_ARCHIVE_SLOW").is_some() {
                    std::thread::sleep(Duration::from_secs(3));
                }
                if revision.as_ref().is_some_and(|value| value != &current) {
                    vec![Response::error(id, code::EXISTS, "source changed")]
                } else {
                    let start = (offset as usize).min(bytes.len());
                    let end = start.saturating_add(length as usize).min(bytes.len());
                    vec![Response::Data { id, size: bytes.len() as u64, revision: current, data: STANDARD.encode(&bytes[start..end]) }, done()]
                }
            }
            Request::Read { path, offset, length, revision, .. } if path.ends_with("table.csv") => {
                let bytes = format!("Name,Value\nz,2\na,1\n{}", format!("z,{}\n", "x".repeat(90)).repeat(140)).into_bytes();
                if let Some(path) = std::env::var_os("XCMD_TEST_CSV_READ_LOG") {
                    let mut log = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
                    writeln!(log, "{offset} {length}").unwrap();
                }
                assert!(revision.as_deref().is_none_or(|value| value == "v1"));
                let start = (offset as usize).min(bytes.len());
                let end = start.saturating_add(length as usize).min(bytes.len());
                vec![Response::Data { id, size: bytes.len() as u64, revision: "v1".into(), data: STANDARD.encode(&bytes[start..end]) }, done()]
            }
            Request::Read { path, offset: 0, length, .. } if path.ends_with("picture.png") && (length == 0 || length == 70) => vec![
                Response::Data { id, size: 70, revision: "v1".into(), data: if length == 0 { "" } else { "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==" }.into() },
                done(),
            ],
            Request::Read { path, offset: 0, length, .. } if path.ends_with("picture.svg") && (length == 0 || length == 106) => vec![
                Response::Data { id, size: 106, revision: "v1".into(), data: if length == 0 { "" } else { "PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHdpZHRoPSIyIiBoZWlnaHQ9IjEiPjxyZWN0IHdpZHRoPSIyIiBoZWlnaHQ9IjEiIGZpbGw9InJlZCIvPjwvc3ZnPg==" }.into() },
                done(),
            ],
            Request::Read { offset: 0, length, .. } if length == 0 || length == 6 => vec![
                Response::Data { id, size: 6, revision: "v1".into(), data: if length == 0 { "" } else { "aGVsbG8K" }.into() },
                done(),
            ],
            Request::WriteBegin { size, revision, .. } if name == "archive-store" => {
                archive_write = Some((id, size, revision, Vec::new()));
                vec![Response::WriteReady { id, offset: 0 }]
            }
            Request::WriteChunk { offset, data, .. } if name == "archive-store" => {
                let (write_id, _, _, bytes) = archive_write.as_mut().unwrap();
                assert_eq!((*write_id, bytes.len() as u64), (id, offset));
                bytes.extend(STANDARD.decode(data).unwrap());
                vec![Response::WriteReady { id, offset: bytes.len() as u64 }]
            }
            Request::WriteCommit { .. } if name == "archive-store" => {
                let (write_id, size, revision, bytes) = archive_write.take().unwrap();
                assert_eq!((write_id, bytes.len() as u64), (id, size));
                let path = std::env::var_os("XCMD_TEST_ARCHIVE").unwrap();
                let current = archive_revision(&std::fs::read(&path).unwrap());
                if revision.as_deref() != Some(&current) {
                    vec![Response::error(id, code::EXISTS, "source changed")]
                } else {
                    std::fs::write(path, bytes).unwrap();
                    vec![done()]
                }
            }
            Request::WriteAbort { .. } if name == "archive-store" => {
                archive_write = None;
                vec![Response::error(id, code::CANCELLED, "cancelled")]
            }
            Request::RemoveIfRevision { path, revision, .. } if name.starts_with("conditional-") => {
                use std::fs::OpenOptions;
                let mut log = OpenOptions::new().create(true).append(true).open(std::env::var_os("XCMD_TEST_MOVE_LOG").unwrap()).unwrap();
                writeln!(log, "file {path} {revision}").unwrap();
                if name == "conditional-stale" {
                    vec![Response::error(id, code::EXISTS, "source changed")]
                } else {
                    vec![done()]
                }
            }
            Request::RemoveEmptyDir { path, .. } if name.starts_with("conditional-") => {
                use std::fs::OpenOptions;
                let mut log = OpenOptions::new().create(true).append(true).open(std::env::var_os("XCMD_TEST_MOVE_LOG").unwrap()).unwrap();
                writeln!(log, "dir {path}").unwrap();
                vec![done()]
            }
            Request::WriteBegin { path, size, .. } if matches!(name.as_str(), "write-remote" | "write-tree" | "write-change") => {
                writes.insert(id, (path, size, String::new()));
                vec![Response::WriteReady { id, offset: 0 }]
            }
            Request::WriteChunk { offset: 0, data, .. } if matches!(name.as_str(), "write-remote" | "write-tree" | "write-change") => {
                let (_, size, encoded) = writes.get_mut(&id).unwrap();
                *encoded = data;
                vec![Response::WriteReady { id, offset: *size }]
            }
            Request::WriteCommit { .. } if matches!(name.as_str(), "write-remote" | "write-tree" | "write-change") => {
                let (path, size, data) = writes.remove(&id).unwrap();
                assert_eq!(size, 8);
                assert_eq!(path, if name == "write-tree" { "/local-item/data.txt" } else { "/file.txt" });
                std::fs::write(std::env::var_os("XCMD_TEST_WRITE_OUTPUT").unwrap(), data).unwrap();
                if name == "write-change" {
                    std::fs::write(std::env::var_os("XCMD_TEST_MOVE_SOURCE").unwrap(), b"changed").unwrap();
                }
                vec![done()]
            }
            Request::Mkdir { .. } if name == "forms-sequence" => vec![Response::Form {
                id, q: 7, title: "Trust".into(), message: "Verify host key".into(),
                sections: Vec::new(), fields: vec![], choices: vec![xcmd_protocol::Choice::new("trust", "Trust")],
            }],
            Request::Mkdir { name, .. } => vec![
                Response::Items { id, items: vec![item(name.clone())] },
                Response::Done { id, path: None, parent: None, name: Some(name) },
            ],
            Request::Read { .. } if name == "forms" => vec![Response::Form {
                id, q: 7, title: "Test".into(), message: String::new(),
                sections: Vec::new(), fields: vec![], choices: vec![xcmd_protocol::Choice::new("ok", "OK")],
            }],
            Request::Read { .. } if name == "late-form" => vec![],
            Request::FormAnswer { target, .. } if name == "forms" =>
                vec![Response::Done { id: target, path: None, parent: None, name: None }],
            Request::FormAnswer { target, q: 7, .. } if name == "forms-sequence" => vec![Response::Form {
                id: target, q: 8, title: "Credentials".into(), message: String::new(),
                sections: Vec::new(), fields: vec![xcmd_protocol::FormField { key: "password".into(), label: "Password".into(), value: String::new(), secret: true, required: true, ..Default::default() }],
                choices: vec![xcmd_protocol::Choice::new("connect", "Connect")],
            }],
            Request::FormAnswer { target, q: 8, .. } if name == "forms-sequence" =>
                vec![Response::Done { id: target, path: Some("/auth".into()), parent: None, name: Some("new".into()) }],
            Request::Cancel { target, .. } if name == "forms" =>
                vec![Response::error(target, code::CANCELLED, "Cancelled")],
            Request::Cancel { target, .. } if name == "late-form" => vec![
                Response::Form { id: target, q: 1, title: "Too late".into(), message: String::new(), sections: Vec::new(), fields: vec![], choices: vec![xcmd_protocol::Choice::new("ok", "OK")] },
                Response::error(target, code::CANCELLED, "Cancelled"),
            ],
            Request::Cancel { .. } => vec![],
            _ => vec![Response::error(id, code::UNSUPPORTED, "unsupported")],
        };
        for response in responses {
            writeln!(stdout, "{}", response.to_line()).unwrap();
        }
        stdout.flush().unwrap();
    }
}

fn fixture_host(name: &str) -> PluginHost {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture"]);
    command.env("XCMD_TEST_PLUGIN", name);
    PluginHost::spawn(command, Arc::new(|| {})).unwrap()
}

#[test]
fn plugin_forms_focus_cancel_and_gate_enter_submission() {
    for (with_field, key) in [(false, egui::Key::Enter), (true, egui::Key::Enter), (true, egui::Key::Escape)] {
        let ctx = egui::Context::default();
        let host = Arc::new(fixture_host("forms"));
        let id = host.next_id();
        let mut replies = host.request(&Request::Read { id, path: "/file".into(), offset: 0, length: 1, revision: None }).unwrap();
        let mut form = loop {
            let event = host.wait(Duration::from_secs(3)).expect("plugin form");
            if let HostEvent::Response(Response::Form { id, q, title, message, sections, mut fields, choices }) = event {
                if with_field {
                    fields.push(xcmd_protocol::FormField {
                        key: "password".into(), label: "Password".into(), value: String::new(), secret: true, required: true,
                        ..Default::default()
                    });
                }
                break crate::plugin_form::PluginForm::new(host.clone(), id, q, title, message, sections, fields, choices);
            }
        };
        let theme = Theme::light();
        let icon = Arc::new(egui::IconData { rgba: Vec::new(), width: 0, height: 0 });
        let env = WindowEnv { theme: &theme, icon: &icon, main_window: None };
        let press = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() };
        let frames = if with_field {
            vec![vec![], vec![], vec![press(egui::Key::Enter)], vec![egui::Event::Text("test".into())], vec![press(key)]]
        } else {
            vec![vec![], vec![], vec![press(egui::Key::Enter)]]
        };
        let last = frames.len() - 1;
        for (frame, events) in frames.into_iter().enumerate() {
            let mut open = false;
            let output = ctx.run_ui(egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                events, ..Default::default()
            }, |ui| { open = form.show(ui.ctx(), &env); });
            output.drop_without_applying_deltas();
            assert_eq!(open, frame != last, "frame {frame}, field {with_field}, key {key:?}");
        }
        let reply = replies.recv_timeout(Duration::from_secs(3)).unwrap();
        if with_field && key == egui::Key::Enter {
            assert!(matches!(reply, Response::Done { .. }));
            assert_eq!(form.fields[0].value, "test");
        } else {
            assert!(matches!(reply, Response::Error { code: ref c, .. } if c.as_deref() == Some(xcmd_protocol::code::CANCELLED)));
        }
    }
}

/// The section opens and closes with its letter, which takes the keyboard
/// into it; ↓ lists a field's suggestions, and the one picked fills in the
/// others too. Enter and Escape are the open list's before the form's.
#[test]
fn a_forms_section_and_suggestions_by_keyboard() {
    use xcmd_protocol::{FormField, FormSection, Suggestion};
    let ctx = egui::Context::default();
    let host = Arc::new(fixture_host("forms"));
    let id = host.next_id();
    let _replies = host.request(&Request::Read { id, path: "/file".into(), offset: 0, length: 1, revision: None }).unwrap();
    let field = |key: &str, label: &str, section: Option<&str>| FormField { key: key.into(), label: label.into(), section: section.map(Into::into), ..Default::default() };
    let known = |host: &str, user: &str| Suggestion {
        label: format!("{user}@{host}"),
        values: [("host".to_owned(), host.to_owned()), ("user".to_owned(), user.to_owned())].into(),
    };
    let mut form = loop {
        let event = host.wait(Duration::from_secs(3)).expect("plugin form");
        if let HostEvent::Response(Response::Form { id, q, title, message, choices, .. }) = event {
            let sections = vec![FormSection { key: "ssh".into(), label: "SSH tunnel".into(), open: false, summary: "{user}@{host}".into(), empty: "none".into() }];
            let fields = vec![
                field("server", "Server", None),
                FormField { suggestions: vec![known("one", "ann"), known("two", "bob")], ..field("host", "Host", Some("ssh")) },
                field("user", "User", Some("ssh")),
            ];
            break crate::plugin_form::PluginForm::new(host.clone(), id, q, title, message, sections, fields, choices);
        }
    };
    let theme = Theme::light();
    let icon = Arc::new(egui::IconData { rgba: Vec::new(), width: 0, height: 0 });
    let env = WindowEnv { theme: &theme, icon: &icon, main_window: None };
    // One frame with a key pressed (or none): whether the form is still
    // open, and the texts shown.
    let frame = |form: &mut crate::plugin_form::PluginForm, key: Option<egui::Key>, modifiers: egui::Modifiers| {
        let events = key.map(|key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }).into_iter().collect();
        let mut open = false;
        let output = ctx.run_ui(
            egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 900.0))), events, ..Default::default() },
            |ui| open = form.show(ui.ctx(), &env),
        );
        let texts: Vec<String> = output.shapes.iter().filter_map(|s| if let egui::Shape::Text(t) = &s.shape { Some(t.galley.text().to_owned()) } else { None }).collect();
        output.drop_without_applying_deltas();
        (open, texts)
    };
    let none = egui::Modifiers::NONE;
    let has = |texts: &[String], text: &str| texts.iter().any(|t| t == text);
    for _ in 0..3 {
        frame(&mut form, None, none);
    }
    let (_, texts) = frame(&mut form, None, none);
    assert!(has(&texts, "SSH tunnel") && has(&texts, "none") && has(&texts, "Server"), "{texts:?}");
    assert!(!has(&texts, "Host"), "closed: {texts:?}");
    // S is Server's: the section has the next letter of its name's words.
    frame(&mut form, Some(egui::Key::T), egui::Modifiers::ALT);
    let (_, texts) = frame(&mut form, None, none);
    assert!(has(&texts, "Host") && has(&texts, "User"), "{texts:?}");
    assert!(!has(&texts, "ann@one"), "the list is closed: {texts:?}");
    // The keyboard is in its first field: ↓ opens the list, Escape closes
    // only that.
    frame(&mut form, Some(egui::Key::ArrowDown), none);
    let (_, texts) = frame(&mut form, None, none);
    assert!(has(&texts, "ann@one") && has(&texts, "bob@two"), "{texts:?}");
    assert!(frame(&mut form, Some(egui::Key::Escape), none).0, "the form stays");
    let (_, texts) = frame(&mut form, None, none);
    assert!(!has(&texts, "ann@one"), "{texts:?}");
    // The second one, picked with Enter: which doesn't submit the form.
    frame(&mut form, Some(egui::Key::ArrowDown), none);
    frame(&mut form, Some(egui::Key::ArrowDown), none);
    assert!(frame(&mut form, Some(egui::Key::Enter), none).0, "the form stays");
    let values: Vec<&str> = form.fields.iter().map(|f| f.value.as_str()).collect();
    assert_eq!(values, ["", "two", "bob"]);
    // Its letter closes it again; its line says what is set.
    frame(&mut form, Some(egui::Key::T), egui::Modifiers::ALT);
    let (_, texts) = frame(&mut form, None, none);
    assert!(!has(&texts, "Host") && has(&texts, "bob@two"), "{texts:?}");
    // A field in it brings the keyboard there, opening it.
    frame(&mut form, Some(egui::Key::U), egui::Modifiers::ALT);
    let (_, texts) = frame(&mut form, None, none);
    assert!(has(&texts, "Host"), "{texts:?}");
    // With the mouse: a click in the list picks, and the keyboard stays in
    // the field.
    form.fields[1].value.clear();
    frame(&mut form, Some(egui::Key::H), egui::Modifiers::ALT);
    frame(&mut form, None, none);
    frame(&mut form, Some(egui::Key::ArrowDown), none);
    frame(&mut form, None, none);
    let mouse = |form: &mut crate::plugin_form::PluginForm, text: &str, events: Vec<egui::Event>| {
        let output = ctx.run_ui(
            egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 900.0))), events, ..Default::default() },
            |ui| assert!(form.show(ui.ctx(), &env)),
        );
        let row = output.shapes.iter().find_map(|s| if let egui::Shape::Text(t) = &s.shape { (t.galley.text() == text).then(|| t.pos + egui::vec2(4.0, 4.0)) } else { None });
        output.drop_without_applying_deltas();
        row
    };
    let at = mouse(&mut form, "ann@one", vec![]).expect("the list is open");
    mouse(&mut form, "", vec![egui::Event::PointerMoved(at)]);
    for pressed in [true, false] {
        mouse(&mut form, "", vec![egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: none }]);
    }
    // (The one picked is on the section's line now.)
    assert!(mouse(&mut form, "bob@two", vec![]).is_none(), "closed");
    mouse(&mut form, "", vec![egui::Event::Text(".net".into())]);
    let values: Vec<&str> = form.fields.iter().map(|f| f.value.as_str()).collect();
    assert_eq!(values, ["", "one.net", "ann"]);
    let mut frame = |key| {
        let mut open = false;
        let events = vec![egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: none }];
        let output = ctx.run_ui(egui::RawInput { events, ..Default::default() }, |ui| open = form.show(ui.ctx(), &env));
        output.drop_without_applying_deltas();
        open
    };
    assert!(!frame(egui::Key::Escape), "with no list open, Escape cancels");
}

#[test]
fn subscribed_forms_are_routed_and_finished_without_request_mapping() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("forms")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let host = app.hosts[S3].as_ref().unwrap().clone();
    let id = host.next_id();
    let mut replies = host.request(&Request::Read { id, path: "/file".into(), offset: 0, length: 1, revision: None }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while app.plugin_forms.is_empty() && Instant::now() < deadline {
        app.process_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(app.plugin_forms.len(), 1);
    assert!(Arc::ptr_eq(&app.plugin_forms[0].host, &host));
    assert_eq!(app.plugin_forms[0].target, id);
    assert!(replies.recv_timeout(Duration::from_millis(20)).is_err());
    host.send(&Request::FormAnswer { id: host.next_id(), target: id, q: 7, choice: "ok".into(), values: Default::default() }).unwrap();
    assert!(matches!(replies.recv_timeout(Duration::from_secs(3)), Ok(Response::Done { .. })));
    while !app.plugin_forms.is_empty() && Instant::now() < deadline {
        app.process_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.plugin_forms.is_empty());

    let id = host.next_id();
    let replies = host.request(&Request::Read { id, path: "/file".into(), offset: 0, length: 1, revision: None }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while app.plugin_forms.is_empty() && Instant::now() < deadline {
        app.process_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(app.plugin_forms.len(), 1);
    drop(replies);
    app.process_events();
    assert!(app.plugin_forms.is_empty());

    let id = host.next_id();
    let _replies = host.request(&Request::Read { id, path: "/file".into(), offset: 0, length: 1, revision: None }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while app.plugin_forms.is_empty() && Instant::now() < deadline {
        app.process_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(app.plugin_forms.len(), 1);
    host.send(&Request::List { id: host.next_id(), path: "/crash".into(), base: None }).unwrap();
    while !app.plugin_forms.is_empty() && Instant::now() < deadline {
        app.process_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.plugin_forms.is_empty());
}

#[test]
fn forms_continue_while_list_and_new_folder_are_pending() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("forms-sequence")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.select_plugin_place(0, S3, "/".into(), false);
    finish_requests(&mut app);
    app.navigate(0, "/auth".into(), None);
    app.start_new_folder(&ctx);
    app.submit_prompt(0, "new".into());
    assert_eq!(app.prompts.len(), 1);
    let mkdir = app.prompts[0].req.expect("mkdir pending");
    let host = app.hosts[S3].as_ref().unwrap().clone();
    let deadline = Instant::now() + Duration::from_secs(3);
    while app.plugin_forms.len() < 2 && Instant::now() < deadline {
        app.process_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(app.plugin_forms.len(), 2);
    assert!(app.pending.values().any(|p| matches!(p, Pending::List(_))));
    assert!(app.plugin_forms.iter().any(|f| f.target == mkdir && f.q == 7 && f.fields.is_empty()));
    host.send(&Request::FormAnswer { id: host.next_id(), target: mkdir, q: 7, choice: "trust".into(), values: Default::default() }).unwrap();
    while !app.plugin_forms.iter().any(|f| f.target == mkdir && f.q == 8) && Instant::now() < deadline {
        app.process_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    let credentials = app.plugin_forms.iter().find(|f| f.target == mkdir).expect("password form");
    assert_eq!(credentials.q, 8);
    assert!(credentials.fields[0].secret && credentials.fields[0].required);
    assert_eq!(app.prompts.len(), 1);
    host.send(&Request::FormAnswer { id: host.next_id(), target: mkdir, q: 8, choice: "connect".into(), values: [("password".into(), "test".into())].into() }).unwrap();
    while app.prompts.len() == 1 && Instant::now() < deadline {
        app.process_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.prompts.is_empty());
    assert!(app.plugin_forms.iter().all(|f| f.target != mkdir));
}

#[test]
fn sftp_tabs_save_and_restore_to_the_registered_host() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None, Some(fixture_host("sftp"))];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None, None]);
    app.select_plugin_place(0, SFTP, "/".into(), false);
    finish_requests(&mut app);
    app.sync_tabs_setting();
    assert_eq!(app.settings.tabs[0][0].plugin, "sftp.files");
    let settings = app.settings.clone();
    drop(app);
    let hosts = [Some(fixture_host("local")), None, None, Some(fixture_host("sftp"))];
    let mut app = XcmdApp::with_hosts(&ctx, settings, Restorer::new(None, false), hosts, [None, None, None, None]);
    finish_requests(&mut app);
    assert_eq!(app.panel(0).plugin, SFTP);
    assert_eq!(app.panel(0).plugin_key, "sftp.files");
    assert!(app.panel(0).listing.row_by_name("sftp-item").is_some());
}

#[test]
fn cancelled_request_ignores_late_form_and_keeps_subscriber_error() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("late-form")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let host = app.hosts[S3].as_ref().unwrap().clone();
    let id = host.next_id();
    let mut replies = host.request(&Request::Read { id, path: "/file".into(), offset: 0, length: 1, revision: None }).unwrap();
    host.cancel(id);
    assert!(matches!(replies.recv_timeout(Duration::from_secs(3)), Ok(Response::Error { .. })));
    app.process_events();
    assert!(app.plugin_forms.is_empty());
}

#[test]
fn cancelled_request_discards_already_queued_form() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("forms")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let host = app.hosts[S3].as_ref().unwrap().clone();
    let id = host.next_id();
    let mut replies = host.request(&Request::Read { id, path: "/file".into(), offset: 0, length: 1, revision: None }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !host.is_form_active(id, 7) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(host.is_form_active(id, 7));
    host.cancel(id);
    app.process_events();
    assert!(app.plugin_forms.is_empty());
    assert!(matches!(replies.recv_timeout(Duration::from_secs(3)), Ok(Response::Error { .. })));
}

#[test]
fn conditional_cross_plugin_folder_moves_copy_before_removing() {
    for (stale, blocked) in [(false, false), (true, false), (false, true)] {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("removals");
        let destination = temp.path().join("destination");
        std::fs::create_dir(&destination).unwrap();
        if blocked {
            // The file is there already, and skipped below.
            std::fs::create_dir(destination.join("folder")).unwrap();
            std::fs::write(destination.join("folder").join("notes.txt"), b"mine").unwrap();
        }
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture"]);
        command.env("XCMD_TEST_PLUGIN", if stale { "conditional-stale" } else { "conditional-remote" });
        command.env("XCMD_TEST_MOVE_LOG", &log);
        let source = Arc::new(PluginHost::spawn(command, Arc::new(|| {})).unwrap());
        let destination_host = Arc::new(fixture_host("local"));
        let names = vec!["folder".to_owned()];
        let responses = std::cell::RefCell::new(Vec::new());
        let (answer, answers) = std::sync::mpsc::channel();
        answer.send((1, "skip".to_owned(), false)).unwrap();
        crate::cross_transfer::copy(crate::cross_transfer::Copy {
            id: 100,
            source,
            destination: destination_host,
            dir: "/",
            dst: destination.to_str().unwrap(),
            names: &names,
            folders: &names,
            rename_to: None,
            moving: true,
            answers: &answers,
            cancelled: Arc::new(AtomicBool::new(false)),
        }, |response| responses.borrow_mut().push(response));
        let responses = responses.into_inner();
        if blocked {
            // The folder stays whole at the source, and isn't reported.
            assert!(matches!(responses.last(), Some(Response::Done { .. })));
            assert!(!responses.iter().any(|r| matches!(r, Response::Item { .. })));
            assert_eq!(std::fs::read(destination.join("folder").join("notes.txt")).unwrap(), b"mine");
            assert!(!log.exists());
            continue;
        }
        assert_eq!(std::fs::read(destination.join("folder").join("notes.txt")).unwrap(), b"hello\n");
        assert!(destination.join("folder").join("empty").is_dir());
        let log = std::fs::read_to_string(log).unwrap();
        assert!(log.starts_with("file /folder/notes.txt v1\n"), "{log}");
        if stale {
            assert!(matches!(responses.last(), Some(Response::Error { message, .. }) if message.contains("source removal may be partial")));
            assert_eq!(log.lines().count(), 1);
        } else {
            assert!(matches!(responses.last(), Some(Response::Done { .. })));
            assert!(log.ends_with("dir /folder/empty\ndir /folder\n"), "{log}");
        }
    }
}

/// Waits for the operation's question about an item that is there already,
/// and answers it; that item.
fn answer_question(app: &mut XcmdApp, choice: &str) -> xcmd_protocol::ItemInfo {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        app.process_events();
        if let Stage::Asking(question) = &app.ops[0].dlg.stage {
            let (q, existing) = (question.q, question.dst.unwrap());
            app.op_action(0, OpAction::Answer { q, choice: choice.into(), all: false });
            return existing;
        }
        assert!(Instant::now() < deadline, "not asked");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn f5_from_a_plugin_merges_a_folder_and_asks_about_the_file_in_it() {
    let temp = tempfile::tempdir().unwrap();
    let there = temp.path().join("folder").join("notes.txt");
    std::fs::create_dir(temp.path().join("folder")).unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), Some(fixture_host("conditional-remote")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, temp.path().to_str().unwrap().into(), None);
    app.select_plugin_place(1, S3, "/".into(), false);
    finish_requests(&mut app);
    for (choice, text, toast) in [
        ("skip", "mine", "“folder” was not copied completely: 1 item skipped"),
        ("overwrite", "hello\n", "Copied “folder”"),
    ] {
        std::fs::write(&there, b"mine").unwrap();
        let panel = app.panel_mut(1);
        panel.cursor = panel.listing.position_of("folder").unwrap() + usize::from(panel.has_up());
        app.active = 1;
        app.start_transfer(&ctx, Op::Copy, false);
        app.op_action(0, OpAction::Start);
        let existing = answer_question(&mut app, choice);
        assert_eq!(existing.size, Some(4));
        finish_requests(&mut app);
        assert!(app.ops.is_empty());
        assert_eq!(std::fs::read_to_string(&there).unwrap(), text);
        assert_eq!(app.toast.as_ref().unwrap().0, toast);
        finish_requests(&mut app);
    }
}

#[test]
fn conditional_folder_move_into_zip_commits_before_removal() {
    for stale in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("archive.zip");
        let log = temp.path().join("removals");
        std::fs::write(&archive, zip_data(&[("existing", b"existing")])).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture"]);
        command.env("XCMD_TEST_PLUGIN", if stale { "conditional-stale" } else { "conditional-remote" });
        command.env("XCMD_TEST_MOVE_LOG", &log);
        let source = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
        let local = fixture_host("local-files");
        let ctx = egui::Context::default();
        let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), [Some(local), Some(source), None], [None, None, None]);
        let parent = temp.path().to_str().unwrap().to_owned();
        app.navigate(0, parent.clone(), None);
        app.select_plugin_place(1, S3, "/".into(), false);
        finish_requests(&mut app);
        app.enter_container_with_command(0, archive.to_str().unwrap().into(), parent, "archive.zip".into(), container_provider("archive.zip").unwrap(), zip_fixture_command());
        finish_mount(&mut app);
        let panel = app.panel_mut(1);
        panel.cursor = panel.listing.position_of("folder").unwrap() + usize::from(panel.has_up());
        app.active = 1;
        app.start_transfer(&ctx, Op::Move, false);
        assert_eq!(app.ops.len(), 1);
        app.op_action(0, OpAction::Start);
        finish_requests(&mut app);
        let archive = xcmd_plugin_zip::open(std::fs::File::open(&archive).unwrap()).unwrap();
        let mut bytes = Vec::new();
        archive.read_file("folder/notes.txt", &mut bytes, 100).unwrap();
        assert_eq!(bytes, b"hello\n");
        assert!(archive.entries().any(|entry| entry.path == "folder/empty" && entry.directory));
        let log = std::fs::read_to_string(log).unwrap();
        assert!(log.starts_with("file /folder/notes.txt v1\n"), "{log}");
        if stale {
            assert_eq!(log.lines().count(), 1);
            assert!(app.ops[0].dlg.dest.as_ref().unwrap().error.as_ref().unwrap().contains("archive was written"));
        } else {
            assert!(app.ops.is_empty());
            assert!(log.ends_with("dir /folder/empty\ndir /folder\n"), "{log}");
        }
    }
}

fn write_fixture_host(output: &std::path::Path) -> PluginHost {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture"]);
    command.env("XCMD_TEST_PLUGIN", "write-remote");
    command.env("XCMD_TEST_WRITE_OUTPUT", output);
    PluginHost::spawn(command, Arc::new(|| {})).unwrap()
}

fn archive_fixture_host(path: &std::path::Path) -> PluginHost {
    archive_fixture_host_with_log(path, None)
}

fn archive_fixture_host_with_log(path: &std::path::Path, log: Option<&std::path::Path>) -> PluginHost {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture"]);
    command.env("XCMD_TEST_PLUGIN", "archive-store");
    command.env("XCMD_TEST_ARCHIVE", path);
    if let Some(log) = log { command.env("XCMD_TEST_ARCHIVE_READ_LOG", log); }
    PluginHost::spawn(command, Arc::new(|| {})).unwrap()
}

fn finish_requests(app: &mut XcmdApp) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !app.pending.is_empty() && Instant::now() < deadline {
        app.finish_mounts();
        app.process_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.pending.is_empty(), "plugin requests did not finish");
}

fn zip_fixture_command() -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture", "--"]);
    command.env("XCMD_TEST_PLUGIN", "zip-fixture");
    command
}

fn zip_data(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    let mut bytes = Vec::new();
    let mut writer = rawzip::ZipArchiveWriter::new(&mut bytes);
    for (name, data) in entries {
        if name.ends_with('/') {
            writer.new_dir(*name).create().unwrap();
            continue;
        }
        let (mut output, config) = writer.new_file(*name).start().unwrap();
        let mut sink = config.wrap(&mut output);
        sink.write_all(data).unwrap();
        let (_, descriptor) = sink.finish().unwrap();
        output.finish(descriptor).unwrap();
    }
    writer.finish().unwrap();
    bytes
}

fn assert_no_move_or_archive_staging(dir: &std::path::Path) {
    let artifacts: Vec<_> = std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().starts_with(".xcmd-")).collect();
    assert!(artifacts.is_empty(), "unexpected staging artifacts: {artifacts:?}");
}

fn finish_mount(app: &mut XcmdApp) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !app.mounting.is_empty() && Instant::now() < deadline {
        app.finish_mounts();
        app.process_events();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.mounting.is_empty(), "archive mount did not finish");
    finish_requests(app);
}

#[test]
fn remote_file_opens_in_quick_view_and_window() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("remote")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.select_plugin_place(0, S3, "/".into(), false);
    finish_requests(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("notes.txt").unwrap() + usize::from(panel.has_up());
    assert!(matches!(app.cursor_target(0), viewer::Target::RemoteFile { .. }));
    app.toggle_quick_view(&ctx);
    assert!(matches!(app.pane.as_ref().unwrap().viewer.target(), viewer::Target::RemoteFile { .. }));
    let quick = app.pane.as_ref().unwrap().viewer.uid();
    app.view_command(&ctx);
    assert!(app.pane.is_none());
    let window = &app.viewers.last().unwrap().viewer;
    assert!(matches!(window.target(), viewer::Target::RemoteFile { .. }));
    // The quick view's viewer itself, moved: what was done in it stays.
    assert_eq!(window.uid(), quick);
}

#[test]
fn column_settings_apply_to_every_tab_of_the_plugin_and_are_saved() {
    let ctx = egui::Context::default();
    let mut settings = Settings::default();
    settings.columns.insert("local.files".into(), ColumnSets::with_default(ColumnPrefs::parse("ext name")));
    let hosts = [Some(fixture_host("columns")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, settings, Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    let shown = |app: &XcmdApp, side: usize| {
        let defs = &app.panel(side).listing.columns().defs;
        defs.iter().map(|d| format!("{}{}", if d.visible { "" } else { "-" }, d.key)).collect::<Vec<_>>().join(" ")
    };
    // Saved settings at start. Version, new to them, keeps its default
    // and goes after Ext, which it follows in the plugin's order.
    assert_eq!(shown(&app, 0), "ext -version name");
    assert_eq!(shown(&app, 1), "ext -version name");
    app.toggle_column(0, "version");
    assert_eq!(shown(&app, 1), "ext version name", "the other panel shows it too");
    app.toggle_column(0, "name");
    assert_eq!(shown(&app, 0), "ext version name", "the name column stays");
    app.settings_columns_action(&ctx, ColumnsAction::Move("ext".into(), 1));
    assert_eq!(shown(&app, 0), "version ext name");
    assert_eq!(app.settings.columns["local.files"].default.to_setting(), "version ext name");
    assert!(app.settings_dirty.is_some());
    // A new tab gets them too.
    let path = app.panel(0).listing.path.clone();
    app.new_tab_at(0, path, None, true, true);
    assert_eq!(shown(&app, 0), "version ext name");
    app.reset_columns(1);
    assert_eq!(shown(&app, 0), "name ext -version");
    assert!(app.settings.columns.is_empty(), "the plugin's own columns: nothing saved");
}

#[test]
fn folders_naming_a_layout_show_its_columns_with_settings_of_their_own() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("columns")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    let shown = |app: &XcmdApp, side: usize| {
        let defs = &app.panel(side).listing.columns().defs;
        defs.iter().map(|d| format!("{}{}", if d.visible { "" } else { "-" }, d.key)).collect::<Vec<_>>().join(" ")
    };
    assert_eq!(shown(&app, 0), "name ext -version");
    app.navigate(0, "/db/Tables".into(), None);
    finish_requests(&mut app);
    // The location named the layout: its columns, and the item's value in
    // its Rows column.
    assert_eq!(app.layout_at(0).as_deref(), Some("tables"));
    assert_eq!(shown(&app, 0), "name rows");
    let listing = &app.panel(0).listing;
    let row = listing.row_by_name("dbo.Customers").unwrap();
    let rows = listing.columns().find("rows").unwrap();
    assert_eq!(listing.columns().value(row, rows), Some(&xcmd_protocol::Value::Int(1250)));
    // Changed there: saved as the layout's, not the folders' columns.
    app.settings_columns_action(&ctx, ColumnsAction::Move("rows".into(), -1));
    assert_eq!(shown(&app, 0), "rows name");
    assert_eq!(app.settings.columns["local.files"].layouts["tables"].to_setting(), "rows name");
    assert!(app.settings.columns["local.files"].default.is_empty());
    assert_eq!(shown(&app, 1), "name ext -version", "the other panel's folder isn't one");
    // No column sets there.
    app.ask_column_set_name(&ctx, 0, false);
    assert_eq!(app.toast.as_ref().unwrap().0, "The Tables columns have no column sets");
    // Elsewhere, the folders' columns; back, from the cache before the
    // plugin answers, the layout's again.
    app.navigate(0, "/".into(), None);
    finish_requests(&mut app);
    assert_eq!(shown(&app, 0), "name ext -version");
    app.navigate(0, "/db/Tables".into(), None);
    assert_eq!(shown(&app, 0), "rows name", "cached rows keep their layout");
    finish_requests(&mut app);
    assert_eq!(shown(&app, 0), "rows name");
    // The Columns setting offers it, as it does the top level.
    app.open_column_settings(&ctx, 0);
    assert_eq!(app.settings_columns_layout().as_deref(), Some("tables"));
    assert_eq!(app.declared_layouts("local.files"), [("tables".to_owned(), "Tables".to_owned())]);
    app.settings_columns_action(&ctx, ColumnsAction::Set(None));
    assert_eq!(app.settings_columns_layout(), None);
    app.settings_columns_action(&ctx, ColumnsAction::Layout("tables".into()));
    app.settings_columns_action(&ctx, ColumnsAction::Reset);
    assert_eq!(shown(&app, 0), "name rows");
    assert!(app.settings.columns.is_empty(), "the plugin's own columns: nothing saved");
}

#[test]
fn a_folder_of_an_ordered_layout_is_shown_as_listed() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("rows")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    let shown = |app: &XcmdApp| {
        let l = &app.panel(0).listing;
        (0..l.len()).filter_map(|i| l.get(i)).map(|r| r.entry.name.clone()).collect::<Vec<_>>().join(" ")
    };
    app.navigate(0, "/db".into(), None);
    finish_requests(&mut app);
    assert_eq!(shown(&app), "Tables Views Synonyms Procedures", "in the plugin's order");
    assert_eq!(app.panel(0).sort, Sort::as_listed());
    // Sorted by the user: kept when read again.
    app.panel_mut(0).set_sort(Sort::default());
    app.navigate(0, "/db".into(), None);
    finish_requests(&mut app);
    assert_eq!(shown(&app), "Procedures Synonyms Tables Views");
    // Name: A to Z, Z to A, then the plugin's order again.
    assert!(app.listed_in_order(0));
    assert!(!app.orderable_list(0), "but not moved with Alt+arrows");
    // Elsewhere by name; entered again, as listed again.
    app.navigate(0, "/db/Tables".into(), None);
    finish_requests(&mut app);
    assert_eq!(app.panel(0).sort, Sort::default());
    app.navigate(0, "/db".into(), None);
    finish_requests(&mut app);
    assert_eq!(shown(&app), "Tables Views Synonyms Procedures");
}

#[test]
fn f3_on_a_table_opens_its_rows_in_a_grid() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("rows")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    // A plain folder: no grid.
    app.view_command(&ctx);
    assert!(app.grids.is_empty());
    app.navigate(0, "/db/Tables".into(), None);
    finish_requests(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("dbo.T").unwrap() + usize::from(panel.has_up());
    app.view_command(&ctx);
    assert_eq!(app.grids.len(), 1);
    let grid_host = app.hosts[0].clone().unwrap();
    let grid = &mut app.grids[0].grid;
    assert_eq!(grid.path, "/db/Tables/dbo.T");
    let wait = |grid: &mut crate::grid::Grid, what: &str, done: &dyn Fn(&crate::grid::Grid) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(grid) {
            grid.poll();
            assert!(Instant::now() < deadline, "no {what}: {:?}", grid.error);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    wait(grid, "schema", &|g| g.schema.is_some() && g.status.complete);
    assert_eq!(grid.rows(), 450, "all read: the count, not the estimate");
    // The rows shown are fetched, a page at a time.
    grid.want(0, 30);
    wait(grid, "rows", &|g| g.row(29).is_some());
    assert_eq!(grid.row(3).unwrap()[1], xcmd_protocol::RowValue::Text("n3".into()));
    wait(grid, "next page", &|g| g.row(crate::grid::PAGE + 1).is_some());
    // A selection copies as tab-separated text (NULL as nothing).
    grid.move_to(2, 0, false);
    grid.move_to(3, 2, true);
    assert_eq!(grid.copy(true), ("Id\tName\tBlob\n2\tn2\t\n3\tn3\t\n".to_owned(), 0));
    // Columns hidden and moved: what is shown and copied follows, and
    // the table keeps them while the app runs (a new grid of it too).
    grid.toggle_column(1);
    let select = |grid: &mut crate::grid::Grid, to: usize| {
        grid.move_to(2, 0, false);
        grid.move_to(3, to, true);
    };
    select(grid, 1);
    assert_eq!(grid.copy(true).0, "Id\tBlob\n2\t\n3\t\n", "Name hidden");
    grid.move_column(1, 0);
    select(grid, 1);
    assert_eq!(grid.copy(true).0, "Blob\tId\n\t2\n\t3\n");
    let mut again = crate::grid::Grid::new(grid_host.clone(), grid.path.clone(), grid.name.clone());
    wait(&mut again, "the same table again", &|g| g.schema.is_some());
    again.want(0, 5);
    wait(&mut again, "its rows", &|g| g.row(3).is_some());
    again.move_to(2, 0, false);
    again.move_to(3, 1, true);
    assert_eq!(again.copy(true).0, "Blob\tId\n\t2\n\t3\n", "kept");
    grid.reset_columns();
    grid.move_to(2, 0, false);
    grid.move_to(3, 2, true);
    assert_eq!(grid.copy(true).0, "Id\tName\tBlob\n2\tn2\t\n3\tn3\t\n", "as the table has them");
    // Enter: the cursor's cell in the viewer below the rows, read whole
    // if it was cut short; it follows the cursor.
    let enter = egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
    grid.move_to(7, 1, false);
    assert_eq!(grid.input(&ctx, &enter, true), Some(None));
    wait(grid, "the whole value", &|g| !g.busy());
    let file = |target: Option<viewer::Target>| match target {
        Some(viewer::Target::File { path, name, place }) => (std::fs::read_to_string(path).unwrap(), name, place),
        other => panic!("{other:?}"),
    };
    // Named by its column; where it is from: the table and the row's key.
    let shown = file(grid.cell_shown());
    assert_eq!((shown.0.as_str(), shown.1.as_str(), shown.2.as_ref().map(|p| (p.at.as_str(), p.item.as_str()))), ("the whole value of row 7", "Name", Some(("/db/Tables/dbo.T", "Id=7"))));
    grid.move_to(3, 1, false);
    grid.poll_cell();
    assert_eq!(file(grid.cell_shown()).0, "n3");
    // F3: in a window of its own (the app opens it); the viewer below the
    // rows moves there.
    let f3 = egui::Event::Key { key: egui::Key::F3, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
    let below = grid.cell_uid();
    assert_eq!(grid.input(&ctx, &f3, true), Some(None));
    let moved = grid.take_cell_window(&ctx).unwrap();
    assert_eq!(file(Some(moved.target().clone())).0, "n3");
    assert_eq!(Some(moved.uid()), below, "the viewer itself, as it was");
    assert!(grid.cell_shown().is_none(), "moved, not copied");
    // Without it: the cursor's cell, read for the window.
    assert_eq!(grid.input(&ctx, &f3, true), Some(None));
    assert_eq!(file(grid.take_cell_window(&ctx).map(|v| v.target().clone())).0, "n3");
    // Sorting opens it again, sorted on the plugin's side.
    grid.sort_by(0, false);
    wait(grid, "sorted", &|g| g.schema.as_ref().is_some_and(|s| s.note.as_deref() == Some("Id asc")));
    grid.sort_by(0, false);
    wait(grid, "sorted down", &|g| g.schema.as_ref().is_some_and(|s| s.note.as_deref() == Some("Id desc")));
    assert_eq!(grid.sort.len(), 1);
    grid.sort_by(2, false);
    assert_eq!(grid.message.as_deref(), Some("Blob (binary) can't be sorted by"));
    // Ctrl+End: all read already, so straight to the last row.
    grid.go_to_end();
    assert_eq!(grid.cursor.0, 449);
    assert!(grid.summary().starts_with("Row 450 of 450"), "{}", grid.summary());
    // Drawn, with keys, a few times (and tiny): no panic, the cursor moves.
    let theme = crate::theme::Theme::light();
    for (size, key) in [(vec2(900.0, 500.0), egui::Key::ArrowUp), (vec2(900.0, 500.0), egui::Key::PageUp), (vec2(60.0, 40.0), egui::Key::End)] {
        let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)), ..Default::default() };
        ctx.run_ui(input, |ui| {
            grid.show(ui, viewer::Look { theme: &theme, focused: true, in_window: true, attached: None, joined: false });
        })
        .drop_without_applying_deltas();
        let event = egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
        assert_eq!(grid.input(&ctx, &event, true), Some(None));
    }
    assert_eq!(grid.cursor.1, 2, "End: the last column");
    assert!(grid.cursor.0 < 449, "moved up");
    // Narrow: the columns scroll so the cursor's is in view, and back.
    let draw = |grid: &mut crate::grid::Grid| {
        let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(160.0, 400.0))), ..Default::default() };
        ctx.run_ui(input, |ui| {
            grid.show(ui, viewer::Look { theme: &theme, focused: true, in_window: true, attached: None, joined: false });
        })
        .drop_without_applying_deltas();
    };
    let at = grid.cursor.0;
    grid.move_to(at, 2, false);
    draw(grid);
    assert!(grid.scrolled() > 0.0, "the last column in view");
    grid.move_to(at, 0, false);
    draw(grid);
    assert_eq!(grid.scrolled(), 0.0, "the first again");
    // Dragging a header, as in the file list: it moves on release, to
    // where it was dropped; a click without dragging sorts.
    let frame = |grid: &mut crate::grid::Grid, events: Vec<egui::Event>| {
        let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(900.0, 500.0))), events, ..Default::default() };
        let output = ctx.run_ui(input, |ui| {
            grid.show(ui, viewer::Look { theme: &theme, focused: true, in_window: true, attached: None, joined: false });
        });
        let heads: Vec<(String, egui::Pos2)> = output.shapes.iter().filter_map(|s| match &s.shape {
            egui::Shape::Text(t) if ["Id", "Name", "Blob"].contains(&t.galley.text()) && t.pos.y < 80.0 => Some((t.galley.text().to_owned(), t.pos + t.galley.rect.center().to_vec2())),
            _ => None,
        }).collect();
        output.drop_without_applying_deltas();
        heads
    };
    let heads = frame(grid, vec![]);
    let at = |name: &str| heads.iter().find(|(n, _)| n == name).map(|(_, p)| *p).unwrap();
    let (id, blob) = (at("Id"), at("Blob"));
    let button = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
    frame(grid, vec![egui::Event::PointerMoved(id), button(id, true)]);
    for step in 1..=10 {
        let p = id + (blob + vec2(60.0, 0.0) - id) * (step as f32 / 10.0);
        frame(grid, vec![egui::Event::PointerMoved(p)]);
    }
    frame(grid, vec![button(blob + vec2(60.0, 0.0), false)]);
    frame(grid, vec![]);
    grid.move_to(2, 0, false);
    grid.move_to(3, 2, true);
    assert_eq!(grid.copy(true).0.lines().next(), Some("Name\tBlob\tId"), "Id moved last");
    grid.reset_columns();
    let escape = egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
    grid.input(&ctx, &escape, true);
    assert_eq!(grid.input(&ctx, &escape, true), Some(Some(viewer::Action::Close)), "the cell's pane first, then the window");
}

#[test]
fn shift_f3_on_a_table_shows_its_rows_in_the_quick_view() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("rows")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    app.navigate(0, "/db/Tables".into(), None);
    finish_requests(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("dbo.T").unwrap() + usize::from(panel.has_up());
    app.toggle_quick_view(&ctx);
    let pane = app.pane.as_ref().unwrap();
    assert_eq!((pane.side, pane.grid.as_ref().map(|g| g.path.as_str())), (1, Some("/db/Tables/dbo.T")));
    // The cursor off the table: the viewer again (the grid closes).
    app.panel_mut(0).cursor = 0;
    assert!(app.follow_cursor());
    assert!(app.pane.as_ref().unwrap().grid.is_none());
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("dbo.T").unwrap() + usize::from(panel.has_up());
    assert!(app.follow_cursor());
    assert!(!app.follow_cursor(), "the same table: not opened again");
    // In the pane: Tab goes back to the list; Shift+F3 shows the cursor's
    // cell below the rows (Esc closes that first).
    let grid = app.pane.as_mut().unwrap().grid.as_mut().unwrap();
    let theme = crate::theme::Theme::light();
    let output = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(600.0, 400.0))), ..Default::default() }, |ui| {
        grid.show(ui, viewer::Look { theme: &theme, focused: true, in_window: false, attached: None, joined: true });
    });
    let shown = output.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == "dbo.T"));
    output.drop_without_applying_deltas();
    assert!(shown, "its name in the header");
    let key = |key, shift| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: if shift { Modifiers::SHIFT } else { Modifiers::NONE } };
    assert_eq!(grid.input(&ctx, &key(egui::Key::Tab, false), false), Some(Some(viewer::Action::ToList)));
    assert_eq!(grid.input(&ctx, &key(egui::Key::F3, true), false), Some(None));
    assert!(grid.cell_shown().is_some());
    assert_eq!(grid.input(&ctx, &key(egui::Key::Escape, false), false), Some(None));
    assert!(grid.cell_shown().is_none());
    // Its ⧉ button: the grid in a window, as it is.
    app.pane_action(&ctx, viewer::Action::PopOut);
    assert!(app.pane.is_none());
    assert_eq!(app.grids.len(), 1);
    assert_eq!(app.grids[0].grid.path, "/db/Tables/dbo.T");
    assert!(app.grids[0].win.title.starts_with("dbo.T"));
}

#[test]
fn column_settings_edit_any_plugin_by_id() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("columns")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    // At first, the active tab's plugin and set.
    assert_eq!(app.settings_columns_target(), ("local.files".to_owned(), None));
    let plugins = app.column_plugins();
    let ids: Vec<&str> = plugins.iter().map(|(id, ..)| id.as_str()).collect();
    // S3 and SFTP aren't installed here: not offered. The Bookmarks
    // location's columns are the app's: always.
    // The archive plugins (here gzip, TAR and ZIP), each started without an
    // archive only once its columns are asked for.
    assert_eq!(ids, ["local.files", "archives.gz", "archives.tar", "archives.zip", "xcmd.bookmarks"]);
    assert_eq!(plugins[3].2, None, "ZIP's columns are known without an archive");

    // ZIP, with no archive open.
    app.settings_columns_action(&ctx, ColumnsAction::Plugin("archives.zip".into()));
    app.settings_columns_action(&ctx, ColumnsAction::Toggle("ext".into()));
    assert_eq!(app.settings.columns["archives.zip"].default.to_setting(), "name -ext size");
    // A set made in the settings: the setting shows it, no tab does.
    app.name_plugin_column_set(None, "archives.zip", None, None, "Bare".into());
    assert_eq!(app.settings_columns_target(), ("archives.zip".to_owned(), Some("Bare".to_owned())));
    app.settings_columns_action(&ctx, ColumnsAction::Move("size".into(), -1));
    assert_eq!(app.settings.columns["archives.zip"].prefs(Some("Bare")).to_setting(), "name size -ext");
    assert_eq!(app.announcement, "Size column, 2 of 3");
    assert_eq!(app.panel(0).column_set, None);
    app.settings_columns_action(&ctx, ColumnsAction::RenameSet);
    assert!(app.prompts.iter().any(|p| matches!(&p.what, PromptFor::ColumnSet { tab: None, rename: Some(r), .. } if r == "Bare")));
    // Delete asks first; yes: the setting shows the default set.
    app.settings_columns_action(&ctx, ColumnsAction::DeleteSet);
    assert_eq!(app.settings.columns["archives.zip"].names(), ["Bare"], "not before yes");
    let k = app.prompts.iter().position(|p| matches!(&p.what, PromptFor::DeleteColumnSet { key, name } if key == "archives.zip" && name == "Bare")).unwrap();
    app.submit_prompt(k, String::new());
    assert_eq!(app.settings_columns_target(), ("archives.zip".to_owned(), None));
    assert_eq!(app.settings.columns["archives.zip"].names(), Vec::<&str>::new());

    // One that isn't installed but has column settings saved is offered,
    // and can't be changed.
    app.settings.columns.insert("s3.files".into(), ColumnSets::with_default(ColumnPrefs::parse("name size")));
    let plugins = app.column_plugins();
    let s3 = plugins.iter().find(|(id, ..)| id == "s3.files").unwrap();
    assert_eq!(s3.2.as_deref(), Some("isn't installed"));
    app.settings_columns_action(&ctx, ColumnsAction::Plugin("s3.files".into()));
    app.settings_columns_action(&ctx, ColumnsAction::Toggle("size".into()));
    assert_eq!(app.settings.columns["s3.files"].default.to_setting(), "name size");
    // "Column settings…" in a tab shows its plugin and set.
    app.open_column_settings(&ctx, 0);
    assert_eq!(app.settings_columns_target(), ("local.files".to_owned(), None));
}

#[test]
fn each_tab_shows_its_column_set() {
    let ctx = egui::Context::default();
    let mut settings = Settings::default();
    let mut sets = ColumnSets::with_default(ColumnPrefs::parse("name ext version"));
    sets.create("dlls", None).unwrap();
    settings.columns.insert("local.files".into(), sets);
    settings.tabs[0] = vec![
        SavedTab::new("/", Sort::default()).with_plugin("local.files").with_column_set(Some("dlls")),
        SavedTab::new("/", Sort::default()).with_plugin("local.files").with_column_set(Some("gone")),
    ];
    let hosts = [Some(fixture_host("columns")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, settings, Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    let shown = |app: &XcmdApp, side: usize, tab: usize| {
        let defs = &app.sides[side].tabs[tab].listing.columns().defs;
        defs.iter().map(|d| format!("{}{}", if d.visible { "" } else { "-" }, d.key)).collect::<Vec<_>>().join(" ")
    };
    let uid = |app: &XcmdApp, side: usize| app.panel(side).uid;
    // The first left tab shows "dlls"; a set that is gone: the default.
    app.sides[0].current = 0;
    assert_eq!(app.shown_column_set(0).as_deref(), Some("dlls"));
    app.sides[0].current = 1;
    assert_eq!(app.shown_column_set(0), None);
    assert_eq!(shown(&app, 0, 1), "name ext version");

    // Changing a set's columns changes them in its tabs only.
    app.sides[0].current = 0;
    app.toggle_column(0, "ext");
    assert_eq!(shown(&app, 0, 0), "name -ext version");
    assert_eq!(shown(&app, 0, 1), "name ext version");
    assert_eq!(shown(&app, 1, 0), "name ext version");

    // A new set is a copy of the one shown, and the tab shows it.
    app.name_column_set(uid(&app, 0), None, " compact ".into());
    assert_eq!(app.panel(0).column_set.as_deref(), Some("compact"));
    app.toggle_column(0, "version");
    assert_eq!(shown(&app, 0, 0), "name -ext -version");
    assert_eq!(app.settings.columns["local.files"].prefs(Some("dlls")).to_setting(), "name -ext version");
    // Picking one in another panel; a new tab shows its tab's set.
    app.use_column_set(1, Some("compact".into()));
    assert_eq!(shown(&app, 1, 0), "name -ext -version");
    let path = app.panel(1).listing.path.clone();
    app.new_tab_at(1, path, None, true, true);
    assert_eq!(app.panel(1).column_set.as_deref(), Some("compact"));
    app.use_column_set(1, Some("nope".into()));
    assert_eq!(app.panel(1).column_set, None, "no such set: the default one");

    // Renaming: its tabs keep showing it, closed ones too, and it is saved.
    app.close_tab(1, 0);
    app.name_column_set(uid(&app, 0), Some("compact".into()), "Narrow".into());
    assert_eq!(app.panel(0).column_set.as_deref(), Some("Narrow"));
    assert_eq!(app.closed_tabs.last().unwrap().1.column_set.as_deref(), Some("Narrow"));
    app.sync_tabs_setting();
    assert_eq!(app.settings.tabs[0][0].column_set.as_deref(), Some("Narrow"));
    app.reopen_tab();
    assert_eq!(app.panel(1).column_set.as_deref(), Some("Narrow"));
    assert_eq!(shown(&app, 1, app.sides[1].current), "name -ext -version");
    // A name that is taken: nothing changes.
    app.name_column_set(uid(&app, 0), None, "DLLS".into());
    assert_eq!(app.settings.columns["local.files"].names(), ["dlls", "Narrow"]);

    // Deleting asks first; yes: its tabs show the default set.
    app.delete_column_set(&ctx, 0);
    assert_eq!(app.settings.columns["local.files"].names(), ["dlls", "Narrow"], "not before yes");
    let k = app.prompts.iter().position(|p| matches!(&p.what, PromptFor::DeleteColumnSet { name, .. } if name == "Narrow")).unwrap();
    app.submit_prompt(k, String::new());
    assert_eq!(app.panel(0).column_set, None);
    assert_eq!(app.panel(1).column_set, None);
    assert_eq!(shown(&app, 0, 0), "name ext version");
    assert_eq!(app.settings.columns["local.files"].names(), ["dlls"]);
    app.delete_column_set(&ctx, 0);
    assert!(!app.prompts.iter().any(|p| matches!(p.what, PromptFor::DeleteColumnSet { .. })), "nothing to ask");
    assert_eq!(app.settings.columns["local.files"].names(), ["dlls"], "the default set can't be deleted");
    app.update_column_set_menus();
    assert_eq!(app.panel(0).column_sets, ColumnSetMenu { names: vec!["dlls".into()], shown: None });
}

#[test]
fn the_update_s_result_is_shown_after_the_restart() {
    let ctx = egui::Context::default();
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), [None, None, None], [None, None, None]);
    let theme = app.theme.clone();
    // In: said in the status bar, with the version, for longer.
    app.report_update("Update installed successfully.".into());
    app.show_update_result(&ctx, &theme);
    assert!(app.toast.as_ref().is_some_and(|t| t.0.starts_with("Updated to ")) && app.toast_long);
    assert!(app.update_failure.is_none());
    // Failed, with the backups kept aside: a dialog, with their folder.
    let backups = tempfile::tempdir().unwrap();
    app.report_update(format!("Update failed: Cannot install xcmd.exe: denied. Rollback failed: x. Backups remain in {}", backups.path().display()));
    ctx.run_ui(Default::default(), |_| app.show_update_result(&ctx, &theme)).drop_without_applying_deltas();
    let (why, dir, _) = app.update_failure.as_ref().expect("a dialog");
    assert!(why.starts_with("Cannot install xcmd.exe"));
    assert_eq!(dir.as_deref(), Some(backups.path()));
}

#[test]
fn plugins_can_be_turned_off_and_on() {
    // Saves the settings: in a config folder of its own.
    const CHILD: &str = "XCMD_TEST_PLUGINS_OFF_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let config = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "app::key_tests::plugins_can_be_turned_off_and_on", "--nocapture"])
            .env(CHILD, "1")
            .env("APPDATA", config.path())
            .env("XDG_CONFIG_HOME", config.path())
            .env("HOME", config.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None, None]);
    finish_requests(&mut app);
    app.set_plugin_enabled("local.files", false);
    assert!(app.settings.disabled_plugins.is_empty(), "Local files is always on");
    // Pack's formats are asked again when one is turned off (or on).
    app.pack_formats = Some(Vec::new());
    app.set_plugin_enabled("archives.rar", false);
    assert!(app.pack_formats.is_none(), "asked again");
    app.set_plugin_enabled("sftp.files", false);
    assert_eq!(app.settings.disabled_plugins, ["archives.rar", "sftp.files"]);
    assert_eq!(Settings::load().disabled_plugins, ["archives.rar", "sftp.files"], "saved");
    // Off: a tab of it offers to turn it on, not to restart it.
    app.restart_plugin(SFTP);
    assert!(app.plugin_errors[SFTP].is_none(), "not started while off");
    app.set_plugin_enabled("sftp.files", true);
    assert_eq!(app.settings.disabled_plugins, ["archives.rar"]);
    // On again: started (here its program isn't next to the test).
    assert!(app.plugin_errors[SFTP].as_deref().is_some_and(|e| e.contains("isn't installed")));
    app.set_plugin_enabled("archives.rar", true);
    assert!(app.settings.disabled_plugins.is_empty());
    crate::containers::set_disabled(&[]);
}

/// A registry of these installed file systems: (package, contribution, name).
fn registry_of(list: &[(&str, &str, &str)]) -> Registry {
    use xcmd_core::registry::{Entry, Launch, Origin, Package};
    use xcmd_protocol::manifest::{Kind, Manifest};
    let mut registry = Registry::default();
    for (id, contribution, name) in list {
        let manifest = Manifest::parse(&format!(
            r#"{{"manifest":1,"id":"{id}","name":"{name}","version":"1.0","contributes":[{{"type":"executable","id":"{contribution}","path":"bin/x","roles":["filesystem"],"name":"{name}","root_icon":"terminal"}}]}}"#
        )).unwrap();
        let Kind::Executable(exe) = &manifest.contributions[0].kind else { unreachable!() };
        // Contributions of one package id go to one package.
        let package = match registry.packages.iter().position(|p| p.manifest.id == *id) {
            Some(i) => {
                registry.packages[i].manifest.contributions.push(manifest.contributions[0].clone());
                i
            }
            None => {
                registry.packages.push(Package { manifest: manifest.clone(), dir: None, origin: Origin::Installed });
                registry.packages.len() - 1
            }
        };
        registry.entries.push(Entry {
            key: format!("{id}.{contribution}"),
            package,
            exe: exe.clone(),
            launch: Launch::Program { program: "xcmd-plugin-missing".into(), args: Vec::new() },
            origin: Origin::Installed,
        });
    }
    registry
}

#[test]
fn plugin_packages_come_and_go_while_running() {
    let today = [("s3", "files", "Amazon S3"), ("sftp", "files", "SFTP"), ("mssql", "servers", "SQL Server")];
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("remote")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None, None]);
    finish_requests(&mut app);
    app.select_plugin_place(1, S3, "/".into(), false);
    finish_requests(&mut app);

    // A package installed: its file system joins the drive menu, not started.
    let mut with_demo = today.to_vec();
    with_demo.push(("demo", "files", "Demo"));
    app.apply_registry(registry_of(&with_demo));
    let demo = app.plugin_keys.iter().position(|k| k == "demo.files").expect("a slot of its own");
    assert!(app.file_systems.contains(&demo));
    assert!(app.hosts[demo].is_none(), "started when first needed");
    assert_eq!(app.plugin_name("demo.files"), "Demo");
    let (packages, _, _) = app.package_views();
    assert!(packages.iter().any(|p| p.id == "demo" && p.removable && p.version.as_deref() == Some("1.0")));

    // One removed: it stops, its tab says so, and it leaves the drive menu.
    app.apply_registry(registry_of(&[today[1], today[2], with_demo[3]]));
    assert!(app.hosts[S3].is_none());
    assert!(!app.file_systems.contains(&S3));
    let state = &app.sides[1].tabs[app.sides[1].current].listing.state;
    assert!(matches!(state, LoadState::Failed(e) if e.contains("plugin was removed")), "{state:?}");

    // Back again: in the slot it had, not a new one.
    let slots = app.plugin_keys.len();
    app.apply_registry(registry_of(&with_demo));
    assert!(app.file_systems.contains(&S3) && app.file_systems.contains(&demo));
    assert_eq!(app.plugin_keys.len(), slots);
}

#[test]
fn settings_lists_plugin_packages_to_remove_and_install() {
    let ctx = egui::Context::default();
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), [None, None, None, None], [None, None, None, None]);
    app.apply_registry(registry_of(&[("demo", "files", "Demo"), ("duo", "a", "Duo"), ("duo", "b", "Duo B")]));
    app.updater.set_catalog_for_test(vec![crate::release::CatalogEntry {
        id: "extra".into(), name: "Extra".into(), description: "More files to browse".into(), contributions: Vec::new(),
    }]);
    app.open_settings(&ctx, Some(Section::Plugins));
    let theme = app.theme.clone();
    let mut seen = HashSet::new();
    for _ in 0..30 {
        let output = ctx.run_ui(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 800.0))),
            events: vec![
                egui::Event::PointerMoved(egui::pos2(600.0, 500.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0.0, -120.0),
                    phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Unknown, modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        }, |_| app.show_settings(&ctx, &theme));
        for shape in &output.shapes {
            if let egui::Shape::Text(t) = &shape.shape {
                seen.insert(t.galley.text().to_owned());
            }
        }
        output.drop_without_applying_deltas();
    }
    // One list: each plugin once, with where it comes from and Remove; a
    // package of several under its name ("Duo", and its two plugins).
    for text in ["Demo", "installed", "Remove", "Duo", "Duo B", "Available", "Extra", "More files to browse"] {
        assert!(seen.contains(text), "{text} not shown: {seen:?}");
    }
    assert!(!seen.contains("Packages"), "no second list");
}

#[test]
fn actions_that_need_a_plugin_not_installed_offer_it() {
    use super::plugin_packages::Offered;
    let catalog = crate::release::parse_catalog(r#"{"catalog":1,"version":"1.0","packages":[
        {"id":"archives","name":"Archives","description":"ZIP and more","contributes":[
            {"type":"executable","id":"zip","roles":["container"],"match":{"extensions":["zip","xarc"],"signatures":[{"bytes":"504b0304"}]}}]},
        {"id":"demo","name":"Demo","contributes":[{"type":"executable","id":"files","roles":["filesystem"],"name":"Demo"}]}]}"#, "1.0").unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None, None];
    let settings = Settings {
        bookmarks: vec![Bookmark { name: "box".into(), plugin: "demo.files".into(), path: "/srv".into() }],
        ..Settings::default()
    };
    let mut app = XcmdApp::with_hosts(&ctx, settings, Restorer::new(None, false), hosts, [None, None, None, None]);
    finish_requests(&mut app);
    let uid = app.panel(0).uid;
    let fail = |app: &mut XcmdApp, name: &str, head: &[u8]| {
        let parent = MountParent { plugin: LOCAL, dir: "/".into(), name: name.into(), display: format!("/{name}"), depth: 1, revision: None, command: None };
        let flag = Arc::new(AtomicBool::new(false));
        app.mounting.insert(uid, Mounting { cancelled: flag.clone(), name: name.into(), cursor: Some(name.into()), started: Instant::now() });
        let error = std::io::Error::new(std::io::ErrorKind::Unsupported, "No container plugin recognizes this file");
        app.mount_tx.send(MountResult { uid, parent, head: head.to_vec(), provider: String::new(), cancelled: flag, result: Err(error) }).unwrap();
        app.finish_mounts();
    };

    // Without a catalog: it fails as it did.
    fail(&mut app, "backup.zip", b"PK\x03\x04");
    assert!(app.offers.is_empty());
    assert!(app.toast.as_ref().is_some_and(|(t, _)| t.starts_with("Cannot open archive")));

    // With one: opening it offers the package that opens it, by its content too.
    app.updater.set_catalog_for_test(catalog);
    assert!(app.opens_as_folder("backup.xarc"), "an available provider recognizes its archive names");
    fail(&mut app, "backup.bin", b"PK\x03\x04");
    let [offer] = &app.offers[..] else { panic!("one offer") };
    assert_eq!((offer.package.id.as_str(), offer.what.as_str()), ("archives", "Opening backup.bin"));
    assert_eq!(offer.then, Offered::OpenArchive { uid, dir: "/".into(), name: "backup.bin".into(), cursor: Some("backup.bin".into()) });
    app.offers.clear();
    fail(&mut app, "notes.txt", b"text");
    assert!(app.offers.is_empty(), "nothing offered opens it");

    // A bookmark of a file system not installed.
    app.open_bookmark_in(1, 0, None);
    let [offer] = &app.offers[..] else { panic!("one offer") };
    assert_eq!(offer.package.id, "demo");
    assert_eq!(offer.then, Offered::Bookmark { side: 1, key: "demo.files".into(), path: "/srv".into(), new_tab: None });

    // Shown as a dialog, once for the same package.
    app.offer_plugin(app.offers[0].package.clone(), "Again".into(), Offered::Tab { uid });
    app.show_offers(&ctx);
    assert!(app.offers.is_empty());
    assert_eq!(app.prompts.iter().filter(|p| matches!(&p.what, PromptFor::InstallPlugin { package, .. } if package == "demo")).count(), 1);

    // A tab of it, restored before it was installed, is read once it is.
    let tab = app.sides[1].current;
    app.sides[1].tabs[tab].plugin = UNKNOWN;
    app.sides[1].tabs[tab].plugin_key = "demo.files".into();
    app.apply_registry(registry_of(&[("demo", "files", "Demo")]));
    let demo = app.plugin_keys.iter().position(|k| k == "demo.files").unwrap();
    assert_eq!(app.sides[1].tabs[tab].plugin, demo);
    // And installed, it is offered no more.
    assert!(app.offered_file_system("demo.files").is_none());
}

#[test]
fn enter_opens_an_archive_a_plugin_here_opens_as_a_folder() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("remote")), None, None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None, None]);
    finish_requests(&mut app);
    let manifest = xcmd_protocol::manifest::Manifest::parse(r#"{"manifest":1,"id":"archives","name":"Archives","contributes":[
        {"type":"executable","id":"txt","path":"bin/x","roles":["container"],"match":{"extensions":["txt"]}}]}"#).unwrap();
    let xcmd_protocol::manifest::Kind::Executable(exe) = &manifest.contributions[0].kind else { unreachable!() };
    let mut registry = Registry::default();
    registry.entries.push(xcmd_core::registry::Entry {
        key: "archives.txt".into(), package: 0, exe: exe.clone(),
        launch: Launch::Program { program: "xcmd-plugin-missing".into(), args: Vec::new() },
        origin: xcmd_core::registry::Origin::Installed,
    });
    registry.packages.push(xcmd_core::registry::Package { manifest, dir: None, origin: xcmd_core::registry::Origin::Installed });
    app.registry = Arc::new(registry);
    app.navigate(0, "/sub".into(), Some("notes.txt".into()));
    finish_requests(&mut app);
    app.active = 0;
    // Its plugin opens .txt (here): Enter mounts it, as Ctrl+PgDn does.
    app.open_at_cursor(0);
    assert!(app.mounting.contains_key(&app.panel(0).uid), "opened as a folder");
    app.mounting.clear();
    // Shift+Enter: with the system's app (here a copy of it, as its plugin's
    // paths aren't local), not as a folder.
    ctx.run_ui(egui::RawInput {
        events: vec![
            egui::Event::ModifiersChanged(Modifiers::SHIFT),
            egui::Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::SHIFT },
        ],
        ..Default::default()
    }, |_| app.handle_keys(&ctx)).drop_without_applying_deltas();
    assert!(app.mounting.is_empty(), "not opened as a folder");
    assert!(app.edits.find(LOCAL, "/sub/notes.txt").is_some(), "opened with the system's app");
    // Turned off: still treated as an archive, not opened by the system.
    app.settings.disabled_plugins = vec!["archives".into()];
    assert!(app.opens_as_folder("notes.txt"));
}

#[test]
fn archive_keys_browse_known_archives_without_a_registered_provider() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("archive.ZIP"), zip_data(&[("readme.txt", b"hello")])).unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, dir.path().to_str().unwrap().into(), Some("archive.ZIP".into()));
    finish_requests(&mut app);
    app.active = 0;
    assert!(app.registry.serving(xcmd_protocol::manifest::role::CONTAINER).next().is_none());
    assert!(app.opens_as_folder("archive.ZIP"));
    assert!(!app.opens_as_folder("notes.txt"));

    for (key, modifiers) in [(Key::Enter, Modifiers::NONE), (Key::PageDown, held(true, false, false))] {
        let event = egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers };
        ctx.run_ui(egui::RawInput {
            events: vec![egui::Event::ModifiersChanged(modifiers), event], ..Default::default()
        }, |_| app.handle_keys(&ctx))
            .drop_without_applying_deltas();
        assert!(app.mounting.contains_key(&app.panel(0).uid), "{key:?} should start browsing");
        finish_mount(&mut app);
        assert!(app.panel(0).listing.row_by_name("readme.txt").is_some());
        app.go_up(0);
        finish_requests(&mut app);
    }
}

#[test]
fn plugins_get_the_key_of_saved_passwords_after_the_master_password() {
    use super::secrets::MasterKind;
    use xcmd_core::secrets::{self, State};
    // Saved in files (portable): in a process and folder of its own.
    const CHILD: &str = "XCMD_TEST_SECRETS_CHILD";
    let Some(data) = std::env::var_os(CHILD).map(std::path::PathBuf::from) else {
        let data = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "app::key_tests::plugins_get_the_key_of_saved_passwords_after_the_master_password", "--nocapture"])
            .env(CHILD, data.path())
            .env(xcmd_core::config::CONFIG_DIR_VAR, data.path())
            .env(secrets::SECRETS_VAR, "file")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    };
    let dir = secrets::store_dir().unwrap();
    assert_eq!(dir, data.join("secrets"));
    let ctx = egui::Context::default();
    let host = Arc::new(fixture_host("local"));
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), [Some(fixture_host("local")), None, None], [None, None, None]);
    let theme = app.theme.clone();
    let frame = |app: &mut XcmdApp| ctx.run_ui(egui::RawInput::default(), |_| app.show_secrets(&ctx, &theme)).drop_without_applying_deltas();
    let kind = |app: &XcmdApp| app.master_dialog.as_ref().map(|d| d.kind);

    // The first save: a master password is set, and the key given.
    app.unlock_asked(host.clone(), 5, 1, "SFTP".into());
    frame(&mut app);
    assert_eq!(kind(&app), Some(MasterKind::Create));
    let d = app.master_dialog.as_mut().unwrap();
    d.type_in("password", "correct horse");
    d.type_in("repeat", "correct hose");
    app.master_choice("save");
    assert!(app.master_dialog.as_ref().and_then(|d| d.error()).is_some_and(|e| e.contains("differ")));
    let d = app.master_dialog.as_mut().unwrap();
    d.type_in("password", "correct horse");
    d.type_in("repeat", "correct horse");
    app.master_choice("save");
    assert!(app.master_dialog.is_none() && app.unlocks.is_empty(), "answered");
    assert_eq!(secrets::state(&dir), State::On);
    assert!(app.secrets_unlocked());

    // Asked again this session: given at once.
    app.unlock_asked(host.clone(), 6, 1, "SFTP".into());
    frame(&mut app);
    assert!(app.master_dialog.is_none() && app.unlocks.is_empty());

    // Locked: asked for, and a wrong one refused.
    app.lock_secrets();
    app.unlock_asked(host.clone(), 7, 1, "SFTP".into());
    frame(&mut app);
    assert_eq!(kind(&app), Some(MasterKind::Unlock));
    app.master_dialog.as_mut().unwrap().type_in("password", "wrong");
    app.master_choice("unlock");
    assert!(app.master_dialog.as_ref().and_then(|d| d.error()).is_some_and(|e| e.contains("Wrong")));
    assert_eq!(app.unlocks.len(), 1, "still waiting");
    app.master_dialog.as_mut().unwrap().type_in("password", "correct horse");
    app.master_choice("unlock");
    assert!(app.master_dialog.is_none() && app.unlocks.is_empty() && app.secrets_unlocked());

    // A new master password, then everything forgotten.
    app.open_master_dialog(MasterKind::Change);
    let d = app.master_dialog.as_mut().unwrap();
    d.type_in("current", "correct horse");
    d.type_in("password", "battery staple");
    d.type_in("repeat", "battery staple");
    app.master_choice("change");
    assert!(app.master_dialog.is_none());
    assert!(secrets::unlock(&dir, "battery staple").is_ok());
    app.open_master_dialog(MasterKind::Forget);
    app.master_choice("forget");
    assert_eq!(secrets::state(&dir), State::Unset);
    assert!(!app.secrets_unlocked());

    // Don't save passwords: plugins are answered without a key from then on.
    app.unlock_asked(host.clone(), 8, 1, "SFTP".into());
    frame(&mut app);
    app.master_choice("off");
    assert_eq!(secrets::state(&dir), State::Off);
    app.unlock_asked(host, 9, 1, "SFTP".into());
    frame(&mut app);
    assert!(app.master_dialog.is_none() && app.unlocks.is_empty() && !app.secrets_unlocked());
}

#[test]
fn searches_count_the_archives_only_a_plugin_not_installed_opens() {
    // A kind of archive no test fixture opens (they are found by other tests).
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("backup.xarc"), b"7z").unwrap();
    std::fs::write(dir.path().join("notes.txt"), b"text").unwrap();
    let ctx = egui::Context::default();
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), [None, None, None], [None, None, None]);
    app.updater.set_catalog_for_test(crate::release::parse_catalog(r#"{"catalog":1,"version":"1.0","packages":[
        {"id":"archives","name":"Archives","contributes":[
            {"type":"executable","id":"xarc","roles":["container"],"match":{"extensions":["xarc"]}}]}]}"#, "1.0").unwrap());
    let host = Arc::new(fixture_host("local-files"));
    let criteria = xcmd_core::find::Criteria { archives: true, ..Default::default() };
    let roots = vec![xcmd_core::find::Root::folder(dir.path().to_str().unwrap())];
    let finder = xcmd_core::find::Finder::start_with(host, roots, None, criteria, Some(app.find_archives()), Arc::new(|| {}));
    let deadline = Instant::now() + Duration::from_secs(10);
    while finder.stats().running {
        assert!(Instant::now() < deadline, "the search didn't end");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(finder.stats().skipped_archives, 1, "backup.xarc, not notes.txt");
}

#[test]
fn pack_offers_a_plugin_that_makes_archives_when_none_here_does() {
    use super::plugin_packages::Offered;
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None, None]);
    finish_requests(&mut app);
    app.updater.set_catalog_for_test(crate::release::parse_catalog(r#"{"catalog":1,"version":"1.0","packages":[
        {"id":"archives","name":"Archives","contributes":[
            {"type":"executable","id":"zip","roles":["container"],"match":{"extensions":["zip"]},"create":{"extensions":["zip"]}}]}]}"#, "1.0").unwrap());
    app.active = 0;
    app.navigate(0, "/sub".into(), Some("notes.txt".into()));
    finish_requests(&mut app);
    assert_eq!(app.panel(0).cursor_name().as_deref(), Some("notes.txt"));
    let uid = app.panel(0).uid;
    app.start_pack_as(&ctx, false);
    let [offer] = &app.offers[..] else { panic!("one offer: {:?}", app.toast) };
    assert_eq!((offer.package.id.as_str(), offer.what.as_str()), ("archives", "Packing"));
    assert_eq!(offer.then, Offered::Pack { uid, moving: false });
    assert!(app.ops.is_empty(), "no Pack window yet");
}

#[test]
fn disabled_plugins_are_not_offered() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("remote")), None, None];
    let settings = Settings {
        bookmarks: vec![Bookmark { name: "box".into(), plugin: "sftp.files".into(), path: "/srv".into() }],
        ..Settings::default()
    };
    let mut app = XcmdApp::with_hosts(&ctx, settings, Restorer::new(None, false), hosts, [None, None, None, None]);
    finish_requests(&mut app);
    app.select_plugin_place(1, S3, "/".into(), false);
    finish_requests(&mut app);
    app.active = 0;
    // Turned off here only: not saved, and archives aren't affected.
    app.settings.disabled_plugins = vec!["s3.files".into(), "sftp.files".into(), "mssql.servers".into(), "archives.zip".into()];

    // The bookmark form offers Local files only; editing a bookmark of
    // SFTP keeps SFTP.
    let keys = |choices: Vec<crate::bookmark_dlg::PluginChoice>| choices.into_iter().map(|c| c.key).collect::<Vec<_>>();
    assert_eq!(keys(app.plugin_choices(None)), ["local.files"]);
    assert_eq!(keys(app.plugin_choices(Some(SFTP))), ["local.files", "sftp.files"]);
    // Add bookmark… in a tab of S3: in Local files, with no folder.
    app.ask_new_bookmark(&ctx, 1);
    let form = &app.bookmark_forms.last().unwrap().form;
    assert_eq!((form.plugin, form.path.as_str()), (LOCAL, ""));

    // The SFTP bookmark says why it can't be opened.
    let rows = app.bookmark_rows();
    assert_eq!(rows[0].unavailable.as_deref(), Some("The SFTP plugin is disabled in Settings → Plugins"));
    assert_eq!(rows[0].plugin, None);

    // Settings → Columns: not S3 (though it runs here) nor ZIP...
    let ids = |app: &XcmdApp| app.column_plugins().into_iter().map(|(id, ..)| id).collect::<Vec<_>>();
    assert_eq!(ids(&app), ["local.files", "archives.gz", "archives.tar", "xcmd.bookmarks"]);
    // ...unless the setting shows it (its tab is active): saying why.
    app.active = 1;
    let plugins = app.column_plugins();
    let s3 = plugins.iter().find(|(id, ..)| id == "s3.files").unwrap();
    assert_eq!(s3.2.as_deref(), Some("is disabled in Settings → Plugins"));
}

#[test]
fn a_failed_plugin_can_be_restarted() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None, None];
    let errors = [None, None, None, Some("The sftp plugin stopped unexpectedly".to_owned())];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, errors);
    finish_requests(&mut app);
    // A plugin that is running isn't started again.
    app.restart_plugin(LOCAL);
    assert!(app.hosts[LOCAL].is_some() && app.plugin_errors[LOCAL].is_none());
    // SFTP's program isn't next to the test: it says so, still failed.
    app.restart_plugin(SFTP);
    assert!(app.hosts[SFTP].is_none());
    assert!(app.plugin_errors[SFTP].as_deref().is_some_and(|e| e.contains("isn't installed")), "{:?}", app.plugin_errors[SFTP]);
}

#[test]
fn delayed_startup_fixture() {
    let Some(path) = std::env::args_os().find_map(|arg| {
        arg.to_str().and_then(|s| s.strip_prefix("XCMD_STARTUP_GATE=").map(std::path::PathBuf::from))
    }) else { return };
    let deadline = Instant::now() + Duration::from_secs(8);
    while !path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if path.exists() {
        println!();
        xcmd_plugin_local::run();
    }
}

#[test]
fn startup_returns_before_a_plugin_handshake_finishes() {
    let gate = tempfile::tempdir().unwrap();
    let path = gate.path().join("release");
    let mut registry = registry_of(&[("local", "files", "Local files")]);
    registry.entries[0].launch = Launch::Program {
        program: std::env::current_exe().unwrap(),
        args: vec![
            "--exact".into(), "app::key_tests::delayed_startup_fixture".into(), "--nocapture".into(), "--".into(),
            format!("XCMD_STARTUP_GATE={}", path.display()).into(),
        ],
    };
    let ctx = egui::Context::default();
    let mut app = XcmdApp::new(&ctx, Settings::default(), Restorer::new(None, false), registry);
    assert!(app.starting_plugins.contains_key(&LOCAL), "the unfinished handshake must not block startup");
    assert!(app.panel(0).listing.is_loading());
    let mut frame = eframe::Frame::_new_kittest();
    ctx.run_ui(egui::RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
        ..Default::default()
    }, |ui| eframe::App::ui(&mut app, ui, &mut frame)).drop_without_applying_deltas();
    assert!(app.starting_plugins.contains_key(&LOCAL), "the app can draw while the handshake waits");
    std::fs::write(&path, b"ready").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.starting_plugins.contains_key(&LOCAL) && Instant::now() < deadline {
        app.poll_starting_plugins();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.hosts[LOCAL].is_some(), "{:?}", app.plugin_errors[LOCAL]);
    finish_requests(&mut app);
    assert_eq!(app.panel(0).listing.path, app.hosts[LOCAL].as_ref().unwrap().info.home);
}

#[test]
fn restored_tabs_load_as_each_starting_plugin_becomes_ready() {
    let ctx = egui::Context::default();
    let (local_tx, local_rx) = mpsc::channel();
    let (remote_tx, remote_rx) = mpsc::channel();
    let starting = HashMap::from([
        (LOCAL, StartingPlugin { rx: local_rx, cancelled: Arc::new(AtomicBool::new(false)) }),
        (S3, StartingPlugin { rx: remote_rx, cancelled: Arc::new(AtomicBool::new(false)) }),
    ]);
    let mut settings = Settings::default();
    settings.tabs[1] = vec![
        SavedTab::new("/first", Sort::default()).with_plugin("s3.files"),
        SavedTab::new("/second", Sort::default()).with_plugin("s3.files"),
    ];
    let mut app = XcmdApp::with_plugins(
        &ctx, settings, Restorer::new(None, false), vec![], vec![],
        PluginSlots::fixtures(), Arc::default(), starting,
    );
    assert!(app.panel(0).listing.is_loading() && app.panel(1).listing.is_loading());
    assert!(app.pending.is_empty(), "neither handshake blocks construction");
    app.activate_tab(1, 1);
    app.activate_tab(1, 0);
    assert!(app.starting_plugins.contains_key(&S3), "changing tabs must not restart a pending plugin");
    app.sync_tabs_setting();
    assert!(app.settings.tabs[0].is_empty(), "an unresolved home is not saved as drives");

    assert!(remote_tx.send(Ok(fixture_host("remote"))).is_ok());
    app.poll_starting_plugins();
    finish_requests(&mut app);
    assert!(app.hosts[S3].is_some() && app.hosts[LOCAL].is_none());
    assert_eq!(app.panel(1).listing.path, "/first");
    assert!(app.sides[1].tabs[1].needs_load, "hidden tabs remain lazy");
    app.activate_tab(1, 1);
    finish_requests(&mut app);
    assert_eq!(app.panel(1).listing.path, "/second");

    assert!(local_tx.send(Ok(fixture_host("local"))).is_ok());
    app.poll_starting_plugins();
    finish_requests(&mut app);
    assert_eq!(app.panel(0).listing.path, "/", "the default tab opens the plugin's home");
    app.sync_tabs_setting();
    assert_eq!(app.settings.tabs[0][0].path, "/");
}

#[test]
fn leaving_a_loading_home_tab_does_not_restore_it_later() {
    let ctx = egui::Context::default();
    let (tx, rx) = mpsc::channel();
    let starting = HashMap::from([(LOCAL, StartingPlugin { rx, cancelled: Arc::new(AtomicBool::new(false)) })]);
    let mut app = XcmdApp::with_plugins(
        &ctx, Settings::default(), Restorer::new(None, false), vec![], vec![],
        PluginSlots::fixtures(), Arc::default(), starting,
    );
    app.select_plugin_place(0, BOOKMARKS, String::new(), false);
    assert_eq!(app.panel(0).plugin, BOOKMARKS);
    assert!(tx.send(Ok(fixture_host("local"))).is_ok());
    app.poll_starting_plugins();
    finish_requests(&mut app);
    assert_eq!(app.panel(0).plugin, BOOKMARKS);
    assert_eq!(app.panel(1).listing.path, "/");
}

#[test]
fn starting_plugin_failure_and_cancellation_update_its_tabs() {
    let ctx = egui::Context::default();
    let (tx, rx) = mpsc::channel();
    let flag = Arc::new(AtomicBool::new(false));
    let starting = HashMap::from([(S3, StartingPlugin { rx, cancelled: flag.clone() })]);
    let mut settings = Settings::default();
    settings.tabs[1] = vec![SavedTab::new("/saved", Sort::default()).with_plugin("s3.files")];
    let mut app = XcmdApp::with_plugins(
        &ctx, settings, Restorer::new(None, false), vec![Some(fixture_host("local"))], vec![],
        PluginSlots::fixtures(), Arc::default(), starting,
    );
    assert!(tx.send(Err(std::io::Error::other("handshake failed"))).is_ok());
    app.poll_starting_plugins();
    assert!(matches!(&app.panel(1).listing.state, LoadState::Failed(e) if e.contains("handshake failed")));
    assert!(app.plugin_errors[S3].as_deref().is_some_and(|e| e.contains("handshake failed")));

    let (tx, rx) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    app.starting_plugins.insert(S3, StartingPlugin { rx, cancelled: cancelled.clone() });
    app.stop_plugin(S3, "disabled".into());
    assert!(cancelled.load(Ordering::Acquire));
    assert!(tx.send(Ok(fixture_host("remote"))).is_err(), "a cancelled result cannot restart the plugin");
    assert!(matches!(&app.panel(1).listing.state, LoadState::Failed(e) if e == "disabled"));
    assert!(flag.load(Ordering::Acquire));
}

#[test]
fn replacing_a_plugin_while_it_starts_discards_the_old_handshake() {
    let ctx = egui::Context::default();
    let (tx, rx) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let starting = HashMap::from([(S3, StartingPlugin { rx, cancelled: cancelled.clone() })]);
    let mut settings = Settings::default();
    settings.tabs[1] = vec![SavedTab::new("/saved", Sort::default()).with_plugin("s3.files")];
    let old = registry_of(&[("s3", "files", "Amazon S3")]);
    let mut app = XcmdApp::with_plugins(
        &ctx, settings, Restorer::new(None, false), vec![Some(fixture_host("local"))], vec![],
        PluginSlots::fixtures(), Arc::new(old), starting,
    );
    let mut replacement = registry_of(&[("s3", "files", "Amazon S3")]);
    replacement.entries[0].launch = Launch::Program { program: "xcmd-plugin-replacement-missing".into(), args: vec![] };
    app.apply_registry(replacement);
    assert!(cancelled.load(Ordering::Acquire));
    assert!(tx.send(Ok(fixture_host("remote"))).is_err());
    assert!(app.starting_plugins.contains_key(&S3), "the replacement starts in the background");
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.starting_plugins.contains_key(&S3) && Instant::now() < deadline {
        app.poll_starting_plugins();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.hosts[S3].is_none());
    assert!(matches!(app.panel(1).listing.state, LoadState::Failed(_)));
}

#[test]
fn routes_events_from_additional_plugin_instances() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    let host = fixture_host("mounted");
    let plugin = app.hosts.len();
    app.columns.push(Arc::new(Columns::new(host.info.columns.clone())));
    app.hosts.push(Some(Arc::new(host)));
    app.plugin_errors.push(None);
    app.plugin_keys.push("mounted".into());
    app.mount_parents.push(None);
    app.select_plugin_place(1, plugin, "/".into(), false);
    finish_requests(&mut app);
    assert!(app.panel(1).listing.row_by_name("mounted-item").is_some());
    assert!(app.panel(0).listing.row_by_name("local-item").is_some());
    app.navigate(1, "/crash".into(), None);
    finish_requests(&mut app);
    assert!(app.plugin_errors[plugin].is_some());
    assert!(app.plugin_errors[LOCAL].is_none());
}

#[test]
fn selection_does_not_follow_names_into_another_folder() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    let here = app.panel(0).listing.path.clone();
    app.panel_mut(0).selected.insert("notes.txt".into());
    // The same folder read again keeps it.
    app.navigate(0, here, None);
    finish_requests(&mut app);
    assert!(app.panel(0).selected.contains("notes.txt"));
    // Another folder with an item of the same name doesn't.
    app.navigate(0, "/sub".into(), None);
    finish_requests(&mut app);
    assert!(app.panel(0).listing.row_by_name("notes.txt").is_some());
    assert!(app.panel(0).selected.is_empty());
}

#[test]
fn navigates_between_archive_and_source_and_through_history() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    let uid = app.panel(0).uid;
    let parent = MountParent { plugin: LOCAL, dir: "/".into(), name: "test.zip".into(), display: "/test.zip".into(), depth: 1, revision: None, command: None };
    let flag = Arc::new(AtomicBool::new(false));
    app.mounting.insert(uid, Mounting { cancelled: flag.clone(), name: "test.zip".into(), cursor: app.panel(0).cursor_name(), started: Instant::now() });
    app.mount_tx.send(MountResult {
        uid, parent, head: Vec::new(), provider: "zip".into(), cancelled: flag, result: Ok(fixture_host("archive")),
    }).unwrap();
    app.finish_mounts();
    app.process_events();
    finish_requests(&mut app);
    let archive = app.panel(0).plugin;
    assert_ne!(archive, LOCAL);
    assert!(app.panel(0).has_up());
    assert!(app.panel(0).listing.row_by_name("archive-item").is_some());
    app.navigate(0, "/sub".into(), None);
    finish_requests(&mut app);
    app.go_up(0);
    finish_requests(&mut app);
    assert_eq!(app.panel(0).plugin, archive);
    assert_eq!(app.panel(0).listing.path, "/");
    app.go_up(0);
    finish_requests(&mut app);
    assert_eq!(app.panel(0).plugin, LOCAL);
    app.go_history(0, true);
    finish_requests(&mut app);
    assert_eq!(app.panel(0).plugin, archive);
    app.go_history(0, false);
    finish_requests(&mut app);
    assert_eq!(app.panel(0).plugin, LOCAL);
}

#[test]
fn path_crumbs_lead_out_of_an_archive_and_editing_lists_folders_to_suggest() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    let uid = app.panel(0).uid;
    let parent = MountParent { plugin: LOCAL, dir: "/".into(), name: "test.zip".into(), display: "/test.zip".into(), depth: 1, revision: None, command: None };
    let flag = Arc::new(AtomicBool::new(false));
    app.mounting.insert(uid, Mounting { cancelled: flag.clone(), name: "test.zip".into(), cursor: app.panel(0).cursor_name(), started: Instant::now() });
    app.mount_tx.send(MountResult { uid, parent, head: Vec::new(), provider: "zip".into(), cancelled: flag, result: Ok(fixture_host("archive")) }).unwrap();
    app.finish_mounts();
    app.process_events();
    finish_requests(&mut app);
    app.navigate(0, "/sub".into(), None);
    finish_requests(&mut app);
    let archive = app.panel(0).plugin;
    assert_ne!(archive, LOCAL);
    // The local folder, the archive, its folder.
    let crumbs = app.panel(0).crumbs();
    let labels: Vec<&str> = crumbs.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(labels, ["/", "test.zip", "sub"]);
    assert_eq!((crumbs[0].plugin, crumbs[0].path.as_str()), (LOCAL, "/"));
    assert_eq!((crumbs[1].plugin, crumbs[1].path.as_str()), (archive, "/"));
    assert_eq!(crumbs[2].display, "/test.zip:/sub");

    // Editing the path: the folders of a folder typed are asked for, and
    // given to the tab.
    app.panel_mut(0).edit_path();
    app.list_path_names(0, app.panel(0).plugin, "/".into());
    finish_requests(&mut app);
    let edit = app.panel_mut(0).path_edit.as_mut().unwrap();
    edit.text = "/a".into();
    edit.typed();
    assert_eq!(edit.suggestions("/", "/sub"), ["archive-item"]);

    // The separator after the local folder: its folders, from the plugin
    // the archive is in.
    app.panel_mut(0).folder_menu = Some(crate::crumbs::FolderMenu { plugin: LOCAL, dir: "/".into(), names: None, resize: false, picked: None });
    app.list_path_names(0, LOCAL, "/".into());
    finish_requests(&mut app);
    assert_eq!(app.panel(0).folder_menu.as_ref().unwrap().names.as_deref(), Some(&["local-item".to_owned()][..]));

    // The local folder's crumb: out of the archive.
    app.panel_mut(0).path_edit = None;
    app.go_to_crumb(0, crumbs[0].plugin, crumbs[0].path.clone(), Some(crumbs[1].name.clone()));
    finish_requests(&mut app);
    assert_eq!(app.panel(0).plugin, LOCAL);
    assert_eq!(app.panel(0).listing.path, "/");
}

#[test]
fn pending_archive_open_is_visible_and_can_be_cancelled() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    let uid = app.panel(0).uid;
    let flag = Arc::new(AtomicBool::new(false));
    app.mounting.insert(uid, Mounting {
        cancelled: flag.clone(), name: "archive.zip".into(), cursor: app.panel(0).cursor_name(), started: Instant::now(),
    });
    assert!(app.tasks().iter().any(|task| task.id == TaskId::Mount(uid) && task.path.ends_with("archive.zip")));
    let output = ctx.run_ui(egui::RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1000.0, 600.0))),
        ..Default::default()
    }, |ui| {
        app.status_bar(ui);
        app.panel_mut(0).show(ui, 0, None, None, true, true, true, &Theme::light());
    });
    let texts: Vec<_> = output.shapes.iter().filter_map(|shape| match &shape.shape {
        egui::Shape::Text(text) => Some(text.galley.job.text.as_str()),
        _ => None,
    }).collect();
    assert!(texts.contains(&"Opening…"));
    assert!(texts.iter().any(|text| text.contains("Opening archive.zip") && text.contains("Esc to cancel")));
    output.drop_without_applying_deltas();

    ctx.run_ui(egui::RawInput {
        events: vec![egui::Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }],
        ..Default::default()
    }, |_| app.handle_keys(&ctx)).drop_without_applying_deltas();
    assert!(flag.load(Ordering::Acquire));
    assert!(!app.mounting.contains_key(&uid));

    let another = Arc::new(AtomicBool::new(false));
    app.mounting.insert(uid, Mounting {
        cancelled: another.clone(), name: "archive.zip".into(), cursor: app.panel(0).cursor_name(), started: Instant::now(),
    });
    app.cancel_task(TaskId::Mount(uid));
    assert!(another.load(Ordering::Acquire));
    assert!(!app.mounting.contains_key(&uid));
}

#[test]
fn cursor_movement_cancels_even_a_completed_archive_open() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    app.panel_mut(0).move_cursor(Move::End);
    let uid = app.panel(0).uid;
    let original_cursor = app.panel(0).cursor_name();
    let flag = Arc::new(AtomicBool::new(false));
    app.mounting.insert(uid, Mounting {
        cancelled: flag.clone(), name: "archive.zip".into(), cursor: original_cursor.clone(), started: Instant::now(),
    });
    let parent = MountParent { plugin: LOCAL, dir: app.panel(0).listing.path.clone(), name: "archive.zip".into(), display: "/archive.zip".into(), depth: 1, revision: None, command: None };
    app.mount_tx.send(MountResult { uid, parent, head: Vec::new(), provider: "zip".into(), cancelled: flag.clone(), result: Ok(fixture_host("archive")) }).unwrap();
    let key = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
    ctx.run_ui(egui::RawInput { events: vec![key(Key::Home), key(Key::End)], ..Default::default() }, |_| {
        app.process_events();
        app.handle_keys(&ctx);
        app.cancel_moved_mounts();
        app.finish_mounts();
    }).drop_without_applying_deltas();
    assert_eq!(app.panel(0).cursor_name(), original_cursor);
    assert!(flag.load(Ordering::Acquire));
    assert_eq!(app.panel(0).plugin, LOCAL);
    assert_eq!(app.hosts.len(), 6);

}

#[test]
fn archive_completion_waits_for_a_pending_panel_click() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    app.panel_mut(0).move_cursor(Move::End);
    app.panel_mut(0).last_rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 400.0));
    let uid = app.panel(0).uid;
    let flag = Arc::new(AtomicBool::new(false));
    app.mounting.insert(uid, Mounting {
        cancelled: flag.clone(), name: "archive.zip".into(), cursor: app.panel(0).cursor_name(), started: Instant::now(),
    });
    let parent = MountParent { plugin: LOCAL, dir: app.panel(0).listing.path.clone(), name: "archive.zip".into(), display: "/archive.zip".into(), depth: 1, revision: None, command: None };
    app.mount_tx.send(MountResult { uid, parent, head: Vec::new(), provider: "zip".into(), cancelled: flag.clone(), result: Ok(fixture_host("archive")) }).unwrap();
    let pos = pos2(20.0, 20.0);
    let button = |pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    ctx.run_ui(egui::RawInput { events: vec![egui::Event::PointerMoved(pos), button(true)], ..Default::default() }, |_| {
        app.finish_mounts_after_input(&ctx);
    }).drop_without_applying_deltas();
    assert!(app.mounting.contains_key(&uid));
    assert_eq!(app.panel(0).plugin, LOCAL);
    ctx.run_ui(egui::RawInput { events: vec![button(false)], ..Default::default() }, |_| {
        app.panel_mut(0).move_cursor(Move::Home);
        app.cancel_moved_mounts();
        app.finish_mounts_after_input(&ctx);
    }).drop_without_applying_deltas();
    assert!(flag.load(Ordering::Acquire));
    assert_eq!(app.panel(0).plugin, LOCAL);
    assert_eq!(app.hosts.len(), 6);

    let next = Arc::new(AtomicBool::new(false));
    app.mounting.insert(uid, Mounting {
        cancelled: next.clone(), name: "archive.zip".into(), cursor: app.panel(0).cursor_name(), started: Instant::now(),
    });
    let parent = MountParent { plugin: LOCAL, dir: app.panel(0).listing.path.clone(), name: "archive.zip".into(), display: "/archive.zip".into(), depth: 1, revision: None, command: None };
    app.mount_tx.send(MountResult { uid, parent, head: Vec::new(), provider: "zip".into(), cancelled: next, result: Ok(fixture_host("archive")) }).unwrap();
    ctx.run_ui(egui::RawInput { events: vec![button(true)], ..Default::default() }, |_| {
        app.finish_mounts_after_input(&ctx);
    }).drop_without_applying_deltas();
    assert_eq!(app.panel(0).plugin, LOCAL);
    ctx.run_ui(egui::RawInput { events: vec![button(false)], ..Default::default() }, |_| {
        app.finish_mounts_after_input(&ctx);
    }).drop_without_applying_deltas();
    assert_ne!(app.panel(0).plugin, LOCAL);
}

#[test]
fn extracts_archives_into_folders_of_their_own() {
    use crate::extract::{extract, Extract, Outcome};
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.zip");
    std::fs::write(&a, zip_data(&[("x/", b""), ("x/1.txt", b"one"), ("x/2.txt", b"two"), ("top.txt", b"top")])).unwrap();
    let one = dir.path().join("notes.zip");
    std::fs::write(&one, zip_data(&[("only.txt", b"only")])).unwrap();
    let dst = dir.path().join("out");
    std::fs::create_dir_all(dst.join("a")).unwrap();
    std::fs::write(dst.join("a").join("top.txt"), b"old").unwrap();
    // The real local plugin: its separator is the system's (`\\` on
    // Windows), as the paths here are.
    let host = Arc::new(fixture_host("local-files"));
    // `answers`: to the questions in order, with whether for the rest too.
    // Returns the names asked about as well.
    let run = |archives: &[&std::path::Path], dst: &std::path::Path, own_folder, answers: &[(&str, bool)]| {
        let (tx, rx) = std::sync::mpsc::channel();
        for (i, (choice, all)) in answers.iter().enumerate() {
            tx.send((i as u64 + 1, choice.to_string(), *all)).unwrap();
        }
        let outcome = std::sync::Mutex::new(Outcome::default());
        let request = Extract {
            id: 1,
            source: host.clone(),
            archives: archives.iter().map(|a| a.to_str().unwrap().to_owned()).collect(),
            destination: host.clone(),
            dst: dst.to_str().unwrap().to_owned(),
            own_folder,
            answers: rx,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let progress = std::sync::Mutex::new(Vec::new());
        extract(&request, &outcome, |r| progress.lock().unwrap().push(r)).unwrap();
        let sent = progress.into_inner().unwrap();
        assert!(matches!(sent.last(), Some(Response::Progress { done, total: Some(total), .. }) if done == total));
        let asked: Vec<String> = sent.iter().filter_map(|r| if let Response::Ask { name, .. } = r { Some(name.clone()) } else { None }).collect();
        (outcome.into_inner().unwrap(), asked)
    };
    let read = |p: std::path::PathBuf| std::fs::read_to_string(p).unwrap();
    // Into a folder named after it (there already: extracted into,
    // its file skipped when asked); one item: straight in.
    let (outcome, asked) = run(&[&a, &one], &dst, true, &[("skip", false)]);
    assert_eq!(asked, ["top.txt"]);
    assert_eq!(outcome, Outcome { files: 3, replaced: 0, skipped: 1, links: 0, first: Some("a".into()) });
    assert_eq!(read(dst.join("a").join("x").join("1.txt")), "one");
    assert_eq!(read(dst.join("a").join("x").join("2.txt")), "two");
    assert_eq!(read(dst.join("a").join("top.txt")), "old");
    assert_eq!(read(dst.join("only.txt")), "only");
    assert!(!dst.join("notes").exists());
    // Overwrite for the rest: asked once, all of them replaced.
    let (outcome, asked) = run(&[&a], &dst, true, &[("overwrite", true)]);
    assert_eq!(asked.len(), 1);
    assert_eq!((outcome.files, outcome.replaced, outcome.skipped), (3, 3, 0));
    assert_eq!(read(dst.join("a").join("top.txt")), "top");
    // If older: only what is older than the archive's.
    std::fs::write(dst.join("a").join("top.txt"), b"mine").unwrap();
    let (outcome, _) = run(&[&a], &dst, true, &[("overwrite_older", true)]);
    assert_eq!((outcome.files, outcome.skipped), (0, 3));
    assert_eq!(read(dst.join("a").join("top.txt")), "mine");
    // A folder in the way stays, whatever was answered.
    std::fs::remove_file(dst.join("only.txt")).unwrap();
    std::fs::create_dir(dst.join("only.txt")).unwrap();
    let (outcome, _) = run(&[&a, &one], &dst, true, &[("overwrite", true)]);
    assert_eq!((outcome.replaced, outcome.skipped), (3, 1));
    assert!(dst.join("only.txt").is_dir());
    let (_, asked) = run(&[&one], &dst, true, &[("skip", false)]);
    assert_eq!(asked, ["only.txt"]);
    // Not into a folder of its own: straight in, nothing asked.
    let flat = dir.path().join("flat");
    std::fs::create_dir(&flat).unwrap();
    let (outcome, asked) = run(&[&a], &flat, false, &[]);
    assert!(asked.is_empty());
    assert_eq!((outcome.files, outcome.first.as_deref()), (3, Some("top.txt")));
    assert_eq!(read(flat.join("x").join("2.txt")), "two");
    assert_eq!(read(flat.join("top.txt")), "top");
    // Not an archive: said, and nothing written.
    let plain = dir.path().join("plain.bin");
    std::fs::write(&plain, b"plain").unwrap();
    let empty = dir.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let request = Extract {
        id: 2,
        source: host.clone(),
        archives: vec![plain.to_str().unwrap().to_owned()],
        destination: host.clone(),
        dst: empty.to_str().unwrap().to_owned(),
        own_folder: true,
        answers: std::sync::mpsc::channel().1,
        cancelled: Arc::new(AtomicBool::new(false)),
    };
    let error = extract(&request, &std::sync::Mutex::default(), |_| {}).unwrap_err();
    assert!(error.to_string().starts_with("plain.bin: "), "{error}");
    assert_eq!(std::fs::read_dir(&empty).unwrap().count(), 0);
}

#[test]
fn extracting_to_a_plugin_asks_about_a_file_there_and_replaces_it_as_it_is() {
    use crate::extract::{extract, Extract, Outcome};
    let dir = tempfile::tempdir().unwrap();
    let zip = dir.path().join("a.zip");
    // A plugin with one file, whatever the path. Its listings show
    // "notes.txt"; "unlisted.txt" is found there only by the write.
    let stored = dir.path().join("stored");
    let store = Arc::new(archive_fixture_host(&stored));
    let choices = [("skip", "old"), ("overwrite_older", "old"), ("overwrite", "new")];
    for ((choice, text), listed) in choices.into_iter().flat_map(|c| [(c, true), (c, false)]) {
        std::fs::write(&stored, b"old").unwrap();
        std::fs::write(&zip, zip_data(&[(if listed { "notes.txt" } else { "unlisted.txt" }, b"new")])).unwrap();
        let (tx, answers) = std::sync::mpsc::channel();
        tx.send((1, choice.to_owned(), false)).unwrap();
        let request = Extract {
            id: 1,
            source: Arc::new(fixture_host("local-files")),
            archives: vec![zip.to_str().unwrap().to_owned()],
            destination: store.clone(),
            dst: "/".into(),
            own_folder: true,
            answers,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let outcome = std::sync::Mutex::new(Outcome::default());
        let asked = std::sync::Mutex::new(Vec::new());
        extract(&request, &outcome, |r| if let Response::Ask { dst, .. } = r { asked.lock().unwrap().push(dst.is_some()) }).unwrap();
        assert_eq!(*asked.lock().unwrap(), [listed], "{choice}");
        assert_eq!(std::fs::read_to_string(&stored).unwrap(), text, "{choice}, listed: {listed}");
        assert_eq!(outcome.into_inner().unwrap().replaced, u64::from(text == "new"));
    }
}

#[test]
fn alt_f9_extracts_into_the_other_panel_with_the_cursor_on_the_result() {
    let temp = tempfile::tempdir().unwrap();
    let (from, to) = (temp.path().join("from"), temp.path().join("to"));
    std::fs::create_dir_all(&from).unwrap();
    std::fs::create_dir_all(&to).unwrap();
    std::fs::write(from.join("site.zip"), zip_data(&[("index.html", b"<p>"), ("css/a.css", b"a{}")])).unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, from.to_str().unwrap().into(), None);
    app.navigate(1, to.to_str().unwrap().into(), None);
    finish_requests(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("site.zip").unwrap() + usize::from(panel.has_up());
    app.active = 0;
    app.start_extract(&ctx);
    assert_eq!(app.ops.len(), 1);
    assert_eq!(app.ops[0].dlg.dest.as_ref().unwrap().dir, to.to_str().unwrap());
    assert_eq!(app.ops[0].dlg.extract.as_ref().unwrap().folder.as_deref(), Some("site"));
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops.is_empty(), "done");
    assert_eq!(std::fs::read(to.join("site").join("css").join("a.css")).unwrap(), b"a{}");
    assert_eq!(app.toast.as_ref().unwrap().0, "Extracted “site.zip”: 2 files");
    finish_requests(&mut app);
    assert_eq!(app.panel(1).cursor_name().as_deref(), Some("site"));
    // Again: asks about the files there; stopped, or answered.
    let css = to.join("site").join("css").join("a.css");
    std::fs::write(&css, b"mine").unwrap();
    let until_asked = |app: &mut XcmdApp| {
        app.active = 0;
        app.start_extract(&ctx);
        app.op_action(0, OpAction::Start);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            app.process_events();
            if let Stage::Asking(q) = &app.ops[0].dlg.stage {
                assert!(q.src.is_some() && q.dst.is_some());
                return q.q;
            }
            assert!(Instant::now() < deadline, "not asked");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    until_asked(&mut app);
    app.op_action(0, OpAction::Stop);
    finish_requests(&mut app);
    assert!(app.ops.is_empty());
    assert_eq!(std::fs::read(&css).unwrap(), b"mine");
    let q = until_asked(&mut app);
    app.op_action(0, OpAction::Answer { q, choice: "overwrite".into(), all: true });
    finish_requests(&mut app);
    assert!(app.ops.is_empty(), "done");
    assert_eq!(std::fs::read(&css).unwrap(), b"a{}");
    assert_eq!(app.toast.as_ref().unwrap().0, "Extracted “site.zip”: 2 files (2 overwritten)");
    finish_requests(&mut app);
    // Folders aren't archives.
    let panel = app.panel_mut(1);
    panel.cursor = panel.listing.position_of("site").unwrap() + usize::from(panel.has_up());
    app.active = 1;
    app.start_extract(&ctx);
    assert!(app.ops.is_empty());
}

#[test]
fn alt_f5_adds_to_an_archive_that_is_there_and_refuses_names_it_has() {
    let temp = tempfile::tempdir().unwrap();
    let (from, to) = (temp.path().join("from"), temp.path().join("to"));
    std::fs::create_dir_all(from.join("docs")).unwrap();
    std::fs::create_dir_all(&to).unwrap();
    std::fs::write(from.join("notes.txt"), b"n").unwrap();
    std::fs::write(from.join("docs").join("a.txt"), b"a").unwrap();
    std::fs::write(to.join("site.zip"), zip_data(&[("index.html", b"<p>")])).unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, from.to_str().unwrap().into(), None);
    app.navigate(1, to.to_str().unwrap().into(), None);
    finish_requests(&mut app);
    let to_dir = app.panel(1).listing.path.clone();
    let panels = app.sides.iter().flat_map(|side| side.tabs.iter());
    assert_eq!(pack::archive_there(true, panels, LOCAL, &to_dir, "site.zip"), Some(true));
    assert_eq!(pack::archive_there(true, std::iter::empty(), LOCAL, &to_dir, "other.zip"), Some(false));
    // Not local: a tab showing the folder says.
    let panels = app.sides.iter().flat_map(|side| side.tabs.iter());
    assert_eq!(pack::archive_there(false, panels, LOCAL, &to_dir, "site.zip"), Some(true));
    assert_eq!(pack::archive_there(false, std::iter::empty(), LOCAL, &to_dir, "site.zip"), None);

    let pack_into_site = |app: &mut XcmdApp| {
        app.panel_mut(0).selected = ["docs", "notes.txt"].map(String::from).into();
        app.active = 0;
        app.start_pack(&ctx);
        assert_eq!(app.ops.len(), 1);
        let deadline = Instant::now() + Duration::from_secs(20);
        while app.ops[0].dlg.pack.as_ref().unwrap().loading() {
            assert!(Instant::now() < deadline, "the plugins didn't say what they make");
            app.receive_pack_formats();
            std::thread::sleep(Duration::from_millis(10));
        }
        let o = &mut app.ops[0];
        o.dlg.dest.as_mut().unwrap().name = Some("site.zip".into());
        let pack = o.dlg.pack.as_mut().unwrap();
        pack.typed("site.zip");
        pack.adding = true; // as the window finds it there
        app.op_action(0, OpAction::Start);
        finish_requests(app);
    };
    let entries = || {
        let mut paths: Vec<String> = xcmd_plugin_zip::open(std::fs::File::open(to.join("site.zip")).unwrap()).unwrap()
            .entries().filter(|e| !e.directory).map(|e| e.path.clone()).collect();
        paths.sort();
        paths
    };

    pack_into_site(&mut app);
    assert!(app.ops.is_empty(), "done");
    assert_eq!(app.toast.as_ref().unwrap().0, "Added 2 items to “site.zip”");
    assert_eq!(entries(), ["docs/a.txt", "index.html", "notes.txt"]);

    // Again: they're there now; nothing is added, and the window says why.
    pack_into_site(&mut app);
    assert_eq!(app.ops.len(), 1);
    let error = app.ops[0].dlg.dest.as_ref().unwrap().error.clone().unwrap_or_default();
    assert_eq!(error, "Already in the archive: docs, notes.txt");
    assert_eq!(entries(), ["docs/a.txt", "index.html", "notes.txt"]);
}

/// Waits until the Pack window knows the formats the plugins make.
fn wait_for_pack_formats(app: &mut XcmdApp) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.ops[0].dlg.pack.as_ref().unwrap().loading() {
        assert!(Instant::now() < deadline, "the plugins didn't say what they make");
        app.receive_pack_formats();
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn alt_shift_f5_moves_items_into_an_archive_and_never_into_themselves() {
    let temp = tempfile::tempdir().unwrap();
    let (from, to) = (temp.path().join("from"), temp.path().join("to"));
    std::fs::create_dir_all(from.join("docs")).unwrap();
    std::fs::create_dir_all(&to).unwrap();
    std::fs::write(from.join("notes.txt"), b"n").unwrap();
    std::fs::write(from.join("docs").join("a.txt"), b"a").unwrap();
    std::fs::write(from.join("keep.txt"), b"k").unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, from.to_str().unwrap().into(), None);
    app.navigate(1, from.join("docs").to_str().unwrap().into(), None);
    finish_requests(&mut app);
    // Skip from an earlier Pack: not used when moving.
    app.pack_skip = "docs/".into();
    let select = |app: &mut XcmdApp| {
        app.panel_mut(0).selected = ["docs", "notes.txt"].map(String::from).into();
        app.active = 0;
    };

    // Into a folder that goes with them: refused, nothing written or deleted.
    select(&mut app);
    app.start_pack_as(&ctx, true);
    wait_for_pack_formats(&mut app);
    assert_eq!(app.ops[0].dlg.pack.as_ref().unwrap().moving, Some(true));
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert_eq!(app.ops.len(), 1, "back to the form");
    let error = app.ops[0].dlg.dest.as_ref().unwrap().error.clone().unwrap_or_default();
    assert!(error.contains("inside a source item"), "{error}");
    assert!(from.join("notes.txt").exists() && from.join("docs").join("a.txt").exists());
    assert_eq!(std::fs::read_dir(from.join("docs")).unwrap().count(), 1, "no archive in docs");
    app.ops.clear();

    // Into the other folder: packed, then the originals go.
    app.navigate(1, to.to_str().unwrap().into(), None);
    finish_requests(&mut app);
    select(&mut app);
    app.start_pack_as(&ctx, true);
    wait_for_pack_formats(&mut app);
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops.is_empty(), "done");
    assert_eq!(app.toast.as_ref().unwrap().0, "Moved 2 items into “from.zip”");
    let mut paths: Vec<String> = xcmd_plugin_zip::open(std::fs::File::open(to.join("from.zip")).unwrap()).unwrap()
        .entries().filter(|e| !e.directory).map(|e| e.path.clone()).collect();
    paths.sort();
    assert_eq!(paths, ["docs/a.txt", "notes.txt"], "Skip wasn't used");
    assert!(!from.join("notes.txt").exists() && !from.join("docs").exists(), "the originals went");
    assert!(from.join("keep.txt").exists(), "what wasn't selected stays");
    finish_requests(&mut app);
    assert!(app.panel(0).listing.row_by_name("notes.txt").is_none());
    assert_eq!(app.pack_skip, "docs/", "kept for packing");
}

#[test]
fn alt_f5_packs_each_item_into_its_own_archive() {
    let temp = tempfile::tempdir().unwrap();
    let (from, to) = (temp.path().join("from"), temp.path().join("to"));
    std::fs::create_dir_all(from.join("docs")).unwrap();
    std::fs::create_dir_all(&to).unwrap();
    std::fs::write(from.join("docs").join("a.txt"), b"a").unwrap();
    std::fs::write(from.join("notes.txt"), b"n").unwrap();
    std::fs::write(from.join("readme.md"), b"r").unwrap();
    std::fs::write(to.join("notes.zip"), zip_data(&[("old.txt", b"o")])).unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, from.to_str().unwrap().into(), None);
    app.navigate(1, to.to_str().unwrap().into(), None);
    finish_requests(&mut app);
    let entries = |name: &str| {
        let mut paths: Vec<String> = xcmd_plugin_zip::open(std::fs::File::open(to.join(name)).unwrap()).unwrap()
            .entries().filter(|e| !e.directory).map(|e| e.path.clone()).collect();
        paths.sort();
        paths
    };
    // Opens Pack for `names`, each into its own archive (of `format`).
    let pack_each = |app: &mut XcmdApp, names: &[&str], format: &str, flatten: bool, moving: bool| {
        app.panel_mut(0).selected = names.iter().map(|n| n.to_string()).collect();
        app.active = 0;
        app.start_pack_as(&ctx, moving);
        wait_for_pack_formats(app);
        let o = &mut app.ops[0];
        let pack = o.dlg.pack.as_mut().unwrap();
        pack.each = Some(true);
        pack.set_each(&mut o.dlg.dest.as_mut().unwrap().name);
        let i = pack.extensions().iter().position(|(ext, _)| ext == format).unwrap();
        pack.choose_format(i);
        pack.flatten = flatten;
        app.op_action(0, OpAction::Start);
        finish_requests(app);
    };

    pack_each(&mut app, &["docs", "notes.txt", "readme.md"], "zip", true, false);
    assert!(app.ops.is_empty(), "done");
    assert_eq!(app.toast.as_ref().unwrap().0, "Packed 3 items into 3 archives");
    assert_eq!(entries("docs.zip"), ["a.txt"], "without the top folder");
    assert_eq!(entries("notes.zip"), ["notes.txt", "old.txt"], "added to the one there");
    assert_eq!(entries("readme.zip"), ["readme.md"]);

    // Moving, each into a TAR of its own: each original goes once its
    // archive is written.
    pack_each(&mut app, &["notes.txt", "readme.md"], "tar", false, true);
    assert!(app.ops.is_empty(), "done");
    assert_eq!(app.toast.as_ref().unwrap().0, "Moved 2 items into 2 archives");
    assert!(to.join("notes.tar").is_file() && to.join("readme.tar").is_file());
    assert!(!from.join("notes.txt").exists() && !from.join("readme.md").exists());
    assert!(from.join("docs").exists(), "not selected");
}

#[test]
fn mounts_local_and_nested_zip_sources() {
    let inner = zip_data(&[("file.txt", b"nested")]);
    let outer = zip_data(&[("inner.zip", &inner)]);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("outer.zip");
    std::fs::write(&file, outer).unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let dir_name = dir.path().to_str().unwrap().to_owned();
    app.navigate(0, dir_name.clone(), None);
    finish_requests(&mut app);
    let zip = container_provider("outer.zip").unwrap();
    app.enter_container_with_command(0, file.to_str().unwrap().into(), dir_name, "outer.zip".into(), zip, zip_fixture_command());
    finish_mount(&mut app);
    assert!(app.panel(0).listing.row_by_name("inner.zip").is_some());
    assert_eq!(app.panel(0).tab_label(), "outer.zip");
    app.sync_tabs_setting();
    assert_eq!(app.settings.tabs[0][0].plugin, "local.files");
    assert_eq!(app.settings.tabs[0][0].path, dir.path().to_str().unwrap());
    let parent = app.panel(0).plugin;
    app.enter_container_with_command(0, "/inner.zip".into(), "/".into(), "inner.zip".into(), zip, zip_fixture_command());
    finish_mount(&mut app);
    assert!(app.panel(0).listing.row_by_name("file.txt").is_some());
    assert!(app.panel(0).display_path().contains("outer.zip:/inner.zip:/"));
    app.go_up(0);
    finish_requests(&mut app);
    assert_eq!(app.panel(0).plugin, parent);
    assert!(app.panel(0).listing.row_by_name("inner.zip").is_some());
}

#[test]
fn ctrl_page_down_detects_extensions_and_signature_including_nested_archives() {
    let inner = zip_data(&[("readme.txt", b"hello")]);
    let outer = zip_data(&[("inner.data", &inner)]);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("archive.JAR"), &outer).unwrap();
    std::fs::write(dir.path().join("mystery.bin"), &outer).unwrap();
    std::fs::write(dir.path().join("plain.bin"), b"plain").unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, dir.path().to_str().unwrap().into(), None);
    finish_requests(&mut app);
    for name in ["archive.JAR", "mystery.bin"] {
        let panel = app.panel_mut(0);
        panel.cursor = panel.listing.position_of(name).unwrap() + usize::from(panel.has_up());
        app.open_container_at_cursor(0);
        finish_mount(&mut app);
        assert!(app.panel(0).listing.row_by_name("inner.data").is_some());
        let panel = app.panel_mut(0);
        panel.cursor = panel.listing.position_of("inner.data").unwrap() + usize::from(panel.has_up());
        app.open_container_at_cursor(0);
        finish_mount(&mut app);
        assert!(app.panel(0).listing.row_by_name("readme.txt").is_some());
        app.go_up(0);
        finish_requests(&mut app);
        app.go_up(0);
        finish_requests(&mut app);
    }
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("plain.bin").unwrap() + usize::from(panel.has_up());
    app.open_container_at_cursor(0);
    finish_mount(&mut app);
    assert_eq!(app.panel(0).plugin, LOCAL);
}

#[test]
fn ctrl_page_down_detects_tar_by_offset_signature() {
    let mut bytes = Vec::new();
    {
        let mut archive = tar::Builder::new(&mut bytes);
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o644);
        header.set_size(5);
        archive.append_data(&mut header, "hello.txt", &b"hello"[..]).unwrap();
        archive.finish().unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("mystery.bin");
    std::fs::write(&archive, bytes).unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, dir.path().to_str().unwrap().into(), None);
    finish_requests(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("mystery.bin").unwrap() + usize::from(panel.has_up());
    app.open_container_at_cursor(0);
    finish_mount(&mut app);
    assert!(app.panel(0).listing.row_by_name("hello.txt").is_some());

    let hosts = [Some(fixture_host("local")), Some(archive_fixture_host(&archive)), None];
    let mut remote = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    remote.select_plugin_place(0, S3, "/".into(), false);
    finish_requests(&mut remote);
    let panel = remote.panel_mut(0);
    panel.cursor = panel.listing.position_of("notes.txt").unwrap() + usize::from(panel.has_up());
    remote.open_container_at_cursor(0);
    finish_mount(&mut remote);
    assert!(remote.panel(0).listing.row_by_name("hello.txt").is_some());
}

#[test]
fn ctrl_page_down_detects_remote_archive_by_signature() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("remote");
    let log = dir.path().join("reads.log");
    std::fs::write(&archive, zip_data(&[("readme.txt", b"remote")])).unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(archive_fixture_host_with_log(&archive, Some(&log))), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.select_plugin_place(0, S3, "/".into(), false);
    finish_requests(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("notes.txt").unwrap() + usize::from(panel.has_up());
    app.open_container_at_cursor(0);
    finish_mount(&mut app);
    assert!(app.panel(0).listing.row_by_name("readme.txt").is_some());
    assert!(std::fs::read_to_string(log).unwrap().lines().any(|line| !line.ends_with(" 0")));
}

#[test]
fn remote_zip_browsing_reads_ranges_and_edit_stages_the_pinned_archive() {
    use xcmd_core::view::source::ByteSource;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("remote.zip");
    let log = dir.path().join("reads.log");
    let filler = vec![37; 4 * 1024 * 1024];
    let bytes = zip_data(&[("readme.txt", b"hello"), ("large.bin", &filler)]);
    std::fs::write(&file, &bytes).unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(archive_fixture_host_with_log(&file, Some(&log))), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.select_plugin_place(0, S3, "/".into(), false);
    finish_requests(&mut app);
    app.enter_container_with_command(0, "/remote.zip".into(), "/".into(), "remote.zip".into(), container_provider("remote.zip").unwrap(), zip_fixture_command());
    finish_mount(&mut app);
    assert!(app.panel(0).listing.row_by_name("readme.txt").is_some());
    let transferred = || -> u64 {
        std::fs::read_to_string(&log).unwrap().lines()
            .map(|line| line.split_whitespace().nth(1).unwrap().parse::<u64>().unwrap())
            .sum()
    };
    assert!(transferred() < bytes.len() as u64 / 5);
    let host = app.hosts[app.panel(0).plugin].as_ref().unwrap().clone();
    let readers: Vec<_> = (0..4).map(|_| {
        let host = host.clone();
        std::thread::spawn(move || {
            let mut source = PluginFile::open(host, "/readme.txt".into(), Arc::new(AtomicBool::new(false))).unwrap();
            let mut data = [0; 5];
            source.read_at(0, &mut data).unwrap();
            data
        })
    }).collect();
    for reader in readers { assert_eq!(&reader.join().unwrap(), b"hello"); }
    assert!(transferred() < bytes.len() as u64 / 5);

    app.start_new_folder(&ctx);
    app.submit_prompt(0, "added".into());
    finish_requests(&mut app);
    assert!(app.prompts.is_empty());
    assert!(transferred() >= bytes.len() as u64);
    let archive = xcmd_plugin_zip::open(std::fs::File::open(&file).unwrap()).unwrap();
    assert!(archive.entries().any(|entry| entry.path == "added" && entry.directory));
}

#[test]
fn remote_zip_range_reads_and_edit_reject_a_changed_source() {
    use xcmd_core::view::source::ByteSource;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("remote.zip");
    let filler = vec![5; 2 * 1024 * 1024];
    std::fs::write(&file, zip_data(&[("readme.txt", b"hello"), ("large.bin", &filler)])).unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(archive_fixture_host(&file)), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.select_plugin_place(0, S3, "/".into(), false);
    finish_requests(&mut app);
    app.enter_container_with_command(0, "/remote.zip".into(), "/".into(), "remote.zip".into(), container_provider("remote.zip").unwrap(), zip_fixture_command());
    finish_mount(&mut app);
    let changed = zip_data(&[("external.txt", b"changed")]);
    std::fs::write(&file, &changed).unwrap();
    let host = app.hosts[app.panel(0).plugin].as_ref().unwrap().clone();
    let mut source = PluginFile::open(host, "/readme.txt".into(), Arc::new(AtomicBool::new(false))).unwrap();
    assert!(source.read_at(0, &mut [0; 5]).is_err());
    app.start_new_folder(&ctx);
    app.submit_prompt(0, "conflict".into());
    finish_requests(&mut app);
    assert_eq!(std::fs::read(&file).unwrap(), changed);
    assert!(!app.prompts.is_empty());
}

#[test]
fn cancelling_a_remote_zip_mount_interrupts_an_inflight_read() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("remote.zip");
    let log = dir.path().join("reads.log");
    std::fs::write(&file, zip_data(&[("readme.txt", b"hello")])).unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture"]);
    command.env("XCMD_TEST_PLUGIN", "archive-store");
    command.env("XCMD_TEST_ARCHIVE", &file);
    command.env("XCMD_TEST_ARCHIVE_READ_LOG", &log);
    command.env("XCMD_TEST_ARCHIVE_SLOW", "1");
    let remote = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(remote), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.select_plugin_place(0, S3, "/".into(), false);
    finish_requests(&mut app);
    app.enter_container_with_command(0, "/remote.zip".into(), "/".into(), "remote.zip".into(), container_provider("remote.zip").unwrap(), zip_fixture_command());
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if std::fs::read_to_string(&log).is_ok_and(|content| content.lines().any(|line| !line.ends_with(" 0"))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(std::fs::read_to_string(&log).unwrap().lines().any(|line| !line.ends_with(" 0")));
    let uid = app.panel(0).uid;
    app.mounting[&uid].cancelled.store(true, Ordering::Release);
    let start = Instant::now();
    finish_mount(&mut app);
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(app.panel(0).plugin, S3);

    // The cancelled mount's range worker still holds the remote host while
    // its slow read unwinds. Wait for it to let go so dropping the last
    // handle kills the fixture process before the test exits; otherwise
    // the child outlives the test holding its stderr (nextest: LEAK).
    let remote = app.hosts[S3].clone().unwrap();
    drop(app);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Arc::strong_count(&remote) > 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(remote);
}

#[test]
fn writes_nested_local_zip_without_retaining_the_original() {
    let inner = zip_data(&[("file.txt", b"nested")]);
    let original = zip_data(&[("inner.zip", &inner)]);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("outer.zip");
    std::fs::write(&file, &original).unwrap();
    let ctx = egui::Context::default();
    let local = fixture_host("local-files");
    let hosts = [Some(local), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let directory = dir.path().to_str().unwrap().to_owned();
    app.navigate(0, directory.clone(), None);
    finish_requests(&mut app);
    let zip = container_provider("outer.zip").unwrap();
    app.enter_container_with_command(0, file.to_str().unwrap().into(), directory, "outer.zip".into(), zip, zip_fixture_command());
    finish_mount(&mut app);
    app.enter_container_with_command(0, "/inner.zip".into(), "/".into(), "inner.zip".into(), zip, zip_fixture_command());
    finish_mount(&mut app);
    app.start_new_folder(&ctx);
    app.submit_prompt(0, "folder".into());
    finish_requests(&mut app);
    assert!(app.prompts.is_empty());
    assert!(app.panel(0).listing.row_by_name("folder").is_some());
    let outer = xcmd_plugin_zip::open(std::fs::File::open(&file).unwrap()).unwrap();
    let mut data = Vec::new();
    outer.read_file("inner.zip", &mut data, 1_000_000).unwrap();
    let inner = xcmd_plugin_zip::open(std::io::Cursor::new(data)).unwrap();
    assert!(inner.entries().any(|entry| entry.path == "folder" && entry.directory));
    assert_no_move_or_archive_staging(dir.path());
}

#[test]
fn rewrites_and_remounts_the_selected_container_provider() {
    static OTHER: ContainerProvider = ContainerProvider { key: "other" };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("archive.other");
    let log = dir.path().join("provider.log");
    std::fs::write(&file, zip_data(&[("file.txt", b"data")])).unwrap();
    let ctx = egui::Context::default();
    let mut app = XcmdApp::with_hosts(
        &ctx, Settings::default(), Restorer::new(None, false),
        [Some(fixture_host("local-files")), None, None], [None, None, None],
    );
    let directory = dir.path().to_str().unwrap().to_owned();
    app.navigate(0, directory.clone(), None);
    finish_requests(&mut app);
    let mut command = zip_fixture_command();
    command.env("XCMD_TEST_CONTAINER_LOG", &log);
    app.enter_container_with_command(0, file.to_str().unwrap().into(), directory, "archive.other".into(), &OTHER, command);
    finish_mount(&mut app);
    app.start_new_folder(&ctx);
    app.submit_prompt(0, "folder".into());
    finish_requests(&mut app);
    assert!(app.panel(0).listing.row_by_name("folder").is_some());
    assert_eq!(app.plugin_keys[app.panel(0).plugin], "other");
    assert_eq!(std::fs::read_to_string(log).unwrap().lines().count(), 2);
}

#[test]
fn rewrites_each_provider_in_a_mixed_nested_chain() {
    static OUTER: ContainerProvider = ContainerProvider { key: "outer" };
    static INNER: ContainerProvider = ContainerProvider { key: "inner" };
    let dir = tempfile::tempdir().unwrap();
    let outer = dir.path().join("outer.bin");
    let outer_log = dir.path().join("outer.log");
    let inner_log = dir.path().join("inner.log");
    let inner = zip_data(&[("file.txt", b"data")]);
    std::fs::write(&outer, zip_data(&[("inner.bin", &inner)])).unwrap();
    let ctx = egui::Context::default();
    let mut app = XcmdApp::with_hosts(
        &ctx, Settings::default(), Restorer::new(None, false),
        [Some(fixture_host("local-files")), None, None], [None, None, None],
    );
    let directory = dir.path().to_str().unwrap().to_owned();
    app.navigate(0, directory.clone(), None);
    finish_requests(&mut app);
    let mut outer_command = zip_fixture_command();
    outer_command.env("XCMD_TEST_CONTAINER_LOG", &outer_log);
    app.enter_container_with_command(0, outer.to_str().unwrap().into(), directory, "outer.bin".into(), &OUTER, outer_command);
    finish_mount(&mut app);
    let mut inner_command = zip_fixture_command();
    inner_command.env("XCMD_TEST_CONTAINER_LOG", &inner_log);
    app.enter_container_with_command(0, "/inner.bin".into(), "/".into(), "inner.bin".into(), &INNER, inner_command);
    finish_mount(&mut app);
    app.start_new_folder(&ctx);
    app.submit_prompt(0, "folder".into());
    finish_requests(&mut app);
    assert!(app.panel(0).listing.row_by_name("folder").is_some());
    assert_eq!(std::fs::read_to_string(outer_log).unwrap().lines().count(), 2);
    assert_eq!(std::fs::read_to_string(inner_log).unwrap().lines().count(), 2);
    let archive = xcmd_plugin_zip::open(std::fs::File::open(outer).unwrap()).unwrap();
    let mut bytes = Vec::new();
    archive.read_file("inner.bin", &mut bytes, 1_000_000).unwrap();
    let nested = xcmd_plugin_zip::open(std::io::Cursor::new(bytes)).unwrap();
    assert!(nested.entries().any(|entry| entry.path == "folder"));
}

#[test]
fn writes_nested_archive_edits_through_a_conditional_source() {
    let inner = zip_data(&[("file.txt", b"nested")]);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("remote.zip");
    std::fs::write(&file, zip_data(&[("inner.zip", &inner)])).unwrap();
    std::fs::write(dir.path().join("notes.txt"), b"imported").unwrap();
    std::fs::create_dir_all(dir.path().join("local-item").join("empty")).unwrap();
    std::fs::write(dir.path().join("local-item").join("data.txt"), b"folder data").unwrap();
    let ctx = egui::Context::default();
    let mut local = fixture_host("local");
    local.info.sep = std::path::MAIN_SEPARATOR.to_string();
    let hosts = [Some(local), Some(archive_fixture_host(&file)), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.select_plugin_place(0, S3, "/".into(), false);
    finish_requests(&mut app);
    let zip = container_provider("outer.zip").unwrap();
    app.enter_container_with_command(0, "/outer.zip".into(), "/".into(), "outer.zip".into(), zip, zip_fixture_command());
    finish_mount(&mut app);
    app.enter_container_with_command(0, "/inner.zip".into(), "/".into(), "inner.zip".into(), zip, zip_fixture_command());
    finish_mount(&mut app);
    app.navigate(1, dir.path().to_str().unwrap().into(), None);
    finish_requests(&mut app);
    let panel = app.panel_mut(1);
    panel.cursor = panel.listing.position_of("notes.txt").unwrap() + usize::from(panel.has_up());
    app.active = 1;
    app.start_transfer(&ctx, Op::Copy, false);
    assert_eq!(app.ops.len(), 1);
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops.is_empty());
    assert!(app.panel(0).listing.row_by_name("notes.txt").is_some());
    app.start_transfer(&ctx, Op::Copy, false);
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops[0].dlg.dest.as_ref().unwrap().error.is_some());
    app.op_action(0, OpAction::Close);
    let panel = app.panel_mut(1);
    panel.cursor = panel.listing.position_of("local-item").unwrap() + usize::from(panel.has_up());
    app.start_transfer(&ctx, Op::Copy, false);
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops.is_empty());
    assert!(app.panel(0).listing.row_by_name("local-item").is_some());
    app.active = 0;
    app.start_new_folder(&ctx);
    app.submit_prompt(0, "folder".into());
    finish_requests(&mut app);
    assert!(app.prompts.is_empty());
    assert!(app.panel(0).listing.row_by_name("folder").is_some());

    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("file.txt").unwrap() + usize::from(panel.has_up());
    app.start_rename(&ctx);
    app.submit_prompt(0, "renamed.txt".into());
    finish_requests(&mut app);
    assert!(app.panel(0).listing.row_by_name("renamed.txt").is_some());

    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("renamed.txt").unwrap() + usize::from(panel.has_up());
    app.start_transfer(&ctx, Op::Copy, true);
    app.ops[0].dlg.dest.as_mut().unwrap().name = Some("copy.txt".into());
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops.is_empty());
    assert!(app.panel(0).listing.row_by_name("copy.txt").is_some());

    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("copy.txt").unwrap() + usize::from(panel.has_up());
    app.start_delete(&ctx, true);
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops.is_empty());
    assert!(app.panel(0).listing.row_by_name("copy.txt").is_none());
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("renamed.txt").unwrap() + usize::from(panel.has_up());
    app.start_transfer(&ctx, Op::Move, true);
    app.ops[0].dlg.dest.as_mut().unwrap().dir = "/folder".into();
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops.is_empty());
    let outer = xcmd_plugin_zip::open(std::fs::File::open(&file).unwrap()).unwrap();
    let mut bytes = Vec::new();
    outer.read_file("inner.zip", &mut bytes, 1_000_000).unwrap();
    let rewritten = xcmd_plugin_zip::open(std::io::Cursor::new(bytes)).unwrap();
    let mut contents = Vec::new();
    rewritten.read_file("folder/renamed.txt", &mut contents, 100).unwrap();
    assert_eq!(contents, b"nested");
    contents.clear();
    rewritten.read_file("notes.txt", &mut contents, 100).unwrap();
    assert_eq!(contents, b"imported");
    contents.clear();
    rewritten.read_file("local-item/data.txt", &mut contents, 100).unwrap();
    assert_eq!(contents, b"folder data");
    assert!(rewritten.entries().any(|entry| entry.path == "local-item/empty" && entry.directory));
    assert!(rewritten.entries().any(|entry| entry.path == "folder" && entry.directory));
    assert!(!rewritten.entries().any(|entry| entry.path == "copy.txt"));

    let changed = zip_data(&[("external.txt", b"changed")]);
    std::fs::write(&file, &changed).unwrap();
    app.start_new_folder(&ctx);
    app.submit_prompt(0, "conflict".into());
    finish_requests(&mut app);
    assert_eq!(std::fs::read(&file).unwrap(), changed);
    assert!(app.archive_root(app.panel(0).plugin).is_none());
}

#[test]
fn copies_a_zip_file_to_the_other_local_panel_asking_before_overwriting() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("archive.zip");
    std::fs::write(&archive, zip_data(&[("file.txt", b"from zip")])).unwrap();
    let destination = dir.path().join("destination");
    std::fs::create_dir(&destination).unwrap();
    let ctx = egui::Context::default();
    let mut local = fixture_host("local");
    local.info.sep = std::path::MAIN_SEPARATOR.to_string();
    let hosts = [Some(local), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let parent = dir.path().to_str().unwrap().to_owned();
    app.navigate(0, parent.clone(), None);
    app.navigate(1, destination.to_str().unwrap().to_owned(), None);
    finish_requests(&mut app);
    app.enter_container_with_command(0, archive.to_str().unwrap().into(), parent, "archive.zip".into(), container_provider("archive.zip").unwrap(), zip_fixture_command());
    finish_mount(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("file.txt").unwrap() + usize::from(panel.has_up());
    app.active = 0;
    app.start_transfer(&ctx, Op::Copy, false);
    assert_eq!(app.ops.len(), 1);
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert_eq!(std::fs::read(destination.join("file.txt")).unwrap(), b"from zip");
    assert!(app.ops.is_empty());

    for (choice, text) in [("skip", "keep"), ("overwrite", "from zip")] {
        std::fs::write(destination.join("file.txt"), b"keep").unwrap();
        app.start_transfer(&ctx, Op::Copy, false);
        app.op_action(0, OpAction::Start);
        answer_question(&mut app, choice);
        finish_requests(&mut app);
        assert_eq!(std::fs::read_to_string(destination.join("file.txt")).unwrap(), text);
        assert!(app.ops.is_empty());
    }
}

#[test]
fn copies_a_zip_folder_with_empty_subfolders_to_local() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("archive.zip");
    let bytes = zip_data(&[("folder/data.txt", b"data"), ("folder/empty/", b"")]);
    std::fs::write(&archive, bytes).unwrap();
    let destination = dir.path().join("destination");
    std::fs::create_dir(&destination).unwrap();
    let ctx = egui::Context::default();
    let mut local = fixture_host("local");
    local.info.sep = std::path::MAIN_SEPARATOR.to_string();
    let hosts = [Some(local), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let parent = dir.path().to_str().unwrap().to_owned();
    app.navigate(0, parent.clone(), None);
    app.navigate(1, destination.to_str().unwrap().to_owned(), None);
    finish_requests(&mut app);
    app.enter_container_with_command(0, archive.to_str().unwrap().into(), parent, "archive.zip".into(), container_provider("archive.zip").unwrap(), zip_fixture_command());
    finish_mount(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("folder").unwrap() + usize::from(panel.has_up());
    app.active = 0;
    app.start_transfer(&ctx, Op::Copy, false);
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops.is_empty());
    assert_eq!(std::fs::read(destination.join("folder").join("data.txt")).unwrap(), b"data");
    assert!(destination.join("folder").join("empty").is_dir());
    std::fs::write(destination.join("folder").join("data.txt"), b"keep").unwrap();
    app.start_transfer(&ctx, Op::Copy, false);
    app.op_action(0, OpAction::Start);
    answer_question(&mut app, "skip");
    finish_requests(&mut app);
    assert!(app.ops.is_empty());
    assert_eq!(std::fs::read(destination.join("folder").join("data.txt")).unwrap(), b"keep");
}

#[test]
fn moves_a_zip_folder_to_local_only_after_the_copy_completes() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("archive.zip");
    let original = zip_data(&[("folder/data.txt", b"data"), ("folder/empty/", b"")]);
    std::fs::write(&archive, &original).unwrap();
    let destination = dir.path().join("destination");
    std::fs::create_dir(&destination).unwrap();
    let ctx = egui::Context::default();
    let local = fixture_host("local-files");
    let hosts = [Some(local), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let parent = dir.path().to_str().unwrap().to_owned();
    app.navigate(0, parent.clone(), None);
    app.navigate(1, destination.to_str().unwrap().to_owned(), None);
    finish_requests(&mut app);
    app.enter_container_with_command(0, archive.to_str().unwrap().into(), parent, "archive.zip".into(), container_provider("archive.zip").unwrap(), zip_fixture_command());
    finish_mount(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("folder").unwrap() + usize::from(panel.has_up());
    app.active = 0;
    // Something in it is there already and skipped: the archive stays as it
    // is.
    std::fs::create_dir(destination.join("folder")).unwrap();
    std::fs::write(destination.join("folder").join("data.txt"), b"mine").unwrap();
    app.start_transfer(&ctx, Op::Move, false);
    assert_eq!(app.ops.len(), 1);
    app.op_action(0, OpAction::Start);
    answer_question(&mut app, "skip");
    finish_requests(&mut app);
    assert!(app.ops.is_empty());
    assert_eq!(app.toast.as_ref().unwrap().0, "“folder” stays: 1 item in it skipped, the rest copied");
    assert_eq!(std::fs::read(&archive).unwrap(), original);
    assert_eq!(std::fs::read(destination.join("folder").join("data.txt")).unwrap(), b"mine");
    // Overwritten: moved.
    app.start_transfer(&ctx, Op::Move, false);
    app.op_action(0, OpAction::Start);
    answer_question(&mut app, "overwrite");
    finish_requests(&mut app);
    assert!(app.ops.is_empty());
    assert_eq!(std::fs::read(destination.join("folder").join("data.txt")).unwrap(), b"data");
    assert!(destination.join("folder").join("empty").is_dir());
    let updated = xcmd_plugin_zip::open(std::fs::File::open(&archive).unwrap()).unwrap();
    assert!(!updated.entries().any(|entry| entry.path == "folder"));
    assert_no_move_or_archive_staging(dir.path());
}

#[test]
fn a_move_out_of_a_zip_removes_only_what_was_copied_whole() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("archive.zip");
    std::fs::write(&archive, zip_data(&[("docs/a.txt", b"a"), ("docs/b.txt", b"b"), ("top.txt", b"top")])).unwrap();
    let destination = dir.path().join("destination");
    std::fs::create_dir_all(destination.join("docs")).unwrap();
    std::fs::write(destination.join("docs").join("a.txt"), b"mine").unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let parent = dir.path().to_str().unwrap().to_owned();
    app.navigate(0, parent.clone(), None);
    app.navigate(1, destination.to_str().unwrap().to_owned(), None);
    finish_requests(&mut app);
    app.enter_container_with_command(0, archive.to_str().unwrap().into(), parent, "archive.zip".into(), container_provider("archive.zip").unwrap(), zip_fixture_command());
    finish_mount(&mut app);
    app.panel_mut(0).selected = ["docs", "top.txt"].map(String::from).into();
    app.active = 0;
    app.start_transfer(&ctx, Op::Move, false);
    app.op_action(0, OpAction::Start);
    answer_question(&mut app, "skip");
    finish_requests(&mut app);
    assert_eq!(app.toast.as_ref().unwrap().0, "Moved: 1 of 2 items; 1 item skipped; “docs” stays");
    let left = xcmd_plugin_zip::open(std::fs::File::open(&archive).unwrap()).unwrap();
    let mut left: Vec<_> = left.entries().filter(|entry| !entry.directory).map(|entry| entry.path.to_string()).collect();
    left.sort();
    assert_eq!(left, ["docs/a.txt", "docs/b.txt"], "docs stays whole");
    assert_eq!(std::fs::read(destination.join("top.txt")).unwrap(), b"top");
    assert_eq!(std::fs::read(destination.join("docs").join("a.txt")).unwrap(), b"mine");
}

#[test]
fn moves_a_folder_between_zip_archives() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.zip");
    let destination = dir.path().join("destination.zip");
    std::fs::write(&source, zip_data(&[("folder/data.txt", b"data"), ("folder/empty/", b"")])).unwrap();
    std::fs::write(&destination, zip_data(&[("existing.txt", b"existing")])).unwrap();
    let ctx = egui::Context::default();
    let local = fixture_host("local-files");
    let hosts = [Some(local), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let parent = dir.path().to_str().unwrap().to_owned();
    app.navigate(0, parent.clone(), None);
    app.navigate(1, parent.clone(), None);
    finish_requests(&mut app);
    let zip = container_provider("source.zip").unwrap();
    app.enter_container_with_command(0, source.to_str().unwrap().into(), parent.clone(), "source.zip".into(), zip, zip_fixture_command());
    finish_mount(&mut app);
    app.enter_container_with_command(1, destination.to_str().unwrap().into(), parent, "destination.zip".into(), zip, zip_fixture_command());
    finish_mount(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("folder").unwrap() + usize::from(panel.has_up());
    app.active = 0;
    app.start_transfer(&ctx, Op::Move, false);
    assert_eq!(app.ops.len(), 1);
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops.is_empty());
    let result = xcmd_plugin_zip::open(std::fs::File::open(&destination).unwrap()).unwrap();
    let mut data = Vec::new();
    result.read_file("folder/data.txt", &mut data, 100).unwrap();
    assert_eq!(data, b"data");
    assert!(result.entries().any(|entry| entry.path == "folder/empty" && entry.directory));
    let result = xcmd_plugin_zip::open(std::fs::File::open(&source).unwrap()).unwrap();
    assert!(!result.entries().any(|entry| entry.path == "folder"));
}

#[test]
fn move_from_an_archive_changed_on_disk_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.zip");
    let destination = dir.path().join("destination.zip");
    std::fs::write(&source, zip_data(&[("folder/data.txt", b"data")])).unwrap();
    std::fs::write(&destination, zip_data(&[("existing.txt", b"existing")])).unwrap();
    let ctx = egui::Context::default();
    let local = fixture_host("local-files");
    let hosts = [Some(local), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let parent = dir.path().to_str().unwrap().to_owned();
    app.navigate(0, parent.clone(), None);
    app.navigate(1, parent.clone(), None);
    finish_requests(&mut app);
    let zip = container_provider("source.zip").unwrap();
    app.enter_container_with_command(0, source.to_str().unwrap().into(), parent.clone(), "source.zip".into(), zip, zip_fixture_command());
    finish_mount(&mut app);
    app.enter_container_with_command(1, destination.to_str().unwrap().into(), parent, "destination.zip".into(), zip, zip_fixture_command());
    finish_mount(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("folder").unwrap() + usize::from(panel.has_up());
    app.active = 0;
    let changed = zip_data(&[("external.txt", b"external")]);
    std::fs::write(&source, &changed).unwrap();
    let before = std::fs::read(&destination).unwrap();
    app.start_transfer(&ctx, Op::Move, false);
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert_eq!(std::fs::read(&source).unwrap(), changed);
    assert!(app.ops[0].dlg.dest.as_ref().unwrap().error.as_ref().unwrap().contains("changed on disk"));
    assert_eq!(std::fs::read(&destination).unwrap(), before);
}

#[test]
fn copies_a_zip_file_to_a_write_capable_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("archive.zip");
    let output = dir.path().join("written");
    std::fs::write(&archive, zip_data(&[("file.txt", b"from zip")])).unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(write_fixture_host(&output)), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let parent = dir.path().to_str().unwrap().to_owned();
    app.navigate(0, parent.clone(), None);
    app.select_plugin_place(1, S3, "/".into(), false);
    finish_requests(&mut app);
    app.enter_container_with_command(0, archive.to_str().unwrap().into(), parent, "archive.zip".into(), container_provider("archive.zip").unwrap(), zip_fixture_command());
    finish_mount(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("file.txt").unwrap() + usize::from(panel.has_up());
    app.active = 0;
    app.start_transfer(&ctx, Op::Copy, false);
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert_eq!(std::fs::read_to_string(output).unwrap(), "ZnJvbSB6aXA=");
    assert!(app.ops.is_empty());
}

#[test]
fn copies_a_local_file_to_a_write_capable_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("written");
    std::fs::write(dir.path().join("notes.txt"), b"from zip").unwrap();
    let ctx = egui::Context::default();
    let mut local = fixture_host("local");
    local.info.sep = std::path::MAIN_SEPARATOR.to_string();
    let hosts = [Some(local), Some(write_fixture_host(&output)), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, dir.path().to_str().unwrap().into(), None);
    app.select_plugin_place(1, S3, "/".into(), false);
    finish_requests(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("notes.txt").unwrap() + usize::from(panel.has_up());
    app.active = 0;
    app.start_transfer(&ctx, Op::Copy, false);
    app.ops[0].dlg.dest.as_mut().unwrap().name = Some("file.txt".into());
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert_eq!(std::fs::read_to_string(output).unwrap(), "ZnJvbSB6aXA=");
    assert!(app.ops.is_empty());
}

#[test]
fn moves_a_local_file_to_a_write_capable_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("written");
    std::fs::write(dir.path().join("notes.txt"), b"from zip").unwrap();
    let ctx = egui::Context::default();
    let mut local = fixture_host("local");
    local.info.sep = std::path::MAIN_SEPARATOR.to_string();
    let hosts = [Some(local), Some(write_fixture_host(&output)), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, dir.path().to_str().unwrap().into(), None);
    app.select_plugin_place(1, S3, "/".into(), false);
    finish_requests(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("notes.txt").unwrap() + usize::from(panel.has_up());
    app.active = 0;
    app.start_transfer(&ctx, Op::Move, false);
    assert_eq!(app.ops.len(), 1);
    app.ops[0].dlg.dest.as_mut().unwrap().name = Some("file.txt".into());
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops.is_empty(), "move failed: {:?}", app.ops.first().and_then(|op| op.dlg.dest.as_ref()).and_then(|dest| dest.error.as_ref()));
    assert_eq!(std::fs::read_to_string(output).unwrap(), "ZnJvbSB6aXA=");
    assert!(!dir.path().join("notes.txt").exists());
    assert_no_move_or_archive_staging(dir.path());
}

#[test]
fn keeps_a_local_file_changed_during_destination_commit() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("notes.txt");
    let output = dir.path().join("written");
    std::fs::write(&source, b"from zip").unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture"]);
    command.env("XCMD_TEST_PLUGIN", "write-change");
    command.env("XCMD_TEST_WRITE_OUTPUT", &output);
    command.env("XCMD_TEST_MOVE_SOURCE", &source);
    let remote = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    let mut local = fixture_host("local");
    local.info.sep = std::path::MAIN_SEPARATOR.to_string();
    let ctx = egui::Context::default();
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), [Some(local), Some(remote), None], [None, None, None]);
    app.navigate(0, dir.path().to_str().unwrap().into(), None);
    app.select_plugin_place(1, S3, "/".into(), false);
    finish_requests(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("notes.txt").unwrap() + usize::from(panel.has_up());
    app.active = 0;
    app.start_transfer(&ctx, Op::Move, false);
    app.ops[0].dlg.dest.as_mut().unwrap().name = Some("file.txt".into());
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops[0].dlg.dest.as_ref().unwrap().error.as_ref().unwrap().contains("changed"));
    assert_eq!(std::fs::read(&source).unwrap(), b"changed");
    assert_eq!(std::fs::read_to_string(output).unwrap(), "ZnJvbSB6aXA=");
}

#[test]
fn moves_a_local_folder_into_zip_and_rejects_an_archive_inside_it() {
    for inside in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("local-item");
        std::fs::create_dir_all(source.join("empty")).unwrap();
        std::fs::write(source.join("data.txt"), b"data").unwrap();
        let archive = if inside { source.join("archive.zip") } else { dir.path().join("archive.zip") };
        let original = zip_data(&[("existing", b"existing")]);
        std::fs::write(&archive, &original).unwrap();
        let ctx = egui::Context::default();
        let local = fixture_host("local-files");
        let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), [Some(local), None, None], [None, None, None]);
        let parent = dir.path().to_str().unwrap().to_owned();
        let archive_parent = archive.parent().unwrap().to_str().unwrap().to_owned();
        app.navigate(0, archive_parent.clone(), None);
        app.navigate(1, parent, None);
        finish_requests(&mut app);
        app.enter_container_with_command(0, archive.to_str().unwrap().into(), archive_parent, "archive.zip".into(), container_provider("archive.zip").unwrap(), zip_fixture_command());
        finish_mount(&mut app);
        let panel = app.panel_mut(1);
        panel.cursor = panel.listing.position_of("local-item").unwrap() + usize::from(panel.has_up());
        app.active = 1;
        app.start_transfer(&ctx, Op::Move, false);
        assert_eq!(app.ops.len(), 1);
        app.op_action(0, OpAction::Start);
        finish_requests(&mut app);
        if inside {
            assert!(app.ops[0].dlg.dest.as_ref().unwrap().error.as_ref().unwrap().contains("inside a source"));
            assert_eq!(std::fs::read(&archive).unwrap(), original);
            assert_eq!(std::fs::read(source.join("data.txt")).unwrap(), b"data");
        } else {
            assert!(app.ops.is_empty());
            assert!(!source.exists());
            let result = xcmd_plugin_zip::open(std::fs::File::open(&archive).unwrap()).unwrap();
            let mut data = Vec::new();
            result.read_file("local-item/data.txt", &mut data, 100).unwrap();
            assert_eq!(data, b"data");
            assert!(result.entries().any(|entry| entry.path == "local-item/empty" && entry.directory));
            assert_no_move_or_archive_staging(dir.path());
        }
    }
}

#[test]
fn moves_a_local_folder_to_a_write_capable_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("written");
    let source = dir.path().join("local-item");
    std::fs::create_dir_all(source.join("empty")).unwrap();
    std::fs::write(source.join("data.txt"), b"from zip").unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture"]);
    command.env("XCMD_TEST_PLUGIN", "write-tree");
    command.env("XCMD_TEST_WRITE_OUTPUT", &output);
    let remote = PluginHost::spawn(command, Arc::new(|| {})).unwrap();
    let mut local = fixture_host("local");
    local.info.sep = std::path::MAIN_SEPARATOR.to_string();
    let ctx = egui::Context::default();
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), [Some(local), Some(remote), None], [None, None, None]);
    app.navigate(0, dir.path().to_str().unwrap().into(), None);
    app.select_plugin_place(1, S3, "/".into(), false);
    finish_requests(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("local-item").unwrap() + usize::from(panel.has_up());
    app.active = 0;
    app.start_transfer(&ctx, Op::Move, false);
    assert_eq!(app.ops.len(), 1);
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops.is_empty(), "move failed: {:?}", app.ops.first().and_then(|op| op.dlg.dest.as_ref()).and_then(|dest| dest.error.as_ref()));
    assert_eq!(std::fs::read_to_string(output).unwrap(), "ZnJvbSB6aXA=");
    assert!(!source.exists());
    assert_no_move_or_archive_staging(dir.path());
}

#[test]
fn failed_and_stale_mounts_do_not_change_the_panel() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("broken.zip");
    std::fs::write(&file, b"not a zip").unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let directory = dir.path().to_str().unwrap().to_owned();
    app.navigate(0, directory.clone(), None);
    finish_requests(&mut app);
    app.enter_container_with_command(0, file.to_str().unwrap().into(), directory, "broken.zip".into(), container_provider("broken.zip").unwrap(), zip_fixture_command());
    finish_mount(&mut app);
    assert_eq!(app.panel(0).plugin, LOCAL);
    assert!(app.toast.as_ref().is_some_and(|(message, _)| message.contains("Cannot open archive")));

    let uid = app.panel(0).uid;
    let flag = Arc::new(AtomicBool::new(false));
    app.mounting.insert(uid, Mounting { cancelled: flag.clone(), name: "broken.zip".into(), cursor: app.panel(0).cursor_name(), started: Instant::now() });
    let parent = MountParent { plugin: LOCAL, dir: app.panel(0).listing.path.clone(), name: "broken.zip".into(), display: file.to_str().unwrap().into(), depth: 1, revision: None, command: None };
    app.navigate(0, "/elsewhere".into(), None);
    assert!(flag.load(Ordering::Acquire));
    app.mount_tx.send(MountResult { uid, parent, head: Vec::new(), provider: "zip".into(), cancelled: flag, result: Ok(fixture_host("stale")) }).unwrap();
    app.finish_mounts();
    app.process_events();
    finish_requests(&mut app);
    assert_eq!(app.panel(0).plugin, LOCAL);
    assert_eq!(app.hosts.len(), 6);
}

#[test]
fn the_name_header_cycles_back_to_the_bookmarks_order_only_in_bookmarks() {
    let name = |descending| Sort { column: "name".into(), descending };
    let mut sort = bookmark_order();
    let mut seen = Vec::new();
    for _ in 0..4 {
        sort = next_sort(&sort, "name", true);
        seen.push(sort.clone());
    }
    assert_eq!(seen, [name(false), name(true), bookmark_order(), name(false)]);
    let where_ = |descending| Sort { column: "where".into(), descending };
    assert_eq!(next_sort(&where_(false), "where", true), where_(true), "other columns: two ways");
    assert_eq!(next_sort(&where_(true), "where", true), where_(false));
    assert_eq!(next_sort(&name(true), "name", false), name(false), "elsewhere: two ways");
}

#[test]
fn bookmarks_location_lists_opens_and_removes_bookmarks() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("remote")), None];
    let settings = Settings {
        bookmarks: vec![
            Bookmark { name: "src".into(), plugin: "s3.files".into(), path: "/".into() },
            Bookmark { name: "src".into(), plugin: "local.files".into(), path: "/".into() },
        ],
        ..Settings::default()
    };
    let mut app = XcmdApp::with_hosts(&ctx, settings, Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    app.select_plugin_place(0, BOOKMARKS, String::new(), false);
    assert_eq!(app.panel(0).plugin, BOOKMARKS);
    assert_eq!(app.panel(0).display_path(), "Bookmarks");
    assert!(app.panel(0).listing.row_by_name("src").is_some());
    assert!(app.panel(0).listing.row_by_name("src (2)").is_some(), "names made unique");
    assert_eq!(app.panel(0).sort, bookmark_order(), "in the bookmarks' order");
    // Alt+↑ on the second, sorted by name: back to #, and it goes first.
    app.panel_mut(0).set_sort(Sort::default());
    assert!(app.panel_mut(0).select_name("src (2)"));
    app.run(&ctx, CommandId::PrevChangedFile);
    assert_eq!(app.panel(0).sort, bookmark_order(), "in the bookmarks' order again, so the move is seen");
    assert_eq!(app.settings.bookmarks[0].plugin, "local.files", "moved up");
    assert_eq!(app.panel(0).cursor_name().as_deref(), Some("src"), "the cursor with it (now the first src)");
    app.run(&ctx, CommandId::NextChangedFile);
    assert_eq!(app.settings.bookmarks[0].plugin, "s3.files", "and back down");
    // A bookmark: its place, in this tab; Alt+← comes back.
    app.open_bookmark_in(0, app.bookmark_by_row("src").unwrap(), None);
    finish_requests(&mut app);
    assert_eq!(app.panel(0).plugin, S3);
    app.go_history(0, true);
    assert_eq!(app.panel(0).plugin, BOOKMARKS);
    // Removing one: only the bookmark, and the list shows it.
    app.panel_mut(0).selected.insert("src (2)".into());
    app.ask_remove_bookmarks(&ctx, 0);
    assert_eq!(app.settings.bookmarks.len(), 2, "asks first");
    let k = app.prompts.iter().position(|p| matches!(&p.what, PromptFor::RemoveBookmarks { names } if names == &["src (2)"])).unwrap();
    app.submit_prompt(k, String::new());
    assert_eq!(app.settings.bookmarks.len(), 1);
    assert!(app.panel(0).listing.row_by_name("src (2)").is_none());
    assert!(app.panel(0).listing.row_by_name("src").is_some());
    assert_eq!(app.panel(0).listing.len(), 1, "and the view, which is drawn");
    // Its columns can be resized, as a plugin's can.
    assert!(app.edit_columns(0, |p, d| p.set_width(d, "where", Some(200.0))));
    let width = app.panel(0).listing.columns().defs.iter().find(|c| c.key == "where").and_then(|c| c.width);
    assert_eq!(width, Some(200.0));
}

#[test]
fn listing_a_top_level_asks_for_its_places_icons() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("root-fixture")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    app.select_plugin_place(1, S3, String::new(), false);
    finish_requests(&mut app);
    // (The drive menu was never opened.)
    let icons: Vec<_> = app.drives.place_icons(S3).into_iter().map(|(_, name, icon)| (name, icon)).collect();
    assert_eq!(icons, [("root-fixture".to_owned(), crate::drives::PlaceIcon::Server)]);
    // Read again, it asks again: a stick may have been plugged in.
    app.navigate(1, String::new(), None);
    assert!(app.pending.values().any(|p| matches!(p, Pending::Roots(S3))));
}

#[test]
fn the_bookmarks_list_draws_a_bookmarked_place_as_that_place() {
    use crate::drives::PlaceIcon;
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("root-fixture")), None];
    let bookmark = |name: &str, path: &str| crate::settings::Bookmark { name: name.into(), plugin: "s3.files".into(), path: path.into() };
    let settings = Settings { bookmarks: vec![bookmark("server", "/"), bookmark("folder", "/docs")], ..Settings::default() };
    let mut app = XcmdApp::with_hosts(&ctx, settings, Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    // (The drive menu was never opened.)
    app.select_plugin_place(0, BOOKMARKS, String::new(), false);
    finish_requests(&mut app);
    let icons: Vec<_> = app.bookmark_icons().into_iter().map(|(_, name, icon)| (name, icon)).collect();
    assert_eq!(icons, [("server".to_owned(), PlaceIcon::Server), ("folder".to_owned(), PlaceIcon::RemoteFolder)]);
}

#[test]
fn locations_and_items_are_drawn_as_what_they_are() {
    use crate::drives::PlaceIcon as P;
    use crate::tabs::RootIcon;
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), Some(fixture_host("root-fixture")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    app.select_plugin_place(1, S3, "/server".into(), false);
    finish_requests(&mut app);
    // A plugin's top level, whichever way it is written, and Bookmarks.
    assert_eq!(app.location_icon(S3, ""), P::Top(RootIcon::Terminal));
    assert_eq!(app.location_icon(S3, "/"), P::Top(RootIcon::Terminal));
    assert_eq!(app.location_icon(BOOKMARKS, ""), P::Top(RootIcon::Bookmark));
    // A folder on this computer, one elsewhere, and files.
    let here = std::env::temp_dir().join("xcmd-icons").display().to_string();
    assert_eq!(app.location_icon(LOCAL, &here), P::Folder);
    assert_eq!(app.location_icon(S3, "/server/docs"), P::RemoteFolder);
    assert_eq!(app.item_icon_at(S3, "/server", "docs", true), P::RemoteFolder);
    assert_eq!(app.item_icon_at(S3, "/server", "a.txt", false), P::File);
    // The top of a disk.
    let disk = std::path::Path::new(&here).ancestors().last().unwrap().display().to_string();
    assert_eq!(app.location_icon(LOCAL, &disk), P::Drive);
    // What a folder's layout says its items are.
    app.hosts[S3] = Some(Arc::new(fixture_host("rows")));
    app.folder_layouts.insert((S3, "/db".into()), "tables".into());
    assert_eq!(app.item_icon_at(S3, "/db", "dbo.T", true), P::Object(crate::panel::ObjectIcon::Table));
    assert_eq!(app.location_icon(S3, "/db/dbo.T"), P::Object(crate::panel::ObjectIcon::Table));
    // Its other folders only group objects: no files elsewhere.
    assert_eq!(app.location_icon(S3, "/other/Tables"), P::Grouping);
    assert_eq!(app.folder_icon(S3, "/other"), P::Grouping);
}

#[test]
fn a_restored_tab_on_a_database_keeps_its_icon() {
    use crate::drives::PlaceIcon as P;
    use crate::panel::ObjectIcon;
    let ctx = egui::Context::default();
    let tab = |path: &str, icon: Option<&str>| SavedTab::new(path, Sort::default()).with_plugin("s3.files").with_icon(icon);
    let mut settings = Settings::default();
    // The first is shown, saved before icons were; the others wait.
    settings.tabs[1] = vec![tab("/db", None), tab("/db/Tables/dbo.T", Some("table")), tab("/db/Tables", Some("group"))];
    let hosts = [Some(fixture_host("local-files")), Some(fixture_host("rows")), None];
    let mut app = XcmdApp::with_hosts(&ctx, settings, Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    let icon = |app: &XcmdApp, t: usize| app.tab_icon(&app.sides[1].tabs[t]);
    assert_eq!(icon(&app, 0), P::Object(ObjectIcon::Database), "its own layout says so");
    assert!(app.sides[1].tabs[1].needs_load);
    assert_eq!(icon(&app, 1), P::Object(ObjectIcon::Table), "as saved");
    assert_eq!(icon(&app, 2), P::Grouping);
    // Gone elsewhere, what was saved no longer counts.
    app.navigate_tab(1, 1, "/elsewhere".into(), None);
    finish_requests(&mut app);
    assert_eq!(icon(&app, 1), P::Grouping);
}

#[test]
fn a_tab_and_its_dialogs_show_the_icon_of_their_folder() {
    use crate::drives::PlaceIcon as P;
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), Some(fixture_host("remote")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    // (The drive menu was never opened: asked for its places once.)
    app.select_plugin_place(1, S3, "/docs".into(), false);
    assert!(app.pending.values().any(|p| matches!(p, Pending::Roots(S3))));
    finish_requests(&mut app);
    app.navigate(1, "/docs/a".into(), None);
    assert!(!app.pending.values().any(|p| matches!(p, Pending::Roots(_))));
    finish_requests(&mut app);
    // Copy from there to this computer: each side's own icon.
    app.active = 1;
    let p = app.panel_mut(1);
    p.cursor = p.listing.position_of("remote-item").unwrap() + usize::from(p.has_up());
    app.start_transfer(&ctx, Op::Copy, false);
    let (from, to) = app.op_icons(&app.ops[0]);
    let is_dir = app.ops[0].dlg.is_dir;
    assert_eq!(from, if is_dir { P::RemoteFolder } else { P::File });
    assert_eq!(to, P::from(is_dir));
}

#[test]
fn routes_panels_and_operations_to_their_own_plugins() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local")), Some(fixture_host("remote")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    app.toggle_drives(0, false, true, false);
    assert_eq!(app.pending.values().filter(|p| matches!(p, Pending::Roots(_))).count(), 2);
    finish_requests(&mut app);

    app.select_plugin_place(1, S3, "/".into(), false);
    finish_requests(&mut app);
    assert!(app.panel(0).listing.row_by_name("local-item").is_some());
    assert!(app.panel(1).listing.row_by_name("remote-item").is_some());
    assert!(app.panel(1).listing.row_by_name("local-item").is_none());
    assert!(!app.hosts[app.panel(1).plugin].as_ref().unwrap().info.local);
    assert_eq!(app.panel(1).back.last().map(|v| v.plugin), Some(LOCAL), "switching plugin keeps the tab's history");
    app.active = 0;
    app.start_transfer(&ctx, Op::Move, false);
    assert!(app.ops.is_empty());
    assert!(app.toast.as_ref().is_some_and(|(message, _)| message.contains("cannot transfer")));

    app.select_plugin_place(0, S3, "/".into(), true);
    finish_requests(&mut app);
    assert!(app.panel(0).listing.row_by_name("remote-item").is_some());
    app.close_tab(0, app.sides[0].current);
    assert!(app.panel(0).listing.row_by_name("local-item").is_some());

    let uid = app.panel(1).uid;
    let prompt = Prompt::new(PromptText {
        title: "New folder".into(), context_label: "Create in", context: "/".into(),
        context_is_dir: true, label: "Folder name", action: "Create", busy_action: "Creating",
    }, "created".into());
    app.open_prompt(&ctx, PromptFor::NewFolder { uid, dir: "/".into() }, prompt);
    app.select_plugin_place(1, LOCAL, "/".into(), false);
    finish_requests(&mut app);
    assert_eq!(app.sides[1].tabs.len(), 2);
    assert_eq!(app.panel(1).plugin, LOCAL);
    app.active = 0;
    app.submit_prompt(0, "created".into());
    finish_requests(&mut app);
    assert!(app.sides[1].tabs[0].listing.row_by_name("created").is_some());
    assert!(app.panel(1).listing.row_by_name("created").is_none());
    assert!(app.panel(0).listing.row_by_name("created").is_none());
    app.close_tab(1, app.sides[1].current);
    assert_eq!(app.panel(1).plugin, S3);

    app.sync_tabs_setting();
    assert_eq!(app.settings.tabs[0][0].plugin, "local.files");
    assert_eq!(app.settings.tabs[1][0].plugin, "s3.files");
    let settings = app.settings.clone();
    drop(app);
    let hosts = [Some(fixture_host("local")), Some(fixture_host("remote")), None];
    let mut app = XcmdApp::with_hosts(&ctx, settings, Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    assert!(app.panel(0).listing.row_by_name("local-item").is_some());
    assert!(app.panel(1).listing.row_by_name("remote-item").is_some());

    app.navigate(1, "/crash".into(), None);
    app.navigate(0, "/still-local".into(), None);
    finish_requests(&mut app);
    assert!(app.plugin_errors[S3].is_some());
    assert!(app.panel(0).listing.row_by_name("local-item").is_some());
    assert!(app.plugin_errors[LOCAL].is_none());
}

fn ctrl() -> Modifiers {
    Modifiers { ctrl: true, command: true, ..Default::default() }
}

#[test]
fn enter_goes_to_an_item_found_and_shift_enter_opens_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("a").join("deep")).unwrap();
    std::fs::write(dir.path().join("a").join("x.rs"), b"a").unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, dir.path().to_str().unwrap().into(), None);
    finish_requests(&mut app);
    let search = |app: &mut XcmdApp, names: &str| {
        let root = app.panel(0).listing.path.clone();
        let form = FindDialog::new(app.panel(0).uid, root, names.into(), Vec::new(), true);
        let criteria = Criteria { names: xcmd_core::search::Query::parse(names).unwrap(), ..Criteria::default() };
        app.find_in_tab(LOCAL, criteria, names.into(), names.into(), false, form);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.panel(0).results.as_ref().is_some_and(FindResults::is_running) || app.panel(0).listing.is_loading() {
            assert!(Instant::now() < deadline, "the search did not end");
            app.panel_mut(0).tick();
            std::thread::sleep(Duration::from_millis(5));
        }
        app.panel_mut(0).tick();
        let found = (0..app.panel(0).listing.len()).find(|&i| app.panel(0).listing.get(i).is_some()).expect("found");
        let row = found + app.panel(0).has_up() as usize;
        app.panel_mut(0).set_cursor_row(row);
    };
    app.active = 0;
    search(&mut app, "x.rs");
    app.run(&ctx, CommandId::Open);
    finish_requests(&mut app);
    assert!(app.panel(0).results.is_none());
    assert!(app.panel(0).listing.path.ends_with("a"), "{}", app.panel(0).listing.path);
    assert_eq!(app.panel(0).cursor_name().as_deref(), Some("x.rs"), "the cursor on it");

    // A folder found: Enter goes to it in its folder, Shift+Enter into it.
    app.navigate(0, dir.path().to_str().unwrap().into(), None);
    finish_requests(&mut app);
    search(&mut app, "deep/");
    app.run(&ctx, CommandId::RevealItem);
    finish_requests(&mut app);
    assert!(app.panel(0).listing.path.ends_with("deep"), "{}", app.panel(0).listing.path);
}

#[test]
fn copies_search_results_with_their_folders_or_refuses_clashes_without() {
    let dir = tempfile::tempdir().unwrap();
    let (root, dest) = (dir.path().join("root"), dir.path().join("dest"));
    std::fs::create_dir_all(root.join("a").join("deep")).unwrap();
    std::fs::create_dir_all(root.join("b")).unwrap();
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(root.join("a").join("x.rs"), b"a").unwrap();
    std::fs::write(root.join("b").join("x.rs"), b"b").unwrap();
    std::fs::write(root.join("a").join("deep").join("y.rs"), b"y").unwrap();
    std::fs::write(root.join("top.rs"), b"top").unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, root.to_str().unwrap().into(), None);
    app.navigate(1, dest.to_str().unwrap().into(), None);
    finish_requests(&mut app);
    let root_path = app.panel(0).listing.path.clone();
    let uid = app.panel(0).uid;
    let form = FindDialog::new(uid, root_path.clone(), "*.rs".into(), Vec::new(), true);
    let criteria = Criteria { names: xcmd_core::search::Query::parse("*.rs").unwrap(), ..Criteria::default() };
    app.find_in_tab(LOCAL, criteria, "*.rs".into(), "“*.rs”".into(), false, form);
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.panel(0).results.as_ref().is_some_and(FindResults::is_running) || app.panel(0).listing.is_loading() {
        assert!(Instant::now() < deadline, "the search did not end");
        app.panel_mut(0).tick();
        std::thread::sleep(Duration::from_millis(5));
    }
    app.panel_mut(0).tick();
    let p = app.panel_mut(0);
    let found: Vec<String> = (0..p.listing.len()).filter_map(|i| p.listing.get(i)).map(|r| r.entry.name.clone()).collect();
    assert_eq!(found.len(), 4, "{found:?}");
    p.selected = found.iter().cloned().collect();
    app.active = 0;

    // Flat (the default): two x.rs; refused before anything is copied.
    app.start_transfer(&ctx, Op::Copy, false);
    assert_eq!(app.ops.len(), 1);
    assert_eq!(app.ops[0].dlg.keep_folders, Some(false));
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    let error = app.ops[0].dlg.dest.as_ref().unwrap().error.clone().unwrap_or_default();
    assert!(error.contains("x.rs"), "{error}");
    assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);

    // With their folders: each where it was found, the folders made.
    app.ops[0].dlg.keep_folders = Some(true);
    app.ops[0].dlg.dest.as_mut().unwrap().error = None;
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops.is_empty());
    assert_eq!(std::fs::read(dest.join("a").join("x.rs")).unwrap(), b"a");
    assert_eq!(std::fs::read(dest.join("b").join("x.rs")).unwrap(), b"b");
    assert_eq!(std::fs::read(dest.join("a").join("deep").join("y.rs")).unwrap(), b"y");
    assert_eq!(std::fs::read(dest.join("top.rs")).unwrap(), b"top");
    assert!(app.transfer_keep_folders, "chosen for next time");

    // Next time (the copy cleared the selection: selected again): with
    // their folders, as chosen.
    app.panel_mut(0).selected = found.into_iter().collect();
    app.start_transfer(&ctx, Op::Copy, false);
    assert_eq!(app.ops.len(), 1);
    assert_eq!(app.ops[0].dlg.keep_folders, Some(true));
    assert_eq!(app.ops[0].dlg.clash(), None);
}

#[test]
fn searches_are_places_in_the_history_and_can_expire() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src").join("app.rs"), b"fn main() {}").unwrap();
    std::fs::write(dir.path().join("notes.txt"), b"notes").unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, dir.path().to_str().unwrap().into(), None);
    finish_requests(&mut app);
    let root = app.panel(0).listing.path.clone();
    let sep = app.panel(0).sep.clone();
    let found = path::join("src", "app.rs", &sep);
    let wait = |app: &mut XcmdApp| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.panel(0).results.as_ref().is_some_and(FindResults::is_running) || app.panel(0).listing.is_loading() {
            assert!(Instant::now() < deadline, "the search did not end");
            app.panel_mut(0).tick();
            std::thread::sleep(Duration::from_millis(5));
        }
        app.panel_mut(0).tick();
    };
    let uid = app.panel(0).uid;
    let form = FindDialog::new(uid, root.clone(), "*.rs".into(), Vec::new(), true);
    let criteria = Criteria { names: xcmd_core::search::Query::parse("*.rs").unwrap(), ..Criteria::default() };
    app.find_in_tab(LOCAL, criteria, "*.rs".into(), "“*.rs”".into(), false, form);
    wait(&mut app);
    assert!(app.panel(0).listing.row_by_name(&found).is_some());
    assert!(app.panel(0).listing.row_by_name("notes.txt").is_none());
    assert_eq!(app.panel(0).back.last().map(|v| (v.path.as_str(), v.search.is_some())), Some((root.as_str(), false)), "the folder searched, before it");
    // On to a folder, and back: the same items, as they were kept.
    app.navigate(0, path::join(&root, "src", &sep), None);
    finish_requests(&mut app);
    assert!(!app.panel(0).in_search());
    app.go_history(0, true);
    assert!(app.panel(0).results.as_ref().is_some_and(|r| !r.expired && !r.is_running()));
    assert!(app.panel(0).listing.row_by_name(&found).is_some(), "shown again from the cache, not searched again");
    assert_eq!(app.panel(0).tab_label(), path::file_name(&root, &sep), "named after the folder searched");
    // Back once more: the folder searched; forward: the search again,
    // and once its items are no longer kept, the offer to search again.
    app.go_history(0, true);
    finish_requests(&mut app);
    assert!(!app.panel(0).in_search());
    assert_eq!(app.panel(0).listing.path, root);
    app.cache = DirCache::new(CACHE_DIRS, CACHE_BYTES);
    app.go_history(0, false);
    assert!(app.panel(0).results.as_ref().is_some_and(|r| r.expired));
    assert!(app.panel(0).listing.is_empty());
    app.refresh(0);
    wait(&mut app);
    assert!(app.panel(0).results.as_ref().is_some_and(|r| !r.expired));
    assert!(app.panel(0).listing.row_by_name(&found).is_some(), "searched again");
    // Searching again is no new place in the history.
    assert_eq!(app.panel(0).back.last().map(|v| v.path.as_str()), Some(root.as_str()));
}

#[test]
fn ctrl_arrows_on_found_items_go_to_their_folder() {
    let place = |name: &str, here| found_item_place("C:\\p", name, &path::join("C:\\p", name, "\\"), "\\", here);
    let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    assert_eq!(place("src\\deep\\y.rs", false), pair("C:\\p\\src\\deep", "y.rs"), "the other panel: its folder, at it");
    assert_eq!(place("a.txt", false), pair("C:\\p", "a.txt"));
    assert_eq!(place("src\\data.zip", false), pair("C:\\p\\src", "data.zip"), "inside an archive: at the archive");
    assert_eq!(place("src\\deep\\y.rs", true), pair("C:\\p", "src"), "this panel: the folder searched");
    assert_eq!(place("a.txt", true), pair("C:\\p", "a.txt"));
    let unix = found_item_place("/", "etc/hosts", "/etc/hosts", "/", false);
    assert_eq!(unix, pair("/etc", "hosts"));
}

#[test]
fn operations_on_found_items_are_grouped_by_folder() {
    let names: Vec<String> = ["a.txt", "src\\x.rs", "src\\util", "b", "src\\deep\\y.rs"].map(String::from).into();
    let folders = vec!["src\\util".to_owned(), "b".to_owned()];
    let g = op_groups("C:\\p", &names, &folders, "\\");
    let summary: Vec<(&str, &str, Vec<&str>, Vec<&str>)> = g
        .iter()
        .map(|g| (g.dir.as_str(), g.sub.as_str(), g.names.iter().map(String::as_str).collect(), g.folders.iter().map(String::as_str).collect()))
        .collect();
    assert_eq!(
        summary,
        [
            ("C:\\p", "", vec!["a.txt", "b"], vec!["b"]),
            ("C:\\p\\src", "src", vec!["x.rs", "util"], vec!["util"]),
            ("C:\\p\\src\\deep", "src\\deep", vec!["y.rs"], vec![]),
        ]
    );
    let one = op_groups("/home", &["a".to_owned(), "b".to_owned()], &[], "/");
    assert!(one.len() == 1 && one[0].dir == "/home" && one[0].sub.is_empty(), "a folder's items: as they are");
}

#[test]
fn key_map() {
    let none = Modifiers::NONE;
    assert!(matches!(key_action(Key::Home, ctrl()), Some(KeyAction::Move(Move::Home))));
    assert!(matches!(key_action(Key::End, ctrl()), Some(KeyAction::Move(Move::End))));
    assert!(matches!(key_action(Key::PageUp, ctrl()), Some(KeyAction::Run(CommandId::GoUp))));
    assert!(matches!(key_action(Key::PageDown, ctrl()), Some(KeyAction::Run(CommandId::OpenContainer))));
    assert!(matches!(key_action(Key::PageDown, none), Some(KeyAction::Move(Move::PageDown))));
    let ctrl_shift = Modifiers { shift: true, ..ctrl() };
    assert!(matches!(key_action(Key::P, ctrl_shift), Some(KeyAction::Run(CommandId::ShowPalette))));
    assert!(key_action(Key::Plus, ctrl()).is_none(), "zoom keys stay with egui");
    assert!(key_action(Key::A, none).is_none());
    assert!(matches!(key_action(Key::Enter, Modifiers::ALT), Some(KeyAction::Run(CommandId::Properties))));
    assert!(matches!(key_action(Key::Z, Modifiers::COMMAND), Some(KeyAction::Run(CommandId::UndoProperties))));
    let alt_shift = Modifiers { shift: true, ..Modifiers::ALT };
    assert!(matches!(key_action(Key::Enter, alt_shift), Some(KeyAction::Run(CommandId::CalcSizes))));
    assert!(matches!(key_action(Key::T, ctrl()), Some(KeyAction::Run(CommandId::NewTab))));
    assert!(matches!(key_action(Key::T, ctrl_shift), Some(KeyAction::Run(CommandId::ReopenTab))));
    assert!(matches!(key_action(Key::Tab, ctrl()), Some(KeyAction::Run(CommandId::NextTab))));
    assert!(matches!(key_action(Key::Tab, ctrl_shift), Some(KeyAction::Run(CommandId::PrevTab))));
    assert!(matches!(key_action(Key::PageUp, ctrl_shift), Some(KeyAction::Run(CommandId::MoveTabLeft))));
    assert!(matches!(key_action(Key::PageDown, ctrl_shift), Some(KeyAction::Run(CommandId::MoveTabRight))));
    assert!(matches!(key_action(Key::PageUp, ctrl()), Some(KeyAction::Run(CommandId::GoUp))));
    let alt = Modifiers { alt: true, ..Default::default() };
    assert!(matches!(key_action(Key::ArrowLeft, alt), Some(KeyAction::Run(CommandId::Back))));
    assert!(matches!(key_action(Key::ArrowRight, alt), Some(KeyAction::Run(CommandId::Forward))));
    assert!(matches!(key_action(Key::ArrowLeft, ctrl()), Some(KeyAction::Run(CommandId::FolderToLeft))));
    assert!(matches!(key_action(Key::ArrowLeft, none), Some(KeyAction::ScrollColumns(d)) if d < 0.0));
    assert!(matches!(key_action(Key::ArrowRight, none), Some(KeyAction::ScrollColumns(d)) if d > 0.0));
    assert!(matches!(key_action(Key::ArrowRight, ctrl()), Some(KeyAction::Run(CommandId::FolderToRight))));
    assert!(matches!(key_action(Key::Tab, none), Some(KeyAction::Run(CommandId::SwitchPanel))));
    assert!(matches!(key_action(Key::Num9, ctrl()), Some(KeyAction::Run(CommandId::GoToTab(9)))));
    assert!(matches!(key_action(Key::Comma, ctrl()), Some(KeyAction::Run(CommandId::OpenSettings))));
    let shift = Modifiers { shift: true, ..Default::default() };
    assert!(matches!(key_action(Key::F7, none), Some(KeyAction::Run(CommandId::NewFolder))));
    assert!(matches!(key_action(Key::F7, Modifiers::ALT), Some(KeyAction::Run(CommandId::FindFiles))));
    assert!(matches!(key_action(Key::F5, Modifiers::ALT), Some(KeyAction::Run(CommandId::Pack))));
    assert!(matches!(key_action(Key::F9, Modifiers::ALT), Some(KeyAction::Run(CommandId::Extract))));
    assert!(matches!(key_action(Key::F5, Modifiers::ALT), Some(KeyAction::Run(CommandId::Pack))));
    assert!(matches!(key_action(Key::F5, Modifiers::ALT | Modifiers::SHIFT), Some(KeyAction::Run(CommandId::PackMove))));
    assert!(matches!(key_action(Key::ArrowDown, Modifiers::ALT), Some(KeyAction::Run(CommandId::NextChangedFile))));
    assert!(matches!(key_action(Key::ArrowUp, Modifiers::ALT), Some(KeyAction::Run(CommandId::PrevChangedFile))));
    assert!(matches!(key_action(Key::Enter, Modifiers::SHIFT), Some(KeyAction::Run(CommandId::RevealItem))));
    assert!(matches!(key_action(Key::F3, none), Some(KeyAction::Run(CommandId::View))));
    assert!(matches!(key_action(Key::F4, none), Some(KeyAction::Run(CommandId::Edit))));
    assert!(matches!(key_action(Key::F4, Modifiers::SHIFT), Some(KeyAction::Run(CommandId::EditNew))));
    assert!(matches!(key_action(Key::F3, Modifiers::SHIFT), Some(KeyAction::Run(CommandId::QuickView))));
    assert!(matches!(key_action(Key::F3, Modifiers::COMMAND), Some(KeyAction::Run(CommandId::CompareFiles))));
    assert!(matches!(
        key_action(Key::F3, Modifiers::COMMAND | Modifiers::SHIFT),
        Some(KeyAction::Run(CommandId::CompareFilesInPanels))
    ));
    assert!(matches!(key_action(Key::F6, shift), Some(KeyAction::Run(CommandId::MoveHere))));
    assert!(matches!(key_action(Key::F5, shift), Some(KeyAction::Run(CommandId::CopyHere))));
    assert!(matches!(key_action(Key::F2, none), Some(KeyAction::Run(CommandId::Rename))));
    assert!(matches!(key_action(Key::M, Modifiers::COMMAND), Some(KeyAction::Run(CommandId::MultiRename))));
    assert!(matches!(key_action(Key::M, Modifiers::COMMAND | Modifiers::SHIFT), Some(KeyAction::Run(CommandId::UndoMultiRename))));
    assert!(matches!(key_action(Key::F2, Modifiers::SHIFT), Some(KeyAction::Run(CommandId::Compare))));
    assert!(matches!(key_action(Key::F6, none), Some(KeyAction::Run(CommandId::Move))));
    assert!(matches!(key_action(Key::F5, none), Some(KeyAction::Run(CommandId::Copy))));
    assert!(matches!(key_action(Key::R, ctrl()), Some(KeyAction::Run(CommandId::Refresh))));
    assert!(matches!(key_action(Key::F8, none), Some(KeyAction::Run(CommandId::Delete))));
    assert!(matches!(key_action(Key::Delete, none), Some(KeyAction::Run(CommandId::Delete))));
    assert!(matches!(key_action(Key::Delete, shift), Some(KeyAction::Run(CommandId::DeletePermanently))));
    assert!(matches!(key_action(Key::F8, shift), Some(KeyAction::Run(CommandId::DeletePermanently))));
    // Windows: Shift+Delete arrives as a Cut event; Ctrl+X too, but isn't ours.
    assert!(matches!(event_action(&Keymap::default(), &egui::Event::Cut, shift), Some(KeyAction::Run(CommandId::DeletePermanently))));
    assert!(matches!(event_action(&Keymap::default(), &egui::Event::Cut, ctrl()), Some(KeyAction::Run(CommandId::CutToClipboard))));
    assert!(matches!(event_action(&Keymap::default(), &egui::Event::Copy, ctrl()), Some(KeyAction::Run(CommandId::CopyToClipboard))));
    assert!(event_action(&Keymap::default(), &egui::Event::Cut, none).is_none(), "a keyboard's own Cut key");
    assert!(matches!(key_action(Key::ArrowDown, shift), Some(KeyAction::Extend(Move::Down))));
    assert!(matches!(key_action(Key::End, shift), Some(KeyAction::Extend(Move::End))));
    assert!(matches!(key_action(Key::Insert, none), Some(KeyAction::Toggle(true))));
    assert!(matches!(key_action(Key::Space, none), Some(KeyAction::Toggle(false))));
    assert!(matches!(key_action(Key::A, ctrl()), Some(KeyAction::Run(CommandId::SelectAll))));
    let text = |t: &str| egui::Event::Text(t.into());
    assert!(matches!(event_action(&Keymap::default(), &text("+"), none), Some(KeyAction::Run(CommandId::SelectPattern))));
    assert!(matches!(event_action(&Keymap::default(), &text("*"), none), Some(KeyAction::Run(CommandId::InvertSelection))));
    assert!(event_action(&Keymap::default(), &text("a"), none).is_none());
    assert!(matches!(key_action(Key::F, ctrl()), Some(KeyAction::Run(CommandId::Filter))));
    assert!(matches!(key_action(Key::Period, alt), Some(KeyAction::Run(CommandId::ToggleHidden))));
    let ctrl_shift_period = Modifiers { shift: true, ..ctrl() };
    if cfg!(target_os = "macos") {
        assert!(key_action(Key::H, ctrl()).is_none(), "Cmd+H is the system's: hide the app");
        assert!(matches!(key_action(Key::Period, ctrl_shift_period), Some(KeyAction::Run(CommandId::ToggleHidden))));
    } else {
        assert!(matches!(key_action(Key::H, ctrl()), Some(KeyAction::Run(CommandId::ToggleHidden))));
        assert!(key_action(Key::Period, ctrl_shift_period).is_none());
    }
    assert!(matches!(key_action(Key::Escape, none), Some(KeyAction::Escape)));
}

#[test]
fn typing_into_quick_search_and_the_filter() {
    let none = Modifiers::NONE;
    let shift = Modifiers { shift: true, ..Default::default() };
    let key = |k| egui::Event::Key { key: k, physical_key: None, pressed: true, repeat: false, modifiers: none };
    assert_eq!(box_input(&egui::Event::Text("ä".into())), Some(BoxInput::Text("ä".into())));
    assert_eq!(box_input(&egui::Event::Paste("a\nb".into())), Some(BoxInput::Text("ab".into())));
    assert_eq!(box_input(&key(Key::Backspace)), Some(BoxInput::Backspace));
    // Keys that type something do nothing themselves: their text follows.
    assert_eq!(box_key(Key::A, none), BoxInput::Swallow);
    assert_eq!(box_key(Key::Space, none), BoxInput::Swallow);
    assert_eq!(box_key(Key::Minus, shift), BoxInput::Swallow);
    assert_eq!(box_key(Key::V, Modifiers { alt: true, ..ctrl() }), BoxInput::Swallow, "AltGr");
    assert_eq!(box_key(Key::V, ctrl()), BoxInput::Swallow, "the paste comes as text");
    assert_eq!(box_key(Key::Insert, shift), BoxInput::Swallow, "Shift+Insert pastes");
    assert_eq!(box_key(Key::ArrowDown, none), BoxInput::Next);
    assert_eq!(box_key(Key::ArrowUp, none), BoxInput::Prev);
    assert_eq!(box_key(Key::Insert, none), BoxInput::Toggle);
    assert_eq!(box_key(Key::S, ctrl()), BoxInput::Search);
    assert!(matches!(key_action(Key::S, ctrl()), Some(KeyAction::Run(CommandId::Search))));
    assert!(matches!(key_action(Key::D, ctrl()), Some(KeyAction::Run(CommandId::Bookmarks))));
    assert!(matches!(key_action(Key::D, Modifiers { shift: true, ..ctrl() }), Some(KeyAction::Run(CommandId::ToggleBookmark))));
    assert_eq!(box_key(Key::F, ctrl()), BoxInput::Filter);
    // Anything else ends typing and does its usual job.
    assert_eq!(box_key(Key::ArrowLeft, none), BoxInput::Edit(EditKey::Left, false));
    assert_eq!(box_key(Key::ArrowRight, shift), BoxInput::Edit(EditKey::Right, true), "Shift selects");
    assert_eq!(box_key(Key::ArrowLeft, ctrl()), BoxInput::Edit(EditKey::WordLeft, false), "not Ctrl+← the command");
    assert_eq!(box_key(Key::ArrowRight, Modifiers { shift: true, ..ctrl() }), BoxInput::Edit(EditKey::WordRight, true));
    assert_eq!(box_key(Key::Home, shift), BoxInput::Edit(EditKey::Home, true));
    assert_eq!(box_key(Key::End, none), BoxInput::Edit(EditKey::End, false));
    assert_eq!(box_key(Key::Delete, none), BoxInput::Edit(EditKey::Delete, false), "deletes a character, not the file");
    assert_eq!(box_key(Key::Delete, shift), BoxInput::CutText, "Shift+Del cuts the text, never deletes the file");
    assert_eq!(box_input(&egui::Event::Cut), Some(BoxInput::CutText));
    assert_eq!(box_input(&egui::Event::Copy), Some(BoxInput::CopyText));
    assert_eq!(box_key(Key::A, ctrl()), BoxInput::SelectAll, "the text, not every item");
    assert_eq!(box_key(Key::Backspace, ctrl()), BoxInput::Edit(EditKey::DeleteWordLeft, false));
    assert_eq!(box_key(Key::Delete, ctrl()), BoxInput::Edit(EditKey::DeleteWordRight, false));
    for (k, m) in [(Key::Tab, none), (Key::F5, none), (Key::ArrowDown, shift), (Key::R, ctrl()), (Key::PageDown, none)] {
        assert_eq!(box_key(k, m), BoxInput::Other, "{k:?}");
    }
    assert!(starts_search("a") && starts_search("Ž") && starts_search("1") && starts_search("."));
    assert!(!starts_search("+") && !starts_search("-") && !starts_search("*") && !starts_search(" "));
}

#[test]
fn checks_where_to_copy() {
    let rules = NameRules::basic("/");
    let names = vec!["docs".to_owned()];
    let folders = names.clone();
    let check = |op, to: &str, name: Option<&str>| transfer_check(op, &rules, "/", "/a", &names, &folders, to, name, false);
    assert!(check(Op::Copy, "/b", Some("docs")) == Ok(None));
    assert!(check(Op::Copy, "/b/", Some("new")).unwrap().unwrap().contains("“new”"));
    assert!(check(Op::Copy, "  ", Some("docs")).is_err());
    assert!(check(Op::Copy, "/a/docs", Some("docs")).unwrap_err().contains("into itself"));
    assert!(check(Op::Move, "/a/docs/x", Some("docs")).unwrap_err().contains("into itself"));
    assert!(check(Op::Copy, "/a/docs2", Some("docs")).is_ok(), "only inside the folder itself");
    assert!(check(Op::Copy, "/a/", Some("docs")).unwrap().unwrap().contains("next to it"));
    assert!(check(Op::Move, "/a", Some("docs")).is_err());
    assert!(check(Op::Move, "/a", Some("papers")).is_ok(), "moving in place renames");
    assert!(check(Op::Copy, "/b", Some("a/b")).is_err(), "names follow the rules");
    assert!(transfer_check(Op::Move, &rules, "/", "", &names, &folders, "", Some("papers"), true).is_ok());
    assert!(transfer_check(Op::Move, &rules, "/", "", &names, &folders, "/docs/sub", Some("docs"), true).is_err());
    assert!(transfer_check(Op::Move, &rules, "/", "/a", &names, &folders, "", Some("docs"), true).is_ok());
}

#[test]
fn compare_f3_opens_the_pair_from_either_side_including_blank_rows() {
    let before = tempfile::tempdir().unwrap();
    let after = tempfile::tempdir().unwrap();
    std::fs::write(before.path().join("both.txt"), "old\n").unwrap();
    std::fs::write(after.path().join("both.txt"), "new\n").unwrap();
    std::fs::write(after.path().join("only-right.txt"), "added\n").unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, before.path().to_str().unwrap().into(), None);
    app.navigate(1, after.path().to_str().unwrap().into(), None);
    finish_requests(&mut app);
    app.toggle_compare();
    for (name, active) in [("both.txt", 1), ("only-right.txt", 0)] {
        app.active = active;
        let row = app.panel(active).compare.as_ref().unwrap().pairs.find(name, false).unwrap() + 1;
        app.panel_mut(active).set_cursor_row(row);
        app.sync_compare();
        let windows = app.viewers.len();
        app.view_command(&ctx);
        assert_eq!(app.viewers.len(), windows + 1);
        let target = app.viewers.last().unwrap().viewer.target();
        if active == 1 {
            assert!(matches!(target, viewer::Target::File { path, .. } if path == before.path().join(name).to_str().unwrap()),
                "the left file is before even when F3 is pressed in the right panel");
        } else {
            assert!(matches!(target, viewer::Target::File { path, .. } if path == after.path().join(name).to_str().unwrap()),
                "a file on one side only is viewed as any file, also from the blank row");
            assert!(app.viewers.last().unwrap().compared_target().is_none(), "not compared with an empty side");
        }
    }
    app.end_compare();
    app.active = 1;
    assert!(app.panel_mut(1).select_name("both.txt"));
    app.view_command(&ctx);
    assert!(matches!(app.viewers.last().unwrap().viewer.target(), viewer::Target::File { path, .. }
        if path == after.path().join("both.txt").to_str().unwrap()), "ordinary F3 still opens only the active file");
}

#[test]
fn ctrl_f3_compares_two_files_outside_compare_mode() {
    let (left, right) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(left.path().join("a.txt"), "one\n").unwrap();
    std::fs::write(left.path().join("b.txt"), "two\n").unwrap();
    std::fs::write(right.path().join("c.txt"), "three\n").unwrap();
    std::fs::write(left.path().join("same.txt"), "four\n").unwrap();
    std::fs::write(right.path().join("Same.txt"), "five\n").unwrap();
    std::fs::create_dir(right.path().join("dir")).unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, left.path().to_str().unwrap().into(), None);
    app.navigate(1, right.path().to_str().unwrap().into(), None);
    finish_requests(&mut app);
    app.active = 0;
    let path = |t: &viewer::Target| match t {
        viewer::Target::File { path, .. } => path.clone(),
        other => panic!("{other:?}"),
    };
    let in_panels = |app: &XcmdApp| {
        let [a, b] = app.diff.as_ref().expect("compared in the panels").targets();
        (path(a), path(b))
    };
    let in_window = |app: &XcmdApp| {
        let w = app.viewers.last().expect("a window");
        (path(w.viewer.target()), path(w.compared_target().expect("comparing")))
    };
    let file = |d: &tempfile::TempDir, n: &str| d.path().join(n).to_str().unwrap().to_owned();
    // Ctrl+F3: the file under the cursor in each panel, in a window.
    assert!(app.panel_mut(0).select_name("b.txt"));
    assert!(app.panel_mut(1).select_name("c.txt"));
    app.run(&ctx, CommandId::CompareFiles);
    assert_eq!(app.viewers.len(), 1);
    assert_eq!(in_window(&app), (file(&left, "b.txt"), file(&right, "c.txt")));
    assert!(app.diff.is_none());
    // Ctrl+Shift+F3: in the panels; again: closed.
    app.run(&ctx, CommandId::CompareFilesInPanels);
    assert_eq!(in_panels(&app), (file(&left, "b.txt"), file(&right, "c.txt")));
    assert_eq!(app.diff_tabs, [true, true], "both panels' tabs are joined to it");
    app.run(&ctx, CommandId::CompareFilesInPanels);
    assert!(app.diff.is_none());
    // Two selected in the active panel: in the list's order.
    app.panel_mut(0).selected.extend(["b.txt".to_owned(), "a.txt".to_owned()]);
    app.run(&ctx, CommandId::CompareFilesInPanels);
    assert_eq!(in_panels(&app), (file(&left, "a.txt"), file(&left, "b.txt")));
    assert_eq!(app.diff_tabs, [true, false], "only the left panel's tab: the right one has neither file");
    // Ctrl+F3 there: the same comparison moves into a window.
    app.run(&ctx, CommandId::CompareFiles);
    assert!(app.diff.is_none());
    assert_eq!(app.viewers.len(), 2);
    assert_eq!(in_window(&app), (file(&left, "a.txt"), file(&left, "b.txt")));
    // A file selected in each panel: the left one before, also from the right panel.
    let close = |app: &mut XcmdApp| {
        app.run(&ctx, CommandId::CompareFilesInPanels);
        assert!(app.diff.is_none());
    };
    app.panel_mut(0).selected = ["a.txt".to_owned()].into();
    app.panel_mut(1).selected = ["c.txt".to_owned()].into();
    app.active = 1;
    app.run(&ctx, CommandId::CompareFilesInPanels);
    assert_eq!(in_panels(&app), (file(&left, "a.txt"), file(&right, "c.txt")));
    assert_eq!(app.diff_tabs, [true, true]);
    close(&mut app);
    app.active = 0;
    app.panel_mut(1).selected.clear();
    // One selected, and the file of that name in the other panel (in any case).
    app.panel_mut(0).selected = ["same.txt".to_owned()].into();
    app.run(&ctx, CommandId::CompareFilesInPanels);
    assert_eq!(in_panels(&app), (file(&left, "same.txt"), file(&right, "Same.txt")));
    close(&mut app);
    // One selected with no file of its name there: the one under the other's cursor.
    app.panel_mut(0).selected = ["a.txt".to_owned()].into();
    app.run(&ctx, CommandId::CompareFilesInPanels);
    assert_eq!(in_panels(&app), (file(&left, "a.txt"), file(&right, "c.txt")));
    close(&mut app);
    // Nothing selected: the file under the cursor, and the file of that name.
    app.panel_mut(0).selected.clear();
    assert!(app.panel_mut(0).select_name("same.txt"));
    app.run(&ctx, CommandId::CompareFilesInPanels);
    assert_eq!(in_panels(&app), (file(&left, "same.txt"), file(&right, "Same.txt")));
    close(&mut app);
    // Three selected, or a folder under the cursor: nothing opens.
    app.panel_mut(0).selected = ["a.txt".to_owned(), "b.txt".to_owned(), "same.txt".to_owned()].into();
    app.run(&ctx, CommandId::CompareFiles);
    app.run(&ctx, CommandId::CompareFilesInPanels);
    app.panel_mut(0).selected.clear();
    assert!(app.panel_mut(0).select_name("b.txt"));
    assert!(app.panel_mut(1).select_name("dir"));
    app.run(&ctx, CommandId::CompareFiles);
    app.run(&ctx, CommandId::CompareFilesInPanels);
    assert!(app.diff.is_none());
    assert_eq!(app.viewers.len(), 2);
}

#[test]
fn shift_f3_compares_a_pair_of_files_in_the_panels() {
    let before = tempfile::tempdir().unwrap();
    let after = tempfile::tempdir().unwrap();
    std::fs::write(before.path().join("both.txt"), "old\n").unwrap();
    std::fs::write(after.path().join("both.txt"), "new\n").unwrap();
    std::fs::write(after.path().join("only-right.txt"), "added\n").unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, before.path().to_str().unwrap().into(), None);
    app.navigate(1, after.path().to_str().unwrap().into(), None);
    finish_requests(&mut app);
    app.toggle_compare();
    let to = |app: &mut XcmdApp, name: &str| {
        let row = app.panel(0).compare.as_ref().unwrap().pairs.find(name, false).unwrap() + 1;
        app.panel_mut(0).set_cursor_row(row);
        app.sync_compare();
    };
    to(&mut app, "both.txt");
    app.run(&ctx, CommandId::QuickView);
    let file = |d: &tempfile::TempDir| d.path().join("both.txt").to_str().unwrap().to_owned();
    let targets = |app: &XcmdApp| {
        app.diff.as_ref().map(|d| d.targets().map(|t| match t {
            viewer::Target::File { path, .. } => path.clone(),
            other => panic!("{other:?}"),
        }))
    };
    assert_eq!(targets(&app), Some([file(&before), file(&after)]));
    assert!(app.pane.is_none() && app.compare.is_some(), "compare mode goes on below it");
    // Ctrl+U swaps the panels, and the files with them.
    app.run(&ctx, CommandId::SwapPanels);
    assert_eq!(targets(&app), Some([file(&after), file(&before)]));
    app.run(&ctx, CommandId::SwapPanels);
    assert_eq!(targets(&app), Some([file(&before), file(&after)]));
    // Shift+F3 again closes it; a command that needs a list does too.
    app.run(&ctx, CommandId::QuickView);
    assert!(app.diff.is_none());
    app.run(&ctx, CommandId::QuickView);
    app.run(&ctx, CommandId::ShowPalette);
    assert!(app.diff.is_some(), "the palette doesn't need a list");
    app.palette.close();
    app.run(&ctx, CommandId::Refresh);
    assert!(app.diff.is_none());
    // (Refreshing lists both folders again: back to the pair once they are.)
    finish_requests(&mut app);
    app.sync_compare();
    to(&mut app, "both.txt");
    // F3 (or its button): into a window.
    app.run(&ctx, CommandId::QuickView);
    assert!(app.diff.is_some());
    app.diff_action(&ctx, viewer::Action::PopOut);
    assert!(app.diff.is_none());
    assert!(app.viewers.last().unwrap().compared_target().is_some());
    // On a file on one side only: shown in the panels too, the other
    // side empty, and compare mode goes on below it.
    to(&mut app, "only-right.txt");
    app.run(&ctx, CommandId::QuickView);
    let sides = app.diff.as_ref().map(|d| d.targets().map(|t| t.clone()));
    let only = after.path().join("only-right.txt").to_str().unwrap().to_owned();
    assert!(matches!(&sides, Some([viewer::Target::Nothing, viewer::Target::File { path, .. }]) if *path == only), "{sides:?}");
    assert!(app.pane.is_none() && app.compare.is_some());
    app.run(&ctx, CommandId::QuickView);
    assert!(app.diff.is_none() && app.compare.is_some(), "Shift+F3 again: back to compare mode");
}

#[test]
fn compare_mode_lists_both_folders_as_one_and_moves_them_together() {
    let (before, after) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let write = |d: &std::path::Path, name: &str, text: &str| std::fs::write(d.join(name), text).unwrap();
    for d in [before.path(), after.path()] {
        std::fs::create_dir(d.join("src")).unwrap();
        write(d, "same.txt", "x");
    }
    std::fs::create_dir(after.path().join("docs")).unwrap();
    write(before.path(), "gone.txt", "x");
    write(after.path(), "new.txt", "x");
    write(before.path(), "grew.txt", "x");
    write(after.path(), "grew.txt", "xyz");
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    let (b, a) = (before.path().to_str().unwrap().to_owned(), after.path().to_str().unwrap().to_owned());
    app.navigate(0, b, None);
    app.navigate(1, a, None);
    finish_requests(&mut app);
    // As the plugin wrote them.
    let (b, a) = (app.panel(0).listing.path.clone(), app.panel(1).listing.path.clone());
    app.active = 0;
    app.toggle_compare();
    let shown = |app: &XcmdApp| -> Vec<String> {
        let pairs = &app.panel(0).compare.as_ref().expect("compare mode").pairs;
        pairs.items.iter().map(|p| format!("{}{}", p.state.marker(), p.name)).collect()
    };
    assert_eq!(shown(&app), ["+docs", "src", "−gone.txt", "~grew.txt", "+new.txt", "same.txt"]);
    // Alt+↓ / Alt+↑: from one changed file to the next (folders and
    // the same files passed by), not past the ends.
    let at = |app: &XcmdApp| app.panel(app.active).pair_at(app.panel(app.active).cursor).map(|p| p.name.clone());
    for name in ["gone.txt", "grew.txt", "new.txt", "new.txt"] {
        app.run(&ctx, CommandId::NextChangedFile);
        app.sync_compare();
        assert_eq!(at(&app).as_deref(), Some(name));
    }
    app.run(&ctx, CommandId::PrevChangedFile);
    app.sync_compare();
    assert_eq!(at(&app).as_deref(), Some("grew.txt"));
    assert_eq!(app.panel(1).cursor, app.panel(0).cursor, "both panels' cursors go there");
    app.panel_mut(0).set_cursor_row(0);
    app.sync_compare();
    // Row for row: blank where a side has no item.
    assert_eq!(app.panel(0).ui_len(), app.panel(1).ui_len());
    let row = |app: &XcmdApp, name: &str, dir: bool| app.panel(0).compare.as_ref().unwrap().pairs.find(name, dir).unwrap() + 1;
    let docs = row(&app, "docs", true);
    assert!(app.panel(0).item(docs).is_none() && app.panel(1).item(docs).is_some());
    assert!(app.panel(1).item(row(&app, "gone.txt", false)).is_none());
    // One cursor.
    app.panel_mut(0).move_cursor(Move::Down);
    app.panel_mut(0).move_cursor(Move::Down);
    app.sync_compare();
    assert_eq!((app.panel(0).cursor, app.panel(1).cursor), (2, 2));

    // A folder only on the right, entered from the left's blank row:
    // both sides go there.
    app.panel_mut(0).set_cursor_row(docs);
    app.sync_compare();
    app.open_at_cursor(0);
    finish_requests(&mut app);
    app.sync_compare();
    assert!(app.compare.is_some());
    assert!(app.panel(0).listing.missing, "not on the left");
    assert!(app.panel(1).listing.path.ends_with("docs"));
    assert!(app.panel(0).listing.path.ends_with("docs"));
    // Up: both, with the cursor on the folder they came from.
    app.go_up(1);
    finish_requests(&mut app);
    app.sync_compare();
    assert_eq!((app.panel(0).listing.path.as_str(), app.panel(1).listing.path.as_str()), (b.as_str(), a.as_str()));
    assert_eq!(app.panel(0).pair_at(app.panel(0).cursor).map(|p| p.name.as_str()), Some("docs"));
    assert_eq!(app.panel(1).cursor, app.panel(0).cursor);

    // Swapped panels: still comparing, the other way round.
    app.run(&ctx, CommandId::SwapPanels);
    app.sync_compare();
    assert_eq!(shown(&app), ["−docs", "src", "+gone.txt", "~grew.txt", "−new.txt", "same.txt"]);
    app.run(&ctx, CommandId::SwapPanels);
    app.sync_compare();

    // Only differences.
    app.compare_command(CommandId::CompareOnlyDifferences);
    assert_eq!(shown(&app), ["+docs", "−gone.txt", "~grew.txt", "+new.txt"]);
    app.compare_command(CommandId::SelectDifferences);
    assert!(app.panel(0).selected.contains("gone.txt") && app.panel(1).selected.contains("new.txt"));
    assert!(!app.panel(0).selected.contains("grew.txt"), "same time, only the size differs");

    // Up from the compared folders: compare mode ends, nobody moves.
    app.go_up(0);
    assert!(app.compare.is_none());
    assert!(app.panel(0).compare.is_none() && app.panel(1).compare.is_none());
    assert_eq!(app.panel(0).listing.path, b);

    // Going elsewhere in a compared tab ends it too.
    app.toggle_compare();
    assert!(app.compare.is_some());
    let sep = app.panel(0).sep.clone();
    app.navigate(0, path::join(&b, "src", &sep), None);
    assert!(app.compare.is_none());
    finish_requests(&mut app);
    // As does another tab.
    app.navigate(0, b.clone(), None);
    finish_requests(&mut app);
    app.toggle_compare();
    app.run(&ctx, CommandId::NewTab);
    app.sync_compare();
    assert!(app.compare.is_none());
    assert!(app.sides[0].tabs.iter().all(|t| t.compare.is_none()));
}

/// Ctrl+R in a folder that was deleted, with the cursor on an item.
#[test]
fn refreshing_a_deleted_folder_says_so() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.txt", "b.txt"] {
        std::fs::write(dir.path().join(name), "x").unwrap();
    }
    let ctx = egui::Context::default();
    let other = tempfile::tempdir().unwrap();
    let mut app = comparing(&ctx, dir.path(), other.path());
    app.end_compare();
    app.panel_mut(0).select_name("b.txt");
    std::fs::remove_dir_all(dir.path()).unwrap();
    app.refresh(0);
    finish_requests(&mut app);
    assert!(app.panel(0).listing.missing && app.panel(0).listing.is_empty());
}

/// A folder renamed or moved in xcmd: panels showing it, or a folder in it,
/// follow, and so do histories.
#[test]
fn panels_follow_a_folder_renamed_or_moved() {
    let dir = tempfile::tempdir().unwrap();
    let at = |parts: &[&str]| parts.iter().fold(dir.path().to_owned(), |p, part| p.join(part));
    std::fs::create_dir_all(at(&["photos", "sub"])).unwrap();
    std::fs::create_dir_all(at(&["photos2"])).unwrap();
    std::fs::create_dir_all(at(&["else"])).unwrap();
    for name in ["a.txt", "b.txt"] {
        std::fs::write(at(&["photos", "sub", name]), "x").unwrap();
    }
    let text = |parts: &[&str]| at(parts).to_str().unwrap().to_owned();
    let ctx = egui::Context::default();
    let mut app = comparing(&ctx, dir.path(), &at(&["photos"]));
    app.end_compare();
    app.navigate(1, text(&["photos", "sub"]), None);
    finish_requests(&mut app);
    app.panel_mut(1).select_name("b.txt");
    app.panel_mut(1).selected.insert("a.txt".into());
    app.new_tab(1, text(&["photos2"]), false);
    finish_requests(&mut app);
    let same_rows = |app: &XcmdApp| {
        let p = app.panel(1);
        assert_eq!((p.cursor_name().as_deref(), p.selected.len(), p.listing.len()), (Some("b.txt"), 1, 2));
        assert!(p.listing.state == LoadState::Complete && !p.listing.missing);
    };

    // F2.
    let rename = |app: &mut XcmdApp, old: &str, new: &str| {
        let host = app.hosts[LOCAL].clone().unwrap();
        let id = host.next_id();
        host.send(&Request::Rename { id, path: text(&[]), name: old.into(), to: new.into() }).unwrap();
        app.pending.insert(id, Pending::Rename { uid: app.panel(0).uid, dir: text(&[]), old: old.into() });
        app.request_plugins.insert(id, LOCAL);
        finish_requests(app);
    };
    rename(&mut app, "photos", "pictures");
    assert_eq!(app.panel(1).listing.path, text(&["pictures", "sub"]));
    same_rows(&app);
    assert_eq!(app.sides[1].tabs[1].listing.path, text(&["photos2"]), "a name that only starts the same");
    app.refresh(1);
    finish_requests(&mut app);
    same_rows(&app);

    // F6, into another folder.
    app.panel_mut(0).select_name("pictures");
    app.active = 0;
    app.start_transfer(&ctx, Op::Move, false);
    let dest = app.ops[0].dlg.dest.as_mut().unwrap();
    (dest.dir, dest.name) = (text(&["else"]), Some("moved".into()));
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops.is_empty());
    assert_eq!(app.panel(1).listing.path, text(&["else", "moved", "sub"]));
    same_rows(&app);

    // Back: where it was before, under its name now.
    app.go_history(1, true);
    finish_requests(&mut app);
    assert_eq!(app.panel(1).listing.path, text(&["else", "moved"]));
    assert!(!app.panel(1).listing.missing);
}

/// The user's own commands: in the palette where they fit, run with both
/// panels' items, and their failures shown.
#[test]
fn own_commands_run_from_the_palette() {
    use crate::own_commands::{tests::probe, OwnCommand};
    let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for name in ["a&b.txt", "c d.txt"] {
        std::fs::write(one.path().join(name), "x").unwrap();
    }
    std::fs::create_dir(two.path().join("sub")).unwrap();
    let ctx = egui::Context::default();
    let mut app = comparing(&ctx, one.path(), two.path());
    app.end_compare();
    let config = |commands: &[(&str, String, &str)]| {
        let table = |(name, run, kinds): &(&str, String, &str)| {
            toml::Value::Table([("name", *name), ("run", run), ("kinds", *kinds)].map(|(k, v)| (k.to_owned(), v.into())).into_iter().collect())
        };
        let list = commands.iter().map(table).collect();
        let app: toml::Table = [("commands".to_owned(), toml::Value::Array(list))].into_iter().collect();
        OwnCommand::read_all(&[("app".to_owned(), toml::Value::Table(app))].into_iter().collect())
    };
    app.own_commands.list = config(&[
        ("Probe", probe("%D/probe.txt %s %F"), "files"),
        ("Fail", probe("fail"), "any"),
        ("Wrong", "p %x".into(), "any"),
    ]);
    let titles = |app: &XcmdApp| app.own_command_entries().into_iter().map(|e| e.title).collect::<Vec<_>>();
    app.panel_mut(0).select_name("c d.txt");
    app.panel_mut(0).selected.extend(["a&b.txt".to_owned(), "c d.txt".to_owned()]);
    app.panel_mut(1).select_name("sub");
    assert_eq!(titles(&app), ["Run: Probe", "Run: Fail", "Run: Wrong"]);
    app.active = 1;
    assert_eq!(titles(&app), ["Run: Fail", "Run: Wrong"], "a folder is under the cursor");
    app.active = 0;

    let run = |app: &mut XcmdApp, index: usize, done: &dyn Fn(&XcmdApp) -> bool| {
        app.toast = None;
        app.run(&ctx, CommandId::OwnCommand(index));
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(app) {
            assert!(Instant::now() < deadline, "{:?}", app.toast);
            std::thread::sleep(Duration::from_millis(5));
            app.poll_own_commands();
            app.follow(false, false);
            app.process_events();
        }
        app.toast.as_ref().unwrap().0.clone()
    };
    // The other panel shows the file it made.
    let toast = run(&mut app, 0, &|app| app.panel(1).listing.len() == 2);
    assert_eq!(toast, "Started “Probe”");
    let written = std::fs::read_to_string(two.path().join("probe.txt")).unwrap();
    let path = |dir: &std::path::Path, name: &str| dir.join(name).to_str().unwrap().to_owned();
    let expected = [path(one.path(), "a&b.txt"), path(one.path(), "c d.txt"), path(two.path(), "sub")];
    assert_eq!(written.lines().skip(1).collect::<Vec<_>>(), expected);

    let failed = |app: &XcmdApp| app.toast.as_ref().is_some_and(|t| t.0.starts_with("Error"));
    assert_eq!(run(&mut app, 1, &failed), "Error: “Fail”: it ended with code 3: no such codec");
    let refused = |app: &XcmdApp| app.toast.is_some();
    assert!(run(&mut app, 2, &refused).starts_with("Could not run “Wrong”: “%x” in"));
}

/// Settings → Commands: a command is added, changed, moved and deleted in
/// the settings file, and its key and context menu follow.
#[test]
fn own_commands_are_changed_in_settings() {
    use crate::keymap::Chord;
    use crate::own_commands::{Kinds, OwnCommand};
    use crate::settings_dlg::OwnCommandsAction as A;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    std::fs::create_dir(dir.path().join("b")).unwrap();
    let ctx = egui::Context::default();
    let mut app = comparing(&ctx, dir.path(), dir.path());
    app.end_compare();
    let file = tempfile::tempdir().unwrap();
    app.own_commands.file = Some(file.path().join("settings.toml"));
    let names = |app: &XcmdApp| app.own_commands.list.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
    let chord = |k: &str| Chord::parse(k).unwrap();
    let add = |app: &mut XcmdApp, command: OwnCommand| {
        app.ask_new_command(&ctx, command);
        let form = &app.own_commands.forms.last().unwrap().form;
        assert_eq!(form.editing, None);
        let command = form.filled();
        assert!(app.save_command(app.own_commands.forms.len() - 1, command));
        app.own_commands.forms.pop();
    };
    // F4 is Edit's: it runs the new command now, and only it.
    add(&mut app, OwnCommand { kinds: Kinds::Files, menu: true, keys: vec!["F4".into()], ..OwnCommand::new("Files", "p %f") });
    add(&mut app, OwnCommand { menu: true, ..OwnCommand::new("Folder", "p %d") });
    assert_eq!(names(&app), ["Files", "Folder"]);
    assert_eq!(app.keymap.command_of(chord("F4")), Some(CommandId::OwnCommand(0)));
    assert_eq!(app.keymap.keys_of(CommandId::Edit).count(), 0);

    let menu = |app: &mut XcmdApp, item: &str| {
        app.panel_mut(0).select_name(item);
        let menu = app.own_menu(0);
        let names = |list: Vec<(CommandId, String)>| list.into_iter().map(|(_, name)| name).collect::<Vec<_>>();
        (names(menu.items), names(menu.empty))
    };
    assert_eq!(menu(&mut app, "a.txt"), (vec!["Files".into(), "Folder".into()], vec!["Folder".into()]));
    assert_eq!(menu(&mut app, "b"), (vec!["Folder".into()], vec!["Folder".into()]));
    // Its key on a folder says why nothing runs.
    app.run(&ctx, CommandId::OwnCommand(0));
    assert!(app.toast.as_ref().unwrap().0.contains("it isn't for what is under the cursor"));

    // The key goes with its command.
    app.own_commands_action(&ctx, A::Move(1, true));
    assert_eq!(names(&app), ["Folder", "Files"]);
    assert_eq!(app.keymap.command_of(chord("F4")), Some(CommandId::OwnCommand(1)));
    app.own_commands_action(&ctx, A::Edit(1));
    let mut form = app.own_commands.forms.pop().unwrap();
    form.form.command.name = "Texts".into();
    let command = form.form.filled();
    app.own_commands.forms.push(form);
    assert!(app.save_command(0, command));
    app.own_commands.forms.clear();
    assert_eq!(names(&app), ["Folder", "Texts"]);

    // Given back to Edit: the command loses it, in the file too.
    app.free_own_keys(vec![chord("F4")]);
    assert!(app.own_commands.list[1].keys.is_empty());
    assert_eq!(app.keymap.command_of(chord("F4")), Some(CommandId::Edit));
    app.own_commands_action(&ctx, A::Delete(0));
    app.own_commands.list.clear();
    app.read_own_commands();
    assert_eq!(names(&app), ["Texts"]);
}

/// The command form and Settings → Commands draw, with and without
/// commands, and fit their windows.
#[test]
fn own_command_windows_draw() {
    use crate::own_commands::{examples, OwnCommand};
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let ctx = egui::Context::default();
    let mut app = comparing(&ctx, dir.path(), dir.path());
    app.end_compare();
    app.panel_mut(0).select_name("a.txt");
    let mut frame = eframe::Frame::_new_kittest();
    let mut draw = |app: &mut XcmdApp| {
        for _ in 0..4 {
            let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 900.0))), ..Default::default() };
            ctx.run_ui(input, |ui| eframe::App::ui(app, ui, &mut frame)).drop_without_applying_deltas();
        }
    };
    app.open_settings(&ctx, Some(Section::Commands));
    draw(&mut app);
    app.own_commands.list = examples();
    draw(&mut app);
    app.settings_win = None;
    app.ask_new_command(&ctx, OwnCommand::new("", ""));
    draw(&mut app);
    app.own_commands.forms.clear();
    app.ask_new_command(&ctx, OwnCommand::new("Risky", "sh -c 'cat %f'"));
    draw(&mut app);
    assert_eq!(app.own_commands.forms.len(), 1);
}

/// What other programs do in the folders shown shows by itself.
#[test]
fn panels_update_by_themselves() {
    let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let put = |dir: &std::path::Path, name: &str| std::fs::write(dir.join(name), name).unwrap();
    for name in ["b.txt", "d.txt", "f.txt"] {
        put(one.path(), name);
        put(two.path(), name);
    }
    let ctx = egui::Context::default();
    let mut app = comparing(&ctx, one.path(), two.path());
    app.end_compare();
    let names = |app: &XcmdApp, side: usize| -> Vec<String> {
        let l = &app.panel(side).listing;
        (0..l.len()).map(|i| l.get(i).unwrap().entry.name.clone()).collect()
    };
    let until = |app: &mut XcmdApp, blocked: bool, what: &str, done: &dyn Fn(&XcmdApp) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(app) {
            assert!(Instant::now() < deadline, "{what}");
            app.follow(false, blocked);
            app.process_events();
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    app.panel_mut(0).select_name("d.txt");
    app.panel_mut(0).selected.extend(["b.txt".to_owned(), "f.txt".to_owned()]);
    app.follow(false, false);
    until(&mut app, false, "looked at", &|app| app.live.looked());
    // Added before the cursor, and removed after it.
    put(one.path(), "a.txt");
    std::fs::remove_file(one.path().join("f.txt")).unwrap();
    until(&mut app, false, "a change shows", &|app| names(app, 0) == ["a.txt", "b.txt", "d.txt"]);
    assert_eq!(app.panel(0).cursor_name().as_deref(), Some("d.txt"));
    assert_eq!(app.panel(0).selected, HashSet::from(["b.txt".to_owned()]), "what is still there stays selected");
    assert_eq!(names(&app, 1), ["b.txt", "d.txt", "f.txt"]);

    // Not while the mouse is pressed or a menu is open, but right after.
    put(two.path(), "g.txt");
    until(&mut app, true, "noticed", &|app| app.live.waiting());
    app.process_events();
    assert_eq!(names(&app, 1).len(), 3);
    until(&mut app, false, "after it", &|app| names(app, 1).len() == 4);

    // A tab nobody looked at meanwhile is read again when shown.
    app.new_tab(0, two.path().to_str().unwrap().to_owned(), true);
    finish_requests(&mut app);
    app.follow(false, false);
    put(one.path(), "h.txt");
    app.activate_tab(0, 0);
    until(&mut app, false, "the other tab", &|app| names(app, 0).contains(&"h.txt".to_owned()));

    // The folder goes, and comes back.
    std::fs::remove_dir_all(one.path()).unwrap();
    until(&mut app, false, "gone", &|app| app.panel(0).listing.missing && app.pending.is_empty());
    while std::fs::create_dir(one.path()).is_err() {
        std::thread::sleep(Duration::from_millis(5));
    }
    put(one.path(), "again.txt");
    until(&mut app, false, "back", &|app| names(app, 0) == ["again.txt"]);
}

/// Compare mode: both sides, and the marks with them.
#[test]
fn compare_mode_updates_by_itself() {
    let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for dir in [&one, &two] {
        std::fs::write(dir.path().join("c.txt"), "x").unwrap();
    }
    let ctx = egui::Context::default();
    let mut app = comparing(&ctx, one.path(), two.path());
    app.panel_mut(0).set_cursor_row(1);
    app.sync_compare();
    let marks = |app: &XcmdApp| -> Vec<String> {
        app.panel(0).compare.as_ref().unwrap().pairs.items.iter().map(|p| format!("{}{}", p.state.marker(), p.name)).collect()
    };
    let scroll = app.panel(0).scroll_offset();
    std::fs::write(two.path().join("a.txt"), "x").unwrap();
    let dir = app.panel(1).listing.path.clone();
    app.reread_quietly(&dir);
    finish_requests(&mut app);
    assert_eq!(marks(&app), ["+a.txt", "c.txt"]);
    assert_eq!(app.panel(0).cursor, 2, "still on c.txt");
    for side in 0..2 {
        assert_eq!(app.panel(side).scroll_offset(), scroll + app.panel(side).row_height(), "which stays in its place");
    }
}

/// A tab's history goes on after a restart, and lists where it was.
#[test]
fn a_tabs_history_is_saved_and_listed() {
    let dir = tempfile::tempdir().unwrap();
    let folder = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
    for name in ["a", "b", "c", "d"] {
        std::fs::create_dir(folder(name)).unwrap();
        for file in ["1.txt", "2.txt"] {
            std::fs::write(dir.path().join(name).join(file), "x").unwrap();
        }
    }
    let ctx = egui::Context::default();
    let start = |settings: Settings| {
        let mut app = XcmdApp::with_hosts(&ctx, settings, Restorer::new(None, false), [Some(fixture_host("local-files")), None, None], [None, None, None]);
        finish_requests(&mut app);
        app.active = 0;
        app
    };
    let mut app = start(Settings::default());
    app.panel_mut(0).back.clear();
    for name in ["a", "b", "c", "b", "d"] {
        app.navigate(0, folder(name), None);
        finish_requests(&mut app);
        app.panel_mut(0).set_cursor_row(2);
    }
    app.panel_mut(0).back.remove(0); // where it started
    app.go_history(0, true);
    finish_requests(&mut app);
    assert_eq!(app.panel(0).listing.path, folder("b"));
    app.sync_tabs_setting();

    // Closed and started again: back and forward, with the cursor.
    let mut app = start(app.settings.clone());
    assert_eq!(app.panel(0).listing.path, folder("b"));
    app.open_history(&ctx);
    let labels: Vec<String> = app.history_menu.as_ref().unwrap().labels();
    assert_eq!(labels, [folder("d"), folder("b"), folder("c"), folder("a")], "each once, the latest first");
    app.go_history(0, false);
    finish_requests(&mut app);
    assert_eq!((app.panel(0).listing.path.clone(), app.panel(0).cursor_name().as_deref()), (folder("d"), Some("2.txt")));

    // The list: down twice, Enter. The others stay in the history.
    let key = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() };
    app.open_history(&ctx);
    assert!(app.overlay_open(), "the panel gets no keys meanwhile");
    let frame = |app: &mut XcmdApp, events: Vec<egui::Event>| {
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 600.0))), focused: true, events, ..Default::default() };
        ctx.run_ui(input, |ui| app.show_history(ui.ctx())).drop_without_applying_deltas();
    };
    frame(&mut app, vec![]);
    frame(&mut app, vec![key(egui::Key::ArrowDown), key(egui::Key::ArrowDown)]);
    frame(&mut app, vec![key(egui::Key::Enter)]);
    finish_requests(&mut app);
    assert!(app.history_menu.is_none());
    assert_eq!((app.panel(0).listing.path.clone(), app.panel(0).cursor_name().as_deref()), (folder("a"), Some("2.txt")));
    assert_eq!((app.panel(0).back.len(), app.panel(0).forward.len()), (0, 4));
    // Esc closes it, and goes nowhere.
    app.open_history(&ctx);
    frame(&mut app, vec![key(egui::Key::Escape)]);
    assert!(app.history_menu.is_none());
    assert_eq!(app.panel(0).listing.path, folder("a"));

    // A tab closed and opened again has it too.
    app.new_tab(0, folder("c"), true);
    finish_requests(&mut app);
    app.navigate(0, folder("d"), None);
    finish_requests(&mut app);
    app.close_tab(0, 1);
    app.reopen_tab();
    finish_requests(&mut app);
    app.go_history(0, true);
    finish_requests(&mut app);
    assert_eq!(app.panel(0).listing.path, folder("c"));
}

/// `xcmd <path>`: a file in its folder, with the cursor on it, once the
/// local plugin is there; a tab showing the folder is used.
#[test]
fn a_path_on_the_command_line_is_shown() {
    let dir = tempfile::tempdir().unwrap();
    let (one, two) = (dir.path().join("one"), dir.path().join("two"));
    for folder in [&one, &two] {
        std::fs::create_dir(folder).unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(folder.join(name), name).unwrap();
        }
    }
    let ctx = egui::Context::default();
    let (tx, rx) = mpsc::channel();
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), [None, None, None], [None, None, None]);
    app.starting_plugins.insert(LOCAL, StartingPlugin { rx, cancelled: Arc::default() });
    let side = app.active;
    app.open_path(two.join("b.txt"));
    assert!(app.to_open.is_some(), "waits for the plugin");
    tx.send(Ok(fixture_host("local-files"))).unwrap();
    app.poll_starting_plugins();
    finish_requests(&mut app);
    assert_eq!(app.panel(side).listing.path, two.to_str().unwrap());
    assert_eq!(app.panel(side).cursor_name().as_deref(), Some("b.txt"));

    // A folder; then the first one again, which another tab shows.
    app.new_tab(side, two.to_str().unwrap().to_owned(), true);
    app.open_path(one.clone());
    finish_requests(&mut app);
    assert_eq!((app.sides[side].current, app.panel(side).listing.path.as_str()), (1, one.to_str().unwrap()));
    app.open_path(two.join("c.txt"));
    finish_requests(&mut app);
    assert_eq!((app.sides[side].current, app.sides[side].tabs.len()), (0, 2));
    assert_eq!(app.panel(side).cursor_name().as_deref(), Some("c.txt"));

    // Not there: said, and nothing moves.
    app.open_path(one.join("gone.txt"));
    assert!(app.toast.as_ref().unwrap().0.ends_with("doesn't exist"));
    assert_eq!(app.panel(side).listing.path, two.to_str().unwrap());
}

#[test]
fn compare_mode_knows_copies_on_plugins_that_keep_no_times() {
    let here = tempfile::tempdir().unwrap();
    std::fs::write(here.path().join("copied.txt"), "12345").unwrap();
    std::fs::write(here.path().join("other.txt"), "123456").unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), Some(fixture_host("no-times")), None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, here.path().to_str().unwrap().to_owned(), None);
    app.navigate_plugin(1, 0, 1, "/bucket".into(), None, None);
    finish_requests(&mut app);
    app.active = 0;
    app.toggle_compare();
    let states = |app: &XcmdApp| -> Vec<String> {
        let pairs = &app.panel(0).compare.as_ref().expect("compare mode").pairs;
        pairs.items.iter().map(|p| format!("{}{}", p.state.marker(), p.name)).collect()
    };
    assert_eq!(states(&app), ["copied.txt", "~other.txt"]);
    // Swapped: it is the left one that keeps no times now.
    app.run(&ctx, CommandId::SwapPanels);
    app.sync_compare();
    assert_eq!(states(&app), ["copied.txt", "~other.txt"]);
}

/// Compare mode on two folders of this computer, and a way to wait for the
/// window that copies their differences to have compared them.
fn comparing(ctx: &egui::Context, before: &std::path::Path, after: &std::path::Path) -> XcmdApp {
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, before.to_str().unwrap().to_owned(), None);
    app.navigate(1, after.to_str().unwrap().to_owned(), None);
    finish_requests(&mut app);
    app.active = 0;
    app.toggle_compare();
    app
}

fn compared_differences(app: &mut XcmdApp) -> &mut crate::differences::DifferencesForm {
    let form = app.ops.last_mut().expect("the window").dlg.differences.as_mut().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while form.plan().is_none() {
        assert!(Instant::now() < deadline, "not compared");
        std::thread::sleep(Duration::from_millis(5));
        form.receive();
    }
    form
}

#[test]
fn compare_mode_copies_differences_all_the_way_down() {
    let (before, after) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let put = |dir: &std::path::Path, folder: &str, name: &str, text: &str, time: i64| {
        std::fs::create_dir_all(dir.join(folder)).unwrap();
        let file = dir.join(folder).join(name);
        std::fs::write(&file, text).unwrap();
        xcmd_core::transfer::set_local_mtime(&file, time).unwrap();
    };
    let (old, new) = (1_400_000_000, 1_600_000_000);
    put(before.path(), "docs", "a.txt", "new a", new);
    put(after.path(), "docs", "a.txt", "old a", old);
    put(before.path(), "docs", "b.txt", "old b", old);
    put(after.path(), "docs", "b.txt", "new b", new);
    put(before.path(), "added", "c.txt", "c", old);
    put(before.path(), "other", "d.txt", "d", old);
    put(after.path(), "docs", "mine.txt", "mine", old);
    let read = |folder: &str, name: &str| std::fs::read_to_string(after.path().join(folder).join(name)).unwrap_or_default();
    let ctx = egui::Context::default();
    let mut app = comparing(&ctx, before.path(), after.path());

    // Only what is selected, on either side.
    app.panel_mut(0).selected.insert("added".into());
    app.run(&ctx, CommandId::CopyDifferencesRight);
    let form = compared_differences(&mut app);
    assert_eq!((form.total().files, form.total().folders), (1, 1));
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert!(app.ops.is_empty(), "done");
    assert_eq!(app.toast.as_ref().unwrap().0, "Copied 1 file");
    assert_eq!([read("added", "c.txt"), read("other", "d.txt"), read("docs", "a.txt")], ["c", "", "old a"]);
    assert!(app.panel(0).selected.is_empty());

    // All of it; what is newer there only if asked for.
    app.sync_compare();
    app.run(&ctx, CommandId::CopyDifferencesRight);
    let form = compared_differences(&mut app);
    assert_eq!(form.groups(), [true, true, false, false]);
    assert_eq!(form.total().files, 2);
    // The same window again, compared anew.
    app.run(&ctx, CommandId::CopyDifferencesRight);
    assert_eq!(app.ops.len(), 1);
    compared_differences(&mut app);
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert_eq!(app.toast.as_ref().unwrap().0, "Copied 2 files");
    assert_eq!([read("other", "d.txt"), read("docs", "a.txt"), read("docs", "b.txt"), read("docs", "mine.txt")], ["d", "new a", "new b", "mine"]);
    app.sync_compare();
    assert!(app.compare.is_some(), "still comparing");
    let counts = app.panel(0).compare.as_ref().unwrap().pairs.counts;
    assert_eq!((counts.new, counts.deleted, counts.changed), (0, 0, 0));

    // The other way.
    app.run(&ctx, CommandId::CopyDifferencesLeft);
    assert_eq!(compared_differences(&mut app).total().files, 2);
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert_eq!(std::fs::read_to_string(before.path().join("docs").join("b.txt")).unwrap(), "new b");
    app.sync_compare();
    app.run(&ctx, CommandId::CopyDifferencesRight);
    assert_eq!(compared_differences(&mut app).total(), Default::default());

    // Closed: its worker stops. Outside compare mode: nothing opens.
    let stop = app.ops[0].dlg.differences.as_ref().unwrap().stop.clone();
    app.op_action(0, OpAction::Close);
    assert!(stop.load(std::sync::atomic::Ordering::Acquire));
    app.end_compare();
    app.run(&ctx, CommandId::CopyDifferencesRight);
    assert!(app.ops.is_empty());
}

#[test]
fn compare_mode_copies_differences_into_a_folder_that_is_missing() {
    let (before, after) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let deep = before.path().join("one").join("two");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(deep.join("a.txt"), "a").unwrap();
    let ctx = egui::Context::default();
    let mut app = comparing(&ctx, before.path(), after.path());
    for name in ["one", "two"] {
        let row = app.panel(0).compare.as_ref().unwrap().pairs.find(name, true).unwrap() + 1;
        app.panel_mut(0).set_cursor_row(row);
        app.sync_compare();
        app.open_at_cursor(0);
        finish_requests(&mut app);
        app.sync_compare();
    }
    assert!(app.panel(1).listing.missing);
    assert!(app.differences_blocked(1).is_some(), "nothing there to copy to the left");
    app.run(&ctx, CommandId::CopyDifferencesLeft);
    assert!(app.ops.is_empty());
    app.run(&ctx, CommandId::CopyDifferencesRight);
    compared_differences(&mut app);
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert_eq!(std::fs::read_to_string(after.path().join("one").join("two").join("a.txt")).unwrap(), "a");
    app.sync_compare();
    assert!(!app.panel(1).listing.missing && app.compare.is_some());
}

/// The window drawn: Enter does nothing until the folders are compared,
/// then copies.
#[test]
fn copy_differences_starts_with_enter() {
    let (before, after) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(before.path().join("a.txt"), "a").unwrap();
    let ctx = egui::Context::default();
    let mut app = comparing(&ctx, before.path(), after.path());
    app.run(&ctx, CommandId::CopyDifferencesRight);
    let theme = Theme::light();
    let press = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() };
    let draw = |dlg: &mut OpDialog, events: Vec<egui::Event>| {
        let mut action = None;
        let output = ctx.run_ui(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(560.0, 700.0))),
            events, ..Default::default()
        }, |ui| action = dlg.ui(ui, &theme, true, |_, _| Ok(None)));
        output.drop_without_applying_deltas();
        action
    };
    let mut early = OpDialog::new(Op::Differences, "x".into(), true, None);
    early.differences = Some(crate::differences::DifferencesForm::new());
    draw(&mut early, vec![]);
    assert!(draw(&mut early, vec![press(egui::Key::Enter)]).is_none());
    compared_differences(&mut app);
    let dlg = &mut app.ops[0].dlg;
    draw(dlg, vec![]);
    // The list of files, by its key.
    let alt_l = egui::Event::Key { key: egui::Key::L, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::ALT };
    draw(dlg, vec![alt_l]);
    assert!(matches!(draw(dlg, vec![press(egui::Key::Enter)]), Some(OpAction::Start)));
    assert!(matches!(draw(dlg, vec![press(egui::Key::Escape)]), Some(OpAction::Close)));
}

#[test]
fn compare_mode_sizes_both_sides_moves_through_history_and_creates_missing_folders() {
    let (before, after) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for d in [before.path(), after.path()] {
        std::fs::create_dir(d.join("src")).unwrap();
    }
    std::fs::write(before.path().join("src").join("a.rs"), "1").unwrap();
    std::fs::write(after.path().join("src").join("a.rs"), "123").unwrap();
    std::fs::create_dir(after.path().join("docs")).unwrap();
    std::fs::write(after.path().join("docs").join("readme.md"), "hello").unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, before.path().to_str().unwrap().to_owned(), None);
    app.navigate(1, after.path().to_str().unwrap().to_owned(), None);
    finish_requests(&mut app);
    let roots = [app.panel(0).listing.path.clone(), app.panel(1).listing.path.clone()];
    app.active = 0;
    app.toggle_compare();
    let row = |app: &XcmdApp, name: &str| app.panel(0).compare.as_ref().unwrap().pairs.find(name, true).unwrap() + 1;

    // Space on a pair of folders: their contents are compared, which
    // also adds up both sides' sizes.
    let src = row(&app, "src");
    app.panel_mut(0).set_cursor_row(src);
    app.sync_compare();
    app.compare_contents(false);
    finish_comparing(&mut app);
    for s in 0..2 {
        let size = app.panel(s).listing.row_by_name("src").and_then(|r| r.folder_size.clone());
        assert!(size.is_some_and(|f| f.complete), "side {s}");
    }
    let pair = app.panel(0).pair_at(row(&app, "src")).unwrap();
    assert!(pair.size_differs);
    assert_eq!(pair.content, xcmd_core::compare::Content::Differ(1));
    assert!(app.tasks().iter().all(|t| !matches!(t.id, TaskId::Compare(_))));

    // Into docs (only on the right) and back up; then back again
    // through the history: both sides, still comparing.
    let docs = row(&app, "docs");
    app.panel_mut(0).set_cursor_row(docs);
    app.sync_compare();
    app.open_at_cursor(0);
    finish_requests(&mut app);
    app.go_up(0);
    finish_requests(&mut app);
    app.sync_compare();
    assert_eq!(app.panel(1).listing.path, roots[1]);
    app.go_history(0, true);
    finish_requests(&mut app);
    app.sync_compare();
    assert!(app.compare.is_some());
    assert!(app.panel(0).listing.missing && app.panel(1).listing.path.ends_with("docs"));
    app.go_history(1, false);
    finish_requests(&mut app);
    app.sync_compare();
    assert!(app.compare.is_some());
    assert_eq!([app.panel(0).listing.path.clone(), app.panel(1).listing.path.clone()], roots);
    app.go_history(0, true);
    finish_requests(&mut app);
    app.sync_compare();

    // F5 from the right into the left's missing docs: the dialog says
    // the folder will be created, and Copy creates it first.
    app.active = 1;
    let readme = app.panel(1).compare.as_ref().unwrap().pairs.find("readme.md", false).unwrap() + 1;
    app.panel_mut(1).set_cursor_row(readme);
    app.sync_compare();
    app.start_transfer(&ctx, Op::Copy, false);
    assert_eq!(app.ops.len(), 1);
    app.sync_compare();
    let missing = app.panel(0).listing.path.clone();
    assert_eq!(app.ops[0].dlg.dest.as_ref().unwrap().creates.as_deref(), Some(missing.as_str()));
    app.op_action(0, OpAction::Start);
    finish_requests(&mut app);
    assert_eq!(std::fs::read_to_string(before.path().join("docs").join("readme.md")).unwrap(), "hello");
    assert!(app.ops.is_empty());
    app.sync_compare();
    assert!(!app.panel(0).listing.missing);

    // History out of the compared folders: compare mode ends first.
    for _ in 0..4 {
        app.go_history(0, true);
        finish_requests(&mut app);
        app.sync_compare();
    }
    assert!(app.compare.is_none());
}

/// Waits for compare mode's comparisons of contents, taking their
/// results as frames do.
fn finish_comparing(app: &mut XcmdApp) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.compare_busy() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
        app.sync_compare();
    }
    assert!(!app.compare_busy(), "comparing contents did not finish");
    app.sync_compare();
    for s in 0..2 {
        app.panel_mut(s).refresh(); // (as the next frame does)
    }
    app.sync_compare();
}

#[test]
fn compare_mode_compares_contents() {
    // Copies whose times differ, an edited file of the same size and
    // time, and two folders differing deep down.
    let (before, after) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for d in [before.path(), after.path()] {
        std::fs::create_dir_all(d.join("tree").join("deep")).unwrap();
        std::fs::write(d.join("tree").join("same.txt"), "same").unwrap();
        std::fs::create_dir(d.join("copy")).unwrap();
        std::fs::write(d.join("copy").join("x.txt"), "x").unwrap();
    }
    std::fs::write(before.path().join("tree").join("deep").join("d.txt"), "old").unwrap();
    std::fs::write(after.path().join("tree").join("deep").join("d.txt"), "new").unwrap();
    std::fs::write(before.path().join("copied.bin"), "abcdef").unwrap();
    std::fs::write(after.path().join("copied.bin"), "abcdef").unwrap();
    std::fs::write(before.path().join("edited.bin"), "abcdef").unwrap();
    std::fs::write(after.path().join("edited.bin"), "abcxef").unwrap();
    std::fs::write(before.path().join("grew.bin"), "a").unwrap();
    std::fs::write(after.path().join("grew.bin"), "ab").unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    std::fs::File::options().write(true).open(before.path().join("copied.bin")).unwrap().set_modified(old).unwrap();
    let t = std::fs::metadata(before.path().join("edited.bin")).unwrap().modified().unwrap();
    std::fs::File::options().write(true).open(after.path().join("edited.bin")).unwrap().set_modified(t).unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, before.path().to_str().unwrap().to_owned(), None);
    app.navigate(1, after.path().to_str().unwrap().to_owned(), None);
    finish_requests(&mut app);
    app.active = 0;
    app.toggle_compare();
    let pair = |app: &XcmdApp, name: &str| {
        let pairs = &app.panel(0).compare.as_ref().unwrap().pairs;
        pairs.items.iter().find(|p| p.name == name).unwrap().clone()
    };
    use xcmd_core::compare::{Content, State};
    assert_eq!(pair(&app, "copied.bin").state, State::Changed, "times differ");
    assert_eq!(pair(&app, "edited.bin").state, State::Same, "same size and time");

    // Alt+Shift+Enter with nothing selected: every pair on both sides.
    app.compare_contents(true);
    finish_comparing(&mut app);
    let found = |app: &XcmdApp, name: &str| {
        let p = pair(app, name);
        (p.state, p.content)
    };
    assert_eq!(found(&app, "copied.bin"), (State::Same, Content::Same), "the same bytes: the same");
    assert!(pair(&app, "copied.bin").time_differs, "(its time still shows as different)");
    assert_eq!(found(&app, "edited.bin"), (State::Changed, Content::Differ(1)));
    assert_eq!(found(&app, "grew.bin"), (State::Changed, Content::Differ(1)), "by size, unread");
    assert_eq!(found(&app, "tree"), (State::Changed, Content::Differ(1)), "deep/d.txt");
    assert_eq!(found(&app, "copy"), (State::Same, Content::Same));
    assert!(app.panel(0).listing.row_by_name("tree").and_then(|r| r.folder_size.clone()).is_some_and(|f| f.complete && f.files == 2));

    // Into a compared folder and back: still known. Ctrl+R forgets.
    let tree = app.panel(0).compare.as_ref().unwrap().pairs.find("tree", true).unwrap() + 1;
    app.panel_mut(0).set_cursor_row(tree);
    app.sync_compare();
    app.open_at_cursor(0);
    finish_requests(&mut app);
    app.go_up(0);
    finish_requests(&mut app);
    app.sync_compare();
    assert_eq!(pair(&app, "tree").content, Content::Differ(1));
    app.compare_refresh();
    finish_requests(&mut app);
    app.sync_compare();
    assert_eq!(pair(&app, "tree").content, Content::Unknown);
}

#[test]
fn compare_mode_goes_on_in_the_parents_of_folders_of_the_same_name() {
    // Two copies of a tree: …/x/proj and …/y/proj.
    let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for d in [one.path(), two.path()] {
        std::fs::create_dir_all(d.join("proj").join("src")).unwrap();
    }
    std::fs::write(one.path().join("only-here.txt"), "x").unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, one.path().join("proj").to_str().unwrap().to_owned(), None);
    app.navigate(1, two.path().join("proj").to_str().unwrap().to_owned(), None);
    finish_requests(&mut app);
    let parents = [0, 1].map(|s| app.panel(s).listing.parent.clone().unwrap());
    app.toggle_compare();
    // Up from proj and proj: their parents, with the cursor on proj.
    app.go_up(0);
    finish_requests(&mut app);
    app.sync_compare();
    assert!(app.compare.is_some());
    assert_eq!([app.panel(0).listing.path.clone(), app.panel(1).listing.path.clone()], parents);
    assert_eq!(app.panel(0).pair_at(app.panel(0).cursor).map(|p| (p.name.as_str(), p.is_dir)), Some(("proj", true)));
    let pairs = &app.panel(0).compare.as_ref().unwrap().pairs;
    assert_eq!(pairs.counts.deleted, 1, "only-here.txt");
    // Into proj and back out: still compared, from the parents now.
    app.open_at_cursor(0);
    finish_requests(&mut app);
    app.go_up(0);
    finish_requests(&mut app);
    app.sync_compare();
    assert!(app.compare.is_some());
    assert_eq!(app.panel(1).listing.path, parents[1]);
    // The temporary folders' names differ: up from there ends it, in place.
    app.go_up(0);
    assert!(app.compare.is_none());
    assert_eq!(app.panel(0).listing.path, parents[0]);
}

/// What `key` with `m` does with the default keys.
fn key_action(key: Key, m: Modifiers) -> Option<KeyAction> {
    Keymap::default().action(key, m)
}

/// The modifiers as egui sets them for the command key, Alt and Shift.
fn held(command: bool, alt: bool, shift: bool) -> Modifiers {
    let mac = cfg!(target_os = "macos");
    Modifiers { alt, shift, command, ctrl: command && !mac, mac_cmd: command && mac }
}

#[test]
fn keymap_does_what_the_old_map_did() {
    let keymap = Keymap::default();
    for &key in Key::ALL {
        for bits in 0..8 {
            let (command, alt, shift) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
            let (old, new) = (legacy_key_action(key, held(command, alt, shift)), keymap.action(key, held(command, alt, shift)));
            if old == new {
                continue;
            }
            // The terminal's keys were caught before the old map.
            let terminal =
                old.is_none() && matches!(new, Some(KeyAction::Run(CommandId::ToggleTerminal | CommandId::ExpandTerminal)));
            // The old map ran some commands with Shift too, only by ignoring
            // Shift (Ctrl+Shift+Q quit); commands run on their own keys now.
            let shift_ignored = shift
                && new.is_none()
                && matches!(old, Some(KeyAction::Run(_)))
                && old == legacy_key_action(key, held(command, alt, false));
            // Commands added since, on keys that did nothing.
            let added = old.is_none() && matches!(new, Some(KeyAction::Run(CommandId::SymbolicLink)));
            assert!(terminal || shift_ignored || added, "{key:?} command={command} alt={alt} shift={shift}: {old:?} became {new:?}");
        }
    }
}

/// The key map as it was before keys could be changed (`key_action` in
/// keys.rs): the default keymap must do the same, apart from what
/// [`keymap_does_what_the_old_map_did`] allows.
fn legacy_key_action(key: Key, m: Modifiers) -> Option<KeyAction> {
    use CommandId as C;
    use KeyAction::{Move as M, Run as R};
    if m.alt {
        return match key {
            // In compare mode: the previous / next changed file (else Alt+↑
            // goes up, as in Explorer).
            Key::ArrowUp if !m.command => Some(R(C::PrevChangedFile)),
            Key::ArrowDown if !m.command => Some(R(C::NextChangedFile)),
            Key::ArrowLeft if !m.command => Some(R(C::Back)),
            Key::ArrowRight if !m.command => Some(R(C::Forward)),
            // The drive menus, as in Total Commander.
            Key::F1 if !m.command => Some(R(C::DrivesLeft)),
            Key::F2 if !m.command => Some(R(C::DrivesRight)),
            // As in Dolphin and Midnight Commander.
            Key::Period if !m.command => Some(R(C::ToggleHidden)),
            // As in Total Commander.
            Key::Enter if m.shift && !m.command => Some(R(C::CalcSizes)),
            // As in Explorer and Total Commander.
            Key::Enter if !m.command => Some(R(C::Properties)),
            Key::F7 if !m.shift && !m.command => Some(R(C::FindFiles)),
            // Pack into archive, as in Total Commander.
            Key::F5 if !m.shift && !m.command => Some(R(C::Pack)),
            Key::F5 if !m.command => Some(R(C::PackMove)),
            // Extract, as in Total Commander.
            Key::F9 if !m.shift && !m.command => Some(R(C::Extract)),
            _ => None,
        };
    }
    if m.command {
        return Some(match key {
            Key::P => R(C::ShowPalette), // Ctrl+P and Ctrl+Shift+P
            Key::L => R(C::GoTo),
            Key::R => R(C::Refresh),
            // Ctrl+H, as in GNOME, KDE and others. On macOS Cmd+H hides the
            // app, so there it is Cmd+Shift+., as in Finder.
            Key::H if !cfg!(target_os = "macos") => R(C::ToggleHidden),
            Key::Period if m.shift && cfg!(target_os = "macos") => R(C::ToggleHidden),
            Key::U => R(C::SwapPanels),
            Key::T if m.shift => R(C::ReopenTab),
            Key::A if m.shift => R(C::DeselectAll),
            Key::A => R(C::SelectAll),
            Key::T => R(C::NewTab),
            Key::W => R(C::CloseTab),
            Key::Tab if m.shift => R(C::PrevTab),
            Key::Tab => R(C::NextTab),
            Key::ArrowUp => R(C::OpenInNewTab),
            Key::ArrowLeft => R(C::FolderToLeft),
            Key::ArrowRight => R(C::FolderToRight),
            Key::Num1 => R(C::GoToTab(1)),
            Key::Num2 => R(C::GoToTab(2)),
            Key::Num3 => R(C::GoToTab(3)),
            Key::Num4 => R(C::GoToTab(4)),
            Key::Num5 => R(C::GoToTab(5)),
            Key::Num6 => R(C::GoToTab(6)),
            Key::Num7 => R(C::GoToTab(7)),
            Key::Num8 => R(C::GoToTab(8)),
            Key::Num9 => R(C::GoToTab(9)),
            Key::Q => R(C::Quit),
            // As in Total Commander; with Shift: undo the last one.
            Key::M if m.shift => R(C::UndoMultiRename),
            Key::M => R(C::MultiRename),
            // Finder's Get Info.
            Key::I if cfg!(target_os = "macos") && !m.shift => R(C::Properties),
            Key::Z if !m.shift => R(C::UndoProperties),
            Key::Comma => R(C::OpenSettings),
            Key::F if !m.shift => R(C::Filter),
            // Total Commander's directory hotlist key.
            Key::D if m.shift => R(C::ToggleBookmark),
            Key::D => R(C::Bookmarks),
            Key::S if !m.shift => R(C::Search),
            // Like browsers.
            Key::PageUp if m.shift => R(C::MoveTabLeft),
            Key::PageDown if m.shift => R(C::MoveTabRight),
            Key::PageUp => R(C::GoUp),
            Key::PageDown => R(C::OpenContainer),
            Key::F3 if m.shift => R(C::CompareFilesInPanels),
            Key::F3 => R(C::CompareFiles),
            Key::Home => M(Move::Home),
            Key::End => M(Move::End),
            _ => return None,
        });
    }
    use KeyAction::{Extend as E, Toggle as T};
    if m.shift {
        let extend = match key {
            Key::ArrowUp => Some(Move::Up),
            Key::ArrowDown => Some(Move::Down),
            Key::PageUp => Some(Move::PageUp),
            Key::PageDown => Some(Move::PageDown),
            Key::Home => Some(Move::Home),
            Key::End => Some(Move::End),
            _ => None,
        };
        if let Some(mv) = extend {
            return Some(E(mv));
        }
    }
    Some(match key {
        Key::Insert => T(true),
        Key::Space => T(false),
        Key::Escape => KeyAction::Escape,
        Key::F1 => R(C::ShowPalette),
        Key::F2 if m.shift => R(C::Compare),
        Key::F2 => R(C::Rename),
        Key::F3 if m.shift => R(C::QuickView),
        Key::F3 => R(C::View),
        Key::F4 if m.shift => R(C::EditNew),
        Key::F4 => R(C::Edit),
        Key::F5 if m.shift => R(C::CopyHere),
        Key::F5 => R(C::Copy),
        Key::F6 if m.shift => R(C::MoveHere),
        Key::F6 => R(C::Move),
        Key::F7 => R(C::NewFolder),
        Key::F8 | Key::Delete if m.shift => R(C::DeletePermanently),
        Key::F8 | Key::Delete => R(C::Delete),
        Key::Backspace => R(C::GoUp),
        Key::Enter if m.shift => R(C::RevealItem),
        Key::Enter => R(C::Open),
        Key::Tab => R(C::SwitchPanel),
        Key::ArrowUp => M(Move::Up),
        Key::ArrowDown => M(Move::Down),
        Key::PageUp => M(Move::PageUp),
        Key::PageDown => M(Move::PageDown),
        Key::Home => M(Move::Home),
        Key::End => M(Move::End),
        // As in Total Commander, when the columns don't fit.
        Key::ArrowLeft => KeyAction::ScrollColumns(-1.0),
        Key::ArrowRight => KeyAction::ScrollColumns(1.0),
        _ => return None,
    })
}

#[test]
fn keys_from_settings_run_their_commands() {
    // Toggling hidden files saves the settings: in a child process with its
    // own configuration folder.
    const CHILD: &str = "XCMD_TEST_KEYS_FROM_SETTINGS_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let config = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "app::key_tests::keys_from_settings_run_their_commands", "--nocapture"])
            .env(CHILD, "1")
            .env("APPDATA", config.path())
            .env("XDG_CONFIG_HOME", config.path())
            .env("HOME", config.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }

    let ctx = egui::Context::default();
    let keys = [("toggle-hidden".to_owned(), vec!["Ctrl+J".to_owned()]), ("frobnicate".to_owned(), vec!["F9".to_owned()])];
    let settings = Settings { keys: keys.into(), ..Settings::default() };
    let hosts = [Some(fixture_host("local")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, settings, Restorer::new(None, false), hosts, [None, None, None]);
    let toast = app.toast.as_ref().map(|(t, _)| t.clone()).unwrap_or_default();
    assert!(toast.contains("frobnicate"), "what was skipped is said: {toast:?}");
    let press_with = |app: &mut XcmdApp, key: Key, modifiers: Modifiers| {
        let event = |pressed| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers };
        ctx.run_ui(egui::RawInput { events: vec![event(true), event(false)], ..Default::default() }, |_| app.handle_keys(&ctx))
            .drop_without_applying_deltas();
    };
    let press = |app: &mut XcmdApp, key: Key| press_with(app, key, ctrl());
    // Alt+. is a default of toggle-hidden on every platform (Ctrl+H isn't on macOS).
    let alt = Modifiers { alt: true, ..Default::default() };
    let shown = app.settings.show_hidden;
    press(&mut app, Key::J);
    assert_eq!(app.settings.show_hidden, !shown, "the user's key runs it");
    press_with(&mut app, Key::Period, alt);
    assert_eq!(app.settings.show_hidden, !shown, "its default key no longer does");

    // Changed in Settings → Keyboard: the keymap follows, and it is saved.
    crate::keymap::set_keys(&mut app.settings.keys, CommandId::ToggleHidden, &[]);
    app.keys_changed();
    press(&mut app, Key::J);
    assert_eq!(app.settings.show_hidden, !shown, "no keys now");
    assert_eq!(Settings::load().keys.get("toggle-hidden"), Some(&Vec::new()));
    app.settings.keys.clear();
    app.keys_changed();
    press_with(&mut app, Key::Period, alt);
    assert_eq!(app.settings.show_hidden, shown, "its default key again");
}

/// A mouse button held a while and released in place is still a click; a
/// touch held as long is not (it opens the context menu instead).
#[test]
fn long_press_is_a_click_with_a_mouse_only() {
    fn held_click(touch: bool) -> bool {
        let ctx = egui::Context::default();
        let pos = egui::pos2(20.0, 10.0);
        let button = |pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        let touch_event = |phase| egui::Event::Touch { device_id: egui::TouchDeviceId(1), id: egui::TouchId(1), phase, pos, force: None };
        let mut clicked = false;
        let mut run = |time: f64, mut events: Vec<egui::Event>| {
            if touch && !events.is_empty() {
                let phase = if matches!(events[0], egui::Event::PointerButton { pressed: true, .. }) { egui::TouchPhase::Start } else { egui::TouchPhase::End };
                events.insert(0, touch_event(phase));
            }
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(200.0, 100.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            click_hold_limit(&ctx, &raw);
            ctx.run_ui(raw, |ui| clicked |= ui.button("Go").clicked()).drop_without_applying_deltas();
        };
        run(0.0, vec![egui::Event::PointerMoved(pos)]);
        run(0.1, vec![button(true)]);
        for i in 1..=20 {
            run(0.1 + f64::from(i) * 0.1, vec![]);
        }
        run(2.2, vec![button(false)]);
        run(2.3, vec![]);
        clicked
    }
    assert!(held_click(false), "a mouse press held for 2 s");
    assert!(!held_click(true), "a touch held for 2 s");
}

#[test]
fn links_go_to_the_other_panel_or_beside_the_item() {
    assert!(matches!(key_action(Key::F5, held(true, false, true)), Some(KeyAction::Run(CommandId::SymbolicLink))));
    let temp = tempfile::tempdir().unwrap();
    let (from, to) = (temp.path().join("from"), temp.path().join("to"));
    std::fs::create_dir_all(from.join("docs")).unwrap();
    std::fs::create_dir_all(&to).unwrap();
    std::fs::write(from.join("a.txt"), b"abc").unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    app.navigate(0, from.to_str().unwrap().into(), None);
    app.navigate(1, to.to_str().unwrap().into(), None);
    finish_requests(&mut app);
    app.active = 0;
    let cursor_on = |app: &mut XcmdApp, name: &str| {
        let panel = app.panel_mut(0);
        panel.cursor = panel.listing.position_of(name).unwrap() + usize::from(panel.has_up());
    };
    let toast = |app: &XcmdApp| app.toast.as_ref().map(|t| t.0.clone()).unwrap_or_default();

    // A hard link, in the other panel's folder, under the item's name.
    cursor_on(&mut app, "a.txt");
    app.start_link(&ctx, true);
    assert_eq!(app.prompts.len(), 1);
    assert_eq!(app.prompts[0].prompt.text, "a.txt");
    assert!(matches!(&app.prompts[0].what, PromptFor::Link { dir, hard: true, .. } if *dir == app.panel(1).listing.path));
    app.submit_prompt(0, "a.txt".into());
    finish_requests(&mut app);
    assert!(app.prompts.is_empty());
    assert_eq!(std::fs::read(to.join("a.txt")).unwrap(), b"abc");
    assert_eq!(app.panel(1).cursor_name().as_deref(), Some("a.txt"));
    assert!(toast(&app).starts_with("Created hard link “a.txt” in "), "{}", toast(&app));

    // A taken name keeps the dialog open, to change it.
    app.start_link(&ctx, true);
    app.submit_prompt(0, "a.txt".into());
    finish_requests(&mut app);
    assert_eq!(app.prompts.len(), 1);
    assert!(app.prompts[0].prompt.error.as_deref().is_some_and(|e| e.contains("already exists")));
    app.prompts.clear();

    // Folders have no hard links.
    cursor_on(&mut app, "docs");
    app.start_link(&ctx, true);
    assert!(app.prompts.is_empty());
    assert!(toast(&app).starts_with("Folders can't have hard links"));

    // Both panels in one folder: beside the item, under another name.
    app.navigate(1, from.to_str().unwrap().into(), None);
    finish_requests(&mut app);
    cursor_on(&mut app, "a.txt");
    app.start_link(&ctx, true);
    assert_eq!(app.prompts[0].prompt.text, "a (link).txt");
    assert!(matches!(&app.prompts[0].what, PromptFor::Link { dir, .. } if *dir == app.panel(0).listing.path));
    app.prompts.clear();

    // A symbolic link to a folder (Windows allows them only in Developer
    // Mode or to administrators).
    cursor_on(&mut app, "docs");
    app.start_link(&ctx, false);
    assert_eq!(app.prompts[0].prompt.text, "docs (link)");
    app.submit_prompt(0, "docs (link)".into());
    finish_requests(&mut app);
    if cfg!(windows) && toast(&app).contains("Developer Mode") {
        return;
    }
    assert!(app.prompts.is_empty());
    assert!(std::fs::symlink_metadata(from.join("docs (link)")).unwrap().file_type().is_symlink());
    assert_eq!(app.panel(0).cursor_name().as_deref(), Some("docs (link)"));
}

#[test]
fn enter_on_an_archive_in_the_viewer_opens_it_as_a_folder() {
    let mut bytes = Vec::new();
    {
        let mut archive = tar::Builder::new(&mut bytes);
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o644);
        header.set_size(5);
        archive.append_data(&mut header, "hello.txt", &b"hello"[..]).unwrap();
        archive.finish().unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("mystery.bin");
    std::fs::write(&archive, bytes).unwrap();
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("local-files")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    // Viewed in a window (from anywhere): opened in the side with the list,
    // in its folder.
    let target = viewer::Target::File { path: archive.to_string_lossy().into_owned(), name: "mystery.bin".into(), place: None };
    app.open_archive(&ctx, target);
    finish_mount(&mut app);
    let panel = app.panel(0);
    assert!(panel.mounted, "opened as a folder");
    assert!(panel.listing.row_by_name("hello.txt").is_some());
}

#[test]
fn f3_on_a_cell_opens_it_in_a_viewer_window_and_the_app_goes_on() {
    let ctx = egui::Context::default();
    let hosts = [Some(fixture_host("rows")), None, None];
    let mut app = XcmdApp::with_hosts(&ctx, Settings::default(), Restorer::new(None, false), hosts, [None, None, None]);
    finish_requests(&mut app);
    app.navigate(0, "/db/Tables".into(), None);
    finish_requests(&mut app);
    let panel = app.panel_mut(0);
    panel.cursor = panel.listing.position_of("dbo.T").unwrap() + usize::from(panel.has_up());
    app.view_command(&ctx);
    let theme = app.theme.clone();
    let frame = |app: &mut XcmdApp, events: Vec<egui::Event>| {
        let started = Instant::now();
        ctx.run_ui(
            egui::RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 800.0))), events, ..Default::default() },
            |_| {
                app.show_viewers(&ctx, &theme);
                app.show_grids(&ctx, &theme);
            },
        )
        .drop_without_applying_deltas();
        assert!(started.elapsed() < Duration::from_secs(5), "a frame took {:?}", started.elapsed());
    };
    let key = |key, shift| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: if shift { Modifiers::SHIFT } else { Modifiers::NONE } };
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.grids[0].grid.row(0).is_none() {
        frame(&mut app, vec![]);
        assert!(Instant::now() < deadline, "no rows");
        std::thread::sleep(Duration::from_millis(5));
    }
    // Copying (keys are handled while egui's input is locked).
    frame(&mut app, vec![egui::Event::Copy]);
    frame(&mut app, vec![egui::Event::Key { key: egui::Key::C, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::COMMAND }]);
    // A cell cut short (read whole), shown below the rows, then F3.
    app.grids[0].grid.move_to(7, 1, false);
    frame(&mut app, vec![key(egui::Key::F3, true)]);
    for _ in 0..20 {
        frame(&mut app, vec![]);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.grids[0].grid.cell_shown().is_some());
    frame(&mut app, vec![key(egui::Key::F3, false)]);
    for _ in 0..20 {
        frame(&mut app, vec![]);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(app.viewers.len(), 1, "a viewer window");
    assert!(app.grids[0].grid.cell_shown().is_none());
    // And again, without the cell's viewer open.
    app.grids[0].grid.move_to(3, 1, false);
    frame(&mut app, vec![key(egui::Key::F3, false)]);
    for _ in 0..20 {
        frame(&mut app, vec![]);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(app.viewers.len(), 2);
}

#[test]
fn file_systems_take_slots_around_the_apps_own_places() {
    use xcmd_core::registry::{Entry, Origin, Package, Registry};
    use xcmd_protocol::manifest::{Executable, Manifest};
    let exe = |roles: &[&str], name: &str| Executable {
        roles: roles.iter().map(|r| (*r).into()).collect(),
        name: Some(name.into()),
        ..Default::default()
    };
    let entry = |key: &str, exe: Executable| Entry {
        key: key.into(), package: 0, exe, launch: Launch::BuiltIn(Vec::new()), origin: Origin::Loose,
    };
    let manifest = Manifest::parse(r#"{"manifest":1,"id":"x"}"#).unwrap();
    let registry = Registry {
        packages: vec![Package { manifest, dir: None, origin: Origin::Loose }],
        entries: vec![
            entry("archives.zip", exe(&["container"], "ZIP")),
            entry("ftp.files", exe(&["filesystem"], "FTP")),
            entry("local.files", exe(&["filesystem"], "Local files")),
            entry("mssql.servers", exe(&["filesystem"], "SQL Server")),
            entry("s3.files", exe(&["filesystem"], "S3")),
            entry("sftp.files", exe(&["filesystem"], "SFTP")),
        ],
        ..Default::default()
    };
    let slots = PluginSlots::from_registry(&registry);
    assert_eq!(slots.file_systems, [LOCAL, 1, 3, 5, 6]);
    assert_eq!(slots.keys, ["local.files", "ftp.files", UNKNOWN_KEY, "mssql.servers", BOOKMARKS_KEY, "s3.files", "sftp.files"]);
    assert_eq!(slots.exes[6].as_ref().and_then(|e| e.name.as_deref()), Some("SFTP"));
    let settings = Settings { disabled_plugins: vec!["sftp".into(), "archives.rar".into()], ..Settings::default() };
    assert!(plugin_disabled_in(&settings, "sftp.files"), "the whole package");
    assert!(plugin_disabled_in(&settings, "archives.rar"));
    assert!(!plugin_disabled_in(&settings, "archives.zip"));
}
