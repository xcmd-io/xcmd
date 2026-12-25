use crate::autoscroll::Area as _;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::dialog::{self, Button, DialogWindow, WindowEnv};
use crate::theme::Theme;
use eframe::egui;
use xcmd_core::host::PluginHost;
use xcmd_protocol::{Choice, FormField, FormSection, Request};

pub struct PluginForm {
    pub host: Arc<PluginHost>,
    pub target: u64,
    pub q: u64,
    pub title: String,
    pub message: String,
    /// Whose `open` is as the user left it.
    pub sections: Vec<FormSection>,
    pub fields: Vec<FormField>,
    pub choices: Vec<Choice>,
    pub window: Option<DialogWindow>,
    has_focus: bool,
}

fn valid(fields: &[FormField]) -> bool {
    fields
        .iter()
        .all(|field| !field.required || !field.value.is_empty())
}

fn wipe(value: &mut String) {
    // Overwrite the allocation before releasing it; copies outside this
    // dialog (including OS text input buffers) are not under our control.
    unsafe {
        for byte in value.as_bytes_mut() {
            std::ptr::write_volatile(byte, 0);
        }
    }
    value.clear();
}

impl Drop for PluginForm {
    fn drop(&mut self) {
        for field in &mut self.fields {
            if field.secret {
                wipe(&mut field.value);
            }
        }
    }
}

impl PluginForm {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        host: Arc<PluginHost>,
        target: u64,
        q: u64,
        title: String,
        message: String,
        sections: Vec<FormSection>,
        fields: Vec<FormField>,
        choices: Vec<Choice>,
    ) -> Self {
        Self {
            host,
            target,
            q,
            title,
            message,
            sections,
            fields,
            choices,
            window: None,
            has_focus: false,
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, env: &WindowEnv<'_>) -> bool {
        if !self.host.is_form_active(self.target, self.q) {
            return false;
        }
        let mut answer = None;
        let mut cancel = false;
        let focus = self.window.is_none();
        let window = self.window.get_or_insert_with(|| {
            DialogWindow::new(ctx, self.target ^ (1 << 63), self.title.clone()).with_width(
                dialog::WIDTH.max((self.choices.len() + 1) as f32 * 104.0 + 2.0 * dialog::PAD),
            )
        });
        let shown = window.show(ctx, env, |ui, own_window| {
            ui.push_id(("plugin-form", self.target, self.q), |ui| {
                // An open list has Enter and Escape before the form does.
                suggestion_keys(ui, &mut self.fields);
                cancel = (own_window || self.has_focus)
                    && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
                let field_focus = self.fields.iter().any(|field| {
                    ui.memory(|m| m.has_focus(ui.make_persistent_id(("field", &field.key))))
                });
                let enter = field_focus
                    && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                let controls = form_contents(
                    ui,
                    env.theme,
                    own_window,
                    &self.title,
                    &self.message,
                    &mut self.sections,
                    &mut self.fields,
                    &self.choices,
                );
                if focus {
                    controls
                        .fields
                        .first()
                        .unwrap_or(&controls.buttons[0])
                        .request_focus();
                }
                self.has_focus = controls
                    .fields
                    .iter()
                    .chain(&controls.sections)
                    .chain(&controls.buttons)
                    .any(|r| r.has_focus());
                cancel |= controls.buttons[0].clicked();
                for (i, choice) in self.choices.iter().enumerate() {
                    if controls.buttons[i + 1].clicked() || (i == 0 && enter && valid(&self.fields))
                    {
                        answer = Some(choice.key.clone());
                    }
                }
            });
        });
        if shown.close_requested || cancel {
            self.host.cancel(self.target);
            return false;
        }
        if let Some(choice) = answer {
            let values: BTreeMap<_, _> = self
                .fields
                .iter()
                .map(|field| (field.key.clone(), field.value.clone()))
                .collect();
            let mut req = Request::FormAnswer {
                id: self.host.next_id(),
                target: self.target,
                q: self.q,
                choice,
                values,
            };
            let sent = self.host.send(&req);
            if let Request::FormAnswer { values, .. } = &mut req {
                for value in values.values_mut() {
                    wipe(value);
                }
            }
            if sent.is_ok() {
                return false;
            }
            self.host.cancel(self.target);
            return false;
        }
        true
    }
}

pub(crate) struct Controls {
    /// The fields shown (not those in closed sections).
    pub(crate) fields: Vec<egui::Response>,
    /// The sections' lines.
    pub(crate) sections: Vec<egui::Response>,
    pub(crate) buttons: Vec<egui::Response>,
}

/// The list of suggestions of a field: open or not, and the one the
/// keyboard is on.
#[derive(Clone, Copy, Default)]
struct List {
    open: bool,
    cursor: Option<usize>,
}

impl List {
    fn of(ui: &egui::Ui, field: egui::Id) -> Self {
        ui.data(|d| d.get_temp(field.with("suggestions"))).unwrap_or_default()
    }

    fn keep(self, ui: &egui::Ui, field: egui::Id) {
        ui.data_mut(|d| d.insert_temp(field.with("suggestions"), self));
    }
}

/// The keys of the suggestions of the field with the keyboard: ↓ opens the
/// list, ↑ ↓ go through it, Enter picks and Escape closes it.
fn suggestion_keys(ui: &egui::Ui, fields: &mut [FormField]) {
    let Some((i, id)) = fields
        .iter()
        .enumerate()
        .filter(|(_, field)| !field.suggestions.is_empty())
        .map(|(i, field)| (i, ui.make_persistent_id(("field", &field.key))))
        .find(|(_, id)| ui.memory(|m| m.has_focus(*id)))
    else {
        return;
    };
    let last = fields[i].suggestions.len() - 1;
    let mut list = List::of(ui, id);
    let pressed = |key| ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, key));
    if !list.open {
        if pressed(egui::Key::ArrowDown) {
            list = List { open: true, cursor: Some(0) };
        }
    } else if pressed(egui::Key::Escape) {
        list = List::default();
    } else if pressed(egui::Key::ArrowDown) {
        list.cursor = Some(list.cursor.map_or(0, |at| (at + 1).min(last)));
    } else if pressed(egui::Key::ArrowUp) {
        list.cursor = Some(list.cursor.map_or(last, |at| at.saturating_sub(1)));
    } else if let Some(at) = list.cursor.filter(|_| pressed(egui::Key::Enter)) {
        pick(ui, id, fields, i, at);
        return;
    }
    list.keep(ui, id);
}

/// Fills in what suggestion `at` of field `i` (`id`) has, and closes the
/// list.
fn pick(ui: &egui::Ui, id: egui::Id, fields: &mut [FormField], i: usize, at: usize) {
    let suggestion = fields[i].suggestions[at].clone();
    suggestion.fill(fields);
    // The caret after what is there now.
    let end = egui::text::CCursor::new(fields[i].value.chars().count());
    let mut state = egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
    state.cursor.set_char_range(Some(egui::text::CCursorRange::one(end)));
    state.store(ui.ctx(), id);
    List::default().keep(ui, id);
    ui.memory_mut(|m| m.request_focus(id));
}

/// A field with suggestions: a ▾ at its right end opens them under it.
/// Also returns the one clicked.
fn suggesting_field(ui: &mut egui::Ui, theme: &Theme, id: egui::Id, field: &mut FormField) -> (egui::Response, Option<usize>) {
    const CHEVRON: f32 = 28.0;
    let mut list = List::of(ui, id);
    let focused = ui.memory(|m| m.has_focus(id));
    let margin = egui::Margin { left: 10, right: CHEVRON as i8, top: 8, bottom: 8 };
    crate::edit_menu::set_secret(ui.ctx(), id, field.secret);
    let response = dialog::field_box_with(ui, theme, focused || list.open, margin, |ui| {
        egui::TextEdit::singleline(&mut field.value)
            .id(id)
            .font(egui::FontId::proportional(14.0))
            .text_color(theme.text)
            .frame(egui::Frame::NONE)
            // ↑ ↓ and Escape are the list's, not for moving the focus.
            .event_filter(egui::EventFilter { tab: false, horizontal_arrows: true, vertical_arrows: true, escape: true })
            .desired_width(f32::INFINITY)
            .password(field.secret)
            .show(ui)
            .response
            .response
    });
    let field_rect = egui::Rect::from_min_max(response.rect.min - egui::vec2(10.0, 8.0), response.rect.max + egui::vec2(CHEVRON, 8.0));
    let chevron_rect = egui::Rect::from_min_max(egui::pos2(field_rect.right() - CHEVRON, field_rect.top()), field_rect.max);
    let chevron = ui.interact(chevron_rect, id.with("chevron"), egui::Sense::click());
    let color = if chevron.hovered() { theme.text } else { theme.muted };
    crate::panel::triangle(ui.painter(), chevron_rect.center(), true, color);
    let chevron = dialog::on_hover_keys(chevron, theme, "Pick one (↓)");
    if chevron.clicked() {
        list = List { open: !list.open, cursor: None };
        ui.memory_mut(|m| m.request_focus(id)); // so ↑ ↓ go through the list
    }
    let mut picked = None;
    if list.open {
        let popup = id.with("list");
        let (at, room) = crate::find_dlg::popup_place(ui, popup, field_rect);
        let area = egui::Area::new(popup).order(egui::Order::Foreground).fixed_pos(at).show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_width(field_rect.width() - 12.0);
                egui::ScrollArea::vertical().auto_shrink([false, true]).max_height((room - 16.0).max(60.0)).show_autoscroll(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let width = ui.available_width();
                    for (i, suggestion) in field.suggestions.iter().enumerate() {
                        let lit = list.cursor == Some(i);
                        let row = crate::find_dlg::list_row(ui, theme, &suggestion.label, lit, None, width);
                        if lit {
                            row.scroll_to_me(None);
                        }
                        if row.clicked() {
                            picked = Some(i);
                        }
                    }
                });
            });
        });
        crate::find_dlg::remember_popup(ui, popup, area.response.rect);
        let inside = area.response.contains_pointer();
        if inside && ui.input(|i| i.pointer.any_down() || i.pointer.any_released()) {
            // The mouse in the list leaves the keyboard in the field.
            ui.memory_mut(|m| m.request_focus(id));
        } else if !chevron.clicked() && (response.changed() || !focused || (!inside && ui.input(|i| i.pointer.any_click()))) {
            list = List::default();
        }
    }
    list.keep(ui, id);
    (response, picked)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn form_contents(
    ui: &mut egui::Ui,
    theme: &Theme,
    own_window: bool,
    title: &str,
    message: &str,
    sections: &mut [FormSection],
    fields: &mut [FormField],
    choices: &[Choice],
) -> Controls {
    let form_id = ui.scope_id();
    ui.spacing_mut().item_spacing = egui::vec2(8.0, 0.0);
    let max_height = ui
        .ctx()
        .input(|i| i.viewport().monitor_size)
        .map_or(600.0, |size| (size.y * 0.7 - 100.0).max(80.0));
    let body = egui::Rect::from_min_size(
        ui.cursor().min,
        egui::vec2(ui.available_width(), max_height),
    );
    let mut inputs = Vec::with_capacity(fields.len());
    let mut lines = Vec::with_capacity(sections.len());
    let field_id = |field: &FormField| form_id.with(("field", &field.key));
    let line_id = |section: &FormSection| form_id.with(("section", &section.key));
    // What is in the form, from its top: the fields in no section, then
    // each section's line and fields.
    #[derive(Clone, Copy)]
    enum Row {
        Field(usize),
        Section(usize),
    }
    let within = |section: Option<&str>| -> Vec<Row> { (0..fields.len()).filter(|&i| fields[i].section.as_deref() == section).map(Row::Field).collect() };
    let mut rows: Vec<Row> = within(None);
    let mut names: Vec<Row> = rows.clone();
    names.extend((0..sections.len()).map(Row::Section));
    for (i, section) in sections.iter().enumerate() {
        rows.push(Row::Section(i));
        rows.extend(within(Some(&section.key)));
        names.extend(within(Some(&section.key)));
    }
    // Each caption gets a letter of its own: Alt and it give the field the
    // keyboard. (Those always in sight choose first; a closed section's
    // have theirs too, so that opening it changes none.)
    let label = |row: Row| match row {
        Row::Field(i) if fields[i].required => format!("{} *", fields[i].label),
        Row::Field(i) => fields[i].label.clone(),
        Row::Section(i) => sections[i].label.clone(),
    };
    let labels: Vec<String> = names.iter().map(|&row| label(row)).collect();
    let keys = dialog::pick_keys(&labels.iter().map(String::as_str).collect::<Vec<_>>(), &[]);
    let mut field_names = vec![(String::new(), None); fields.len()];
    let mut section_keys = vec![None; sections.len()];
    for ((row, label), key) in names.iter().zip(labels).zip(&keys) {
        match *row {
            Row::Field(i) => field_names[i] = (label, *key),
            Row::Section(i) => section_keys[i] = *key,
        }
    }
    let ours = own_window || ui.memory(|m| fields.iter().map(field_id).chain(sections.iter().map(line_id)).any(|id| m.has_focus(id)));
    let jump = names.iter().zip(&keys).find(|(_, k)| k.is_some_and(|k| dialog::alt_key(ui, k, ours))).map(|(row, _)| *row);
    match jump {
        // (Its section is opened.)
        Some(Row::Field(i)) => {
            if let Some(section) = sections.iter_mut().find(|s| Some(&s.key) == fields[i].section.as_ref()) {
                section.open = true;
            }
            ui.memory_mut(|m| m.request_focus(field_id(&fields[i])));
        }
        // Opened, the keyboard goes to its first field.
        Some(Row::Section(i)) => {
            sections[i].open = !sections[i].open;
            let first = fields.iter().find(|f| f.section.as_ref() == Some(&sections[i].key)).filter(|_| sections[i].open);
            let id = first.map_or(line_id(&sections[i]), field_id);
            ui.memory_mut(|m| m.request_focus(id));
        }
        None => {}
    }
    let mut picked = None;
    ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
        egui::ScrollArea::vertical()
            .auto_shrink([false, true])
            .max_height(max_height)
            .show_autoscroll(ui, |ui| {
                dialog::heading(ui, theme, title);
                if !message.is_empty() {
                    egui::Frame::NONE
                        .fill(theme.panel)
                        .stroke(egui::Stroke::new(1.0, theme.border))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(message).size(13.5).color(theme.text),
                                )
                                .wrap()
                                .selectable(true),
                            );
                        });
                    ui.add_space(14.0);
                }
                let mut open = true;
                for (n, row) in rows.iter().enumerate() {
                    let i = match *row {
                        Row::Section(i) => {
                            let section = &mut sections[i];
                            ui.add_space(12.0);
                            let line = ui.cursor().top();
                            ui.painter().hline(ui.max_rect().x_range(), line, egui::Stroke::new(1.0_f32, theme.border));
                            ui.add_space(6.0);
                            let summary = section.summary_of(fields);
                            let line = dialog::disclosure(ui, theme, line_id(section), section.open, &section.label, section_keys[i], &summary);
                            if line.clicked() {
                                section.open = !section.open;
                            }
                            open = section.open;
                            lines.push(line);
                            continue;
                        }
                        Row::Field(_) if !open => continue,
                        Row::Field(i) => i,
                    };
                    if n > 0 {
                        ui.add_space(10.0);
                    }
                    let field = &mut fields[i];
                    let (label, key) = field_names[i].clone();
                    let id = field_id(field);
                    // Those in a section are under its name.
                    let left = if field.section.is_some() { 22 } else { 0 };
                    let response = egui::Frame::NONE
                        .inner_margin(egui::Margin { left, ..Default::default() })
                        .show(ui, |ui| {
                            match key {
                                Some(k) => dialog::keyed_caption(ui, theme, &label, k),
                                None => dialog::caption(ui, theme, &label),
                            }
                            if field.suggestions.is_empty() {
                                dialog::text_field(ui, theme, id, &mut field.value, &mut None, field.secret)
                            } else {
                                let (response, at) = suggesting_field(ui, theme, id, field);
                                picked = picked.or(at.map(|at| (id, i, at)));
                                response
                            }
                        })
                        .inner;
                    ui.ctx()
                        .accesskit_node_builder(response.id, |b| b.set_label(label));
                    inputs.push(response);
                }
                if fields.iter().any(|field| field.required) {
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new("Fields marked * are required.")
                            .size(12.5)
                            .color(theme.muted),
                    );
                }
            });
    });
    if let Some((id, i, at)) = picked {
        pick(ui, id, fields, i, at);
    }
    ui.add_space(16.0);
    let ready = valid(fields);
    let mut buttons = vec![Button::plain("Cancel")];
    for (i, choice) in choices.iter().enumerate() {
        let button = if matches!(choice.key.as_str(), "delete" | "overwrite") {
            Button::danger(&choice.label)
        } else if i == 0 {
            Button::primary(&choice.label)
        } else {
            Button::plain(&choice.label)
        };
        buttons.push(button.enabled(ready));
    }
    Controls {
        fields: inputs,
        sections: lines,
        buttons: dialog::footer(ui, theme, own_window, &buttons),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_fields_block_submission_but_confirmation_is_valid() {
        let mut fields = vec![FormField {
            key: "key".into(),
            label: "Key".into(),
            value: String::new(),
            secret: true,
            required: true,
            ..Default::default()
        }];
        assert!(valid(&[]));
        assert!(!valid(&fields));
        fields[0].value = "secret".into();
        assert!(valid(&fields));
        fields[0].required = false;
        fields[0].value.clear();
        assert!(valid(&fields));
    }

    #[test]
    fn fields_use_full_width_and_standard_footer_in_both_themes() {
        for theme in [Theme::light(), Theme::dark()] {
            let ctx = egui::Context::default();
            let mut fields = vec![
                FormField {
                    key: "host".into(),
                    label: "Hostname".into(),
                    value: String::new(),
                    secret: false,
                    required: true,
                    ..Default::default()
                },
                FormField {
                    key: "port".into(),
                    label: "Port".into(),
                    value: "22".into(),
                    secret: false,
                    required: true,
                    ..Default::default()
                },
                FormField {
                    key: "password".into(),
                    label: "Password".into(),
                    value: "private value".into(),
                    secret: true,
                    required: false,
                    ..Default::default()
                },
            ];
            let mut measured = None;
            let mut height = 0.0;
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(460.0, 900.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    let (_, content_height) = dialog::fill_window(ui, &theme, |ui| {
                        let expected_id = ui.make_persistent_id(("field", "host"));
                        let controls = form_contents(
                            ui,
                            &theme,
                            true,
                            "New connection",
                            "Enter the connection details.",
                            &mut [],
                            &mut fields,
                            &[Choice::new("save", "Save")],
                        );
                        measured = Some((controls, expected_id));
                    });
                    height = content_height;
                },
            );
            let (controls, expected_id) = measured.unwrap();
            let visible_text: String = output
                .shapes
                .iter()
                .filter_map(|shape| {
                    if let egui::Shape::Text(text) = &shape.shape {
                        Some(text.galley.text())
                    } else {
                        None
                    }
                })
                .collect();
            output.drop_without_applying_deltas();
            assert_eq!(controls.fields[0].id, expected_id);
            assert!(
                controls
                    .fields
                    .iter()
                    .all(|field| field.rect.width() > 380.0)
            );
            assert!(controls.fields.windows(2).all(|pair| {
                (pair[0].rect.left() - pair[1].rect.left()).abs() < 1.0
                    && pair[1].rect.top() > pair[0].rect.bottom() + 20.0
            }));
            assert!(
                height < 430.0,
                "Small forms should size to their contents: {height}"
            );
            assert!(controls.buttons[0].enabled());
            assert!(!controls.buttons[1].enabled());
            assert!((controls.buttons[1].rect.height() - 30.0).abs() < 1.0);
            assert!(controls.buttons[1].rect.left() > controls.buttons[0].rect.right());
            assert!(visible_text.contains("New connection"));
            assert!(!visible_text.contains("private value"));
        }
    }

    #[test]
    fn long_questions_scroll_without_pushing_the_footer_off_screen() {
        let ctx = egui::Context::default();
        let theme = Theme::dark();
        let mut fields = Vec::new();
        let mut measured = None;
        let mut height = 0.0;
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(460.0, 900.0),
                )),
                ..Default::default()
            },
            |ui| {
                let (_, content_height) = dialog::fill_window(ui, &theme, |ui| {
                    measured = Some(form_contents(
                        ui,
                        &theme,
                        true,
                        "Confirm",
                        &"Long question\n".repeat(100),
                        &mut [],
                        &mut fields,
                        &[Choice::new("accept", "Accept")],
                    ));
                });
                height = content_height;
            },
        );
        let controls = measured.unwrap();
        output.drop_without_applying_deltas();
        assert!(height < 750.0);
        assert!(controls.buttons[1].enabled());
        assert!(controls.buttons[1].rect.bottom() < 750.0);
    }
}
