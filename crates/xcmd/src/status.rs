//! Status bar at the bottom of the window: on the left a gear button with a
//! small menu (the command palette, keyboard shortcuts, settings) and the
//! latest message; on the right a button listing the background tasks (with
//! a way to cancel each). Both buttons open a popup above the bar; Escape
//! or a click outside closes it.

use crate::autoscroll::Area as _;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, accesskit, pos2, vec2, Align2, Color32, Context, FontId, Id, Key, Margin, Modifiers, Order, Painter, Pos2,
    Rect, RichText, Sense, Stroke, Ui,
};

use crate::palette::CommandId;
use crate::panel::{elide_end, elide_start, spinner};
use crate::theme::Theme;

/// Height of the bar. The panels above end 2 pt above it (room for their
/// border), so 1 pt above the buttons and 3 below center them between the
/// panels' bottom border and the window's edge: a slim bar.
pub const BAR_H: f32 = 26.0;
const BUTTON_H: f32 = 22.0;
/// Tasks shorter than this never show up (most folders read in a few ms;
/// listing them would only make the bar flicker).
pub const SHOW_AFTER: Duration = Duration::from_millis(400);
const TASK_ROW_H: f32 = 46.0;
const MENU_W: f32 = 270.0;
const MENU_ROW_H: f32 = 30.0;
const TASKS_W: f32 = 440.0;
/// Clickable but never takes keyboard focus (keys are handled globally;
/// the menu's commands have shortcuts, and "Show background tasks" opens
/// the tasks popup).
const CLICK: Sense = Sense::CLICK;

/// Identifies a background task for cancelling.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum TaskId {
    /// Opening a container, by its tab uid.
    Mount(u64),
    /// Downloading a file to edit or open it, or saving it back, by the
    /// id of its copy (see `remote_edit`).
    Edit(u64),
    /// Reading a folder: the `list` request id.
    List(u64),
    /// Reading lazy column values (e.g. Version) for a tab, by its uid.
    Details(u64),
    /// A file operation (Delete…), by its request id.
    Job(u64),
    /// Adding up folder sizes: the `size` request id.
    Size(u64),
    /// Finding files (Alt+F7), by the uid of the tab showing the results.
    Find(u64),
    /// Comparing contents in compare mode, by its run's number.
    Compare(u64),
    /// Downloading an update (there is at most one).
    Update,
}

/// One running background task, as the status bar shows it.
pub struct TaskInfo {
    pub id: TaskId,
    /// What it does, e.g. "Reading folder".
    pub title: String,
    /// What it works on (a path).
    pub path: String,
    /// Where, e.g. "Left panel, tab 2".
    pub place: String,
    /// Progress so far, e.g. "1 234 items".
    pub progress: String,
    pub started: Instant,
}

/// What the status bar needs to know about the app this frame.
pub struct StatusView<'a> {
    pub tasks: &'a [TaskInfo],
    /// Error or toast to show, with its color.
    pub message: Option<(&'a str, Color32)>,
    /// The update button, when there is something to do about an update.
    pub update: Option<UpdateBadge>,
}

/// The update button: what it says, and the version it is about.
pub struct UpdateBadge {
    pub state: UpdateState,
    pub version: String,
}

/// Where an update is (see [`UpdateBadge`]).
pub enum UpdateState {
    /// One can be downloaded: "Update".
    Available,
    /// Downloading: how far (0–1), if its size is known.
    Downloading(Option<f32>),
    Verifying,
    /// Downloaded and verified: "Restart" (to install it).
    Ready,
    /// Restart was chosen: xcmd is closing to be updated.
    Restarting,
    /// The download or install failed: why.
    Failed(String),
}

/// What a click on the update button asks for.
pub enum UpdateClick {
    Download,
    Cancel,
    Restart,
    TryAgain,
    /// Settings → About, where updates are.
    Details,
}

/// The gear menu: what it lists, in order.
const MENU: &[(CommandId, &str, &str)] = &[
    (CommandId::ShowPalette, "Command palette", "Ctrl+Shift+P"),
    (CommandId::ShowShortcuts, "Keyboard shortcuts", ""),
    (CommandId::OpenSettings, "Settings", "Ctrl+,"),
];

pub enum StatusAction {
    Run(CommandId),
    Update(UpdateClick),
    Cancel(TaskId),
    CancelAll,
    Announce(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Popup {
    /// The gear button's menu.
    Menu,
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

    pub fn show(&mut self, ui: &mut Ui, theme: &Theme, v: &StatusView<'_>) -> Vec<StatusAction> {
        let ctx = &ui.ctx().clone();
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
            ctx.request_repaint_after(crate::system::spinner_frame()); // spinners, elapsed time
        }

        if self.open.is_some() && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.close();
        }

        let mut menu_btn = Rect::NOTHING;
        let mut tasks_btn = Rect::NOTHING;
        let bar = egui::Panel::bottom("xcmd-status")
            .exact_size(BAR_H)
            .show_separator_line(false)
            .frame(egui::Frame::NONE.fill(theme.bg).inner_margin(Margin { left: 12, right: 8, top: 1, bottom: 3 }))
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    // The gear menu (leftmost).
                    let open = self.open == Some(Popup::Menu);
                    let (rect, resp) = bar_button(ui, BUTTON_H + 6.0, open, theme);
                    gear_icon(&ui.painter_at(rect), rect.center(), button_color(&resp, open, theme));
                    name_button(ctx, &resp, rect, "Settings and commands", open);
                    if resp.clicked() {
                        self.toggle(Popup::Menu, false);
                    }
                    if !open {
                        resp.on_hover_text("Settings and commands");
                    }
                    menu_btn = rect;
                    // The update button, right after the gear.
                    if let Some(update) = &v.update {
                        ui.add_space(2.0);
                        if let Some(click) = update_button(ui, theme, update) {
                            actions.push(StatusAction::Update(click));
                        }
                    }
                    ui.add_space(8.0);

                    // Background tasks (rightmost), measured first so the
                    // message can take the space up to it.
                    let label = match tasks.len() {
                        0 => "Tasks".to_owned(),
                        1 => "1 task".to_owned(),
                        n => format!("{n} tasks"),
                    };
                    let font = FontId::proportional(12.0);
                    let text_w = ui.fonts_mut(|f| f.layout_no_wrap(label.clone(), font.clone(), theme.text)).size().x;
                    let tasks_w = 8.0 + 14.0 + 6.0 + text_w + 10.0;

                    if let Some((msg, color)) = v.message {
                        let room = ui.available_width() - tasks_w - 16.0;
                        if room > 24.0 {
                            let galley = elide_end(ui, msg, FontId::proportional(12.0), color, room);
                            let resp = ui.label(galley);
                            if resp.hovered() && ui.fonts_mut(|f| f.layout_no_wrap(msg.to_owned(), FontId::proportional(12.0), color)).size().x > room {
                                resp.on_hover_text(msg);
                            }
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let open = self.open == Some(Popup::Tasks);
                        let (rect, resp) = bar_button(ui, tasks_w, open, theme);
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
                        if !open {
                            resp.on_hover_text("Background tasks");
                        }
                        tasks_btn = rect;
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
                Popup::Menu => "Settings and commands menu".to_owned(),
                Popup::Tasks => match tasks.len() {
                    0 => "Background tasks, none running".to_owned(),
                    n => format!("Background tasks, {n} running"),
                },
            }));
        }
        let focus_first = just_opened == Some(true);

        let screen = ctx.viewport_rect();
        let x = match popup {
            // The menu opens from the gear, at the left edge.
            Popup::Menu => {
                let left = if menu_btn.is_positive() { menu_btn.left() } else { screen.left() + 8.0 };
                left.min(screen.right() - MENU_W - 8.0).max(screen.left() + 8.0)
            }
            Popup::Tasks => {
                let width = TASKS_W.min(screen.width() - 16.0);
                let right = if tasks_btn.is_positive() { tasks_btn.right() } else { screen.right() - 12.0 };
                (right - width).max(screen.left() + 8.0)
            }
        };
        let (width, margin) = match popup {
            Popup::Menu => (MENU_W.min(screen.width() - 16.0), 6.0),
            Popup::Tasks => (TASKS_W.min(screen.width() - 16.0), 12.0),
        };
        let area = egui::Area::new(Id::unique("xcmd-status-popup"))
            .order(Order::Foreground)
            .pivot(Align2::LEFT_BOTTOM)
            .fixed_pos(pos2(x, bar_top - 4.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).fill(theme.raised).corner_radius(10).inner_margin(Margin::same(margin as i8)).show(
                    ui,
                    |ui| {
                        ui.set_width(width - 2.0 * margin);
                        match popup {
                            Popup::Menu => {
                                if let Some(cmd) = menu_ui(ui, theme, focus_first) {
                                    actions.push(StatusAction::Run(cmd));
                                }
                            }
                            Popup::Tasks => tasks_ui(ui, theme, &tasks, focus_first, &mut actions),
                        }
                    },
                );
            });

        // A click outside closes the popup (the buttons toggle it themselves).
        let clicked_outside = ctx.input(|i| {
            i.pointer.any_pressed()
                && i.pointer.interact_pos().is_some_and(|p| {
                    !area.response.rect.contains(p) && !menu_btn.contains(p) && !tasks_btn.contains(p)
                })
        });
        if clicked_outside {
            self.close();
        }
        actions
    }
}

/// The gear menu. Returns the command chosen; the app closes the menu
/// when it runs it.
fn menu_ui(ui: &mut Ui, theme: &Theme, focus_first: bool) -> Option<CommandId> {
    let ctx = ui.ctx().clone();
    let menu_id = Id::unique("xcmd-gear-menu");
    ctx.accesskit_node_builder(menu_id, |b| {
        b.set_role(accesskit::Role::Menu);
        b.set_label("Settings and commands");
    });
    let mut chosen = None;
    ui.spacing_mut().item_spacing.y = 0.0;
    ui.scope_builder(egui::UiBuilder::new().accessibility_parent(menu_id), |ui| {
        for (k, (cmd, label, keys)) in MENU.iter().enumerate() {
            if k == MENU.len() - 1 {
                // Settings stands apart from the two lists of commands.
                ui.add_space(4.0);
                let y = ui.cursor().top();
                ui.painter().hline(ui.max_rect().x_range(), y, Stroke::new(1.0_f32, theme.border));
                ui.add_space(4.0);
            }
            let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), MENU_ROW_H), Sense::click());
            let p = ui.painter();
            let lit = resp.hovered() || resp.has_focus();
            if lit {
                theme.fill(&p, rect, 6.0, theme.selection);
            }
            if resp.has_focus() {
                p.rect_stroke(rect.shrink(1.0), 6.0, Stroke::new(2.0_f32, theme.accent), egui::StrokeKind::Middle);
            }
            p.text(pos2(rect.left() + 10.0, rect.center().y), Align2::LEFT_CENTER, *label, FontId::proportional(13.5), theme.text);
            if !keys.is_empty() {
                p.text(pos2(rect.right() - 10.0, rect.center().y), Align2::RIGHT_CENTER, *keys, FontId::proportional(12.0), theme.muted);
            }
            if focus_first && k == 0 {
                resp.request_focus();
            }
            ctx.accesskit_node_builder(resp.id, |b| {
                b.set_role(accesskit::Role::MenuItem);
                b.set_label(*label);
                if !keys.is_empty() {
                    b.set_keyboard_shortcut(*keys);
                }
                b.add_action(accesskit::Action::Click);
            });
            if resp.clicked() {
                chosen = Some(*cmd);
            }
        }
    });
    chosen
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
    egui::ScrollArea::vertical().id_salt("xcmd-tasks").max_height(TASK_ROW_H * 7.0).auto_shrink([false, true]).show_autoscroll(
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
                    .fonts_mut(|f| f.layout_no_wrap(format!("{}  ", t.place), FontId::proportional(12.0), theme.muted))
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
                );
                painter.galley(pos2(text_left + place_w, rect.top() + 26.0), g2, theme.muted);

                let resp = ui.put(button, egui::Button::new("Cancel"));
                if focus_first && i == 0 {
                    resp.request_focus();
                }
                // "Cancel" alone says nothing to a screen reader user.
                ctx.accesskit_node_builder(resp.id, |b| {
                    b.set_label(format!("Cancel {}, {}, {}", t.title.to_lowercase(), t.place, t.path));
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
/// The update button: its label follows the update (Update, Updating 42 %
/// filling from the left, Verifying…, Restart, Update failed).
/// Update and Restart act at a click; Updating and Update failed open a
/// menu (Cancel; why, Try again); a right-click has Details….
fn update_button(ui: &mut Ui, theme: &Theme, update: &UpdateBadge) -> Option<UpdateClick> {
    let label = match &update.state {
        UpdateState::Available => "Update".to_owned(),
        UpdateState::Downloading(Some(done)) => format!("Updating {} %", (done * 100.0).floor() as u32),
        UpdateState::Downloading(None) => "Updating…".to_owned(),
        UpdateState::Verifying => "Verifying…".to_owned(),
        UpdateState::Ready => "Restart".to_owned(),
        UpdateState::Restarting => "Restarting…".to_owned(),
        UpdateState::Failed(_) => "Update failed".to_owned(),
    };
    let font = FontId::proportional(12.0);
    // One width for every state (the widest label's), so the button doesn't
    // grow and shrink as the update goes on, nor the message after it move.
    let text_w = ["Updating 100 %", "Update failed", "Restarting…"]
        .iter()
        .map(|l| ui.fonts_mut(|f| f.layout_no_wrap((*l).to_owned(), font.clone(), theme.text)).size().x)
        .fold(0.0_f32, f32::max);
    // Room for its icon before the text: as wide as the icons are drawn
    // (about 11 points), so the two together center as they look.
    const ICON_W: f32 = 11.0;
    const GAP: f32 = 5.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(ICON_W + GAP + text_w + 16.0, BUTTON_H), CLICK);
    let p = ui.painter_at(rect);
    let hot = resp.hovered();
    let text_color = match &update.state {
        // Outlined in the accent in every state from Update to Restart (red
        // only when it failed): none of it is urgent; the icon tells them
        // apart.
        // No fill until hovered, as the bar's other buttons.
        UpdateState::Available | UpdateState::Ready => {
            p.rect(rect, 5.0, if hot { theme.hover } else { Color32::TRANSPARENT }, Stroke::new(1.0_f32, theme.accent), egui::StrokeKind::Inside);
            theme.accent
        }
        UpdateState::Downloading(done) => {
            p.rect(rect, 5.0, if hot { theme.hover } else { Color32::TRANSPARENT }, Stroke::new(1.0_f32, theme.accent), egui::StrokeKind::Inside);
            // How far: a fill from the left; unknown, a band going across
            // (or, with animations off, a still tint all along).
            let t = ui.input(|i| i.time) as f32;
            let (from, to) = match done {
                Some(done) => (0.0, done.clamp(0.0, 1.0)),
                None if crate::system::reduce_motion() => (0.0, 1.0),
                None => {
                    let x = (t * 0.6).fract();
                    (x * 0.75, x * 0.75 + 0.25)
                }
            };
            let fill = Rect::from_min_max(
                pos2(rect.left() + rect.width() * from, rect.top()),
                pos2(rect.left() + rect.width() * to, rect.bottom()),
            );
            theme.text_band(&p.with_clip_rect(fill), rect, 5.0, theme.strong_fill(theme.accent.gamma_multiply(0.35)));
            ui.ctx().request_repaint_after(Duration::from_millis(100));
            theme.text
        }
        UpdateState::Verifying | UpdateState::Restarting => {
            p.rect(rect, 5.0, theme.tint(theme.accent, 0.35), Stroke::new(1.0_f32, theme.accent), egui::StrokeKind::Inside);
            theme.text
        }
        UpdateState::Failed(_) => {
            p.rect(rect, 5.0, if hot { theme.hover } else { Color32::TRANSPARENT }, Stroke::new(1.0_f32, theme.error), egui::StrokeKind::Inside);
            theme.error
        }
    };
    // The icon and the text together, centered: a short label doesn't
    // leave the icon alone at the edge.
    // An icon only where there is something to click for: Update, Restart,
    // Update failed; while it downloads, the label and the fill say it all.
    let iconed = matches!(update.state, UpdateState::Available | UpdateState::Ready | UpdateState::Failed(_));
    let label_w = ui.fonts_mut(|f| f.layout_no_wrap(label.clone(), font.clone(), text_color)).size().x;
    let icon_room = if iconed { ICON_W + GAP } else { 0.0 };
    let left = rect.center().x - (icon_room + label_w) / 2.0;
    let icon_c = pos2(left + ICON_W / 2.0, rect.center().y);
    let ink = Stroke::new(1.4_f32, text_color);
    match &update.state {
        UpdateState::Downloading(_) | UpdateState::Verifying | UpdateState::Restarting => {}
        // A down arrow: getting it.
        UpdateState::Available => {
            p.line_segment([icon_c + vec2(0.0, -5.0), icon_c + vec2(0.0, 3.0)], ink);
            p.line_segment([icon_c + vec2(-3.5, 0.0), icon_c + vec2(0.0, 3.5)], ink);
            p.line_segment([icon_c + vec2(3.5, 0.0), icon_c + vec2(0.0, 3.5)], ink);
            p.line_segment([icon_c + vec2(-4.5, 5.5), icon_c + vec2(4.5, 5.5)], ink);
        }
        // The power symbol: restart.
        UpdateState::Ready => {
            let r = 4.8;
            let at = |deg: f32| {
                let a = deg.to_radians();
                icon_c + vec2(a.cos(), a.sin()) * r
            };
            // An open ring, its gap at the top, and the stroke through it.
            let arc: Vec<Pos2> = (0..=20).map(|i| at(-55.0 + i as f32 * 14.5)).collect();
            p.add(egui::Shape::line(arc, ink));
            p.line_segment([icon_c + vec2(0.0, -6.0), icon_c + vec2(0.0, -0.5)], ink);
        }
        // An exclamation mark: it failed.
        UpdateState::Failed(_) => {
            p.line_segment([icon_c + vec2(0.0, -5.0), icon_c + vec2(0.0, 1.5)], Stroke::new(1.8_f32, text_color));
            p.circle_filled(icon_c + vec2(0.0, 4.5), 1.1, text_color);
        }
    }
    p.text(pos2(left + icon_room, rect.center().y), Align2::LEFT_CENTER, &label, font, text_color);
    if hot {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let tip = match &update.state {
        UpdateState::Available => format!("Download and install {}", update.version),
        UpdateState::Downloading(_) => format!("Downloading {} (click to cancel)", update.version),
        UpdateState::Verifying => format!("Verifying {}", update.version),
        UpdateState::Restarting => format!("Restarting to install {}", update.version),
        UpdateState::Ready => format!("Restart xcmd to install {} now (or it is installed when xcmd closes)", update.version),
        UpdateState::Failed(why) => why.clone(),
    };
    name_button(ui.ctx(), &resp, rect, &format!("{label}: {tip}"), false);
    let mut click = None;
    let menu = matches!(update.state, UpdateState::Downloading(_) | UpdateState::Failed(_));
    if resp.clicked() {
        click = match update.state {
            UpdateState::Available => Some(UpdateClick::Download),
            UpdateState::Ready => Some(UpdateClick::Restart),
            _ => None,
        };
    }
    if menu {
        egui::Popup::menu(&resp).show(|ui| crate::menu_keys::keyboard(ui, |ui| {
            match &update.state {
                UpdateState::Failed(why) => {
                    ui.add(egui::Label::new(RichText::new(why).size(12.5).color(theme.error)).wrap());
                    ui.separator();
                    if ui.button("Try again").clicked() {
                        click = Some(UpdateClick::TryAgain);
                        ui.close();
                    }
                }
                _ => {
                    if ui.button("Cancel").clicked() {
                        click = Some(UpdateClick::Cancel);
                        ui.close();
                    }
                }
            }
            if ui.button("Details…").clicked() {
                click = Some(UpdateClick::Details);
                ui.close();
            }
        }));
    }
    let resp = resp.on_hover_text(tip);
    resp.context_menu(|ui| crate::menu_keys::keyboard(ui, |ui| {
        if ui.button("Details…").clicked() {
            click = Some(UpdateClick::Details);
            ui.close();
        }
    }));
    click
}

fn bar_button(ui: &mut Ui, width: f32, open: bool, theme: &Theme) -> (Rect, egui::Response) {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, BUTTON_H), CLICK);
    let painter = ui.painter_at(rect);
    if open {
        theme.fill(&painter, rect, 6.0, theme.selection);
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
        b.set_label(name);
        b.set_bounds(accesskit::Rect {
            x0: rect.min.x.into(),
            y0: rect.min.y.into(),
            x1: rect.max.x.into(),
            y1: rect.max.y.into(),
        });
        b.set_expanded(expanded);
        b.add_action(accesskit::Action::Click);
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
