//! A small dialog that asks for one line of text, e.g. the name of a new
//! folder (F7). The app shows it in a window of its own (see `app.rs`);
//! this module draws what goes inside:
//!
//! * what the dialog acts on, in full (e.g. the folder a new folder goes in),
//! * the text field,
//! * one line for a problem with the text, or a preview of what will happen,
//! * Cancel and the action button, in a footer.
//!
//! The text is checked as the user types (with a check the caller
//! supplies, usually the plugin's naming rules). While the request runs the
//! dialog stays open, so an error from the plugin can be fixed in place.
//!
//! Keyboard: the field has the focus when the dialog opens; Tab and
//! Shift+Tab move between the field and the buttons; Enter in the field runs
//! the action, Enter or Space on a button presses it; Escape cancels. For
//! names of existing items (Rename), F2 or Shift+F6 in the field changes
//! what is selected: the name without the extension, all, the extension.

use eframe::egui::{
    self, pos2, text::CCursor, text::CCursorRange, vec2, Align, Align2, Color32, FontId, Id, Key, Layout, Margin,
    Modifiers, Response, RichText, Rounding, Sense, Stroke, Ui,
};

use xcmd_core::listing::split_ext;

use crate::panel::{file_icon, folder_icon};
use crate::theme::Theme;

pub enum PromptOutcome {
    /// Enter or the action button, with the text (which passed the check).
    Submit(String),
    /// Escape or Cancel.
    Cancel,
}

pub struct Prompt {
    /// Window title, e.g. "New folder in Projects".
    pub title: String,
    /// What the dialog acts on, shown in full: e.g. "Create in" and the
    /// folder's full path.
    context_label: String,
    context: String,
    /// The context is a folder (icon).
    context_is_dir: bool,
    /// The text is the name of an item (`Some(is_dir)`): F2 / Shift+F6
    /// cycle the selection through name, all, extension.
    name_of: Option<bool>,
    /// Position in that cycle.
    cycle: u8,
    /// Label of the text field, e.g. "Folder name".
    label: String,
    /// Action button, e.g. "Create", and its label while busy, "Creating…".
    action: String,
    busy_action: String,
    pub text: String,
    /// Character range to select once the field exists (on open).
    select: Option<(usize, usize)>,
    /// The plugin's answer to the last attempt; cleared when the text changes.
    pub error: Option<String>,
    /// A request is running: the field is read-only, Enter does nothing.
    pub busy: bool,
    /// The text field had the keyboard focus at the end of the last frame.
    pub has_focus: bool,
    /// One of the buttons had it.
    button_focus: bool,
    /// Give the field the focus next frame (on open, and after a refused attempt).
    focus: bool,
}

pub struct PromptText<'a> {
    pub title: String,
    pub context_label: &'a str,
    pub context: String,
    /// The context is a folder (else a file): which icon it gets.
    pub context_is_dir: bool,
    pub label: &'a str,
    pub action: &'a str,
    pub busy_action: &'a str,
}

/// The caller's verdict on the text: `Ok` with an optional preview of what
/// it will do (shown under the field, e.g. "Creates “a”, with “b” inside
/// it"), or `Err` with what's wrong.
pub type Check = Result<Option<String>, String>;

/// Inner margins of a dialog window (the footer reaches the edges).
const PAD: f32 = 18.0;
const BUTTON: egui::Vec2 = egui::Vec2::new(96.0, 30.0);

impl Prompt {
    /// The initial `text` is all selected, so typing replaces it.
    pub fn new(t: PromptText<'_>, text: String) -> Self {
        Prompt {
            title: t.title,
            context_label: t.context_label.into(),
            context: t.context,
            context_is_dir: t.context_is_dir,
            name_of: None,
            cycle: 0,
            label: t.label.into(),
            action: t.action.into(),
            busy_action: t.busy_action.into(),
            select: Some((0, text.chars().count())),
            text,
            error: None,
            busy: false,
            has_focus: false,
            button_focus: false,
            focus: true,
        }
    }

    /// The text is the name of an existing item (a folder if `is_dir`):
    /// only the part before the extension is selected at first, and F2 /
    /// Shift+F6 change the selection.
    pub fn for_item_name(mut self, is_dir: bool) -> Self {
        self.name_of = Some(is_dir);
        self.select = Some(self.selection(0));
        self
    }

    /// Selection number `n` of the cycle (name, all, extension), in characters.
    fn selection(&self, n: u8) -> (usize, usize) {
        let all = self.text.chars().count();
        let (stem, ext) = split_ext(&self.text, self.name_of.unwrap_or(true));
        if ext.is_empty() {
            return (0, all); // nothing to cycle through
        }
        let stem = stem.chars().count();
        match n % 3 {
            0 => (0, stem),
            1 => (0, all),
            _ => (stem + 1, all),
        }
    }

    /// Gives the text field the keyboard focus (e.g. F7 again on a folder
    /// whose dialog is already open).
    pub fn focus_field(&mut self) {
        self.focus = true;
    }

    /// The plugin refused the text: show why and let the user fix it.
    pub fn refused(&mut self, message: String) {
        self.busy = false;
        self.error = Some(message);
        self.focus = true;
    }

    /// Fills a window of its own with the dialog. Returns what the user did
    /// and the height the contents need, in points.
    pub fn window(
        &mut self,
        ctx: &egui::Context,
        theme: &Theme,
        check: impl Fn(&str) -> Check,
    ) -> (Option<PromptOutcome>, f32) {
        let frame = egui::Frame::none().fill(theme.raised).inner_margin(Margin {
            left: PAD,
            right: PAD,
            top: PAD - 2.0,
            bottom: 0.0, // the footer has its own
        });
        let shown = egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            let out = self.ui(ui, theme, true, check);
            (out, ui.min_rect().height() + PAD - 2.0)
        });
        shown.inner
    }

    /// Draws the dialog's contents. `check` validates the text (the problem
    /// is shown under the field, and Enter is ignored while there is one).
    ///
    /// `own_window`: the dialog is a window of its own, so its keys are its
    /// own. Otherwise (drawn inside the main window) Enter and Escape are
    /// taken only while the dialog has the focus, so the panels keep working
    /// while it is open.
    pub fn ui(
        &mut self,
        ui: &mut Ui,
        theme: &Theme,
        own_window: bool,
        check: impl Fn(&str) -> Check,
    ) -> Option<PromptOutcome> {
        let ctx = ui.ctx().clone();
        // Enter in the field (or with nothing focused, in a window of its
        // own) runs the action; on a button, the button handles it. Taken
        // before the field sees it, which would otherwise lose the focus.
        let ours = self.has_focus || self.button_focus;
        let esc = (own_window || ours) && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        if esc {
            return Some(PromptOutcome::Cancel);
        }
        let enter_is_ours = self.has_focus || (own_window && !self.button_focus);
        let enter = enter_is_ours && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
        if enter && !self.busy && check(&self.text).is_ok() {
            return Some(PromptOutcome::Submit(self.text.clone()));
        }
        if self.name_of.is_some() && self.has_focus && !self.busy {
            let next = ctx.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::F2) || i.consume_key(Modifiers::SHIFT, Key::F6)
            });
            if next {
                self.cycle = (self.cycle + 1) % 3;
                self.select = Some(self.selection(self.cycle));
            }
        }
        let valid = check(&self.text);
        let can_submit = valid.is_ok() && !self.busy;
        ui.spacing_mut().item_spacing = vec2(8.0, 0.0);

        // What it acts on, in full: wrapped, selectable so it can be copied.
        caption(ui, theme, &self.context_label);
        egui::Frame::none()
            .fill(theme.panel)
            .stroke(Stroke::new(1.0_f32, theme.border))
            .rounding(6.0)
            .inner_margin(Margin::symmetric(10.0, 8.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_top(|ui| {
                    let (icon, _) = ui.allocate_exact_size(vec2(16.0, 18.0), Sense::hover());
                    if self.context_is_dir {
                        folder_icon(ui.painter(), icon.center(), theme.folder, theme.folder_edge);
                    } else {
                        file_icon(ui.painter(), icon.center(), theme.file_icon);
                    }
                    ui.vertical(|ui| {
                        let path = RichText::new(&self.context).size(13.5).color(theme.text);
                        ui.add(egui::Label::new(path).wrap().selectable(true));
                    });
                });
            });
        ui.add_space(14.0);

        // The field, in a frame of our own: the accent border shows the focus.
        caption(ui, theme, &self.label);
        let (border, width) = if self.has_focus { (theme.accent, 1.5_f32) } else { (theme.border, 1.0_f32) };
        let mut field = None;
        egui::Frame::none()
            .fill(theme.panel)
            .stroke(Stroke::new(width, border))
            .rounding(6.0)
            .inner_margin(Margin::symmetric(9.0, 7.0))
            .show(ui, |ui| {
                let out = egui::TextEdit::singleline(&mut self.text)
                    .id(Id::new("xcmd-prompt-field").with(&self.title))
                    .font(FontId::proportional(15.0))
                    .text_color(theme.text)
                    .frame(false)
                    .desired_width(f32::INFINITY)
                    .interactive(!self.busy)
                    .show(ui);
                if let Some((a, b)) = self.select.take() {
                    let mut state = out.state;
                    state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(a), CCursor::new(b))));
                    state.store(&ctx, out.response.id);
                    ctx.request_repaint();
                }
                field = Some(out.response);
            });
        let field = field.expect("frame contents always run");
        if self.focus && !self.busy {
            field.request_focus();
            self.focus = false;
        }
        if field.changed() {
            self.error = None;
        }
        let name = format!("{}, in {}", self.label, self.context);
        ctx.accesskit_node_builder(field.id, |b| b.set_name(name));

        // One line under the field (always reserved, so nothing jumps):
        // what's wrong, or what will happen.
        ui.add_space(8.0);
        let problem = match (&self.error, &valid) {
            (Some(e), _) => Some(e.clone()),
            (None, Err(e)) if !self.text.is_empty() => Some(e.clone()),
            _ => None,
        };
        let (line, _) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
        let painter = ui.painter();
        match &problem {
            Some(msg) => {
                let c = pos2(line.left() + 7.0, line.center().y);
                painter.circle_filled(c, 7.0, theme.error);
                painter.text(c, Align2::CENTER_CENTER, "!", FontId::proportional(11.0), theme.raised);
                let galley = ui.fonts(|f| {
                    f.layout(msg.clone(), FontId::proportional(12.5), theme.error, line.width() - 20.0)
                });
                painter.galley(pos2(line.left() + 20.0, line.center().y - 8.0), galley, theme.error);
                ctx.accesskit_node_builder(Id::new("xcmd-prompt-status").with(&self.title), |b| {
                    b.set_role(egui::accesskit::Role::Status);
                    b.set_live(egui::accesskit::Live::Polite);
                    b.set_name(msg.clone());
                });
            }
            None => {
                if let Ok(Some(p)) = &valid {
                    painter.text(
                        pos2(line.left(), line.center().y),
                        Align2::LEFT_CENTER,
                        p,
                        FontId::proportional(12.5),
                        theme.muted,
                    );
                }
            }
        }
        ui.add_space(14.0);

        // Footer: a band across the whole window (own window), with the
        // buttons on the right, in Tab order: Cancel, then the action.
        let top = ui.cursor().top();
        let band_h = BUTTON.y + 24.0;
        if own_window {
            let screen = ctx.screen_rect();
            let band = egui::Rect::from_min_max(pos2(screen.left(), top), pos2(screen.right(), top + band_h));
            let footer = if theme.dark { theme.panel } else { Color32::from_rgb(0xf4, 0xf6, 0xf9) };
            ui.painter().rect_filled(band, Rounding::ZERO, footer);
            ui.painter().hline(band.x_range(), top, Stroke::new(1.0_f32, theme.border));
        } else {
            ui.painter().hline(ui.max_rect().x_range(), top, Stroke::new(1.0_f32, theme.border));
        }
        let mut outcome = None;
        ui.add_space(12.0);
        let row = vec2(ui.available_width(), BUTTON.y);
        ui.allocate_ui_with_layout(row, Layout::left_to_right(Align::Center), |ui| {
            ui.add_space((ui.available_width() - 2.0 * BUTTON.x - 8.0).max(0.0));
            let cancel = egui::Button::new(RichText::new("Cancel").color(theme.text))
                .fill(Color32::TRANSPARENT)
                .stroke(Stroke::new(1.0_f32, theme.border))
                .rounding(6.0)
                .min_size(BUTTON);
            let cancel = ui.add(cancel);
            focus_ring(ui, &cancel, theme);
            // Dark text on the light dark-theme accent, white on the light
            // theme's deep blue: both well above 4.5:1.
            let on_accent = if theme.dark { Color32::from_rgb(0x0b, 0x12, 0x20) } else { Color32::WHITE };
            let label = if self.busy { &self.busy_action } else { &self.action };
            let action = egui::Button::new(RichText::new(label).color(on_accent).strong())
                .fill(theme.accent)
                .stroke(Stroke::NONE)
                .rounding(6.0)
                .min_size(BUTTON);
            let action = ui.add_enabled(can_submit, action);
            focus_ring(ui, &action, theme);
            self.button_focus = cancel.has_focus() || action.has_focus();
            if cancel.clicked() {
                outcome = Some(PromptOutcome::Cancel);
            }
            if action.clicked() {
                outcome = Some(PromptOutcome::Submit(self.text.clone()));
            }
        });
        ui.add_space(12.0);
        self.has_focus = field.has_focus();
        outcome
    }
}

/// The small label above a part of the dialog.
fn caption(ui: &mut Ui, theme: &Theme, text: &str) {
    ui.label(RichText::new(text).size(12.0).color(theme.muted));
    ui.add_space(5.0);
}

/// A keyboard focus indicator around a button (3:1 against the background).
fn focus_ring(ui: &Ui, r: &Response, theme: &Theme) {
    if r.has_focus() {
        ui.painter().rect_stroke(r.rect.expand(2.5), 8.0, Stroke::new(2.0_f32, theme.accent));
    }
}

/// Preview for a new folder's name, split into levels: nested folders are
/// spelled out.
pub fn folder_preview(parts: &[&str]) -> Option<String> {
    match parts.len() {
        0 | 1 => None,
        2 => Some(format!("Creates “{}”, with “{}” inside it", parts[0], parts[1])),
        n => Some(format!("Creates {n} folders, one inside the other: {}", parts.join(" › "))),
    }
}
