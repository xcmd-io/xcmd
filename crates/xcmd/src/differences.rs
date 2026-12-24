//! The form of *Copy differences* (compare mode), in the window of the
//! operation (op_dlg.rs): what differs, in groups the user checks. It opens
//! at once and fills in while a worker reads both folders.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui::{self, vec2, FontId, Id, Response, RichText, Sense, Ui};
use xcmd_core::copy_differences::{Group, Outcome, Plan, Total, Why};

use crate::dialog::{alt_key, footer, Button};
use crate::find_dlg::checkbox;
use crate::fmt;
use crate::op_dlg::{progress_bar, OpAction};
use crate::theme::Theme;

/// Height of a line of the list of files, and how many show at once.
const ROW: f32 = 20.0;
const ROWS: usize = 8;

/// How far the worker is, and what it found.
#[derive(Default)]
pub struct Reading {
    pub folders: usize,
    pub found: Option<Result<Arc<Plan>, String>>,
}

pub struct DifferencesForm {
    /// Filled by the worker, which `stop` stops.
    pub reading: Arc<Mutex<Reading>>,
    pub stop: Arc<AtomicBool>,
    /// The groups to copy, in the order of [`Group::ALL`].
    pub chosen: [bool; 4],
    /// What was copied, filled in while it is.
    pub outcome: Arc<Mutex<Outcome>>,
    plan: Option<Arc<Plan>>,
    failed: Option<String>,
    totals: [Total; 4],
    /// The list of files is open.
    listed: bool,
    /// Its files, as numbers in the plan (those of the groups checked).
    rows: Vec<usize>,
    focus: bool,
}

impl Drop for DifferencesForm {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// How a group is called; its access key.
fn label(group: Group) -> (&'static str, char) {
    match group {
        Group::New => ("New", 'n'),
        Group::Newer => ("Changed, newer at the source", 's'),
        Group::Older => ("Changed, newer at the target", 't'),
        Group::Unclear => ("Changed, can't tell which is newer", 'w'),
    }
}

/// "12 files, 3 folders, 4.1 MB".
fn describe(total: Total) -> String {
    let mut parts = Vec::new();
    if total.files > 0 || total.folders == 0 {
        parts.push(fmt::plural(total.files, "file", "files"));
    }
    if total.folders > 0 {
        parts.push(fmt::plural(total.folders, "folder", "folders"));
    }
    if total.files > 0 {
        parts.push(fmt::size(total.bytes));
    }
    parts.join(", ")
}

/// What isn't copied: "1 folder that can't be read, 2 symbolic links".
fn left_out(plan: &Plan) -> Option<String> {
    let count = |why: Why| plan.left_out.iter().filter(|(w, _)| *w == why).count();
    let parts: Vec<String> = [
        (Why::Unreadable, "folder that can't be read", "folders that can't be read"),
        (Why::Link, "symbolic link", "symbolic links"),
        (Why::OtherKind, "file or folder in the other's way", "files or folders in the other's way"),
        (Why::Ambiguous, "name that stands for several items", "names that stand for several items"),
        (Why::Name, "name not allowed there", "names not allowed there"),
    ]
    .into_iter()
    .map(|(why, one, many)| (count(why), one, many))
    .filter(|(n, ..)| *n > 0)
    .map(|(n, one, many)| fmt::plural(n, one, many))
    .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

impl DifferencesForm {
    pub fn new() -> Self {
        DifferencesForm {
            reading: Arc::default(),
            stop: Arc::default(),
            // What is newer at the target, or might be, only if asked for.
            chosen: [true, true, false, false],
            outcome: Arc::default(),
            plan: None,
            failed: None,
            totals: [Total::default(); 4],
            listed: false,
            rows: Vec::new(),
            focus: true,
        }
    }

    pub fn plan(&self) -> Option<&Arc<Plan>> {
        self.plan.as_ref()
    }

    /// Takes what the worker found.
    pub fn receive(&mut self) {
        if self.plan.is_some() || self.failed.is_some() {
            return;
        }
        let found = self.reading.lock().unwrap_or_else(|e| e.into_inner()).found.take();
        match found {
            Some(Ok(plan)) => {
                self.totals = Group::ALL.map(|group| plan.total(group));
                self.plan = Some(plan);
                self.focus = true;
                self.list();
            }
            Some(Err(message)) => {
                self.failed = Some(message);
                self.focus = true;
            }
            None => {}
        }
    }

    /// The groups checked that hold anything.
    pub fn groups(&self) -> [bool; 4] {
        std::array::from_fn(|i| self.chosen[i] && self.totals[i] != Total::default())
    }

    /// All that is checked.
    pub fn total(&self) -> Total {
        let mut sum = Total::default();
        for (total, _) in self.totals.iter().zip(self.groups()).filter(|(_, chosen)| *chosen) {
            sum.files += total.files;
            sum.folders += total.folders;
            sum.bytes = sum.bytes.saturating_add(total.bytes);
        }
        sum
    }

    fn differs(&self) -> bool {
        self.totals.iter().any(|total| *total != Total::default())
    }

    /// Makes the list's rows again.
    fn list(&mut self) {
        let Some(plan) = &self.plan else { return };
        let chosen = self.chosen;
        let shown = |group: Group| Group::ALL.iter().position(|g| *g == group).is_some_and(|i| chosen[i]);
        self.rows = (0..plan.files.len()).filter(|&i| shown(plan.files[i].group)).collect();
    }

    /// The button that starts: "Copy 17 files".
    fn go(&self) -> String {
        match self.total() {
            total if total.files > 0 => format!("Copy {}", fmt::plural(total.files, "file", "files")),
            total if total.folders > 0 => format!("Create {}", fmt::plural(total.folders, "folder", "folders")),
            _ => "Copy".to_owned(),
        }
    }

    /// Draws the form below the two folders. Returns what was done, and
    /// whether the keyboard is on one of its buttons or boxes.
    pub fn ui(&mut self, ui: &mut Ui, theme: &Theme, own_window: bool, ours: bool) -> (Option<OpAction>, bool) {
        self.receive();
        let id = Id::unique("xcmd-differences").with(Arc::as_ptr(&self.outcome) as usize);
        let mut inside: Vec<Response> = Vec::new();
        ui.add_space(14.0);
        let mut changed = false;
        match (&self.plan, &self.failed) {
            (_, Some(message)) => {
                ui.add(egui::Label::new(RichText::new(message.as_str()).size(12.5).color(theme.error)).wrap());
            }
            (None, None) => {
                progress_bar(ui, theme, None);
                ui.add_space(6.0);
                let folders = self.reading.lock().map_or(0, |r| r.folders);
                let text = format!("Comparing… {} read", fmt::plural(folders, "folder", "folders"));
                ui.label(RichText::new(text).size(12.5).color(theme.muted));
            }
            (Some(plan), None) => {
                if !self.differs() {
                    ui.label(RichText::new("Nothing to copy: the target has it all.").size(13.5).color(theme.text));
                }
                for (i, group) in Group::ALL.into_iter().enumerate() {
                    if self.totals[i] == Total::default() {
                        continue;
                    }
                    let (name, key) = label(group);
                    if alt_key(ui, key, ours) {
                        self.chosen[i] = !self.chosen[i];
                        changed = true;
                    }
                    let what = describe(self.totals[i]);
                    let row = ui.horizontal(|ui| {
                        let r = checkbox(ui, theme, id.with(i), &mut self.chosen[i], &format!("{name}: {what}"), Some(key), true, None);
                        changed |= r.clicked();
                        r
                    });
                    inside.push(row.inner);
                }
                if let Some(text) = left_out(plan) {
                    ui.add_space(8.0);
                    ui.add(egui::Label::new(RichText::new(format!("Not copied: {text}")).size(12.5).color(theme.muted)).wrap());
                }
                if !plan.files.is_empty() || !plan.left_out.is_empty() {
                    ui.add_space(6.0);
                    if alt_key(ui, 'l', ours) {
                        self.listed = !self.listed;
                    }
                    inside.push(checkbox(ui, theme, id.with("list"), &mut self.listed, "List them", Some('l'), true, None));
                }
                if self.listed {
                    self.files(ui, theme, plan);
                }
            }
        }
        if changed {
            self.list();
        }
        ui.add_space(16.0);
        // The buttons have an id of their own, so that what opens above them
        // doesn't take the focus away.
        let own_id = || egui::UiBuilder::new().scope_id(id.with("buttons"));
        let ready = self.total() != Total::default();
        let go = self.go();
        let nothing = self.failed.is_some() || (self.plan.is_some() && !self.differs());
        let action = if nothing {
            let b = ui.scope_builder(own_id(), |ui| footer(ui, theme, own_window, &[Button::plain("Close")])).inner;
            if self.focus {
                b[0].request_focus();
                self.focus = false;
            }
            let action = b[0].clicked().then_some(OpAction::Close);
            inside.extend(b);
            action
        } else {
            let b = ui.scope_builder(own_id(), |ui| footer(ui, theme, own_window, &[Button::plain("Cancel"), Button::primary(&go).enabled(ready)])).inner;
            // Enter copies, once there is something to.
            if self.focus && self.plan.is_some() {
                b[if ready { 1 } else { 0 }].request_focus();
                self.focus = false;
            }
            let action = if b[0].clicked() {
                Some(OpAction::Close)
            } else if ready && b[1].clicked() {
                Some(OpAction::Start)
            } else {
                None
            };
            inside.extend(b);
            action
        };
        (action, inside.iter().any(|r| r.has_focus()))
    }

    /// The files checked, then what isn't copied and why.
    fn files(&self, ui: &mut Ui, theme: &Theme, plan: &Plan) {
        ui.add_space(4.0);
        let count = self.rows.len() + plan.left_out.len();
        let height = ROW * count.clamp(1, ROWS) as f32;
        egui::ScrollArea::vertical().id_salt("xcmd-differences-files").max_height(height).min_scrolled_height(height).auto_shrink([false, false]).show_rows(
            ui,
            ROW,
            count,
            |ui, range| {
                for i in range {
                    let (mark, color, text) = match self.rows.get(i) {
                        Some(&file) => {
                            let file = &plan.files[file];
                            let new = file.group == Group::New;
                            (if new { "+" } else { "~" }, if new { theme.added } else { theme.changed }, file.shown.clone())
                        }
                        None => {
                            let (why, path) = &plan.left_out[i - self.rows.len()];
                            let why = match why {
                                Why::Unreadable => "can't be read",
                                Why::Link => "symbolic link",
                                Why::OtherKind => "a file and a folder",
                                Why::Ambiguous => "several items",
                                Why::Name => "name not allowed",
                            };
                            ("!", theme.muted, format!("{path} ({why})"))
                        }
                    };
                    let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
                    let y = rect.center().y;
                    ui.painter().text(egui::pos2(rect.left() + 6.0, y), egui::Align2::CENTER_CENTER, mark, FontId::proportional(12.5), color);
                    let galley = crate::panel::elide_end(ui, &text, FontId::proportional(12.5), theme.text, rect.width() - 24.0);
                    ui.painter().galley(egui::pos2(rect.left() + 18.0, y - galley.size().y / 2.0), galley, theme.text);
                    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &text));
                    r.on_hover_text(text);
                }
            },
        );
    }
}

/// What was done, said when done: "Copied 17 files; 1 changed meanwhile and
/// was left as it is".
pub fn done_note(outcome: &Outcome) -> String {
    let mut note = match (outcome.files, outcome.folders) {
        (0, 0) => "Nothing was copied".to_owned(),
        (0, folders) => format!("Created {}", fmt::plural(folders, "folder", "folders")),
        (files, _) => format!("Copied {}", fmt::plural(files, "file", "files")),
    };
    if outcome.changed > 0 {
        note.push_str(&match outcome.changed {
            1 => "; 1 changed meanwhile and was left as it is".to_owned(),
            n => format!("; {n} changed meanwhile and were left as they are"),
        });
    }
    if outcome.skipped > 0 {
        note.push_str(&format!("; {} skipped", outcome.skipped));
    }
    note
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_what_is_copied_and_what_was() {
        assert_eq!(describe(Total { files: 12, folders: 3, bytes: 2048 }), "12 files, 3 folders, 2.0 KB");
        assert_eq!(describe(Total { files: 0, folders: 1, bytes: 0 }), "1 folder");
        assert_eq!(describe(Total { files: 1, folders: 0, bytes: 5 }), "1 file, 5 B");
        let done = |files, folders, changed, skipped| done_note(&Outcome { files, folders, changed, skipped });
        assert_eq!(done(17, 2, 1, 0), "Copied 17 files; 1 changed meanwhile and was left as it is");
        assert_eq!(done(1, 0, 2, 3), "Copied 1 file; 2 changed meanwhile and were left as they are; 3 skipped");
        assert_eq!(done(0, 2, 0, 0), "Created 2 folders");
        assert_eq!(done(0, 0, 0, 0), "Nothing was copied");
    }

    #[test]
    fn only_what_is_checked_and_there_is_copied() {
        let mut form = DifferencesForm::new();
        let some = Total { files: 2, folders: 0, bytes: 10 };
        form.totals = [Total::default(), some, some, Total::default()];
        assert_eq!(form.groups(), [false, true, false, false]);
        assert_eq!((form.total(), form.go().as_str()), (some, "Copy 2 files"));
        form.chosen[2] = true;
        assert_eq!(form.go(), "Copy 4 files");
        form.chosen = [true, false, false, true];
        assert_eq!((form.total(), form.go().as_str()), (Total::default(), "Copy"));
        // Closing it stops the worker.
        let stop = form.stop.clone();
        drop(form);
        assert!(stop.load(Ordering::Acquire));
    }
}
