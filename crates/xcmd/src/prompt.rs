//! A small dialog that asks for one line of text, e.g. the name of a new
//! folder (F7). The app shows it in a window of its own (see `dialog.rs`);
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
//! names of existing items (Rename), F2 in the field changes
//! what is selected: the name without the extension, all, the extension.

use eframe::egui::{
    self, pos2, text::CCursor, text::CCursorRange, vec2, Align2, FontId, Id, Key, Modifiers, Sense, Ui,
};
use xcmd_core::listing::split_ext;

use crate::dialog::{alt_key, caption, context_box, context_text_box, field_box, footer, heading, keyed_caption, pick_keys, Button};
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
    /// The context's icon: of a folder (`Some(true)`), of a file, or none
    /// when the context is no file or folder.
    context_icon: Option<bool>,
    /// The context is a plugin: its icon (instead of `context_icon`).
    context_plugin: Option<crate::tabs::RootIcon>,
    /// The text is the name of an item (`Some(is_dir)`): F2
    /// cycles the selection through name, all, extension.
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
    /// No text field: it only asks to confirm (see `confirm`).
    confirm: Option<Confirm>,
}

/// What a confirmation shows, as the Delete dialog does: the question, what
/// it acts on (the context, and for several items their names under it),
/// a note, and the action as a red button.
struct Confirm {
    question: String,
    names: Option<String>,
    note: String,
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
/// Selection number `n` of an item name's cycle (the part before the
/// extension, all, the extension), in characters. F2 moves through it.
pub fn name_selection(text: &str, is_dir: bool, n: u8) -> (usize, usize) {
    let all = text.chars().count();
    let (stem, ext) = split_ext(text, is_dir);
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

pub type Check = Result<Option<String>, String>;

impl Prompt {
    /// The initial `text` is all selected, so typing replaces it.
    pub fn new(t: PromptText<'_>, text: String) -> Self {
        Prompt {
            title: t.title,
            context_label: t.context_label.into(),
            context: t.context,
            context_icon: Some(t.context_is_dir),
            context_plugin: None,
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
            confirm: None,
        }
    }

    /// The context box, with its icon.
    fn context_box(&self, ui: &mut Ui, theme: &Theme) {
        if let Some(icon) = self.context_plugin {
            return crate::dialog::context_plugin_box(ui, theme, &self.context, icon);
        }
        match self.context_icon {
            Some(is_dir) => context_box(ui, theme, &self.context, is_dir),
            None => context_text_box(ui, theme, &self.context),
        }
    }

    /// No text field: it asks `question` about what the context shows (for
    /// several items, `names` under it), with `note` below, looking like
    /// the Delete dialog. The action button has the focus: Enter is yes,
    /// Escape or Cancel no.
    pub fn confirm(mut self, question: String, names: Option<String>, note: String) -> Self {
        self.confirm = Some(Confirm { question, names, note });
        self.select = None;
        self
    }

    /// The context is a plugin: it gets the plugin's `icon`, as the drive
    /// menu shows it.
    pub fn plugin_context(mut self, icon: crate::tabs::RootIcon) -> Self {
        self.context_plugin = Some(icon);
        self
    }

    /// The text is the name of an existing item (a folder if `is_dir`):
    /// only the part before the extension is selected at first, and F2
    /// changes the selection.
    pub fn for_item_name(mut self, is_dir: bool) -> Self {
        self.name_of = Some(is_dir);
        self.select = Some(self.selection(0));
        self
    }

    /// Selection number `n` of the cycle (name, all, extension), in characters.
    fn selection(&self, n: u8) -> (usize, usize) {
        name_selection(&self.text, self.name_of.unwrap_or(true), n)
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
        // A confirmation's Enter is its focused button's.
        let enter_is_ours = self.confirm.is_none() && (self.has_focus || (own_window && !self.button_focus));
        let enter = enter_is_ours && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
        if enter && !self.busy && check(&self.text).is_ok() {
            return Some(PromptOutcome::Submit(self.text.clone()));
        }
        if self.name_of.is_some() && self.has_focus && !self.busy {
            let next = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F2));
            if next {
                self.cycle = (self.cycle + 1) % 3;
                self.select = Some(self.selection(self.cycle));
            }
        }
        let valid = check(&self.text);
        let can_submit = valid.is_ok() && !self.busy;
        ui.spacing_mut().item_spacing = vec2(8.0, 0.0);
        if let Some(c) = &self.confirm {
            heading(ui, theme, &c.question);
            if c.names.is_some() {
                caption(ui, theme, &self.context_label);
            }
            self.context_box(ui, theme);
            if let Some(names) = &c.names {
                ui.add_space(6.0);
                ui.add(egui::Label::new(egui::RichText::new(names).size(12.5).color(theme.muted)).wrap());
            }
            ui.add_space(10.0);
            ui.label(egui::RichText::new(&c.note).size(12.5).color(theme.muted));
            ui.add_space(16.0);
            let b = footer(ui, theme, own_window, &[Button::plain("Cancel"), Button::danger(&self.action).enabled(can_submit)]);
            if self.focus {
                b[1].request_focus();
                self.focus = false;
            }
            self.button_focus = b.iter().any(|r| r.has_focus());
            self.has_focus = false;
            return if b[0].clicked() {
                Some(PromptOutcome::Cancel)
            } else if b[1].clicked() {
                Some(PromptOutcome::Submit(self.text.clone()))
            } else {
                None
            };
        }

        // What it acts on, in full: wrapped, selectable so it can be copied.
        caption(ui, theme, &self.context_label);
        self.context_box(ui, theme);
        ui.add_space(14.0);
        // The field, in a frame of our own: the accent border shows the
        // focus. Its caption's letter with Alt gives it the keyboard.
        let key = pick_keys(&[self.label.as_str()], &[])[0];
        if key.is_some_and(|k| alt_key(ui, k, own_window || ours)) {
            self.focus = true;
        }
        match key {
            Some(k) => keyed_caption(ui, theme, &self.label, k),
            None => caption(ui, theme, &self.label),
        }
        let mut field = None;
        field_box(ui, theme, self.has_focus, |ui| {
                let out = egui::TextEdit::singleline(&mut self.text)
                    .id(Id::unique("xcmd-prompt-field").with(&self.title))
                    .font(FontId::proportional(15.0))
                    .text_color(theme.text)
                    .frame(egui::Frame::NONE)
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
        let field = field.expect("box contents always run");
        if self.focus && !self.busy {
            field.request_focus();
            self.focus = false;
        }
        if field.changed() {
            self.error = None;
        }
        let name = format!("{}, in {}", self.label, self.context);
        ctx.accesskit_node_builder(field.id, |b| b.set_label(name));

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
                let galley = ui.fonts_mut(|f| {
                    f.layout(msg.clone(), FontId::proportional(12.5), theme.error, line.width() - 20.0)
                });
                painter.galley(pos2(line.left() + 20.0, line.center().y - 8.0), galley, theme.error);
                ctx.accesskit_node_builder(Id::unique("xcmd-prompt-status").with(&self.title), |b| {
                    b.set_role(egui::accesskit::Role::Status);
                    b.set_live(egui::accesskit::Live::Polite);
                    b.set_label(msg.clone());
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

        let action = if self.busy { &self.busy_action } else { &self.action };
        let buttons = footer(ui, theme, own_window, &[Button::plain("Cancel"), Button::primary(action).enabled(can_submit)]);
        self.button_focus = buttons.iter().any(|b| b.has_focus());
        let outcome = if buttons[0].clicked() {
            Some(PromptOutcome::Cancel)
        } else if buttons[1].clicked() {
            Some(PromptOutcome::Submit(self.text.clone()))
        } else {
            None
        };
        self.has_focus = field.has_focus();
        outcome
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
