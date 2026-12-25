//! The form of one of the user's own commands (New command…, or a command
//! chosen in Settings → Commands), with what it would run now.

use eframe::egui::{self, vec2, FontId, Id, Key, Modifiers, RichText, Ui};

use crate::dialog::{alt_key, caption, footer, keyed_caption, pick_keys, plain_button, text_field, Button};
use crate::keymap::{Chord, Keymap};
use crate::own_commands::{Kinds, OwnCommand, Place, PLACEHOLDERS};
use crate::palette::CommandId;
use crate::settings_dlg::{command_title, key_chip, link_button, new_key_button, recording_chip, take_key};
use crate::theme::Theme;

pub const WIDTH: f32 = 560.0;

pub enum FormOutcome {
    Submit(OwnCommand),
    Cancel,
}

/// What the form needs from the app.
pub struct FormView<'a> {
    pub keymap: &'a Keymap,
    /// The command edited, as the keymap knows it now.
    pub own_id: Option<CommandId>,
    /// The active panel, and the other one.
    pub here: &'a Place,
    pub other: &'a Place,
}

pub struct OwnCommandForm {
    /// The command as it was, and its number; None: a new one.
    pub editing: Option<(usize, OwnCommand)>,
    /// As filled in, except its extensions and keys.
    pub command: OwnCommand,
    extensions: String,
    pub keys: Vec<Chord>,
    recording: bool,
    /// A key another command has: asks before taking it.
    conflict: Option<(Chord, CommandId)>,
    /// Why the key pressed can't be used.
    key_message: Option<String>,
    /// The field to give the keyboard next frame, with the text to select.
    focus: Option<(usize, Option<(usize, usize)>)>,
    /// A field had the keyboard last frame.
    fields_focus: bool,
    /// Something of the form had it.
    pub has_focus: bool,
    id: Id,
}

/// The height of [`text_field`].
const FIELD_H: f32 = 36.0;

const NAME: usize = 0;
const RUN: usize = 1;
const FOLDER: usize = 2;
const EXTENSIONS: usize = 3;

impl OwnCommandForm {
    /// A new command, starting from `command` (empty, an example or a copy).
    pub fn add(command: OwnCommand) -> Self {
        Self::new(None, command)
    }

    /// Command number `i` as it is.
    pub fn edit(i: usize, command: OwnCommand) -> Self {
        Self::new(Some((i, command.clone())), command)
    }

    fn new(editing: Option<(usize, OwnCommand)>, command: OwnCommand) -> Self {
        let name = command.name.chars().count();
        OwnCommandForm {
            id: Id::unique("xcmd-own-command").with(editing.as_ref().map(|(i, _)| *i)),
            editing,
            extensions: command.extensions.join(" "),
            keys: command.keys.iter().filter_map(|k| Chord::parse(k)).collect(),
            command,
            recording: false,
            conflict: None,
            key_message: None,
            focus: Some((NAME, Some((0, name)))),
            fields_focus: false,
            has_focus: false,
        }
    }

    pub fn title(&self) -> &'static str {
        if self.editing.is_some() { "Edit command" } else { "New command" }
    }

    pub fn focus_field(&mut self) {
        self.focus = Some((NAME, None));
    }

    /// The command as filled in.
    pub fn filled(&self) -> OwnCommand {
        let c = &self.command;
        OwnCommand {
            name: c.name.trim().to_owned(),
            run: c.run.trim().to_owned(),
            folder: c.folder.trim().to_owned(),
            extensions: crate::own_commands::extensions(self.extensions.split([' ', ',', ';'])),
            keys: self.keys.iter().map(|k| k.to_setting()).collect(),
            ..c.clone()
        }
    }

    /// A key was pressed while recording.
    fn record(&mut self, v: &FormView<'_>, chord: Chord) {
        if let Some(why) = crate::keymap::why_not(chord) {
            self.key_message = Some(format!("{} {why}.", chord.label()));
            return;
        }
        self.recording = false;
        self.key_message = None;
        if self.keys.contains(&chord) {
            return;
        }
        match v.keymap.command_of(chord) {
            Some(other) if Some(other) != v.own_id => self.conflict = Some((chord, other)),
            _ => self.keys.push(chord),
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, theme: &Theme, own_window: bool, v: &FormView<'_>) -> Option<FormOutcome> {
        let ctx = ui.ctx().clone();
        let ours = own_window || self.has_focus;
        // The next key is the one recorded (Esc stops), before anything here
        // takes keys.
        if self.recording {
            match take_key(ui) {
                Some(c) if c.key == Key::Escape => {
                    self.recording = false;
                    self.key_message = None;
                }
                Some(c) => self.record(v, c),
                None => {}
            }
        }
        let popup = egui::Popup::is_any_open(&ctx);
        if ours && !popup && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            return Some(FormOutcome::Cancel);
        }
        let filled = self.filled();
        let mistake = filled.mistake();
        // Enter in a field is the action; the buttons keep it.
        if self.fields_focus && !popup && mistake.is_none() && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
            return Some(FormOutcome::Submit(filled));
        }
        ui.spacing_mut().item_spacing = vec2(8.0, 0.0);
        const LABELS: [&str; 7] =
            ["Name", "Command line", "Start in", "For", "Extensions", "Show in the context menu", "Say when it fails"];
        let keys = pick_keys(&LABELS, &[]);
        let take = |ui: &Ui, n: usize| keys[n].is_some_and(|k| alt_key(ui, k, ours));
        for (n, field) in [(0, NAME), (1, RUN), (2, FOLDER), (4, EXTENSIONS)] {
            if take(ui, n) {
                self.focus = Some((field, None));
            }
        }
        let mut fields = false;

        labeled(ui, theme, LABELS[0], keys[0]);
        fields |= self.field(ui, theme, NAME, LABELS[0]);
        ui.add_space(12.0);

        labeled(ui, theme, LABELS[1], keys[1]);
        const INSERT_W: f32 = 36.0;
        ui.horizontal(|ui| {
            let w = ui.available_width() - INSERT_W - 8.0;
            ui.vertical(|ui| {
                ui.set_width(w);
                fields |= self.field(ui, theme, RUN, LABELS[1]);
            });
            let button = plain_button(ui, theme, "%", true, FIELD_H).on_hover_text("Insert a placeholder");
            ctx.accesskit_node_builder(button.id, |b| b.set_label("Insert a placeholder"));
            egui::Popup::menu(&button).align(egui::RectAlign::BOTTOM_END).show(|ui| crate::menu_keys::keyboard(ui, |ui| {
                ui.set_min_width(300.0);
                for (mark, what) in PLACEHOLDERS {
                    if ui.button(format!("{mark}   {what}")).clicked() {
                        self.insert(&ctx, mark);
                        ui.close();
                    }
                }
                ui.separator();
                ui.label(RichText::new("A capital letter: the same of the other panel (%F, %D…)").size(12.0).color(theme.muted));
            }));
        });
        ui.add_space(12.0);

        labeled(ui, theme, LABELS[2], keys[2]);
        fields |= self.field(ui, theme, FOLDER, LABELS[2]);
        ui.add_space(12.0);

        let half = (ui.available_width() - 12.0) / 2.0;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            ui.vertical(|ui| {
                ui.set_width(half);
                labeled(ui, theme, LABELS[3], keys[3]);
                let options = [(Kinds::Any, "Files and folders"), (Kinds::Files, "Files"), (Kinds::Folders, "Folders")];
                let r = crate::find_dlg::dropdown_tall(ui, theme, self.id.with("kinds"), &mut self.command.kinds, &options, (half, FIELD_H));
                if take(ui, 3) {
                    r.request_focus();
                }
            });
            ui.vertical(|ui| {
                ui.set_width(half);
                labeled(ui, theme, LABELS[4], keys[4]);
                fields |= self.field(ui, theme, EXTENSIONS, LABELS[4]);
            });
        });
        ui.add_space(12.0);

        caption(ui, theme, "Keys");
        self.keys_row(ui, theme, v);
        ui.add_space(8.0);
        for (n, value) in [(5, &mut self.command.menu), (6, &mut self.command.report)] {
            if take(ui, n) {
                *value = !*value;
            }
            crate::find_dlg::checkbox(ui, theme, self.id.with(n), value, LABELS[n], keys[n], true, None);
        }
        ui.add_space(10.0);
        preview(ui, theme, self.id, &filled, mistake.as_deref(), v);
        ui.add_space(14.0);

        let action = if self.editing.is_some() { "Save" } else { "Add" };
        let buttons = footer(ui, theme, own_window, &[Button::plain("Cancel"), Button::primary(action).enabled(mistake.is_none())]);
        self.fields_focus = fields;
        // (Drawn inside the main window: whatever has the keyboard there and
        // isn't a panel's.)
        let area = ui.min_rect();
        self.has_focus = fields
            || self.recording
            || ctx.memory(|m| m.focused()).and_then(|id| ctx.read_response(id)).is_some_and(|r| area.contains(r.rect.center()));
        if buttons[0].clicked() {
            Some(FormOutcome::Cancel)
        } else if buttons[1].clicked() {
            Some(FormOutcome::Submit(filled))
        } else {
            None
        }
    }

    /// Field `n`. Whether it has the keyboard.
    fn field(&mut self, ui: &mut Ui, theme: &Theme, n: usize, label: &str) -> bool {
        let mut select = None;
        let mut focus = false;
        if self.focus.as_ref().is_some_and(|(want, _)| *want == n) {
            select = self.focus.take().and_then(|(_, select)| select);
            focus = true;
        }
        let id = self.field_id(n);
        let text = match n {
            NAME => &mut self.command.name,
            RUN => &mut self.command.run,
            FOLDER => &mut self.command.folder,
            _ => &mut self.extensions,
        };
        let empty = text.is_empty();
        let r = text_field(ui, theme, id, text, &mut select, false);
        if focus {
            r.request_focus();
        }
        let hint = match n {
            RUN => "program %f",
            FOLDER => "The panel's folder",
            EXTENSIONS => "Any, or such as: jpg png",
            _ => "",
        };
        if empty && !hint.is_empty() {
            let at = egui::pos2(r.rect.left(), r.rect.center().y);
            ui.painter().text(at, egui::Align2::LEFT_CENTER, hint, FontId::proportional(14.0), theme.disabled);
        }
        ui.ctx().accesskit_node_builder(r.id, |b| b.set_label(label));
        r.has_focus()
    }

    fn field_id(&self, n: usize) -> Id {
        self.id.with(("field", n))
    }

    /// Puts `mark` into the command line where its cursor is (over what is
    /// selected), or at its end.
    fn insert(&mut self, ctx: &egui::Context, mark: &str) {
        let id = self.field_id(RUN);
        let end = self.command.run.chars().count();
        let state = egui::text_edit::TextEditState::load(ctx, id);
        let (a, b) = state.and_then(|s| s.cursor.char_range()).map_or((end, end), |r| {
            let (a, b) = (r.primary.index.min(r.secondary.index), r.primary.index.max(r.secondary.index));
            (usize::from(a).min(end), usize::from(b).min(end))
        });
        let run = &self.command.run;
        let after = a + mark.chars().count();
        self.command.run = run.chars().take(a).chain(mark.chars()).chain(run.chars().skip(b)).collect();
        self.focus = Some((RUN, Some((after, after))));
    }

    /// Its keys, New key, and under them what has to be said about one.
    fn keys_row(&mut self, ui: &mut Ui, theme: &Theme, v: &FormView<'_>) {
        ui.horizontal(|ui| {
            ui.set_min_height(24.0);
            ui.spacing_mut().item_spacing.x = 6.0;
            let mut removed = None;
            for &k in &self.keys {
                if key_chip(ui, theme, &k.label()).clicked() {
                    removed = Some(k);
                }
            }
            self.keys.retain(|k| Some(*k) != removed);
            if self.recording {
                recording_chip(ui, theme);
            } else if new_key_button(ui, theme).clicked() {
                (self.recording, self.conflict, self.key_message) = (true, None, None);
            }
            if let Some((chord, other)) = self.conflict {
                let mut other = command_title(v.keymap, other);
                if other.chars().count() > 40 {
                    other = other.chars().take(40).chain(['…']).collect();
                }
                ui.add_space(6.0);
                ui.label(RichText::new(format!("{} is used by {other}.", chord.label())).size(12.5).color(theme.text));
                if link_button(ui, theme, "Replace", &format!("Take {} from {other}", chord.label())).clicked() {
                    self.keys.push(chord);
                    self.conflict = None;
                }
                if link_button(ui, theme, "Cancel", "Leave the key as it is").clicked() {
                    self.conflict = None;
                }
            } else if let Some(message) = &self.key_message {
                ui.add(egui::Label::new(RichText::new(message).size(12.5).color(theme.error)).truncate());
            }
        });
    }
}

/// What would run now, one argument a line; or why nothing would.
fn preview(ui: &mut Ui, theme: &Theme, id: Id, command: &OwnCommand, mistake: Option<&str>, v: &FormView<'_>) {
    caption(ui, theme, "What it would run now, one argument a line");
    let warning = command.warning();
    let (text, color, mono) = match mistake {
        // (Nothing is wrong yet with an empty form.)
        Some(_) if command.run.is_empty() => (String::new(), theme.muted, false),
        Some(why) => (why.to_owned(), theme.error, false),
        None => match command.arguments(v.here, v.other) {
            Ok(words) => (words.join("\n"), theme.text, true),
            Err(why) => (format!("Not now: {why}"), theme.muted, false),
        },
    };
    crate::dialog::field_box(ui, theme, false, |ui| {
        ui.set_width(ui.available_width());
        // Always as high, so nothing jumps.
        egui::ScrollArea::both().id_salt(id.with("preview")).auto_shrink([false, false]).max_height(84.0).min_scrolled_height(84.0).show(ui, |ui| {
            let font = if mono { FontId::monospace(12.0) } else { FontId::proportional(12.5) };
            let r = if mono {
                ui.add(egui::Label::new(RichText::new(&text).font(font).color(color)).extend())
            } else {
                ui.add(egui::Label::new(RichText::new(&text).font(font).color(color)).wrap())
            };
            ui.ctx().accesskit_node_builder(r.id, |b| b.set_live(egui::accesskit::Live::Polite));
            if let Some(warning) = warning.filter(|_| mistake.is_none()) {
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new(format!("Careful: {warning}")).size(12.5).color(theme.text)).wrap());
            }
        });
    });
}

fn labeled(ui: &mut Ui, theme: &Theme, text: &str, key: Option<char>) {
    match key {
        Some(k) => keyed_caption(ui, theme, text, k),
        None => caption(ui, theme, text),
    }
}

#[cfg(test)]
mod tests {
    use eframe::egui::text::{CCursor, CCursorRange};

    use super::*;

    fn chord(s: &str) -> Chord {
        Chord::parse(s).unwrap()
    }

    #[test]
    fn the_form_gives_the_command_filled_in() {
        let was = OwnCommand { terminal: true, keys: vec!["Shift+F11".into()], ..OwnCommand::new("A", "a %f") };
        let mut form = OwnCommandForm::edit(2, was.clone());
        assert_eq!(form.filled(), was, "nothing changed, also what the form doesn't show");
        form.command.name = " B ".into();
        form.extensions = ".JPG, png;gif ".into();
        let filled = form.filled();
        assert_eq!((filled.name.as_str(), filled.extensions), ("B", vec!["jpg".to_owned(), "png".into(), "gif".into()]));
    }

    #[test]
    fn a_key_of_another_command_is_asked_about() {
        let keymap = Keymap::default();
        let place = Place::default();
        let v = FormView { keymap: &keymap, own_id: None, here: &place, other: &place };
        let mut form = OwnCommandForm::add(OwnCommand::new("", ""));
        form.recording = true;
        form.record(&v, chord("Space"));
        assert!(form.recording && form.key_message.is_some(), "it can't be used: recording goes on");
        form.record(&v, chord("F4"));
        assert_eq!(form.conflict, Some((chord("F4"), CommandId::Edit)));
        assert!(!form.recording && form.keys.is_empty());
        form.record(&v, chord("Shift+F11"));
        assert_eq!(form.keys, [chord("Shift+F11")]);
    }

    #[test]
    fn placeholders_go_where_the_cursor_is() {
        let ctx = egui::Context::default();
        let mut form = OwnCommandForm::add(OwnCommand::new("x", "ž "));
        form.insert(&ctx, "%f");
        assert_eq!(form.command.run, "ž %f", "no cursor yet: at the end");
        let mut state = egui::text_edit::TextEditState::default();
        state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(0), CCursor::new(1))));
        state.store(&ctx, form.field_id(RUN));
        form.insert(&ctx, "%d");
        assert_eq!(form.command.run, "%d %f");
    }
}
