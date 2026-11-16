//! The Delete dialog (F8 / Delete, Shift+Delete): it asks first, then shows
//! the deletion's progress in the same window, asks the plugin's questions
//! (a read-only file, a file in use, a drive without a Recycle Bin) and
//! closes when done. Like every dialog it is not modal, and it shows in full
//! what it acts on.
//!
//! Keyboard: the action button has the focus when the dialog opens, so
//! Enter (or Space) confirms; Tab moves between the buttons; Escape cancels,
//! or stops a deletion that is running.

use eframe::egui::{self, vec2, Id, Key, Margin, Modifiers, RichText, Rounding, Sense, Stroke, Ui};
use xcmd_protocol::{ask, Choice};

use crate::dialog::{caption, context_box, footer, heading, Button};
use crate::fmt;
use crate::theme::Theme;

/// What the system calls its trash.
pub const TRASH: &str = if cfg!(windows) { "Recycle Bin" } else { "Trash" };
const TO_TRASH: &str = if cfg!(windows) { "Move to Recycle Bin" } else { "Move to Trash" };

pub enum Stage {
    /// Waiting for the user to confirm.
    Confirm,
    /// The plugin is working.
    Running,
    /// Stop was pressed; waiting for the plugin to stop.
    Stopping,
    /// The plugin asks something and waits.
    Asking(Question),
    /// The operation ended with an error.
    Failed(String),
}

pub struct Question {
    pub q: u64,
    pub kind: String,
    pub message: String,
    pub choices: Vec<Choice>,
    /// The answer may be given for all later questions of this kind.
    pub all_allowed: bool,
    pub for_all: bool,
}

/// What the user did in the dialog.
pub enum DeleteAction {
    /// Confirmed: start.
    Start,
    /// Closed before starting, or after a failure.
    Close,
    /// Stop the running operation.
    Stop,
    /// Answer question `q`.
    Answer { q: u64, choice: String, all: bool },
}

/// Several items of one folder (else the dialog is about one item).
pub struct Several {
    pub dirs: usize,
    pub files: usize,
    /// The first few names, e.g. "a.txt, b.txt, docs and 9 more".
    pub names: String,
}

impl Several {
    pub fn new(items: &[(String, bool)]) -> Self {
        const SHOWN: usize = 4;
        let dirs = items.iter().filter(|(_, d)| *d).count();
        let names: Vec<&str> = items.iter().take(SHOWN).map(|(n, _)| n.as_str()).collect();
        let more = items.len().saturating_sub(SHOWN);
        let mut text = names.join(", ");
        if more > 0 {
            text.push_str(&format!(" and {more} more"));
        }
        Several { dirs, files: items.len() - dirs, names: text }
    }

    /// "3 folders and 9 files", "2 files".
    pub fn what(&self) -> String {
        match (self.dirs, self.files) {
            (0, f) => fmt::plural(f, "file", "files"),
            (d, 0) => fmt::plural(d, "folder", "folders"),
            (d, f) => format!("{} and {}", fmt::plural(d, "folder", "folders"), fmt::plural(f, "file", "files")),
        }
    }
}

pub struct DeleteDialog {
    /// Move to the trash (else delete permanently).
    pub trash: bool,
    /// One item: its full path and whether it's a folder. Several: the
    /// folder they are in.
    pub path: String,
    pub is_dir: bool,
    pub several: Option<Several>,
    pub stage: Stage,
    pub done: u64,
    pub total: Option<u64>,
    pub bytes: u64,
    pub total_bytes: Option<u64>,
    pub current: Option<String>,
    pub skipped: u64,
    /// Give the default button the focus next frame.
    focus: bool,
    /// One of our buttons had the keyboard focus last frame.
    pub has_focus: bool,
}

impl DeleteDialog {
    /// One item at `path`, or `several` items in folder `path`.
    pub fn new(path: String, is_dir: bool, several: Option<Several>, trash: bool) -> Self {
        DeleteDialog {
            trash,
            path,
            is_dir: is_dir || several.is_some(),
            several,
            stage: Stage::Confirm,
            done: 0,
            total: None,
            bytes: 0,
            total_bytes: None,
            current: None,
            skipped: 0,
            focus: true,
            has_focus: false,
        }
    }

    /// The plugin asks something: show it, with the safest choice focused.
    pub fn ask(&mut self, q: Question) {
        self.stage = Stage::Asking(q);
        self.focus = true;
    }

    pub fn running_title(&self) -> String {
        if self.trash {
            format!("Moving to the {TRASH}")
        } else {
            "Deleting".to_owned()
        }
    }

    /// e.g. "12 of 340 items · 1.2 MB of 40 MB", or "Counting… 1 234 items".
    pub fn progress_text(&self) -> String {
        let mut s = match self.total {
            None => format!("Counting… {}", fmt::plural(self.done as usize, "item", "items")),
            Some(t) => format!("{} of {}", self.done, fmt::plural(t as usize, "item", "items")),
        };
        if let Some(tb) = self.total_bytes.filter(|&b| b > 0) {
            s.push_str(&format!("  ·  {} of {}", fmt::size(self.bytes), fmt::size(tb)));
        }
        if self.skipped > 0 {
            s.push_str(&format!("  ·  {} skipped", self.skipped));
        }
        s
    }

    pub fn ui(&mut self, ui: &mut Ui, theme: &Theme, own_window: bool) -> Option<DeleteAction> {
        let ctx = ui.ctx().clone();
        let what = match &self.several {
            Some(_) => "items",
            None if self.is_dir => "folder",
            None => "file",
        };
        if (own_window || self.has_focus) && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            return Some(match self.stage {
                Stage::Confirm | Stage::Failed(_) => DeleteAction::Close,
                _ => DeleteAction::Stop,
            });
        }
        ui.spacing_mut().item_spacing = vec2(8.0, 0.0);
        let mut action = None;
        match &mut self.stage {
            Stage::Confirm => {
                let this = match &self.several {
                    Some(s) => format!("these {}", s.what()),
                    None if self.is_dir => "this folder and everything in it".to_owned(),
                    None => "this file".to_owned(),
                };
                let title = if self.trash {
                    format!("Move {this} to the {TRASH}?")
                } else {
                    format!("Delete {this} permanently?")
                };
                heading(ui, theme, &title);
                self.target(ui, theme);
                ui.add_space(10.0);
                let (note, color) = if self.trash {
                    (format!("You can restore it from the {TRASH}."), theme.muted)
                } else {
                    ("It can't be restored.".to_owned(), theme.error)
                };
                ui.label(RichText::new(note).size(12.5).color(color));
                ui.add_space(16.0);
                let go = if self.trash { Button::primary(TO_TRASH) } else { Button::danger("Delete") };
                let b = footer(ui, theme, own_window, &[Button::plain("Cancel"), go]);
                if self.focus {
                    b[1].request_focus();
                    self.focus = false;
                }
                self.has_focus = b.iter().any(|r| r.has_focus());
                if b[0].clicked() {
                    action = Some(DeleteAction::Close);
                } else if b[1].clicked() {
                    action = Some(DeleteAction::Start);
                }
            }
            Stage::Running | Stage::Stopping | Stage::Asking(_) => {
                let stopping = matches!(self.stage, Stage::Stopping);
                let title = if stopping { "Stopping…".to_owned() } else { format!("{}…", self.running_title()) };
                heading(ui, theme, &title);
                self.target(ui, theme);
                ui.add_space(12.0);
                progress_bar(ui, theme, self.total.map(|t| if t == 0 { 1.0 } else { self.done as f32 / t as f32 }));
                ui.add_space(6.0);
                ui.label(RichText::new(self.progress_text()).size(12.5).color(theme.muted));
                // What it is working on now (one line, shortened at the end).
                let current = self.current.clone().unwrap_or_default();
                let (line, _) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
                let galley = crate::panel::elide_end(ui, &current, egui::FontId::proportional(12.5), theme.faint, line.width());
                ui.painter().galley(line.left_top() + vec2(0.0, 2.0), galley, theme.faint);
                ui.add_space(10.0);

                if let Stage::Asking(q) = &mut self.stage {
                    question_box(ui, theme, q);
                    ui.add_space(14.0);
                    let mut buttons = vec![Button::plain("Stop")];
                    for c in &q.choices {
                        // Deleting (for good) is red; other choices plain.
                        let danger = c.key == "delete";
                        buttons.push(if danger { Button::danger(&c.label) } else { Button::plain(&c.label) });
                    }
                    let b = footer(ui, theme, own_window, &buttons);
                    if self.focus {
                        // The safe choice gets the focus: Skip if offered.
                        let safe = q.choices.iter().position(|c| c.key == "skip").map_or(0, |i| i + 1);
                        b[safe].request_focus();
                        self.focus = false;
                    }
                    self.has_focus = b.iter().any(|r| r.has_focus());
                    if b[0].clicked() {
                        action = Some(DeleteAction::Stop);
                    }
                    for (i, c) in q.choices.iter().enumerate() {
                        if b[i + 1].clicked() {
                            action = Some(DeleteAction::Answer { q: q.q, choice: c.key.clone(), all: q.for_all });
                        }
                    }
                } else {
                    ui.add_space(4.0);
                    let b = footer(ui, theme, own_window, &[Button::plain("Stop").enabled(!stopping)]);
                    if self.focus {
                        b[0].request_focus();
                        self.focus = false;
                    }
                    self.has_focus = b[0].has_focus();
                    if b[0].clicked() {
                        action = Some(DeleteAction::Stop);
                    }
                }
            }
            Stage::Failed(message) => {
                let message = message.clone();
                let title = match &self.several {
                    Some(_) => "Not everything could be deleted".to_owned(),
                    None => format!("The {what} could not be deleted"),
                };
                heading(ui, theme, &title);
                self.target(ui, theme);
                ui.add_space(10.0);
                ui.add(egui::Label::new(RichText::new(message.as_str()).size(12.5).color(theme.error)).wrap());
                ui.add_space(16.0);
                let b = footer(ui, theme, own_window, &[Button::plain("Close")]);
                if self.focus {
                    b[0].request_focus();
                    self.focus = false;
                }
                self.has_focus = b[0].has_focus();
                if b[0].clicked() {
                    action = Some(DeleteAction::Close);
                }
            }
        }
        action
    }
}

impl DeleteDialog {
    /// What it acts on: the item's full path, or the folder and the names.
    fn target(&self, ui: &mut Ui, theme: &Theme) {
        match &self.several {
            None => context_box(ui, theme, &self.path, self.is_dir),
            Some(s) => {
                caption(ui, theme, "In");
                context_box(ui, theme, &self.path, true);
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new(&s.names).size(12.5).color(theme.muted)).wrap());
            }
        }
    }
}

/// A thin bar; `None` while the total isn't known (counting).
fn progress_bar(ui: &mut Ui, theme: &Theme, fraction: Option<f32>) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, Rounding::same(3.0), theme.border);
    match fraction {
        Some(f) => {
            let mut fill = rect;
            fill.set_width((rect.width() * f.clamp(0.0, 1.0)).max(6.0));
            p.rect_filled(fill, Rounding::same(3.0), theme.accent);
        }
        None => {
            // Not known yet: a short segment sweeping across.
            let t = ui.input(|i| i.time) as f32;
            let w = rect.width() * 0.25;
            let x = rect.left() + (rect.width() + w) * (t * 0.6).fract() - w;
            let seg = egui::Rect::from_min_max(
                egui::pos2(x.max(rect.left()), rect.top()),
                egui::pos2((x + w).min(rect.right()), rect.bottom()),
            );
            p.rect_filled(seg, Rounding::same(3.0), theme.accent);
            ui.ctx().request_repaint();
        }
    }
}

/// The plugin's question, in a box with a coloured edge, and "for all".
fn question_box(ui: &mut Ui, theme: &Theme, q: &mut Question) {
    let edge = if q.kind == ask::ERROR { theme.error } else { theme.accent };
    let inner = egui::Frame::none()
        .fill(theme.panel)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .rounding(6.0)
        .inner_margin(Margin { left: 14.0, right: 10.0, top: 10.0, bottom: 10.0 })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(egui::Label::new(RichText::new(&q.message).size(13.5).color(theme.text)).wrap());
            if q.all_allowed {
                ui.add_space(8.0);
                ui.checkbox(&mut q.for_all, RichText::new("Do the same for the rest").size(12.5).color(theme.text));
            }
        });
    let r = inner.response.rect;
    ui.painter().rect_filled(
        egui::Rect::from_min_max(r.left_top() + vec2(1.0, 1.0), egui::pos2(r.left() + 4.0, r.bottom() - 1.0)),
        Rounding { nw: 5.0, sw: 5.0, ne: 0.0, se: 0.0 },
        edge,
    );
    ui.ctx().accesskit_node_builder(Id::new("xcmd-delete-question").with(q.q), |b| {
        b.set_role(egui::accesskit::Role::Status);
        b.set_live(egui::accesskit::Live::Assertive);
        b.set_name(q.message.clone());
    });
}
