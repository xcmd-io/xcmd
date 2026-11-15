//! Status bar at the bottom of the window: key hints on the left; on the
//! right the latest message, a button listing the background tasks (with a
//! way to cancel each) and a settings button. Both buttons open a popup
//! above the bar; Escape or a click outside closes it.

use std::time::{Duration, Instant};

use eframe::egui::{
    self, accesskit, pos2, vec2, Align2, Color32, Context, FontId, Id, Key, Margin, Modifiers, Order, Painter, Pos2,
    Rect, RichText, Sense, Stroke, Ui,
};

use crate::palette::CommandId;
use crate::panel::{elide_end, elide_start, spinner};
use crate::theme::{Theme, ThemeMode};

pub const BAR_H: f32 = 28.0;
const BUTTON_H: f32 = 22.0;
/// Tasks shorter than this never show up (most folders read in a few ms;
/// listing them would only make the bar flicker).
pub const SHOW_AFTER: Duration = Duration::from_millis(400);
const TASK_ROW_H: f32 = 46.0;
const SETTINGS_W: f32 = 320.0;
const TASKS_W: f32 = 440.0;
/// Clickable but never takes keyboard focus (keys are handled globally;
/// the commands "Settings…" and "Show background tasks" open the popups).
const CLICK: Sense = Sense { click: true, drag: false, focusable: false };

/// Identifies a background task for cancelling.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum TaskId {
    /// Reading a folder: the `list` request id.
    List(u64),
    /// Reading lazy column values (e.g. Version) for a tab, by its uid.
    Details(u64),
    /// A file operation (Delete…), by its request id.
    Job(u64),
}

/// One running background task, as the status bar shows it.
pub struct TaskInfo {
    pub id: TaskId,
    /// What it does, e.g. "Reading folder".
    pub title: String,
    /// What it works on (a path).
    pub path: String,
    pub sep: String,
    /// Where, e.g. "Left panel, tab 2".
    pub place: String,
    /// Progress so far, e.g. "1 234 items".
    pub progress: String,
    pub started: Instant,
}

/// What the status bar needs to know about the app this frame.
pub struct StatusView<'a> {
    pub tasks: &'a [TaskInfo],
    /// Error or toast to show, with its colour.
    pub message: Option<(&'a str, Color32)>,
    pub theme_mode: ThemeMode,
    pub show_hidden: bool,
    pub zoom: f32,
}

pub enum StatusAction {
    Run(CommandId),
    Cancel(TaskId),
    CancelAll,
    Announce(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Popup {
    Settings,
    Tasks,
}

pub struct StatusBar {
    open: Option<Popup>,
    /// Set when a popup opens: the next frame moves the keyboard focus into
    /// it (`true` when opened from the keyboard) or just away from the panel.
    just_opened: Option<bool>,
}

impl StatusBar {
    pub fn new() -> Self {
        StatusBar { open: None, just_opened: None }
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    pub fn open(&mut self, popup: Popup, keyboard: bool) {
        if self.open != Some(popup) {
            self.open = Some(popup);
            self.just_opened = Some(keyboard);
        }
    }

    pub fn toggle(&mut self, popup: Popup, keyboard: bool) {
        if self.open == Some(popup) {
            self.close();
        } else {
            self.open(popup, keyboard);
        }
    }

    pub fn close(&mut self) {
        self.open = None;
        self.just_opened = None;
    }

    pub fn show(&mut self, ctx: &Context, theme: &Theme, v: &StatusView<'_>) -> Vec<StatusAction> {
        let mut actions = Vec::new();
        let now = Instant::now();
        let tasks: Vec<&TaskInfo> = v.tasks.iter().filter(|t| now.duration_since(t.started) >= SHOW_AFTER).collect();
        // Wake up when the next short task becomes long enough to show.
        if let Some(wait) = v
            .tasks
            .iter()
            .map(|t| SHOW_AFTER.saturating_sub(now.duration_since(t.started)))
            .filter(|w| !w.is_zero())
            .min()
        {
            ctx.request_repaint_after(wait);
        }
        if !tasks.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(33)); // spinners, elapsed time
        }

        if self.open.is_some() && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.close();
        }

        let mut settings_btn = Rect::NOTHING;
        let mut tasks_btn = Rect::NOTHING;
        let bar = egui::TopBottomPanel::bottom("xcmd-status")
            .exact_height(BAR_H)
            .show_separator_line(false)
            .frame(egui::Frame::none().fill(theme.bg).inner_margin(Margin::symmetric(12.0, 3.0)))
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let hint = |ui: &mut Ui, keys: &str, what: &str| {
                        ui.label(RichText::new(keys).size(11.5).color(theme.text).background_color(theme.raised));
                        ui.label(RichText::new(what).size(11.5).color(theme.muted));
                        ui.add_space(6.0);
                    };
                    hint(ui, " Ctrl+Shift+P ", "Commands");
                    hint(ui, " Enter ", "Open");
                    hint(ui, " Backspace ", "Up");
                    hint(ui, " Tab ", "Switch panel");
                    hint(ui, " Ctrl+L ", "Go to");

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        // Settings (rightmost).
                        let open = self.open == Some(Popup::Settings);
                        let (rect, resp) = bar_button(ui, BUTTON_H + 6.0, open, theme);
                        gear_icon(&ui.painter_at(rect), rect.center(), button_color(&resp, open, theme));
                        name_button(ctx, &resp, rect, "Settings", open);
                        if resp.clicked() {
                            self.toggle(Popup::Settings, false);
                        }
                        resp.on_hover_text("Settings (Ctrl+,)");
                        settings_btn = rect;

                        // Background tasks.
                        let open = self.open == Some(Popup::Tasks);
                        let label = match tasks.len() {
                            0 => "Tasks".to_owned(),
                            1 => "1 task".to_owned(),
                            n => format!("{n} tasks"),
                        };
                        let font = FontId::proportional(12.0);
                        let text_w = ui.fonts(|f| f.layout_no_wrap(label.clone(), font.clone(), theme.text)).size().x;
                        let (rect, resp) = bar_button(ui, 8.0 + 14.0 + 6.0 + text_w + 10.0, open, theme);
                        let painter = ui.painter_at(rect);
                        let icon_c = pos2(rect.left() + 15.0, rect.center().y);
                        let color = button_color(&resp, open, theme);
                        if tasks.is_empty() {
                            list_icon(&painter, icon_c, color);
                        } else {
                            spinner(&painter, icon_c, 4.5, theme.accent, ui.input(|i| i.time));
                        }
                        let text_color = if tasks.is_empty() { color } else { theme.text };
                        painter.text(
                            pos2(icon_c.x + 13.0, rect.center().y),
                            Align2::LEFT_CENTER,
                            &label,
                            font,
                            text_color,
                        );
                        let name = match tasks.len() {
                            0 => "Background tasks, none running".to_owned(),
                            n => format!("Background tasks, {n} running"),
                        };
                        name_button(ctx, &resp, rect, &name, open);
                        if resp.clicked() {
                            self.toggle(Popup::Tasks, false);
                        }
                        resp.on_hover_text("Background tasks");
                        tasks_btn = rect;

                        ui.add_space(10.0);
                        if let Some((msg, color)) = v.message {
                            ui.label(RichText::new(msg).size(12.0).color(color));
                        }
                    });
                });
            });
        let bar_top = bar.response.rect.top();

        let Some(popup) = self.open else { return actions };
        let just_opened = self.just_opened.take();
        if just_opened.is_some() {
            // Leave the panel's cursor row, which holds the focus (and keeps
            // Tab/arrows for itself), so the popup can be used from the keyboard.
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
            actions.push(StatusAction::Announce(match popup {
                Popup::Settings => "Settings".to_owned(),
                Popup::Tasks => match tasks.len() {
                    0 => "Background tasks, none running".to_owned(),
                    n => format!("Background tasks, {n} running"),
                },
            }));
        }
        let focus_first = just_opened == Some(true);

        let screen = ctx.screen_rect();
        let (anchor, width) = match popup {
            Popup::Settings => (settings_btn, SETTINGS_W),
            Popup::Tasks => (tasks_btn, TASKS_W),
        };
        let width = width.min(screen.width() - 16.0);
        let right = if anchor.is_positive() { anchor.right() } else { screen.right() - 12.0 };
        let x = (right - width).max(screen.left() + 8.0);
        let area = egui::Area::new(Id::new("xcmd-status-popup"))
            .order(Order::Foreground)
            .pivot(Align2::LEFT_BOTTOM)
            .fixed_pos(pos2(x, bar_top - 4.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).fill(theme.raised).rounding(10.0).inner_margin(Margin::same(12.0)).show(
                    ui,
                    |ui| {
                        ui.set_width(width - 24.0);
                        match popup {
                            Popup::Settings => settings_ui(ui, theme, v, focus_first, &mut actions),
                            Popup::Tasks => tasks_ui(ui, theme, &tasks, focus_first, &mut actions),
                        }
                    },
                );
            });

        // A click outside closes the popup (the buttons toggle it themselves).
        let clicked_outside = ctx.input(|i| {
            i.pointer.any_pressed()
                && i.pointer.interact_pos().is_some_and(|p| {
                    !area.response.rect.contains(p) && !settings_btn.contains(p) && !tasks_btn.contains(p)
                })
        });
        if clicked_outside {
            self.close();
        }
        actions
    }
}

fn settings_ui(ui: &mut Ui, theme: &Theme, v: &StatusView<'_>, focus_first: bool, actions: &mut Vec<StatusAction>) {
    ui.label(RichText::new("Settings").size(15.0).strong().color(theme.text));
    ui.add_space(8.0);

    ui.label(RichText::new("Theme").size(12.0).color(theme.muted));
    ui.horizontal(|ui| {
        for (mode, name) in [(ThemeMode::System, "System"), (ThemeMode::Light, "Light"), (ThemeMode::Dark, "Dark")] {
            let resp = ui.selectable_label(v.theme_mode == mode, name);
            if focus_first && v.theme_mode == mode {
                resp.request_focus();
            }
            if resp.clicked() && v.theme_mode != mode {
                actions.push(StatusAction::Run(CommandId::SetTheme(mode)));
            }
        }
    });
    ui.add_space(8.0);

    let mut hidden = v.show_hidden;
    if ui.checkbox(&mut hidden, "Show hidden files").on_hover_text("Ctrl+H").changed() {
        actions.push(StatusAction::Run(CommandId::ToggleHidden));
    }
    ui.add_space(8.0);

    ui.label(RichText::new("Zoom").size(12.0).color(theme.muted));
    ui.horizontal(|ui| {
        if ui.button(" − ").on_hover_text("Zoom out (Ctrl+-)").clicked() {
            actions.push(StatusAction::Run(CommandId::ZoomOut));
        }
        ui.label(RichText::new(format!("{:.0} %", v.zoom * 100.0)).color(theme.text));
        if ui.button(" + ").on_hover_text("Zoom in (Ctrl++)").clicked() {
            actions.push(StatusAction::Run(CommandId::ZoomIn));
        }
        let reset = ui.add_enabled((v.zoom - 1.0).abs() > 0.001, egui::Button::new("Reset"));
        if reset.on_hover_text("Ctrl+0").clicked() {
            actions.push(StatusAction::Run(CommandId::ZoomReset));
        }
    });

    if let Some(path) = crate::settings::config_file() {
        ui.add_space(10.0);
        let text = format!("Saved automatically to {}", path.display());
        let galley = elide_end(ui, &text, FontId::proportional(11.5), theme.muted, ui.available_width());
        ui.label(galley).on_hover_text(path.display().to_string());
    }
}

fn tasks_ui(ui: &mut Ui, theme: &Theme, tasks: &[&TaskInfo], focus_first: bool, actions: &mut Vec<StatusAction>) {
    let ctx = ui.ctx().clone();
    ui.horizontal(|ui| {
        ui.label(RichText::new("Background tasks").size(15.0).strong().color(theme.text));
        if tasks.len() > 1 {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Cancel all").clicked() {
                    actions.push(StatusAction::CancelAll);
                }
            });
        }
    });
    ui.add_space(6.0);
    if tasks.is_empty() {
        ui.label(RichText::new("Nothing is running in the background.").color(theme.muted));
        return;
    }

    let now = Instant::now();
    let time = ui.input(|i| i.time);
    egui::ScrollArea::vertical().id_salt("xcmd-tasks").max_height(TASK_ROW_H * 7.0).auto_shrink([false, true]).show(
        ui,
        |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (i, t) in tasks.iter().enumerate() {
                let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), TASK_ROW_H), Sense::hover());
                if i > 0 {
                    ui.painter().hline(rect.x_range(), rect.top(), Stroke::new(1.0_f32, theme.border));
                }
                let painter = ui.painter_at(rect);
                spinner(&painter, pos2(rect.left() + 8.0, rect.top() + 15.0), 4.5, theme.accent, time);

                let button = Rect::from_min_size(pos2(rect.right() - 70.0, rect.center().y - 12.0), vec2(70.0, 24.0));
                let text_left = rect.left() + 24.0;
                let text_w = (button.left() - 10.0 - text_left).max(40.0);
                let elapsed = elapsed_text(now.duration_since(t.started));
                let line1 = format!("{}  ·  {}  ·  {elapsed}", t.title, t.progress);
                let g1 = elide_end(ui, &line1, FontId::proportional(13.5), theme.text, text_w);
                painter.galley(pos2(text_left, rect.top() + 6.0), g1, theme.text);
                let place_w = ui
                    .fonts(|f| f.layout_no_wrap(format!("{}  ", t.place), FontId::proportional(12.0), theme.muted))
                    .size()
                    .x;
                painter.text(
                    pos2(text_left, rect.top() + 26.0),
                    Align2::LEFT_TOP,
                    format!("{}  ", t.place),
                    FontId::proportional(12.0),
                    theme.muted,
                );
                let g2 = elide_start(
                    ui,
                    &t.path,
                    FontId::proportional(12.0),
                    theme.muted,
                    (text_w - place_w).max(20.0),
                    &t.sep,
                );
                painter.galley(pos2(text_left + place_w, rect.top() + 26.0), g2, theme.muted);

                let resp = ui.put(button, egui::Button::new("Cancel"));
                if focus_first && i == 0 {
                    resp.request_focus();
                }
                // "Cancel" alone says nothing to a screen reader user.
                ctx.accesskit_node_builder(resp.id, |b| {
                    b.set_name(format!("Cancel {}, {}, {}", t.title.to_lowercase(), t.place, t.path));
                });
                if resp.clicked() {
                    actions.push(StatusAction::Cancel(t.id));
                }
            }
        },
    );
}

fn elapsed_text(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s} s")
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// A flat button in the bar; the caller paints its content.
fn bar_button(ui: &mut Ui, width: f32, open: bool, theme: &Theme) -> (Rect, egui::Response) {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, BUTTON_H), CLICK);
    let painter = ui.painter_at(rect);
    if open {
        painter.rect_filled(rect, 6.0, theme.selection);
    } else if resp.hovered() {
        painter.rect_filled(rect, 6.0, theme.hover);
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    (rect, resp)
}

fn button_color(resp: &egui::Response, open: bool, theme: &Theme) -> Color32 {
    if open || resp.hovered() {
        theme.text
    } else {
        theme.muted
    }
}

fn name_button(ctx: &Context, resp: &egui::Response, rect: Rect, name: &str, expanded: bool) {
    ctx.accesskit_node_builder(resp.id, |b| {
        b.set_role(accesskit::Role::Button);
        b.set_name(name);
        b.set_bounds(accesskit::Rect {
            x0: rect.min.x.into(),
            y0: rect.min.y.into(),
            x1: rect.max.x.into(),
            y1: rect.max.y.into(),
        });
        b.set_expanded(expanded);
        b.set_default_action_verb(accesskit::DefaultActionVerb::Click);
    });
}

fn gear_icon(p: &Painter, c: Pos2, color: Color32) {
    const TEETH: usize = 8;
    for k in 0..TEETH {
        let a = k as f32 * std::f32::consts::TAU / TEETH as f32;
        let d = vec2(a.cos(), a.sin());
        p.line_segment([c + d * 4.6, c + d * 7.0], Stroke::new(2.4_f32, color));
    }
    p.circle_stroke(c, 4.6, Stroke::new(1.6_f32, color));
    p.circle_stroke(c, 1.6, Stroke::new(1.2_f32, color));
}

fn list_icon(p: &Painter, c: Pos2, color: Color32) {
    for dy in [-4.0, 0.0, 4.0] {
        p.circle_filled(c + vec2(-5.0, dy), 1.1, color);
        p.hline(c.x - 2.0..=c.x + 6.0, c.y + dy, Stroke::new(1.3_f32, color));
    }
}
