//! The user's own commands (see [`crate::own_commands`]): offered in the
//! palette and the context menu, changed in Settings → Commands, and run in
//! the background.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};

use super::*;
use crate::keymap::Chord;
use crate::own_command_dlg::{FormOutcome, FormView, OwnCommandForm};
use crate::own_commands::{apply, place_item, run, Edit, OwnCommand, Place};
use crate::settings_dlg::OwnCommandsAction;

/// What a command that runs has to say.
enum Event {
    Started { name: String },
    Ended { name: String, folders: Vec<String>, result: Result<(), String> },
}

/// A command's form, in a window of its own.
pub(super) struct OpenForm {
    pub(super) form: OwnCommandForm,
    pub(super) win: DialogWindow,
}

pub(super) struct OwnCommands {
    /// As the settings file has them.
    pub(super) list: Vec<OwnCommand>,
    /// The settings file. (Tests don't use that of whoever runs them.)
    pub(super) file: Option<PathBuf>,
    /// Keys of theirs that can't be used, as last said.
    problems: Vec<String>,
    pub(super) forms: Vec<OpenForm>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    waker: Waker,
}

impl OwnCommands {
    pub(super) fn new(waker: Waker) -> Self {
        let (tx, rx) = channel();
        let file = crate::settings::config_file().filter(|_| !cfg!(test));
        OwnCommands { list: Vec::new(), file, problems: Vec::new(), forms: Vec::new(), tx, rx, waker }
    }
}

impl XcmdApp {
    /// Reads the commands from the settings file: at the start, when xcmd
    /// gets the focus, and as the palette or Settings opens, since they can
    /// be written there by hand while xcmd runs too. If it can't be read,
    /// they stay as they were.
    pub(super) fn read_own_commands(&mut self) {
        let Some(file) = &self.own_commands.file else { return };
        let list = match xcmd_core::config::load_from(file) {
            Ok(config) => OwnCommand::read_all(&config),
            Err(e) => {
                let message = format!("Error: your commands could not be read from {}: {e}", file.display());
                return self.long_toast(message);
            }
        };
        if list != self.own_commands.list {
            self.own_commands.list = list;
            self.rebuild_keymap();
        }
    }

    /// The keymap follows the user's keys and own commands.
    pub(super) fn rebuild_keymap(&mut self) {
        let (keymap, problems) = Keymap::new(&self.settings.keys).0.with_own(&self.own_commands.list);
        self.keymap = keymap;
        if problems != self.own_commands.problems {
            if !problems.is_empty() {
                self.long_toast(format!("Keys of your commands skipped: {}", problems.join("; ")));
            }
            self.own_commands.problems = problems;
        }
    }

    /// Makes `edit` in the settings file; false (and says why) if it
    /// couldn't be made.
    pub(super) fn edit_own_commands(&mut self, edit: Edit) -> bool {
        let Some(file) = self.own_commands.file.clone() else {
            self.toast("Your commands can't be saved: there is no settings file on this system");
            return false;
        };
        let result = xcmd_core::config::update_at(&file, |config| apply(config, edit));
        if let Err(e) = &result {
            self.long_toast(format!("Error: your commands could not be saved: {e}"));
        }
        // (Also after a failure: the file may have been edited.)
        self.read_own_commands();
        result.is_ok()
    }

    /// `keys` were given to one of xcmd's commands: the user's own have them
    /// no more.
    pub(super) fn free_own_keys(&mut self, keys: Vec<Chord>) {
        let taken = |c: &OwnCommand| c.keys.iter().filter_map(|k| Chord::parse(k)).any(|k| keys.contains(&k));
        if self.own_commands.list.iter().any(taken) {
            self.edit_own_commands(Edit::FreeKeys(keys));
        }
    }

    pub(super) fn own_commands_action(&mut self, ctx: &egui::Context, action: OwnCommandsAction) {
        let get = |app: &Self, i: usize| app.own_commands.list.get(i).cloned();
        match action {
            OwnCommandsAction::Add(command) => self.ask_new_command(ctx, command),
            OwnCommandsAction::Edit(i) => {
                let Some(command) = get(self, i) else { return };
                if let Some(o) = self.own_commands.forms.iter_mut().find(|o| o.form.editing.as_ref().is_some_and(|(_, c)| *c == command)) {
                    o.form.focus_field();
                    return o.win.focus(ctx);
                }
                self.open_command_form(ctx, OwnCommandForm::edit(i, command));
            }
            OwnCommandsAction::Duplicate(i) => {
                // Its keys stay with the first.
                if let Some(command) = get(self, i) {
                    self.ask_new_command(ctx, OwnCommand { name: format!("{} (copy)", command.name), keys: Vec::new(), ..command });
                }
            }
            OwnCommandsAction::Move(i, up) => {
                if let Some(command) = get(self, i) {
                    let name = command.name.clone();
                    if self.edit_own_commands(Edit::Move(i, command, up)) {
                        self.announce(format!("{name} moved {}", if up { "up" } else { "down" }));
                    }
                }
            }
            OwnCommandsAction::Delete(i) => {
                if let Some(command) = get(self, i) {
                    let name = command.name.clone();
                    if self.edit_own_commands(Edit::Remove(i, command)) {
                        self.toast(format!("Deleted command “{name}”"));
                    }
                }
            }
        }
    }

    /// New command…: the form, starting from `command`.
    pub(super) fn ask_new_command(&mut self, ctx: &egui::Context, command: OwnCommand) {
        // One new command at a time; an empty form takes what is asked for.
        if let Some(at) = self.own_commands.forms.iter().position(|o| o.form.editing.is_none()) {
            let o = &mut self.own_commands.forms[at];
            if o.form.filled() == OwnCommand::new("", "") {
                o.form = OwnCommandForm::add(command);
            } else {
                o.form.focus_field();
            }
            return o.win.focus(ctx);
        }
        self.open_command_form(ctx, OwnCommandForm::add(command));
    }

    fn open_command_form(&mut self, ctx: &egui::Context, form: OwnCommandForm) {
        let win = self.new_window(ctx, form.title().to_owned()).with_width(crate::own_command_dlg::WIDTH);
        self.own_commands.forms.push(OpenForm { form, win });
    }

    pub(super) fn show_command_forms(&mut self, ctx: &egui::Context, theme: &Theme) {
        if self.own_commands.forms.is_empty() {
            return;
        }
        let (here, other) = (self.command_place(self.active), self.command_place(1 - self.active));
        let mut done = Vec::new();
        for (k, o) in self.own_commands.forms.iter_mut().enumerate() {
            // (Moved since, perhaps.)
            let own_id = o.form.editing.as_ref().and_then(|(_, old)| self.own_commands.list.iter().position(|c| c == old)).map(CommandId::OwnCommand);
            let view = FormView { keymap: &self.keymap, own_id, here: &here, other: &other };
            let env = WindowEnv { theme, icon: &self.icon, main_window: self.main_window };
            let form = &mut o.form;
            let shown = o.win.show(ctx, &env, |ui, own_window| form.ui(ui, theme, own_window, &view));
            let outcome = if shown.close_requested { Some(FormOutcome::Cancel) } else { shown.inner.flatten() };
            done.extend(outcome.map(|outcome| (k, outcome)));
        }
        for (k, outcome) in done.into_iter().rev() {
            match outcome {
                FormOutcome::Submit(command) => {
                    // Not saved: the form stays, with what was typed.
                    if self.save_command(k, command) {
                        self.own_commands.forms.remove(k);
                    }
                }
                FormOutcome::Cancel => {
                    self.own_commands.forms.remove(k);
                    self.announce("Cancelled");
                }
            }
        }
    }

    /// Saves what form `k` was filled in with.
    pub(super) fn save_command(&mut self, k: usize, command: OwnCommand) -> bool {
        let name = command.name.clone();
        let (edit, done) = match self.own_commands.forms[k].form.editing.clone() {
            Some((i, old)) => (Edit::Replace(i, old, command), "saved"),
            None => (Edit::Add(command), "added"),
        };
        let saved = self.edit_own_commands(edit);
        if saved {
            self.toast(format!("Command “{name}” {done}"));
        }
        saved
    }

    /// The commands the context menus of the panel on `side` have: for the
    /// items, and for the empty area below them.
    pub(super) fn own_menu(&self, side: usize) -> crate::panel::OwnMenu {
        let mut menu = crate::panel::OwnMenu::default();
        if !self.own_commands.list.iter().any(|c| c.menu) {
            return menu;
        }
        let here = self.command_place(side);
        if here.unusable.is_some() {
            return menu;
        }
        for (i, c) in self.own_commands.list.iter().enumerate().filter(|(_, c)| c.menu) {
            if c.fits(&here) {
                menu.items.push((CommandId::OwnCommand(i), c.name.clone()));
            }
            if c.for_folder() {
                menu.empty.push((CommandId::OwnCommand(i), c.name.clone()));
            }
        }
        menu
    }

    /// "Run: …" for each command that fits where the active panel is.
    pub(super) fn own_command_entries(&self) -> Vec<DynCommand> {
        if self.own_commands.list.is_empty() {
            return Vec::new();
        }
        let here = self.command_place(self.active);
        let list = self.own_commands.list.iter().enumerate();
        list.filter(|(_, c)| here.unusable.is_none() && c.fits(&here))
            .map(|(i, c)| DynCommand { id: CommandId::OwnCommand(i), title: format!("Run: {}", c.name) })
            .collect()
    }

    /// What the panel on `side` gives to a command.
    fn command_place(&self, side: usize) -> Place {
        let p = self.panel(side);
        let folder = &p.listing.path;
        let local = self.hosts[p.plugin].as_ref().is_some_and(|h| h.info.local);
        let targets = p.targets();
        let archived = |name: &str| p.results.as_ref().is_some_and(|r| r.archive_of(name).is_some());
        let cursor = match p.item(p.cursor) {
            Some(Item::Row(r)) => Some((r.entry.name.clone(), r.entry.is_dir())),
            _ => None,
        };
        let unusable = if !local {
            Some("doesn't show files of this computer")
        } else if p.listing.missing {
            Some("shows a folder that isn't there")
        } else if cursor.iter().chain(&targets).any(|(name, _)| archived(name)) {
            Some("has items found inside archives")
        } else {
            None
        };
        let item = |(name, is_dir): &(String, bool)| place_item(folder, name, *is_dir, &p.sep);
        Place {
            folder: (!p.in_search() && !folder.is_empty()).then(|| folder.clone()),
            cursor: cursor.as_ref().map(item),
            selection: targets.iter().map(item).collect(),
            unusable,
        }
    }

    pub(super) fn run_own_command(&mut self, index: usize) {
        let Some(command) = self.own_commands.list.get(index).cloned() else { return };
        let name = command.name.clone();
        let (here, other) = (self.command_place(self.active), self.command_place(1 - self.active));
        let words = if command.terminal {
            Err("commands in the terminal aren't supported yet".to_owned())
        } else if command.each {
            Err("running once for each item isn't supported yet".to_owned())
        } else if let Some(why) = here.unusable {
            Err(format!("The panel {why}"))
        } else if !command.fits(&here) {
            Err("it isn't for what is under the cursor or selected".to_owned())
        } else {
            command.arguments(&here, &other).and_then(|words| Ok((words, command.start_folder(&here, &other)?)))
        };
        let (words, own_folder) = match words {
            Ok(words) => words,
            Err(why) => return self.toast(format!("Could not run “{name}”: {why}")),
        };
        // The folder shown, also of a search.
        let folder = own_folder.or_else(|| Some(self.panel(self.active).listing.path.clone()).filter(|f| !f.is_empty()));
        let folders: Vec<String> = [here.folder, other.folder.filter(|_| other.unusable.is_none())].into_iter().flatten().collect();
        let (tx, waker, label) = (self.own_commands.tx.clone(), self.own_commands.waker.clone(), name.clone());
        let thread = std::thread::Builder::new().name("own command".into()).spawn(move || {
            let send = |event| {
                let _ = tx.send(event);
                waker();
            };
            let result = run(&words, folder.as_deref(), command.report, || send(Event::Started { name: name.clone() }));
            send(Event::Ended { name, folders, result });
        });
        if let Err(e) = thread {
            self.toast(format!("Could not run “{label}”: {e}"));
        }
    }

    /// Once a frame: what the commands that run have to say.
    pub(super) fn poll_own_commands(&mut self) {
        let events: Vec<Event> = self.own_commands.rx.try_iter().collect();
        for event in events {
            match event {
                Event::Started { name } => self.toast(format!("Started “{name}”")),
                Event::Ended { name, folders, result } => {
                    if let Err(why) = result {
                        self.long_toast(format!("Error: “{name}”: {why}"));
                    }
                    for folder in folders {
                        self.folder_changed(&folder);
                    }
                }
            }
        }
    }
}
