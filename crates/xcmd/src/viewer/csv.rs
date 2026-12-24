use std::sync::{Arc, Mutex};

use eframe::egui::{self, pos2, vec2, Align2, FontId, Rect, Sense, Ui};
use xcmd_core::view::csv::Separator;
use xcmd_core::view::encoding::Encoding;
use xcmd_core::view::loader::FileView;

use super::{csv_source::CsvSource, Ak, Viewer};
use crate::grid::Grid;
use crate::theme::Theme;

pub(super) struct Table {
    pub grid: Box<Grid>,
    pub encoding: Encoding,
    pub version: u64,
    pub selected: Option<Separator>,
    separator: Arc<Mutex<Option<Separator>>>,
}

impl Table {
    fn new(view: Arc<FileView>, encoding: Encoding, bom: usize, version: u64, selected: Option<Separator>, ctx: egui::Context, name: String) -> Self {
        let path = view.path.to_string_lossy().into_owned();
        let source = CsvSource::new(view, encoding, bom, selected, ctx);
        let separator = source.separator.clone();
        Self { grid: Box::new(Grid::with_source(Box::new(source), path, name)), encoding, version, selected, separator }
    }

    fn separator(&self) -> Option<Separator> {
        *self.separator.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Viewer {
    pub(super) fn choose_csv_separator(&mut self, index: usize) {
        self.csv_separator = index.checked_sub(1).and_then(|i| Separator::ALL.get(i).copied());
        self.csv_menu = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viewer::{Look, Mode, Target};
    use eframe::egui::{Key, Modifiers};
    use std::time::{Duration, Instant};
    use xcmd_protocol::RowValue;

    fn frame(viewer: &mut Viewer, ctx: &egui::Context) {
        ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(800.0, 500.0))), ..Default::default() }, |ui| {
            viewer.show(ui, Look { theme: &Theme::light(), focused: true, in_window: true, attached: None, joined: false });
        })
        .drop_without_applying_deltas();
    }

    fn wait(viewer: &mut Viewer, ctx: &egui::Context, done: impl Fn(&Viewer) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            frame(viewer, ctx);
            if done(viewer) {
                return;
            }
            assert!(Instant::now() < deadline, "CSV viewer timed out: {:?}", viewer.csv.as_ref().and_then(|table| table.grid.error.as_ref()));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn open(ctx: &egui::Context, path: &std::path::Path) -> Viewer {
        let mut viewer = Viewer::new(ctx);
        viewer.follow(Target::File { path: path.to_string_lossy().into_owned(), name: "test.csv".into(), place: None });
        viewer
    }

    #[test]
    fn csv_uses_grid_and_keeps_separator_and_modes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("people.csv");
        std::fs::write(&path, "Name;Note\n\"Ada; A\";\"line one\nline two\"\n").unwrap();
        let ctx = egui::Context::default();
        let mut viewer = open(&ctx, &path);
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| t.grid.row(0).is_some()));
        assert_eq!(viewer.mode, Mode::Table);
        let table = viewer.csv.as_ref().unwrap();
        assert_eq!(table.separator(), Some(Separator::Semicolon));
        assert_eq!(table.grid.schema.as_ref().unwrap().columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["Name", "Note"]);
        assert_eq!(table.grid.row(0).unwrap(), &[RowValue::Text("Ada; A".into()), RowValue::Text("line one\nline two".into())]);

        viewer.choose_csv_separator(3);
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| t.selected == Some(Separator::Tab) && t.grid.error.is_some()));
        viewer.choose_csv_separator(0);
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| t.selected.is_none() && t.grid.row(0).is_some()));
        viewer.key(Key::T, Modifiers::NONE, true);
        assert_eq!(viewer.mode, Mode::Text);
        assert!(viewer.csv.is_none());
        viewer.set_mode(Mode::Table, viewer.shown_kind());
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| t.grid.row(0).is_some()));
    }

    #[test]
    fn csv_opening_remembers_modes_without_using_table_for_other_text_files() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.csv");
        let second = dir.path().join("second.csv");
        let text = dir.path().join("notes.txt");
        for path in [&first, &second, &text] {
            std::fs::write(path, "Name,Value\nAda,1\n").unwrap();
        }
        let ctx = egui::Context::default();
        let mut viewer = open(&ctx, &first);
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| t.grid.row(0).is_some()));
        for mode in [Mode::Text, Mode::Hex, Mode::Table] {
            viewer.set_mode(mode, viewer.shown_kind());
            viewer.follow(Target::File { path: second.to_string_lossy().into_owned(), name: "second.csv".into(), place: None });
            wait(&mut viewer, &ctx, |v| v.next.is_none() && v.mode_set);
            assert_eq!(viewer.mode, mode);
            viewer.follow(Target::File { path: first.to_string_lossy().into_owned(), name: "first.csv".into(), place: None });
            wait(&mut viewer, &ctx, |v| v.next.is_none() && v.mode_set);
            assert_eq!(viewer.mode, mode);
        }
        viewer.follow(Target::File { path: text.to_string_lossy().into_owned(), name: "notes.txt".into(), place: None });
        wait(&mut viewer, &ctx, |v| v.next.is_none() && v.mode_set);
        assert_eq!(viewer.mode, Mode::Text);
        assert!(viewer.csv.is_none());
        viewer.follow(Target::File { path: first.to_string_lossy().into_owned(), name: "first.csv".into(), place: None });
        wait(&mut viewer, &ctx, |v| v.next.is_none() && v.mode_set);
        assert_eq!(viewer.mode, Mode::Table);
    }

    #[test]
    fn csv_grid_sorts_duplicate_headers_and_ragged_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sort.csv");
        std::fs::write(&path, "Name,Name,,Note\nb,2,,first\na,10\na,2,,third\n").unwrap();
        let ctx = egui::Context::default();
        let mut viewer = open(&ctx, &path);
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| t.grid.status.complete && t.grid.row(0).is_some()));
        let grid = &mut viewer.csv.as_mut().unwrap().grid;
        grid.sort_by(1, false);
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| t.grid.status.complete && t.grid.row(0).is_some()));
        let grid = &mut viewer.csv.as_mut().unwrap().grid;
        assert_eq!(grid.row(0).unwrap()[0], RowValue::Text("a".into()));
        assert_eq!(grid.row(0).unwrap()[1], RowValue::Text("10".into()));
        grid.sort_by(0, true);
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| t.grid.status.complete && t.grid.row(2).is_some()));
        let grid = &mut viewer.csv.as_mut().unwrap().grid;
        assert_eq!(grid.row(1).unwrap()[0], RowValue::Text("a".into()));
        assert_eq!(grid.row(2).unwrap()[0], RowValue::Text("b".into()));
        grid.move_to(0, 0, false);
        grid.move_to(2, 1, true);
        assert_eq!(grid.copy(true).0, "Name\tName\na\t10\na\t2\nb\t2\n");
        let output = ctx.run_ui(
            egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(800.0, 500.0))), ..Default::default() },
            |ui| {
                viewer.show(ui, Look { theme: &Theme::light(), focused: true, in_window: true, attached: None, joined: false });
            },
        );
        assert!(!output.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == "…")), "missing fields should be blank");
        output.drop_without_applying_deltas();
    }

    #[test]
    fn csv_grid_navigation_and_full_cell_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rows.csv");
        let long = "wide".repeat(200);
        let mut contents = format!("Number,Value\n0,{long}\n");
        for i in 1..600 {
            contents.push_str(&format!("{i},value {i}\n"));
        }
        std::fs::write(&path, contents).unwrap();
        let ctx = egui::Context::default();
        let mut viewer = open(&ctx, &path);
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| t.grid.row(0).is_some()));
        viewer.key(Key::Space, Modifiers::NONE, true);
        assert!(viewer.csv.as_ref().unwrap().grid.cursor.0 > 0);
        let grid = &mut viewer.csv.as_mut().unwrap().grid;
        grid.move_to(0, 1, false);
        viewer.key(Key::C, Modifiers::COMMAND, true);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                viewer.show(ui, Look { theme: &Theme::light(), focused: true, in_window: true, attached: None, joined: false });
            });
            let copied = output.platform_output.commands.iter().any(|command| matches!(command, egui::OutputCommand::CopyText(text) if text == &long));
            output.drop_without_applying_deltas();
            if copied {
                break;
            }
            assert!(Instant::now() < deadline, "CSV cell copy timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        viewer.key(Key::Enter, Modifiers::NONE, true);
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| matches!(t.grid.cell_shown(), Some(Target::File { .. }))));
        let target = viewer.csv.as_ref().unwrap().grid.cell_shown().unwrap();
        let Target::File { path, .. } = target else { panic!("expected cell file") };
        assert_eq!(std::fs::read_to_string(path).unwrap(), long);
        viewer.key(Key::End, Modifiers::COMMAND, true);
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| t.grid.cursor.0 == 599 && t.grid.row(599).is_some()));
        assert_eq!(viewer.csv.as_ref().unwrap().grid.row(599).unwrap()[0], RowValue::Text("599".into()));
        viewer.key(Key::F3, Modifiers::NONE, true);
        assert!(viewer.take_cell_window(&ctx).is_some());
    }

    #[test]
    fn empty_csv_has_no_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.csv");
        std::fs::write(&path, "").unwrap();
        let ctx = egui::Context::default();
        let mut viewer = open(&ctx, &path);
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| t.grid.status.complete));
        let grid = &viewer.csv.as_ref().unwrap().grid;
        assert_eq!(grid.rows(), 0);
        assert!(grid.schema.as_ref().unwrap().columns.is_empty());
    }

    #[test]
    fn remote_csv_uses_the_grid_and_sorts() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("reads.log");
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "app::key_tests::plugin_fixture", "--nocapture"]);
        command.env("XCMD_TEST_PLUGIN", "remote");
        command.env("XCMD_TEST_CSV_READ_LOG", &log);
        let host = Arc::new(xcmd_core::host::PluginHost::spawn(command, Arc::new(|| {})).unwrap());
        let ctx = egui::Context::default();
        let mut viewer = Viewer::new(&ctx);
        viewer.follow(Target::RemoteFile { path: "/bucket/table.csv".into(), name: "table.csv".into(), host: crate::viewer::RemoteHost(host) });
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| t.grid.row(0).is_some()));
        assert_eq!(viewer.csv.as_ref().unwrap().grid.row(0).unwrap()[0], RowValue::Text("z".into()));
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
        viewer.csv.as_mut().unwrap().grid.sort_by(0, false);
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| t.grid.status.complete && t.grid.row(0).is_some()));
        assert_eq!(viewer.csv.as_ref().unwrap().grid.row(0).unwrap()[0], RowValue::Text("a".into()));
        viewer.csv.as_mut().unwrap().grid.sort_by(0, false);
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| t.grid.status.complete && t.grid.row(0).is_some()));
        assert_eq!(viewer.csv.as_ref().unwrap().grid.row(0).unwrap()[0], RowValue::Text("z".into()));
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2, "cached CSV should not be read again");
    }

    #[test]
    fn csv_grid_reloads_when_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("change.csv");
        std::fs::write(&path, "Name\nold\n").unwrap();
        let ctx = egui::Context::default();
        let mut viewer = open(&ctx, &path);
        wait(&mut viewer, &ctx, |v| v.csv.as_ref().is_some_and(|t| t.grid.row(0).is_some()));
        std::fs::write(&path, "Name\nupdated value\n").unwrap();
        wait(&mut viewer, &ctx, |v| {
            v.csv.as_ref().is_some_and(|t| t.version > 0 && t.grid.row(0).is_some_and(|row| row[0] == RowValue::Text("updated value".into())))
        });
    }

    #[test]
    fn navigation_during_initialization_does_not_queue_text_operations() {
        let ctx = egui::Context::default();
        let mut viewer = Viewer::new(&ctx);
        viewer.mode = Mode::Table;
        viewer.key(Key::PageDown, Modifiers::NONE, true);
        viewer.key(Key::End, Modifiers::COMMAND, true);
        assert!(viewer.ops.is_empty());
    }
}

impl Viewer {
    pub(super) fn csv_separator_button(&mut self, ui: &mut Ui, painter: &egui::Painter, x: f32, y: f32, theme: &Theme, font: &FontId) -> f32 {
        let separator = self.csv.as_ref().and_then(Table::separator);
        let label = separator.map_or("Detecting…", Separator::label);
        let label = format!("Separator: {label}{}", if self.csv_separator.is_some() { " •" } else { "" });
        let width = ui.fonts_mut(|f| f.layout_no_wrap(label.clone(), font.clone(), theme.text)).size().x;
        let rect = Rect::from_min_size(pos2(x, y - 10.0), vec2(width + 14.0, 20.0));
        let id = egui::Id::unique(("xcmd-viewer-csv-separator", self.uid));
        let response = ui.interact(rect, id, Sense::click());
        super::ak_button(ui.ctx(), id, rect, "CSV separator", Ak::Button, true);
        ui.ctx().accesskit_node_builder(id, |b| b.set_expanded(self.csv_menu.is_some()));
        if self.csv_menu.is_some() {
            super::draw_on(painter, rect, theme);
        } else if response.hovered() {
            painter.rect_filled(rect, 5.0, theme.hover);
        }
        painter.text(pos2(rect.left() + 7.0, y), Align2::LEFT_CENTER, label, font.clone(), theme.text);
        if crate::dialog::on_hover_keys(response, theme, "Choose the CSV separator").clicked() {
            self.csv_menu = if self.csv_menu.is_some() {
                None
            } else {
                self.enc_menu = None;
                self.lang_menu = None;
                Some(self.csv_separator.and_then(|s| Separator::ALL.iter().position(|v| *v == s)).map_or(0, |i| i + 1))
            };
        }
        self.csv_button = rect;
        rect.right() + 4.0
    }

    pub(super) fn csv_separator_menu(&mut self, ctx: &egui::Context, theme: &Theme) {
        let Some(lit) = self.csv_menu else { return };
        let screen = ctx.viewport_rect();
        let x = (self.csv_button.left() - 6.0).min(screen.right() - 190.0).max(screen.left() + 8.0);
        let mut chosen = None;
        let area = egui::Area::new(egui::Id::unique(("xcmd-viewer-csv-separators", self.uid)))
            .order(egui::Order::Foreground)
            .pivot(Align2::LEFT_BOTTOM)
            .fixed_pos(pos2(x, self.csv_button.top() - 2.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).fill(theme.raised).corner_radius(10).inner_margin(egui::Margin::same(6)).show(ui, |ui| {
                    ui.set_width(178.0);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for (i, separator) in std::iter::once(None).chain(Separator::ALL.into_iter().map(Some)).enumerate() {
                        let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::click());
                        if i == lit {
                            self.menu_node = Some(response.id);
                            theme.fill(ui.painter(), rect, 6.0, theme.selection);
                        } else if response.hovered() {
                            ui.painter().rect_filled(rect, 6.0, theme.hover);
                        }
                        let label = separator.map_or("Automatic", Separator::label);
                        let mark = if separator == self.csv_separator { "✓  " } else { "    " };
                        ui.painter().text(
                            pos2(rect.left() + 8.0, rect.center().y),
                            Align2::LEFT_CENTER,
                            format!("{mark}{label}"),
                            FontId::proportional(13.5),
                            theme.text,
                        );
                        ui.ctx().accesskit_node_builder(response.id, |b| {
                            b.set_role(egui::accesskit::Role::MenuItemRadio);
                            b.set_label(label);
                            super::set_toggled(
                                b,
                                if separator == self.csv_separator { egui::accesskit::Toggled::True } else { egui::accesskit::Toggled::False },
                            );
                            b.set_bounds(super::ak(rect));
                            b.add_action(egui::accesskit::Action::Click);
                        });
                        if response.clicked() {
                            chosen = Some(i);
                        }
                    }
                });
            });
        if let Some(i) = chosen {
            self.choose_csv_separator(i);
        } else if ctx.input(|i| i.pointer.any_pressed())
            && !area.response.rect.contains(ctx.input(|i| i.pointer.interact_pos()).unwrap_or_default())
            && !self.csv_button.contains(ctx.input(|i| i.pointer.interact_pos()).unwrap_or_default())
        {
            self.csv_menu = None;
        }
    }

    pub(super) fn csv_body(
        &mut self,
        ui: &mut Ui,
        body: Rect,
        theme: &Theme,
        view: &Arc<FileView>,
        encoding: Encoding,
        bom: usize,
        version: u64,
        size: u64,
    ) -> (String, String) {
        let restart = self.csv.as_ref().is_none_or(|table| table.encoding != encoding || table.version != version || table.selected != self.csv_separator);
        if restart {
            self.csv = Some(Table::new(view.clone(), encoding, bom, version, self.csv_separator, ui.ctx().clone(), self.shown_name()));
        }
        let focused = self.shows_caret();
        let table = self.csv.as_mut().expect("CSV table");
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(body).id_salt(("xcmd-csv-grid", self.uid)));
        table.grid.rows_ui(&mut child, theme, focused);
        let pane_focused = table.grid.pane_focused();
        let id = egui::Id::unique(("xcmd-csv-table", self.uid));
        ui.ctx().accesskit_node_builder(id, |b| {
            b.set_role(egui::accesskit::Role::Table);
            b.set_label(format!("{}, CSV table", self.shown_name()));
            b.set_bounds(super::ak(body));
        });
        self.body_node = (!pane_focused).then_some(id);
        (self.size_label(size), String::new())
    }
}
