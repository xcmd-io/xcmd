use super::{App, Form, Pending};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use xcmd_core::cross_transfer;
use xcmd_protocol::{op, Choice, FormField, Request, Response};

#[derive(Clone, Copy)]
pub(super) enum FileAction {
    Copy,
    Move,
    Rename,
    Mkdir,
    Delete { permanent: bool },
    /// Changes properties (the form comes from `properties`).
    Properties,
}

impl FileAction {
    fn title(self) -> &'static str {
        match self {
            Self::Copy => "Copy",
            Self::Move => "Move",
            Self::Rename => "Rename",
            Self::Mkdir => "Create folder",
            Self::Delete { .. } => "Delete",
            Self::Properties => "Properties",
        }
    }
}

#[derive(Clone)]
pub(super) struct Draft {
    action: FileAction,
    pub(super) plugin: usize,
    path: String,
    pub(super) names: Vec<String>,
    pub(super) folders: Vec<String>,
    destination: usize,
    dst: String,
    trash: bool,
    /// Properties: the form's properties and, once checked, the changes.
    pub(super) props: Option<super::properties::PropsDraft>,
}

impl Draft {
    pub(super) fn properties(plugin: usize, path: String, names: Vec<String>, folders: Vec<String>, props: super::properties::PropsDraft) -> Self {
        Draft {
            action: FileAction::Properties,
            plugin,
            dst: path.clone(),
            path,
            names,
            folders,
            destination: plugin,
            trash: false,
            props: Some(props),
        }
    }
}

pub(super) enum FormTarget {
    Plugin,
    Ask,
    Operation(Draft),
}

pub(super) struct Operation {
    draft: Draft,
    pub(super) id: u64,
    cancelled: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    replies: Option<mpsc::Receiver<Response>>,
    /// Where answers go when the worker asks (else to the plugin).
    pub(super) answers: Option<mpsc::Sender<xcmd_core::clash::Answer>>,
    status: String,
}

fn field(key: &str, label: &str, value: String, required: bool) -> FormField {
    FormField {
        key: key.into(),
        label: label.into(),
        value,
        secret: false,
        required,
    }
}

impl App {
    pub(super) fn operation_uses_plugin(&self, plugin: usize) -> bool {
        self.operation.as_ref().is_some_and(|operation| {
            operation.draft.plugin == plugin || operation.draft.destination == plugin
        })
    }

    pub(super) fn operation_has_worker(&self) -> bool {
        self.operation
            .as_ref()
            .is_some_and(|operation| operation.worker.is_some())
    }

    pub(super) fn is_operation_form(&self, plugin: usize, id: u64) -> bool {
        self.operation_uses_plugin(plugin)
            && self.operation.as_ref().is_some_and(|operation| {
                operation.id == id
                    || (operation.worker.is_some() && !self.pending.contains_key(&id))
            })
    }

    pub fn operation_status(&self) -> Option<&str> {
        self.operation
            .as_ref()
            .map(|operation| operation.status.as_str())
    }

    pub(super) fn can_quit(&mut self) -> bool {
        if self.operation.is_some() {
            self.message = "An operation is running; press Esc to cancel it before quitting".into();
            false
        } else {
            true
        }
    }

    pub(crate) fn toggle_mark(&mut self, advance: bool) {
        let panel = &mut self.panels[self.active];
        if let Some(name) = panel.selected_name().map(str::to_owned) {
            if !panel.marked.remove(&name) {
                panel.marked.insert(name);
            }
            if advance {
                panel.cursor = (panel.cursor + 1).min(panel.len().saturating_sub(1));
            }
            panel.manual_scroll = false;
        }
    }

    pub(super) fn select_all(&mut self) {
        let panel = &mut self.panels[self.active];
        panel.marked = (0..panel.listing.len())
            .filter_map(|index| panel.listing.get(index))
            .map(|row| row.entry.name.clone())
            .collect();
    }

    pub(super) fn start_file_action(&mut self, action: FileAction, here: bool) {
        if self.operation.is_some() {
            self.message = "An operation is already running; press Esc to cancel it".into();
            return;
        }
        self.cancel_tab_drag();
        let panel = &self.panels[self.active];
        if panel.listing.path.is_empty() || panel.request.is_some() {
            self.message =
                "Open a folder and wait for its listing before operating on files".into();
            return;
        }
        let source = &self.hosts[panel.plugin];
        let mut names = Vec::new();
        let mut folders = Vec::new();
        for row in (0..panel.listing.len()).filter_map(|index| panel.listing.get(index)) {
            let selected = if matches!(action, FileAction::Rename) || panel.marked.is_empty() {
                panel.selected_name() == Some(row.entry.name.as_str())
            } else {
                panel.marked.contains(&row.entry.name)
            };
            if selected {
                names.push(row.entry.name.clone());
                if row.entry.is_dir() {
                    folders.push(row.entry.name.clone());
                }
            }
        }
        if names.is_empty() && !matches!(action, FileAction::Mkdir) {
            self.message =
                "Select an item; the parent folder cannot be a file-operation target".into();
            return;
        }
        let other = &self.panels[if here { self.active } else { 1 - self.active }];
        let destination = if matches!(action, FileAction::Copy | FileAction::Move) {
            other.plugin
        } else {
            panel.plugin
        };
        let target = &self.hosts[destination];
        let supported = match action {
            FileAction::Copy | FileAction::Move if destination != panel.plugin => {
                (source.info.local || source.info.supports(op::READ))
                    && (target.info.local || target.info.supports(op::WRITE))
                    && (folders.is_empty() || target.info.local || target.info.supports(op::MKDIR))
                    && (!matches!(action, FileAction::Move)
                        || source.info.local
                        || source.info.supports(op::REMOVE_IF_REVISION))
            }
            FileAction::Copy => source.info.supports(op::COPY),
            FileAction::Move => source.info.supports(op::MOVE),
            FileAction::Rename => source.info.supports(op::RENAME),
            FileAction::Mkdir => source.info.supports(op::MKDIR),
            FileAction::Delete { .. } => source.info.supports(op::DELETE),
            // Opened by `start_properties`.
            FileAction::Properties => false,
        };
        if !supported {
            self.message = format!("{} is not supported by these plugins", action.title());
            return;
        }
        let trash = matches!(action, FileAction::Delete { permanent: false })
            && source.info.supports(op::TRASH);
        let draft = Draft {
            action,
            plugin: panel.plugin,
            path: panel.listing.path.clone(),
            names,
            folders,
            destination,
            dst: if matches!(action, FileAction::Copy | FileAction::Move) {
                other.listing.path.clone()
            } else {
                panel.listing.path.clone()
            },
            trash,
            props: None,
        };
        let fields = match action {
            FileAction::Copy | FileAction::Move => {
                let mut fields = vec![field(
                    "destination",
                    "Destination folder",
                    draft.dst.clone(),
                    true,
                )];
                if draft.names.len() == 1 {
                    fields.push(field(
                        "name",
                        "Destination name",
                        draft.names[0].clone(),
                        true,
                    ));
                }
                fields
            }
            FileAction::Rename => vec![field("name", "New name", draft.names[0].clone(), true)],
            FileAction::Mkdir => vec![field("name", "Folder name", String::new(), true)],
            FileAction::Delete { .. } | FileAction::Properties => Vec::new(),
        };
        let title = if trash {
            "Move to trash"
        } else {
            action.title()
        };
        let message = if matches!(action, FileAction::Mkdir) {
            format!("In {}", draft.path)
        } else {
            format!(
                "{} item(s) in {}\n{}\n{}",
                draft.names.len(),
                draft.path,
                draft.names.join(", "),
                if matches!(action, FileAction::Delete { .. }) && !trash {
                    "This permanently deletes these items and their contents."
                } else if destination != draft.plugin && matches!(action, FileAction::Move) {
                    "Moves between plugins never overwrite existing items."
                } else {
                    ""
                }
            )
        };
        self.forms.push_back(Form {
            plugin: draft.plugin,
            id: source.next_id(),
            q: 0,
            title: title.into(),
            message,
            fields,
            choices: vec![Choice::new("start", title), Choice::new("cancel", "Cancel")],
            focus: if matches!(action, FileAction::Delete { .. }) {
                1
            } else {
                0
            },
            scroll: None,
            error: None,
            target: FormTarget::Operation(draft),
        });
    }

    pub(super) fn submit_operation(
        &mut self,
        id: u64,
        mut draft: Draft,
        values: HashMap<String, String>,
    ) -> Result<(), String> {
        let source = self.hosts[draft.plugin].clone();
        let destination = self.hosts[draft.destination].clone();
        // Properties: the changes, or (if they need a yes first) not yet.
        let mut set = None;
        if matches!(draft.action, FileAction::Properties) {
            match self.check_properties(id, &draft, &values)? {
                Some(changes) => set = Some(changes),
                None => return Ok(()),
            }
        }
        let name = values.get("name").cloned();
        if let Some(name) = &name {
            match draft.action {
                FileAction::Mkdir => {
                    source.info.names.components(name, &source.info.sep)?;
                }
                _ => destination.info.names.check(name)?,
            }
        }
        if matches!(draft.action, FileAction::Copy | FileAction::Move) {
            draft.dst = values
                .get("destination")
                .cloned()
                .ok_or_else(|| "A destination folder is required".to_owned())?;
            if draft.dst.is_empty() {
                return Err("A destination folder is required".into());
            }
            let absolute = if destination.info.local {
                std::path::Path::new(&draft.dst).is_absolute()
            } else {
                draft.dst.starts_with(&destination.info.sep)
            };
            if !absolute {
                return Err("An absolute destination folder is required".into());
            }
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut worker = None;
        let mut replies = None;
        let mut answers = None;
        if draft.destination != draft.plugin {
            let (tx, rx) = mpsc::channel();
            // A copy asks about what is there; a move refuses it.
            let (answers_tx, answers_rx) = mpsc::channel();
            let asks = matches!(draft.action, FileAction::Copy);
            answers = asks.then_some(answers_tx);
            let work = draft.clone();
            let flag = cancelled.clone();
            worker = Some(
                thread::Builder::new()
                    .name("xcmd-cli-transfer".into())
                    .spawn(move || {
                        cross_transfer::copy(
                            cross_transfer::Copy {
                                id,
                                source,
                                destination,
                                dir: &work.path,
                                dst: &work.dst,
                                names: &work.names,
                                folders: &work.folders,
                                rename_to: name.as_deref(),
                                moving: matches!(work.action, FileAction::Move),
                                answers: asks.then_some(&answers_rx),
                                cancelled: flag,
                            },
                            |response| {
                                if tx.send(response).is_err() {
                                    eprintln!("xcmd-cli: transfer result receiver closed");
                                }
                            },
                        )
                    })
                    .map_err(|error| format!("Could not start transfer: {error}"))?,
            );
            replies = Some(rx);
        } else {
            let request = match draft.action {
                FileAction::Copy | FileAction::Move => Request::Copy {
                    id,
                    path: draft.path.clone(),
                    names: draft.names.clone(),
                    dst: draft.dst.clone(),
                    rename_to: name,
                    move_items: matches!(draft.action, FileAction::Move),
                },
                FileAction::Rename => Request::Rename {
                    id,
                    path: draft.path.clone(),
                    name: draft.names[0].clone(),
                    to: name.ok_or_else(|| "A new name is required".to_owned())?,
                },
                FileAction::Mkdir => Request::Mkdir {
                    id,
                    path: draft.path.clone(),
                    name: name.ok_or_else(|| "A folder name is required".to_owned())?,
                },
                FileAction::Delete { .. } => Request::Delete {
                    id,
                    path: draft.path.clone(),
                    names: draft.names.clone(),
                    trash: draft.trash,
                },
                FileAction::Properties => {
                    let (set, recurse) = set.ok_or("Nothing to change")?;
                    Request::SetProps { id, path: draft.path.clone(), names: draft.names.clone(), set, recurse }
                }
            };
            source
                .send(&request)
                .map_err(|error| format!("Could not start operation: {error}"))?;
        }
        self.message.clear();
        let status = format!("{} running - Esc to cancel", draft.action.title());
        self.operation = Some(Operation {
            draft,
            id,
            cancelled,
            worker,
            replies,
            answers,
            status,
        });
        self.pending.insert(id, Pending::Operation);
        Ok(())
    }

    pub(super) fn cancel_operation(&mut self) {
        if let Some(operation) = &mut self.operation {
            operation.cancelled.store(true, Ordering::Release);
            operation.status = "Cancelling; waiting for the operation's result...".into();
            if operation.worker.is_none() {
                let host = &self.hosts[operation.draft.plugin];
                if let Err(error) = host.send(&Request::Cancel {
                    id: host.next_id(),
                    target: operation.id,
                }) {
                    self.message =
                        format!("Could not cancel operation: {error}; its outcome is uncertain");
                }
            }
        }
    }

    pub(super) fn poll_operation(&mut self) {
        let mut events = Vec::new();
        let mut disconnected = false;
        if let Some(replies) = self
            .operation
            .as_ref()
            .and_then(|operation| operation.replies.as_ref())
        {
            loop {
                match replies.try_recv() {
                    Ok(response) => events.push(response),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        for response in events {
            if let Some(operation) = &self.operation {
                self.response(operation.draft.plugin, response);
            }
        }
        if disconnected && self.operation.is_some() {
            self.finish_operation(
                Some(
                    "Transfer worker stopped without a completion result; its outcome is uncertain"
                        .into(),
                ),
                None,
            );
        }
    }

    pub(super) fn operation_progress(&mut self, response: &Response) {
        if let (
            Some(operation),
            Response::Progress {
                id,
                done,
                total,
                bytes,
                current,
                skipped,
                waiting,
                ..
            },
        ) = (&mut self.operation, response)
        {
            if operation.id == *id {
                operation.status = format!(
                    "{}: {done}/{} items, {}, {skipped} skipped - {}{} - {}",
                    operation.draft.action.title(),
                    total.map_or("?".into(), |total| total.to_string()),
                    xcmd_core::fmt::size(*bytes),
                    current.as_deref().unwrap_or(""),
                    waiting
                        .as_ref()
                        .map_or(String::new(), |waiting| format!("waiting for {waiting}")),
                    if operation.cancelled.load(Ordering::Acquire) {
                        "cancelling"
                    } else {
                        "Esc to cancel"
                    },
                );
            }
        }
    }

    pub(super) fn finish_operation(&mut self, error: Option<String>, selected: Option<String>) {
        let Some(mut operation) = self.operation.take() else {
            return;
        };
        self.pending.remove(&operation.id);
        self.forms.retain(|form| form.id != operation.id);
        let mut error = error;
        if let Some(worker) = operation.worker.take() {
            if worker.join().is_err() {
                error = Some("Transfer worker panicked; its outcome is uncertain".into());
            }
        }
        self.message = error.map_or_else(
            || {
                if operation.cancelled.load(Ordering::Acquire) {
                    format!(
                        "{} finished after cancellation was requested; verify the results",
                        operation.draft.action.title()
                    )
                } else {
                    format!("{} completed", operation.draft.action.title())
                }
            },
            |error| format!("{}: {error}", operation.draft.action.title()),
        );
        for side in 0..2 {
            let panel = &self.panels[side];
            if (panel.plugin == operation.draft.plugin
                && panel.listing.path == operation.draft.path)
                || (panel.plugin == operation.draft.destination
                    && panel.listing.path == operation.draft.dst)
            {
                let plugin = panel.plugin;
                let path = panel.listing.path.clone();
                let wanted = selected
                    .clone()
                    .or_else(|| panel.selected_name().map(str::to_owned));
                if let Err(error) = self.navigate_to(side, plugin, path, wanted, false) {
                    self.message
                        .push_str(&format!("; could not refresh folder: {error}"));
                }
            }
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.cancel_operation();
        if let Some(operation) = &mut self.operation {
            if let Some(worker) = operation.worker.take() {
                if worker.join().is_err() {
                    eprintln!("xcmd-cli: transfer worker panicked during shutdown; its outcome is uncertain");
                }
            }
        }
    }
}
