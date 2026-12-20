use crate::autoscroll::Area as _;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::dialog::{self, Button, DialogWindow, WindowEnv};
use crate::theme::Theme;
use eframe::egui;
use xcmd_core::host::PluginHost;
use xcmd_protocol::{Choice, FormField, Request};

pub struct PluginForm {
    pub host: Arc<PluginHost>,
    pub target: u64,
    pub q: u64,
    pub title: String,
    pub message: String,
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
    pub fn new(
        host: Arc<PluginHost>,
        target: u64,
        q: u64,
        title: String,
        message: String,
        fields: Vec<FormField>,
        choices: Vec<Choice>,
    ) -> Self {
        Self {
            host,
            target,
            q,
            title,
            message,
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
    pub(crate) fields: Vec<egui::Response>,
    pub(crate) buttons: Vec<egui::Response>,
}

pub(crate) fn form_contents(
    ui: &mut egui::Ui,
    theme: &Theme,
    own_window: bool,
    title: &str,
    message: &str,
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
    // Each field's caption gets a letter of its own: Alt and it give the
    // field the keyboard.
    let labels: Vec<String> = fields
        .iter()
        .map(|field| if field.required { format!("{} *", field.label) } else { field.label.clone() })
        .collect();
    let keys = dialog::pick_keys(&labels.iter().map(String::as_str).collect::<Vec<_>>(), &[]);
    let ours = own_window || ui.memory(|m| fields.iter().any(|field| m.has_focus(form_id.with(("field", &field.key)))));
    let jump = keys.iter().position(|k| k.is_some_and(|k| dialog::alt_key(ui, k, ours)));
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
                for (i, field) in fields.iter_mut().enumerate() {
                    if i > 0 {
                        ui.add_space(10.0);
                    }
                    let label = labels[i].clone();
                    match keys[i] {
                        Some(k) => dialog::keyed_caption(ui, theme, &label, k),
                        None => dialog::caption(ui, theme, &label),
                    }
                    let id = form_id.with(("field", &field.key));
                    let response = dialog::text_field(
                        ui,
                        theme,
                        id,
                        &mut field.value,
                        &mut None,
                        field.secret,
                    );
                    if jump == Some(i) {
                        response.request_focus();
                    }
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
                },
                FormField {
                    key: "port".into(),
                    label: "Port".into(),
                    value: "22".into(),
                    secret: false,
                    required: true,
                },
                FormField {
                    key: "password".into(),
                    label: "Password".into(),
                    value: "private value".into(),
                    secret: true,
                    required: false,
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
