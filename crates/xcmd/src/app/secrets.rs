//! Saved passwords of portable xcmd: plugins ask for their key (`unlock`),
//! and xcmd gives it, after asking for the master password once a session,
//! or for a new one at the first save. Settings → Plugins changes it,
//! forgets the saved passwords, or locks them again.

use super::*;
use crate::dialog::DialogWindow;
use xcmd_core::secrets::{self, State};
use xcmd_protocol::{Choice, FormField};

/// A plugin's `unlock`, waiting for its answer.
pub(super) struct Unlock {
    host: Arc<PluginHost>,
    target: u64,
    q: u64,
    /// The plugin's name, for the dialog.
    plugin: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MasterKind {
    /// The first save: a new master password, or don't save passwords.
    Create,
    Unlock,
    Change,
    Forget,
}

/// The master password's dialog.
pub(super) struct MasterDialog {
    pub(super) kind: MasterKind,
    fields: Vec<FormField>,
    error: Option<String>,
    window: Option<DialogWindow>,
}

impl Drop for MasterDialog {
    fn drop(&mut self) {
        for field in &mut self.fields {
            zeroize::Zeroize::zeroize(&mut field.value);
        }
    }
}

fn secret_field(key: &str, label: &str) -> FormField {
    FormField { key: key.into(), label: label.into(), value: String::new(), secret: true, required: true, ..Default::default() }
}

impl MasterDialog {
    pub(super) fn new(kind: MasterKind) -> Self {
        let fields = match kind {
            MasterKind::Create => vec![secret_field("password", "Master password"), secret_field("repeat", "Repeat it")],
            MasterKind::Unlock => vec![secret_field("password", "Master password")],
            MasterKind::Change => vec![
                secret_field("current", "Current master password"),
                secret_field("password", "New master password"),
                secret_field("repeat", "Repeat it"),
            ],
            MasterKind::Forget => Vec::new(),
        };
        MasterDialog { kind, fields, error: None, window: None }
    }

    fn value(&self, key: &str) -> &str {
        self.fields.iter().find(|f| f.key == key).map_or("", |f| f.value.as_str())
    }

    #[cfg(test)]
    pub(super) fn type_in(&mut self, key: &str, value: &str) {
        if let Some(field) = self.fields.iter_mut().find(|f| f.key == key) {
            field.value = value.to_owned();
        }
    }

    #[cfg(test)]
    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn clear(&mut self) {
        for field in &mut self.fields {
            zeroize::Zeroize::zeroize(&mut field.value);
        }
    }

    /// Title, message and choices; `needs`: the plugins waiting, if any.
    fn texts(&self, needs: Option<&str>) -> (&'static str, String, Vec<Choice>) {
        let wants = needs.map_or_else(String::new, |n| format!("{n} wants to save a password. "));
        let (title, message, choices) = match self.kind {
            MasterKind::Create => (
                "Save passwords in this folder",
                format!(
                    "{wants}This xcmd is portable: passwords are kept in its folder, \
                     encrypted with a master password, which it asks for once a session.\n\n\
                     If the master password is forgotten, the passwords saved with it can't be recovered."
                ),
                vec![Choice::new("save", "Save passwords"), Choice::new("off", "Don't save passwords")],
            ),
            MasterKind::Unlock => (
                "Saved passwords",
                format!("{} needs a password saved in this folder. Type the master password of its saved passwords.", needs.unwrap_or("A plugin")),
                vec![Choice::new("unlock", "Unlock")],
            ),
            MasterKind::Change => (
                "Change the master password",
                "The passwords saved in this folder are encrypted again with the new one.".to_owned(),
                vec![Choice::new("change", "Change")],
            ),
            MasterKind::Forget => (
                "Forget saved passwords",
                "Every password saved in this folder, and its master password, are deleted. This can't be undone.".to_owned(),
                vec![Choice::new("forget", "Forget them")],
            ),
        };
        let message = match &self.error {
            Some(error) => format!("{message}\n\n{error}"),
            None => message,
        };
        (title, message, choices)
    }
}

impl XcmdApp {
    /// A plugin asked for the key of the saved passwords (`unlock` number
    /// `q` of its request `target`).
    pub(super) fn unlock_asked(&mut self, host: Arc<PluginHost>, target: u64, q: u64, plugin: String) {
        self.unlocks.push(Unlock { host, target, q, plugin });
    }

    /// Answers every waiting `unlock`: with the key, or none.
    fn answer_unlocks(&mut self, give: bool) {
        let key = self.secrets_key.as_ref().filter(|_| give).map(secrets::encode_key);
        for u in std::mem::take(&mut self.unlocks) {
            let _ = u.host.send(&Request::UnlockAnswer { id: u.host.next_id(), target: u.target, q: u.q, key: key.clone() });
        }
    }

    /// Settings → Plugins: Change master password, Forget saved passwords,
    /// or (when not saved) Save passwords.
    pub(super) fn open_master_dialog(&mut self, kind: MasterKind) {
        if self.master_dialog.as_ref().is_some_and(|d| d.kind == MasterKind::Create || d.kind == MasterKind::Unlock) {
            return; // a plugin's question first
        }
        self.master_dialog = Some(MasterDialog::new(kind));
    }

    /// Settings → Plugins' Lock now: the key is forgotten; the next plugin
    /// to need it asks for the master password again.
    pub(super) fn lock_secrets(&mut self) {
        self.secrets_key = None;
        self.toast("Saved passwords locked");
    }

    pub(super) fn secrets_unlocked(&self) -> bool {
        self.secrets_key.is_some()
    }

    /// Each frame: answers the plugins waiting for the key (asking for the
    /// master password first, if it must), and shows the dialog.
    pub(super) fn show_secrets(&mut self, ctx: &egui::Context, theme: &Theme) {
        if !self.unlocks.is_empty() && self.master_dialog.is_none() {
            match secrets::store_dir() {
                // Not portable: no plugin should ask.
                None => self.answer_unlocks(false),
                Some(_) if self.secrets_key.is_some() => self.answer_unlocks(true),
                Some(dir) => match secrets::state(&dir) {
                    State::Off => self.answer_unlocks(false),
                    State::Unset => self.master_dialog = Some(MasterDialog::new(MasterKind::Create)),
                    State::On => self.master_dialog = Some(MasterDialog::new(MasterKind::Unlock)),
                },
            }
        }
        let Some(dialog) = &mut self.master_dialog else { return };
        let mut names: Vec<String> = self.unlocks.iter().map(|u| u.plugin.clone()).collect();
        names.dedup();
        let needs = match names.as_slice() {
            [] => None,
            [one] => Some(format!("The {one} plugin")),
            more => Some(format!("The {} plugins", more.join(" and "))),
        };
        let (title, message, choices) = dialog.texts(needs.as_deref());
        let first = dialog.window.is_none();
        let window = dialog.window.get_or_insert_with(|| DialogWindow::new(ctx, 0x05ec_2e75, title.to_owned()));
        let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
        let mut choice = None;
        let mut cancel = false;
        let shown = window.show(ctx, &env, |ui, own_window| {
            ui.push_id("master-password", |ui| {
                cancel = own_window && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
                let enter = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                let controls = crate::plugin_form::form_contents(ui, theme, own_window, title, &message, &mut [], &mut dialog.fields, &choices);
                if first {
                    controls.fields.first().unwrap_or(&controls.buttons[0]).request_focus();
                }
                cancel |= controls.buttons[0].clicked();
                for (i, c) in choices.iter().enumerate() {
                    if controls.buttons[i + 1].clicked() || (i == 0 && enter) {
                        choice = Some(c.key.clone());
                    }
                }
            });
        });
        if shown.close_requested || cancel {
            let kind = dialog.kind;
            self.master_dialog = None;
            if matches!(kind, MasterKind::Create | MasterKind::Unlock) {
                self.answer_unlocks(false);
            }
            return;
        }
        if let Some(choice) = choice {
            self.master_choice(&choice);
        }
    }

    /// A button of the master password's dialog.
    pub(super) fn master_choice(&mut self, choice: &str) {
        let Some(dir) = secrets::store_dir() else {
            self.master_dialog = None;
            return self.answer_unlocks(false);
        };
        let Some(dialog) = &mut self.master_dialog else { return };
        let repeated = dialog.value("password") == dialog.value("repeat");
        let result: Result<Option<&'static str>, String> = match (dialog.kind, choice) {
            (MasterKind::Create | MasterKind::Change, _) if choice != "off" && !repeated => {
                Err("The two new master passwords differ.".into())
            }
            (MasterKind::Create, "off") => secrets::turn_off(&dir).map(|_| None).map_err(|e| e.to_string()),
            (MasterKind::Create, _) => secrets::create(&dir, dialog.value("password"))
                .map(|key| {
                    self.secrets_key = Some(key);
                    None
                })
                .map_err(|e| e.to_string()),
            (MasterKind::Unlock, _) => match secrets::unlock(&dir, dialog.value("password")) {
                Ok(key) => {
                    self.secrets_key = Some(key);
                    Ok(None)
                }
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Err("Wrong master password.".into()),
                Err(e) => Err(e.to_string()),
            },
            (MasterKind::Change, _) => secrets::unlock(&dir, dialog.value("current"))
                .and_then(|key| secrets::change(&dir, &key, dialog.value("password")))
                .map(|key| {
                    self.secrets_key = Some(key);
                    Some("Master password changed")
                })
                .map_err(|e| if e.kind() == std::io::ErrorKind::PermissionDenied { "Wrong master password.".to_owned() } else { e.to_string() }),
            (MasterKind::Forget, _) => secrets::forget(&dir)
                .map(|_| {
                    self.secrets_key = None;
                    Some("Saved passwords forgotten")
                })
                .map_err(|e| e.to_string()),
        };
        let Some(dialog) = &mut self.master_dialog else { return };
        match result {
            Ok(said) => {
                let kind = dialog.kind;
                self.master_dialog = None;
                if matches!(kind, MasterKind::Create | MasterKind::Unlock) {
                    self.answer_unlocks(self.secrets_key.is_some());
                }
                if let Some(said) = said {
                    self.toast(said);
                }
            }
            Err(error) => {
                dialog.clear();
                dialog.error = Some(error);
            }
        }
    }
}
