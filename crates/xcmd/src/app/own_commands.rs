//! The user's own commands (see [`crate::own_commands`]): offered in the
//! palette, and run in the background.

use std::sync::mpsc::{channel, Receiver, Sender};

use super::*;
use crate::own_commands::{arguments, place_item, run, OwnCommand, Place};

/// What a command that runs has to say.
enum Event {
    Started { name: String },
    Ended { name: String, folders: Vec<String>, result: Result<(), String> },
}

pub(super) struct OwnCommands {
    pub(super) list: Vec<OwnCommand>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    waker: Waker,
}

impl OwnCommands {
    pub(super) fn new(waker: Waker) -> Self {
        let (tx, rx) = channel();
        OwnCommands { list: Vec::new(), tx, rx, waker }
    }
}

impl XcmdApp {
    /// Reads the commands from the settings file, as the palette opens: they
    /// are written there by hand, while xcmd runs too. If it can't be read,
    /// they stay as they were.
    pub(super) fn read_own_commands(&mut self) {
        // (Tests don't read the settings of whoever runs them.)
        let Some(file) = crate::settings::config_file().filter(|_| !cfg!(test)) else { return };
        match xcmd_core::config::load_from(&file) {
            Ok(config) => self.own_commands.list = OwnCommand::read_all(&config),
            Err(e) => self.long_toast(format!("Error: your commands could not be read from {}: {e}", file.display())),
        }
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
        let name = command.name;
        let (here, other) = (self.command_place(self.active), self.command_place(1 - self.active));
        let words = if command.terminal {
            Err("commands in the terminal aren't supported yet".to_owned())
        } else if command.each {
            Err("running once for each item isn't supported yet".to_owned())
        } else {
            arguments(&command.run, &here, &other)
        };
        let words = match words {
            Ok(words) => words,
            Err(why) => return self.toast(format!("Could not run “{name}”: {why}")),
        };
        // The folder shown, also of a search.
        let folder = Some(self.panel(self.active).listing.path.clone()).filter(|f| here.unusable.is_none() && !f.is_empty());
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
