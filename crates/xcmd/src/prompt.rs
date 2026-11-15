//! A small modal dialog that asks for one line of text, e.g. the name of a
//! new folder (F7). It checks the text as the user types (with a check the
//! caller supplies, usually the plugin's naming rules) and stays open while
//! the request runs, so an error from the plugin can be fixed in place.

use eframe::egui::{
    self, pos2, text::CCursor, text::CCursorRange, vec2, Align, Color32, FontId, Id, Key, Layout, Margin, Modifiers,
    Order, RichText, Sense,
};

use crate::theme::Theme;

pub enum PromptOutcome {
    /// Enter or the action button, with the text (which passed the check).
    Submit(String),
    /// Escape or Cancel.
    Cancel,
}

pub struct Prompt {
    /// Dialog title, e.g. "New folder".
    title: String,
    /// Name of the text field for screen readers, e.g. "Folder name".
    label: String,
    /// Action button, e.g. "Create", and its label while busy, "Creating…".
    action: String,
    busy_action: String,
    /// Shown under the field while there is nothing wrong.
    hint: String,
    pub text: String,
    /// Character range to select once the field exists (on open).
    select: Option<(usize, usize)>,
    /// The plugin's answer to the last attempt; cleared when the text changes.
    pub error: Option<String>,
    /// A request is running: the field is read-only, Enter does nothing.
    pub busy: bool,
}

impl Prompt {
    pub fn new(title: &str, label: &str, action: &str, busy_action: &str, hint: String, text: String) -> Self {
        Prompt {
            title: title.into(),
            label: label.into(),
            action: action.into(),
            busy_action: busy_action.into(),
            hint,
            select: Some((0, text.chars().count())),
            text,
            error: None,
            busy: false,
        }
    }

    /// Draws the dialog. `check` validates the text (the error is shown
    /// under the field, and Enter is ignored while there is one).
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        theme: &Theme,
        check: impl Fn(&str) -> Result<(), String>,
    ) -> Option<PromptOutcome> {
        // Taken before the text field sees them: Enter would otherwise make
        // it lose focus, Escape is ours.
        let (enter, esc) = ctx.input_mut(|i| {
            (i.consume_key(Modifiers::NONE, Key::Enter), i.consume_key(Modifiers::NONE, Key::Escape))
        });
        if esc {
            return Some(PromptOutcome::Cancel);
        }
        let valid = check(&self.text);
        let can_submit = valid.is_ok() && !self.busy;
        if enter && can_submit {
            return Some(PromptOutcome::Submit(self.text.clone()));
        }

        // Dim the window and swallow clicks: the dialog is modal.
        let screen = ctx.screen_rect();
        egui::Area::new(Id::new("xcmd-prompt-backdrop")).order(Order::Middle).fixed_pos(screen.min).show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter().rect_filled(rect, 0.0, Color32::from_black_alpha(if theme.dark { 110 } else { 60 }));
        });

        let width = (screen.width() * 0.4).clamp(340.0, 520.0);
        let mut outcome = None;
        egui::Area::new(Id::new("xcmd-prompt"))
            .order(Order::Foreground)
            .fixed_pos(pos2(screen.center().x - width / 2.0, screen.top() + screen.height().min(900.0) * 0.18))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .fill(theme.raised)
                    .rounding(10.0)
                    .inner_margin(Margin::same(14.0))
                    .show(ui, |ui| {
                        ui.set_width(width - 28.0);
                        ui.label(RichText::new(&self.title).size(16.0).strong().color(theme.text));
                        ui.add_space(8.0);

                        let out = egui::TextEdit::singleline(&mut self.text)
                            .id(Id::new("xcmd-prompt-field"))
                            .font(FontId::proportional(15.0))
                            .desired_width(f32::INFINITY)
                            .interactive(!self.busy)
                            .show(ui);
                        let field = out.response;
                        if !self.busy {
                            field.request_focus();
                        }
                        if field.changed() {
                            self.error = None;
                        }
                        if let Some((a, b)) = self.select.take() {
                            let mut state = out.state;
                            state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(a), CCursor::new(b))));
                            state.store(ctx, field.id);
                            ctx.request_repaint();
                        }
                        let label = self.label.clone();
                        ctx.accesskit_node_builder(field.id, |b| b.set_name(label));

                        // One line under the field: what's wrong, or a hint.
                        ui.add_space(6.0);
                        let (message, color, is_error) = match (&self.error, &valid) {
                            (Some(e), _) => (e.clone(), theme.error, true),
                            (None, Err(e)) if !self.text.is_empty() => (e.clone(), theme.error, true),
                            _ => (self.hint.clone(), theme.muted, false),
                        };
                        ui.label(RichText::new(&message).size(12.5).color(color));
                        if is_error {
                            ctx.accesskit_node_builder(Id::new("xcmd-prompt-status"), |b| {
                                b.set_role(egui::accesskit::Role::Status);
                                b.set_live(egui::accesskit::Live::Polite);
                                b.set_name(message.clone());
                            });
                        }

                        ui.add_space(10.0);
                        let row = vec2(ui.available_width(), 28.0);
                        ui.allocate_ui_with_layout(row, Layout::right_to_left(Align::Center), |ui| {
                            let action = if self.busy { self.busy_action.as_str() } else { self.action.as_str() };
                            if ui.add_enabled(can_submit, egui::Button::new(action)).clicked() {
                                outcome = Some(PromptOutcome::Submit(self.text.clone()));
                            }
                            if ui.button("Cancel").clicked() {
                                outcome = Some(PromptOutcome::Cancel);
                            }
                        });
                    });
            });
        outcome
    }
}
